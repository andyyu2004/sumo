//! A small AST for the subset of Sumo Logic's metrics query language this tool
//! generates, plus rendering back to query strings.
//!
//! A [`Query`] is one metrics row: a selector followed by a pipeline of
//! operators (`metric=foo bar=baz | rate | sum by pod`). A [`Formula`] is a
//! join/result expression that combines rows by id (`(#A / #B) * 100`), which
//! Sumo evaluates as its own row.

use std::fmt::{self, Write};

/// A single Sumo metrics query row.
#[derive(Debug, Clone)]
pub struct Query {
    pub selector: Selector,
    pub ops: Vec<Op>,
}

/// The leading `metric=... key=value` selector of a query.
#[derive(Debug, Clone, Default)]
pub struct Selector {
    pub metric: Option<String>,
    pub filters: Vec<Filter>,
}

/// A single `key=value` (or negated `key=!value`) selector filter.
#[derive(Debug, Clone)]
pub struct Filter {
    pub key: String,
    pub negated: bool,
    pub value: String,
}

/// A pipeline operator applied after the selector.
#[derive(Debug, Clone)]
pub enum Op {
    /// Per-second rate of change.
    Rate,
    /// Difference between consecutive values.
    Delta,
    /// An aggregation, optionally grouped `by` some dimensions.
    Aggregate { func: Agg, by: Vec<String> },
}

/// A Sumo aggregation reducer.
#[derive(Debug, Clone, Copy)]
pub enum Agg {
    Sum,
    Avg,
    Min,
    Max,
    Count,
}

impl Agg {
    fn as_str(self) -> &'static str {
        match self {
            Agg::Sum => "sum",
            Agg::Avg => "avg",
            Agg::Min => "min",
            Agg::Max => "max",
            Agg::Count => "count",
        }
    }
}

/// A result expression combining rows (referenced by 0-based index → `#A`,
/// `#B`, …), scalars, arithmetic, and an optional `where` value filter.
#[derive(Debug, Clone)]
pub enum Formula {
    /// A reference to a row by its 0-based index (`#A` == 0).
    Row(usize),
    /// A scalar constant.
    Scalar(f64),
    /// Unary negation.
    Neg(Box<Formula>),
    /// Arithmetic between two sub-expressions.
    Binary {
        lhs: Box<Formula>,
        op: BinOp,
        rhs: Box<Formula>,
    },
    /// `<inner> | where _value <op> <value>`.
    Filter {
        inner: Box<Formula>,
        op: Cmp,
        value: f64,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

impl BinOp {
    fn as_str(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Mod => "%",
            BinOp::Pow => "^",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Cmp {
    Gt,
    Lt,
    Ge,
    Le,
    Eq,
    Ne,
}

impl Cmp {
    fn as_str(self) -> &'static str {
        match self {
            Cmp::Gt => ">",
            Cmp::Lt => "<",
            Cmp::Ge => ">=",
            Cmp::Le => "<=",
            Cmp::Eq => "==",
            Cmp::Ne => "!=",
        }
    }

    /// The comparison you get by swapping the operands (`a < b` ⇔ `b > a`).
    pub fn flipped(self) -> Cmp {
        match self {
            Cmp::Gt => Cmp::Lt,
            Cmp::Lt => Cmp::Gt,
            Cmp::Ge => Cmp::Le,
            Cmp::Le => Cmp::Ge,
            Cmp::Eq => Cmp::Eq,
            Cmp::Ne => Cmp::Ne,
        }
    }
}

impl Formula {
    /// If this formula is nothing but a bare `#X` reference, return that row's
    /// index. Such a result needs no dedicated join row — the referenced row is
    /// the answer.
    pub fn as_bare_row(&self) -> Option<usize> {
        match self {
            Formula::Row(i) => Some(*i),
            _ => None,
        }
    }

    /// Whether this expression references at least one row (i.e. is a metric
    /// expression rather than a pure scalar constant).
    pub fn references_row(&self) -> bool {
        match self {
            Formula::Row(_) => true,
            Formula::Scalar(_) => false,
            Formula::Neg(inner) => inner.references_row(),
            Formula::Binary { lhs, rhs, .. } => lhs.references_row() || rhs.references_row(),
            Formula::Filter { inner, .. } => inner.references_row(),
        }
    }

    /// Render as a join row: the arithmetic expression, an optional
    /// `along <dims>` qualifier (Sumo's label-matched join — without it a
    /// vector÷vector op cross-joins), then any `| where` value filter. The
    /// `along` goes after the arithmetic but before `| where`, which is the
    /// only placement Sumo accepts.
    pub fn render_join(&self, along: &[String]) -> String {
        let along_clause = if along.is_empty() {
            String::new()
        } else {
            format!(" along {}", along.join(", "))
        };
        match self {
            Formula::Filter { inner, op, value } => format!(
                "{inner}{along_clause} | where _value {} {}",
                op.as_str(),
                fmt_scalar(*value)
            ),
            other => format!("{other}{along_clause}"),
        }
    }
}

/// The row letter for a 0-based index: 0 → `A`, 1 → `B`, …
pub fn row_letter(index: usize) -> char {
    (b'A' + (index % 26) as u8) as char
}

/// Render a scalar without a trailing `.0` for whole numbers.
fn fmt_scalar(v: f64) -> String {
    if v.fract() == 0.0 && v.is_finite() {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Whether a selector value can be written bare or needs double quotes.
fn is_bare_value(v: &str) -> bool {
    !v.is_empty()
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '*'))
}

impl fmt::Display for Filter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = if is_bare_value(&self.value) {
            self.value.clone()
        } else {
            format!("\"{}\"", self.value.replace('"', "\\\""))
        };
        // Sumo negates by prefixing the value with `!`, e.g. `key=!value`.
        if self.negated {
            write!(f, "{}=!{}", self.key, value)
        } else {
            write!(f, "{}={}", self.key, value)
        }
    }
}

impl fmt::Display for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.render(None))
    }
}

impl Query {
    /// Render the query. When `quantize` is set (e.g. `"quantize to 5m"`), that
    /// operator is inserted right after the selector — where Sumo requires it.
    fn render(&self, quantize: Option<&str>) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(metric) = &self.selector.metric {
            parts.push(format!("metric={metric}"));
        }
        for filter in &self.selector.filters {
            parts.push(filter.to_string());
        }
        // A selector with nothing in it matches everything.
        if parts.is_empty() {
            parts.push("*".to_string());
        }
        let mut out = parts.join(" ");

        if let Some(q) = quantize {
            out.push_str(" | ");
            out.push_str(q);
        }

        for op in &self.ops {
            match op {
                Op::Rate => out.push_str(" | rate"),
                Op::Delta => out.push_str(" | delta"),
                Op::Aggregate { func, by } => {
                    out.push_str(" | ");
                    out.push_str(func.as_str());
                    if !by.is_empty() {
                        out.push_str(" by ");
                        out.push_str(&by.join(", "));
                    }
                }
            }
        }
        out
    }

    /// Render for the Sumo UI's Metrics Explorer, with an inline `quantize to`
    /// operator. The Metrics Query API rejects that operator in the query string
    /// (it takes quantization as a request field), but the UI accepts it, so
    /// this form is directly pasteable. `interval` is like `"5m"`; `using` is an
    /// optional rollup (`min`/`max`/…), omitted for the default `avg`.
    pub fn to_ui(&self, interval: &str, using: Option<&str>) -> String {
        let clause = match using {
            Some(r) => format!("quantize to {interval} using {r}"),
            None => format!("quantize to {interval}"),
        };
        self.render(Some(&clause))
    }
}

impl fmt::Display for Formula {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Formula::Row(i) => write!(f, "#{}", row_letter(*i)),
            Formula::Scalar(v) => write!(f, "{}", fmt_scalar(*v)),
            Formula::Neg(inner) => write!(f, "-{}", parenthesize(inner)),
            Formula::Binary { lhs, op, rhs } => {
                write!(
                    f,
                    "{} {} {}",
                    parenthesize(lhs),
                    op.as_str(),
                    parenthesize(rhs)
                )
            }
            Formula::Filter { inner, op, value } => {
                write!(
                    f,
                    "{} | where _value {} {}",
                    inner,
                    op.as_str(),
                    fmt_scalar(*value)
                )
            }
        }
    }
}

/// Wrap compound sub-expressions in parentheses so operator precedence in the
/// generated Sumo query matches the PromQL we came from.
fn parenthesize(formula: &Formula) -> String {
    match formula {
        Formula::Binary { .. } | Formula::Filter { .. } => {
            let mut s = String::new();
            let _ = write!(s, "({formula})");
            s
        }
        _ => formula.to_string(),
    }
}
