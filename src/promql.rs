//! Best-effort translation of a subset of PromQL into Sumo Logic metrics
//! queries.
//!
//! We parse PromQL with the `promql-parser` crate and lower its AST into our
//! own [`sumoql`] AST: leaf vector expressions become metrics rows (`#A`, `#B`,
//! …) and the surrounding arithmetic/comparisons become a join [`Formula`].
//!
//! This is deliberately partial. Anything without a faithful Sumo equivalent
//! (regex label matchers, `without`, vector matching modifiers, most
//! functions, subqueries) is rejected with a clear error rather than silently
//! mistranslated — a plausible-but-wrong metrics query is worse than none.

use std::time::Duration;

use anyhow::{Result, bail};
use promql_parser::label::MatchOp;
use promql_parser::parser::{self, Expr, LabelModifier, VectorMatchCardinality};

use crate::sumoql::{Agg, BinOp, Cmp, Filter, Formula, Op, Query, Selector};

/// A translated leaf row: the metric query plus the PromQL range window it was
/// derived from (if any). The range is used to infer per-row quantization —
/// Sumo has no in-query window, so `rate(foo[5m])` becomes `metric=foo | rate`
/// quantized to 5m buckets.
pub struct LeafRow {
    pub query: Query,
    pub range: Option<Duration>,
}

/// The result of translating a PromQL query.
pub struct Transpiled {
    /// Leaf metric queries, in the order they become rows `A`, `B`, `C`, …
    pub rows: Vec<LeafRow>,
    /// The result expression referencing those rows.
    pub formula: Formula,
    /// Dimensions to join the result rows along (from `by (...)` / `on (...)`).
    /// Rendered as Sumo's `along` operator so a vector÷vector op matches series
    /// by these labels instead of cross-joining.
    pub along: Vec<String>,
}

/// Parse and translate a PromQL query string.
pub fn transpile(input: &str) -> Result<Transpiled> {
    let expr = parser::parse(input).map_err(|e| anyhow::anyhow!("PromQL parse error: {e}"))?;
    let mut ctx = Ctx::default();
    let formula = ctx.lower(&expr)?;
    Ok(Transpiled {
        rows: ctx.rows,
        formula,
        along: ctx.join_dims,
    })
}

#[derive(Default)]
struct Ctx {
    rows: Vec<LeafRow>,
    join_dims: Vec<String>,
}

impl Ctx {
    /// Register a leaf query as a new row and return a reference to it.
    fn push_row(&mut self, query: Query, range: Option<Duration>) -> Formula {
        let idx = self.rows.len();
        self.rows.push(LeafRow { query, range });
        Formula::Row(idx)
    }

    /// Lower a PromQL expression into a Sumo [`Formula`], creating rows as needed.
    fn lower(&mut self, expr: &Expr) -> Result<Formula> {
        match expr {
            Expr::NumberLiteral(n) => Ok(Formula::Scalar(n.val)),
            Expr::Paren(p) => self.lower(&p.expr),
            Expr::Unary(u) => Ok(Formula::Neg(Box::new(self.lower(&u.expr)?))),
            Expr::VectorSelector(vs) => {
                let selector = self.selector_from(vs)?;
                Ok(self.push_row(
                    Query {
                        selector,
                        ops: Vec::new(),
                    },
                    None,
                ))
            }
            Expr::MatrixSelector(_) => bail!(
                "a range selector like `foo[5m]` only means something inside a function such as \
                 rate(); it can't be translated on its own"
            ),
            Expr::Call(call) => self.lower_call(call),
            Expr::Aggregate(agg) => self.lower_aggregate(agg),
            Expr::Binary(bin) => self.lower_binary(bin),
            Expr::StringLiteral(_) => bail!("string literals have no metrics equivalent"),
            Expr::Subquery(_) => bail!("subqueries are not supported"),
            Expr::Extension(_) => bail!("extension expressions are not supported"),
        }
    }

    /// Build a Sumo selector from a PromQL vector selector.
    fn selector_from(&mut self, vs: &parser::VectorSelector) -> Result<Selector> {
        if vs.offset.is_some() {
            bail!(
                "`offset` isn't supported; it would shift the time range and silently change the \
                 result. Use --from/--to to select the window instead"
            );
        }
        if vs.at.is_some() {
            bail!("`@` modifier isn't supported; it has no Sumo equivalent");
        }

        let mut metric = vs.name.clone();
        let mut filters = Vec::new();
        for m in &vs.matchers.matchers {
            // The metric name may arrive as a `__name__` matcher rather than `name`.
            if m.name == "__name__" {
                if let MatchOp::Equal = m.op {
                    metric.get_or_insert_with(|| m.value.clone());
                    continue;
                }
                bail!("only exact metric names are supported (`__name__=~...` can't translate)");
            }
            // PromQL regex is anchored, and Sumo selector globs (`*`) are too, so
            // a pattern that's just literals with `.*` maps faithfully to a glob.
            // Real regex (alternation, char classes, `.`/`+`/`?`, …) can't, and
            // Sumo has no negated glob, so `!~` only translates a pure literal.
            let (negated, value) = match m.op {
                MatchOp::Equal => (false, m.value.clone()),
                MatchOp::NotEqual => (true, m.value.clone()),
                MatchOp::Re(_) => {
                    let glob = regex_to_glob(&m.value).ok_or_else(|| {
                        anyhow::anyhow!(
                            "regex `{}` on `{}` can't map to a Sumo glob; only literals with `.*` \
                             translate (e.g. `foo=~\"bar.*\"` → `foo=bar*`)",
                            m.value,
                            m.name
                        )
                    })?;
                    (false, glob)
                }
                MatchOp::NotRe(_) => {
                    let glob = regex_to_glob(&m.value).ok_or_else(|| {
                        anyhow::anyhow!(
                            "regex `{}` on `{}` can't map to a Sumo glob",
                            m.value,
                            m.name
                        )
                    })?;
                    if glob.contains('*') {
                        bail!(
                            "negated regex `{}` on `{}` needs a negated wildcard, which Sumo \
                             doesn't support",
                            m.value,
                            m.name
                        );
                    }
                    (true, glob)
                }
            };
            filters.push(Filter {
                key: m.name.clone(),
                negated,
                value,
            });
        }

        Ok(Selector { metric, filters })
    }

    /// Lower a function call. Only rate-like functions are supported.
    fn lower_call(&mut self, call: &parser::Call) -> Result<Formula> {
        let op = match call.func.name {
            "rate" | "irate" => Op::Rate,
            "increase" | "delta" | "idelta" => Op::Delta,
            other => bail!(
                "function `{other}()` isn't supported; only rate/irate/increase/delta translate \
                 (wrap a metric selector, e.g. rate(foo[5m]))"
            ),
        };

        let [arg] = call.args.args.as_slice() else {
            bail!(
                "`{}()` expects a single range-vector argument",
                call.func.name
            );
        };

        // The argument is normally a matrix selector (`foo[5m]`); accept a bare
        // vector selector too. Sumo has no in-query window, so we carry the
        // range up to become this row's quantization.
        let (vs, range) = match arg.as_ref() {
            Expr::MatrixSelector(ms) => (&ms.vs, Some(ms.range)),
            Expr::VectorSelector(vs) => (vs, None),
            _ => bail!(
                "`{}()` must wrap a metric selector, e.g. {}(foo[5m])",
                call.func.name,
                call.func.name
            ),
        };

        let selector = self.selector_from(vs)?;
        Ok(self.push_row(
            Query {
                selector,
                ops: vec![op],
            },
            range,
        ))
    }

    /// Lower an aggregation (`sum by (pod)(...)`). The inner expression must be
    /// a single metric row so we can append the aggregation to its pipeline.
    fn lower_aggregate(&mut self, agg: &parser::AggregateExpr) -> Result<Formula> {
        let func = match agg.op.to_string().as_str() {
            "sum" => Agg::Sum,
            "avg" => Agg::Avg,
            "min" => Agg::Min,
            "max" => Agg::Max,
            "count" => Agg::Count,
            other => bail!("aggregation `{other}` isn't supported; use sum/avg/min/max/count"),
        };

        let by = match &agg.modifier {
            None => Vec::new(),
            Some(LabelModifier::Include(labels)) => labels.labels.clone(),
            Some(LabelModifier::Exclude(_)) => {
                bail!("`without (...)` isn't supported; Sumo groups with `by` only")
            }
        };

        let inner = self.lower(&agg.expr)?;
        let Formula::Row(idx) = inner else {
            bail!("aggregation must wrap a metric selector, not a computed expression");
        };
        self.rows[idx].query.ops.push(Op::Aggregate { func, by });
        Ok(Formula::Row(idx))
    }

    /// Lower a binary expression: arithmetic becomes a join formula, a
    /// comparison against a scalar becomes a `where` value filter.
    fn lower_binary(&mut self, bin: &parser::BinaryExpr) -> Result<Formula> {
        if bin
            .modifier
            .as_ref()
            .is_some_and(|m| !matches!(m.card, VectorMatchCardinality::OneToOne))
        {
            bail!("`group_left`/`group_right` (many-to-one matching) isn't supported");
        }

        let lhs = self.lower(&bin.lhs)?;
        let rhs = self.lower(&bin.rhs)?;
        let token = bin.op.to_string();

        if let Some(op) = binop(&token) {
            // A vector÷vector op needs Sumo's `along` operator to match series by
            // label, or it cross-joins. Work out which labels to join on.
            if lhs.references_row() && rhs.references_row() {
                let dims = self.join_dimensions(bin, &lhs, &rhs)?;
                self.set_join_dims(dims);
            }
            return Ok(Formula::Binary {
                lhs: Box::new(lhs),
                op,
                rhs: Box::new(rhs),
            });
        }

        if let Some(cmp) = cmp(&token) {
            // A comparison filters a series against a scalar threshold.
            return match (lhs, rhs) {
                (vector, Formula::Scalar(v)) => Ok(Formula::Filter {
                    inner: Box::new(vector),
                    op: cmp,
                    value: v,
                }),
                (Formula::Scalar(v), vector) => Ok(Formula::Filter {
                    inner: Box::new(vector),
                    op: cmp.flipped(),
                    value: v,
                }),
                _ => bail!(
                    "comparing two series (`{token}`) isn't supported; compare against a scalar, \
                     e.g. `... {token} 0.5`"
                ),
            };
        }

        bail!("binary operator `{token}` isn't supported")
    }

    /// Work out which dimensions a vector÷vector op should join along. In order
    /// of preference: an explicit `on (...)`, then the `by (...)` labels the
    /// operands were aggregated with. Without either, Sumo would cross-join
    /// every series, so we refuse.
    fn join_dimensions(
        &self,
        bin: &parser::BinaryExpr,
        lhs: &Formula,
        rhs: &Formula,
    ) -> Result<Vec<String>> {
        if let Some(m) = &bin.modifier {
            match &m.matching {
                Some(LabelModifier::Include(labels)) if !labels.labels.is_empty() => {
                    return Ok(labels.labels.clone());
                }
                Some(LabelModifier::Include(_)) => {
                    bail!("`on ()` with no labels can't map to Sumo's `along` operator")
                }
                Some(LabelModifier::Exclude(_)) => bail!(
                    "`ignoring (...)` isn't supported; use `on (...)` or aggregate both sides \
                     `by (...)` the same labels"
                ),
                None => {}
            }
        }

        if let Some(by) = self.agg_by_labels(lhs).or_else(|| self.agg_by_labels(rhs)) {
            return Ok(by);
        }

        bail!(
            "dividing two metrics needs matching dimensions, but neither side is aggregated \
             `by (...)` and there's no `on (...)` — Sumo would cross-join every series. Aggregate \
             both sides by the same labels, e.g. `sum by (pod)(...) / sum by (pod)(...)`"
        )
    }

    /// The `by` labels of the aggregation on a bare row reference, if any.
    fn agg_by_labels(&self, formula: &Formula) -> Option<Vec<String>> {
        let Formula::Row(idx) = formula else {
            return None;
        };
        self.rows[*idx]
            .query
            .ops
            .iter()
            .rev()
            .find_map(|op| match op {
                Op::Aggregate { by, .. } if !by.is_empty() => Some(by.clone()),
                _ => None,
            })
    }

    /// Record the dimensions to join along. The whole result joins along one set
    /// of labels; if a later op names different ones, keep the first.
    fn set_join_dims(&mut self, dims: Vec<String>) {
        if self.join_dims.is_empty() {
            self.join_dims = dims;
        }
    }
}

/// Translate an (anchored) PromQL regex into a Sumo selector glob, or `None` if
/// it uses any regex feature beyond literal text and `.*`. Explicit `^`/`$`
/// anchors are stripped since PromQL matches are already fully anchored.
fn regex_to_glob(re: &str) -> Option<String> {
    let re = re.strip_prefix('^').unwrap_or(re);
    let re = re.strip_suffix('$').unwrap_or(re);
    let mut out = String::new();
    let mut chars = re.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // `.*` → `*`; a bare `.` or any other metacharacter isn't a glob.
            '.' if chars.peek() == Some(&'*') => {
                chars.next();
                out.push('*');
            }
            '.' | '*' | '+' | '?' | '|' | '(' | ')' | '[' | ']' | '{' | '}' | '\\' | '^' | '$' => {
                return None;
            }
            _ => out.push(c),
        }
    }
    Some(out)
}

fn binop(token: &str) -> Option<BinOp> {
    Some(match token {
        "+" => BinOp::Add,
        "-" => BinOp::Sub,
        "*" => BinOp::Mul,
        "/" => BinOp::Div,
        "%" => BinOp::Mod,
        "^" => BinOp::Pow,
        _ => return None,
    })
}

fn cmp(token: &str) -> Option<Cmp> {
    Some(match token {
        ">" => Cmp::Gt,
        "<" => Cmp::Lt,
        ">=" => Cmp::Ge,
        "<=" => Cmp::Le,
        "==" => Cmp::Eq,
        "!=" => Cmp::Ne,
        _ => return None,
    })
}

/// Format a duration compactly (e.g. `5m`, `1h30m`) for display.
pub(crate) fn fmt_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 {
        return "0s".to_string();
    }
    let mut out = String::new();
    let units = [("d", 86_400), ("h", 3_600), ("m", 60), ("s", 1)];
    let mut rem = secs;
    for (label, size) in units {
        let n = rem / size;
        if n > 0 {
            out.push_str(&format!("{n}{label}"));
            rem %= size;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Render a transpiled query the way the CLI does: leaf rows `A: ...`, then
    /// the join formula (with `along`) unless the result is just a bare row.
    fn render(input: &str) -> String {
        let t = transpile(input).expect("should transpile");
        let mut lines: Vec<String> = t
            .rows
            .iter()
            .enumerate()
            .map(|(i, leaf)| format!("{}: {}", crate::sumoql::row_letter(i), leaf.query))
            .collect();
        if t.formula.as_bare_row().is_none() {
            lines.push(format!("=> {}", t.formula.render_join(&t.along)));
        }
        lines.join("\n")
    }

    #[test]
    fn bare_selector() {
        assert_eq!(render("up"), "A: metric=up");
    }

    #[test]
    fn selector_with_matchers() {
        assert_eq!(
            render(r#"node_cpu{mode!="idle",cpu="0"}"#),
            "A: metric=node_cpu mode=!idle cpu=0"
        );
    }

    #[test]
    fn rate_and_aggregation() {
        assert_eq!(
            render(r#"sum by (pod) (rate(http_requests_total{job="api"}[5m]))"#),
            "A: metric=http_requests_total job=api | rate | sum by pod"
        );
    }

    #[test]
    fn ratio_of_aggregated_rates_joins_along() {
        assert_eq!(
            render("sum by (pod)(rate(a_total[5m])) / sum by (pod)(rate(b_total[5m])) * 100"),
            "A: metric=a_total | rate | sum by pod\n\
             B: metric=b_total | rate | sum by pod\n\
             => (#A / #B) * 100 along pod"
        );
    }

    #[test]
    fn raw_ratio_without_grouping_is_rejected() {
        // No `by`/`on` → Sumo would cross-join, so we refuse rather than guess.
        assert!(transpile("rate(a_total[5m]) / rate(b_total[5m])").is_err());
    }

    #[test]
    fn explicit_on_becomes_along() {
        assert_eq!(
            render("foo / on (pod) bar"),
            "A: metric=foo\nB: metric=bar\n=> #A / #B along pod"
        );
    }

    #[test]
    fn comparison_becomes_where() {
        assert_eq!(
            render("rate(errors[5m]) > 0.5"),
            "A: metric=errors | rate\n=> #A | where _value > 0.5"
        );
    }

    #[test]
    fn scalar_on_left_flips_comparison() {
        assert_eq!(
            render("0.5 < rate(errors[5m])"),
            render("rate(errors[5m]) > 0.5")
        );
    }

    #[test]
    fn name_matcher_is_the_metric() {
        assert_eq!(render(r#"{__name__="up",host="a"}"#), "A: metric=up host=a");
    }

    #[test]
    fn regex_prefix_becomes_glob() {
        assert_eq!(render(r#"foo{job=~"api.*"}"#), "A: metric=foo job=api*");
    }

    #[test]
    fn regex_contains_becomes_glob() {
        assert_eq!(
            render(r#"foo{pod=~".*redis.*"}"#),
            "A: metric=foo pod=*redis*"
        );
    }

    #[test]
    fn regex_pure_literal_is_exact() {
        assert_eq!(render(r#"foo{pod=~"exact"}"#), "A: metric=foo pod=exact");
    }

    #[test]
    fn negated_literal_regex_translates() {
        assert_eq!(render(r#"foo{pod!~"redis"}"#), "A: metric=foo pod=!redis");
    }

    #[test]
    fn rejects_complex_regex() {
        // Alternation, char classes, bare `.`, `.+` — no faithful glob.
        assert!(transpile(r#"foo{job=~"a|b"}"#).is_err());
        assert!(transpile(r#"foo{job=~"a.b"}"#).is_err());
        assert!(transpile(r#"foo{job=~"a.+"}"#).is_err());
    }

    #[test]
    fn rejects_negated_glob() {
        // Sumo can't negate a wildcard.
        assert!(transpile(r#"foo{pod!~"redis.*"}"#).is_err());
    }

    #[test]
    fn rejects_without() {
        assert!(transpile("sum without (pod) (foo)").is_err());
    }

    #[test]
    fn rejects_unknown_function() {
        assert!(transpile("histogram_quantile(0.9, rate(foo[5m]))").is_err());
    }

    #[test]
    fn rejects_two_vector_comparison() {
        assert!(transpile("foo > bar").is_err());
    }

    #[test]
    fn rejects_subquery() {
        assert!(transpile("rate(foo[5m])[1h:5m]").is_err());
    }

    #[test]
    fn captures_range_per_row() {
        let t = transpile("sum by (pod)(rate(a[5m])) / sum by (pod)(rate(b[1h]))").unwrap();
        assert_eq!(t.rows[0].range, Some(Duration::from_secs(300)));
        assert_eq!(t.rows[1].range, Some(Duration::from_secs(3600)));
        assert_eq!(t.along, vec!["pod".to_string()]);
    }

    #[test]
    fn bare_selector_has_no_range() {
        let t = transpile("up").unwrap();
        assert_eq!(t.rows[0].range, None);
    }

    #[test]
    fn rejects_offset() {
        assert!(transpile("foo offset 5m").is_err());
    }

    #[test]
    fn rejects_at_modifier() {
        assert!(transpile("foo @ 1609459200").is_err());
    }

    #[test]
    fn rejects_ignoring() {
        // `ignoring` can't map to `along` (which needs a positive label list).
        assert!(transpile("foo / ignoring(instance) bar").is_err());
    }

    #[test]
    fn rejects_group_left() {
        assert!(transpile("foo / on(instance) group_left bar").is_err());
    }
}
