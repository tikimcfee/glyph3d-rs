//! Step-bounded [`ProbeExpr`] evaluator and [`ProbeValue`] runtime values.

use super::expr_parse::{parse_expr, BinOp, Expr, Func, Seg};
use super::schema::{MAX_EXPR_LEN, MAX_EXPR_STEPS, MAX_EXPR_STRING_BYTES};

/// Runtime value produced by [`ProbeExpr::eval`].
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeValue {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
}

impl ProbeValue {
    /// JavaScript/JQ-style truthiness for boolean predicates (`false`, `null`, `0`, `""` are false).
    #[must_use]
    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(b) => *b,
            Self::Number(n) => n.is_finite() && *n != 0.0,
            Self::Str(s) => !s.is_empty(),
        }
    }

    /// Extract a finite floating-point number when available.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(n) if n.is_finite() => Some(*n),
            _ => None,
        }
    }

    /// Format this value for `{{expr}}` display interpolation.
    #[must_use]
    pub fn to_display_string(&self) -> String {
        match self {
            Self::Null => "-".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Number(n) => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{:.0}", n)
                } else {
                    format!("{n}")
                }
            }
            Self::Str(s) => s.clone(),
        }
    }
}

/// Internal evaluation value: a [`ProbeValue`] or an inspectable JSON array/object length.
enum Val {
    P(ProbeValue),
    /// A JSON array or object of the given length; `null` everywhere except `len`, `exists`,
    /// `??` (present) and truthiness (non-empty).
    Coll(usize),
}

impl Val {
    fn truthy(&self) -> bool {
        match self {
            Self::P(p) => p.is_truthy(),
            Self::Coll(n) => *n > 0,
        }
    }

    fn into_probe(self) -> ProbeValue {
        match self {
            Self::P(p) => p,
            Self::Coll(_) => ProbeValue::Null,
        }
    }

    fn num(&self) -> Option<f64> {
        match self {
            Self::P(p) => p.as_f64(),
            Self::Coll(_) => None,
        }
    }
}

fn num_val(n: f64) -> Val {
    Val::P(if n.is_finite() {
        ProbeValue::Number(n)
    } else {
        ProbeValue::Null
    })
}

fn resolve_path(data: &serde_json::Value, segs: &[Seg]) -> Result<Val, String> {
    use serde_json::Value as J;
    let mut cur = data;
    for seg in segs {
        let next = match (seg, cur) {
            (Seg::Key(k), J::Object(m)) => m.get(k),
            (Seg::Key(k), J::Array(a)) => k.parse::<usize>().ok().and_then(|i| a.get(i)),
            (Seg::Index(i), J::Array(a)) => a.get(*i),
            (Seg::Index(i), J::Object(m)) => m.get(&i.to_string()),
            _ => None,
        };
        match next {
            Some(v) => cur = v,
            None => return Ok(Val::P(ProbeValue::Null)),
        }
    }
    match cur {
        J::Null => Ok(Val::P(ProbeValue::Null)),
        J::Bool(b) => Ok(Val::P(ProbeValue::Bool(*b))),
        J::Number(n) => Ok(num_val(n.as_f64().unwrap_or(f64::NAN))),
        J::String(s) => {
            if s.len() > MAX_EXPR_STRING_BYTES {
                return Err(format!(
                    "JSON string length {} exceeds cap {MAX_EXPR_STRING_BYTES}",
                    s.len()
                ));
            }
            Ok(Val::P(ProbeValue::Str(s.clone())))
        }
        J::Array(a) => Ok(Val::Coll(a.len())),
        J::Object(m) => Ok(Val::Coll(m.len())),
    }
}

fn compare(op: BinOp, a: &ProbeValue, b: &ProbeValue) -> bool {
    use std::cmp::Ordering;
    use ProbeValue as P;
    let ord = match (a, b) {
        (P::Number(x), P::Number(y)) => x.partial_cmp(y),
        (P::Str(x), P::Str(y)) => Some(x.cmp(y)),
        (P::Bool(x), P::Bool(y)) if matches!(op, BinOp::Eq | BinOp::Ne) => Some(x.cmp(y)),
        (P::Null, P::Null) if matches!(op, BinOp::Eq | BinOp::Ne) => Some(Ordering::Equal),
        _ => None,
    };
    match op {
        BinOp::Eq => ord == Some(Ordering::Equal),
        BinOp::Ne => ord != Some(Ordering::Equal),
        BinOp::Lt => ord == Some(Ordering::Less),
        BinOp::Le => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
        BinOp::Gt => ord == Some(Ordering::Greater),
        BinOp::Ge => matches!(ord, Some(Ordering::Greater | Ordering::Equal)),
        _ => false,
    }
}

fn digits_arg(v: &Val) -> Option<usize> {
    v.num().map(|d| d.round().clamp(0.0, 6.0) as usize)
}

fn arith(a: &ProbeValue, b: &ProbeValue, f: impl Fn(f64, f64) -> f64) -> Val {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => num_val(f(x, y)),
        _ => Val::P(ProbeValue::Null),
    }
}

struct Evaluator<'a> {
    data: &'a serde_json::Value,
    steps: usize,
}

impl Evaluator<'_> {
    fn step(&mut self) -> Result<(), String> {
        self.steps += 1;
        if self.steps > MAX_EXPR_STEPS {
            Err(format!(
                "expression exceeded {MAX_EXPR_STEPS} evaluation steps"
            ))
        } else {
            Ok(())
        }
    }

    fn eval(&mut self, e: &Expr) -> Result<Val, String> {
        self.step()?;
        Ok(match e {
            Expr::Lit(v) => Val::P(v.clone()),
            Expr::Path(segs) => resolve_path(self.data, segs)?,
            Expr::Not(inner) => Val::P(ProbeValue::Bool(!self.eval(inner)?.truthy())),
            Expr::Neg(inner) => match self.eval(inner)?.num() {
                Some(n) => num_val(-n),
                None => Val::P(ProbeValue::Null),
            },
            Expr::Bin(op, l, r) => self.binary(*op, l, r)?,
            Expr::Call(f, args) => self.call(*f, args)?,
        })
    }

    fn binary(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<Val, String> {
        let lhs = self.eval(l)?;
        match op {
            BinOp::Or => {
                return Ok(Val::P(ProbeValue::Bool(
                    lhs.truthy() || self.eval(r)?.truthy(),
                )))
            }
            BinOp::And => {
                return Ok(Val::P(ProbeValue::Bool(
                    lhs.truthy() && self.eval(r)?.truthy(),
                )))
            }
            BinOp::Coalesce => {
                return if matches!(lhs, Val::P(ProbeValue::Null)) {
                    self.eval(r)
                } else {
                    Ok(lhs)
                }
            }
            _ => {}
        }
        let rhs = self.eval(r)?;
        let (a, b) = (lhs.into_probe(), rhs.into_probe());
        Ok(match op {
            BinOp::Add => match (&a, &b) {
                (ProbeValue::Str(_), _) | (_, ProbeValue::Str(_)) => {
                    let sa = a.to_display_string();
                    let sb = b.to_display_string();
                    let total = sa.len().saturating_add(sb.len());
                    if total > MAX_EXPR_STRING_BYTES {
                        return Err(format!(
                            "string concatenation length {total} exceeds cap {MAX_EXPR_STRING_BYTES}"
                        ));
                    }
                    let mut combined = String::with_capacity(total);
                    combined.push_str(&sa);
                    combined.push_str(&sb);
                    Val::P(ProbeValue::Str(combined))
                }
                _ => arith(&a, &b, |x, y| x + y),
            },
            BinOp::Sub => arith(&a, &b, |x, y| x - y),
            BinOp::Mul => arith(&a, &b, |x, y| x * y),
            BinOp::Div => arith(&a, &b, |x, y| x / y),
            _ => Val::P(ProbeValue::Bool(compare(op, &a, &b))),
        })
    }

    fn call(&mut self, f: Func, args: &[Expr]) -> Result<Val, String> {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(self.eval(a)?);
        }
        let null = Val::P(ProbeValue::Null);
        let n = |i: usize| vals.get(i).and_then(Val::num);
        Ok(match f {
            Func::Round => match (n(0), vals.get(1).map_or(Some(0), digits_arg)) {
                (Some(x), Some(d)) => {
                    let scale = 10f64.powi(d as i32);
                    num_val((x * scale).round() / scale)
                }
                _ => null,
            },
            Func::Fmt => {
                let formatted = match (n(0), vals.get(1).and_then(digits_arg)) {
                    (Some(x), Some(d)) => format!("{x:.d$}"),
                    _ => "-".to_owned(),
                };
                if formatted.len() > MAX_EXPR_STRING_BYTES {
                    return Err(format!(
                        "fmt() output length {} exceeds cap {MAX_EXPR_STRING_BYTES}",
                        formatted.len()
                    ));
                }
                Val::P(ProbeValue::Str(formatted))
            }
            Func::Min => match (n(0), n(1)) {
                (Some(a), Some(b)) => num_val(a.min(b)),
                _ => null,
            },
            Func::Max => match (n(0), n(1)) {
                (Some(a), Some(b)) => num_val(a.max(b)),
                _ => null,
            },
            // `max` then `min` (not `f64::clamp`, which panics when lo > hi).
            Func::Clamp => match (n(0), n(1), n(2)) {
                (Some(x), Some(lo), Some(hi)) => num_val(x.max(lo).min(hi)),
                _ => null,
            },
            Func::Abs => n(0).map_or(null, |x| num_val(x.abs())),
            Func::Len => match vals.first() {
                Some(Val::Coll(len)) => num_val(*len as f64),
                Some(Val::P(ProbeValue::Str(s))) => num_val(s.chars().count() as f64),
                Some(Val::P(ProbeValue::Null)) => num_val(0.0),
                _ => null,
            },
            Func::Exists => Val::P(ProbeValue::Bool(!matches!(
                vals.first(),
                None | Some(Val::P(ProbeValue::Null))
            ))),
        })
    }
}

/// Pre-parsed, step-bounded probe expression AST.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeExpr {
    source: String,
    ast: Expr,
}

impl ProbeExpr {
    /// Parse and validate an expression string within [`MAX_EXPR_LEN`] and
    /// [`MAX_EXPR_DEPTH`](super::MAX_EXPR_DEPTH).
    pub fn parse(src: &str) -> Result<Self, String> {
        if src.len() > MAX_EXPR_LEN {
            return Err(format!(
                "expression length {} exceeds cap {}",
                src.len(),
                MAX_EXPR_LEN
            ));
        }
        let ast = parse_expr(src)?;
        Ok(Self {
            source: src.to_owned(),
            ast,
        })
    }

    /// Return the original expression source text.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    fn eval_val(&self, data: &serde_json::Value) -> Result<Val, String> {
        Evaluator { data, steps: 0 }.eval(&self.ast)
    }

    /// Evaluate the expression against a JSON document with a hard [`MAX_EXPR_STEPS`] cap.
    ///
    /// A JSON array or object result is returned as [`ProbeValue::Null`]; inspect collections
    /// with `len(...)` / `exists(...)`.
    pub fn eval(&self, data: &serde_json::Value) -> Result<ProbeValue, String> {
        self.eval_val(data).map(Val::into_probe)
    }

    /// Evaluate the expression as a boolean truthiness predicate (a non-empty JSON array or
    /// object is truthy).
    pub fn eval_bool(&self, data: &serde_json::Value) -> Result<bool, String> {
        Ok(self.eval_val(data)?.truthy())
    }
}
