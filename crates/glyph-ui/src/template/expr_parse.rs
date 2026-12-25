//! Lexer, AST, and depth-bounded recursive-descent parser for [`ProbeExpr`](super::ProbeExpr).
//!
//! Precedence, loosest first (all binary operators left-associative):
//!
//!   `||`   `&&`   `== !=`   `< <= > >=`   `??`   `+ -`   `* /`   unary `! -`   primary
//!
//! `??` binds tighter than comparison (as in Swift), so `fps ?? 0 < 30` reads `(fps ?? 0) < 30`.
//! Primaries: number / string / `true` / `false` / `null` literals, `( expr )`, builtin calls
//! `name(args)`, and JSON paths `ident(.ident | [int] | ["key"])*` resolved against the data.

use super::expr_eval::ProbeValue;
use super::schema::MAX_EXPR_DEPTH;

/// One JSON path step: `.key` / `["key"]` or `[index]`.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Seg {
    Key(String),
    Index(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BinOp {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Coalesce,
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Func {
    Round,
    Fmt,
    Min,
    Max,
    Clamp,
    Abs,
    Len,
    Exists,
}

impl Func {
    fn lookup(name: &str) -> Option<(Self, &'static [usize])> {
        Some(match name {
            "round" => (Self::Round, &[1, 2]),
            "fmt" => (Self::Fmt, &[2]),
            "min" => (Self::Min, &[2]),
            "max" => (Self::Max, &[2]),
            "clamp" => (Self::Clamp, &[3]),
            "abs" => (Self::Abs, &[1]),
            "len" => (Self::Len, &[1]),
            "exists" => (Self::Exists, &[1]),
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Expr {
    Lit(ProbeValue),
    Path(Vec<Seg>),
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Bin(BinOp, Box<Expr>, Box<Expr>),
    Call(Func, Vec<Expr>),
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    Sym(&'static str),
}

const SYMBOLS: [&str; 20] = [
    "==", "!=", "<=", ">=", "&&", "||", "??", "(", ")", "[", "]", ".", ",", "!", "-", "+", "*",
    "/", "<", ">",
];

fn lex(src: &str) -> Result<Vec<Tok>, String> {
    let bytes = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                let mut j = i + 1;
                if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j].is_ascii_digit() {
                    while j < bytes.len() && bytes[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                }
            }
            let text = &src[start..i];
            let n: f64 = text
                .parse()
                .map_err(|_| format!("invalid number literal '{text}'"))?;
            if !n.is_finite() {
                return Err(format!("number literal '{text}' is not finite"));
            }
            toks.push(Tok::Num(n));
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            toks.push(Tok::Ident(src[start..i].to_owned()));
        } else if c == b'"' || c == b'\'' {
            let quote = c as char;
            let mut out = String::new();
            let mut chars = src[i + 1..].char_indices();
            let mut closed = false;
            while let Some((off, ch)) = chars.next() {
                if ch == quote {
                    i += 1 + off + 1;
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    match chars.next() {
                        Some((_, '"')) => out.push('"'),
                        Some((_, '\'')) => out.push('\''),
                        Some((_, '\\')) => out.push('\\'),
                        Some((_, 'n')) => out.push('\n'),
                        Some((_, 't')) => out.push('\t'),
                        Some((_, other)) => {
                            return Err(format!("unsupported string escape '\\{other}'"))
                        }
                        None => break,
                    }
                } else {
                    out.push(ch);
                }
            }
            if !closed {
                return Err("unterminated string literal".to_owned());
            }
            toks.push(Tok::Str(out));
        } else {
            let rest = &src[i..];
            let Some(sym) = SYMBOLS.iter().find(|s| rest.starts_with(**s)) else {
                let ch = rest.chars().next().unwrap_or('?');
                return Err(format!("unexpected character '{ch}' at byte {i}"));
            };
            toks.push(Tok::Sym(sym));
            i += sym.len();
        }
    }
    Ok(toks)
}

/// Parsed sub-expression with its AST depth.
struct Parsed {
    expr: Expr,
    depth: usize,
}

fn depth_ok(depth: usize) -> Result<usize, String> {
    if depth > MAX_EXPR_DEPTH {
        Err(format!(
            "expression nesting depth exceeds cap {MAX_EXPR_DEPTH}"
        ))
    } else {
        Ok(depth)
    }
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    /// Current syntactic nesting (parens, calls, brackets, unary prefixes).
    nest: usize,
}

type Level = fn(&mut Parser) -> Result<Parsed, String>;

impl Parser {
    fn peek_sym(&self) -> Option<&'static str> {
        match self.toks.get(self.pos) {
            Some(Tok::Sym(s)) => Some(s),
            _ => None,
        }
    }

    fn eat(&mut self, sym: &str) -> bool {
        if self.peek_sym() == Some(sym) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, sym: &str) -> Result<(), String> {
        if self.eat(sym) {
            Ok(())
        } else {
            Err(format!("expected '{sym}' at token {}", self.pos))
        }
    }

    fn enter(&mut self) -> Result<(), String> {
        self.nest += 1;
        depth_ok(self.nest).map(|_| ())
    }

    fn binary(&mut self, ops: &[(&str, BinOp)], next: Level) -> Result<Parsed, String> {
        let mut lhs = next(self)?;
        'outer: loop {
            for &(sym, op) in ops {
                if self.eat(sym) {
                    let rhs = next(self)?;
                    let depth = depth_ok(1 + lhs.depth.max(rhs.depth))?;
                    lhs = Parsed {
                        expr: Expr::Bin(op, Box::new(lhs.expr), Box::new(rhs.expr)),
                        depth,
                    };
                    continue 'outer;
                }
            }
            return Ok(lhs);
        }
    }

    fn or(&mut self) -> Result<Parsed, String> {
        self.binary(&[("||", BinOp::Or)], Self::and)
    }

    fn and(&mut self) -> Result<Parsed, String> {
        self.binary(&[("&&", BinOp::And)], Self::equality)
    }

    fn equality(&mut self) -> Result<Parsed, String> {
        self.binary(&[("==", BinOp::Eq), ("!=", BinOp::Ne)], Self::comparison)
    }

    fn comparison(&mut self) -> Result<Parsed, String> {
        self.binary(
            &[
                ("<=", BinOp::Le),
                (">=", BinOp::Ge),
                ("<", BinOp::Lt),
                (">", BinOp::Gt),
            ],
            Self::coalesce,
        )
    }

    fn coalesce(&mut self) -> Result<Parsed, String> {
        self.binary(&[("??", BinOp::Coalesce)], Self::additive)
    }

    fn additive(&mut self) -> Result<Parsed, String> {
        self.binary(
            &[("+", BinOp::Add), ("-", BinOp::Sub)],
            Self::multiplicative,
        )
    }

    fn multiplicative(&mut self) -> Result<Parsed, String> {
        self.binary(&[("*", BinOp::Mul), ("/", BinOp::Div)], Self::unary)
    }

    fn unary(&mut self) -> Result<Parsed, String> {
        let wrap: Option<fn(Box<Expr>) -> Expr> = if self.eat("!") {
            Some(Expr::Not)
        } else if self.eat("-") {
            Some(Expr::Neg)
        } else {
            None
        };
        let Some(wrap) = wrap else {
            return self.primary();
        };
        self.enter()?;
        let inner = self.unary()?;
        self.nest -= 1;
        Ok(Parsed {
            expr: wrap(Box::new(inner.expr)),
            depth: depth_ok(inner.depth + 1)?,
        })
    }

    fn primary(&mut self) -> Result<Parsed, String> {
        let tok = self
            .toks
            .get(self.pos)
            .cloned()
            .ok_or_else(|| "unexpected end of expression".to_owned())?;
        self.pos += 1;
        let leaf = |v| {
            Ok(Parsed {
                expr: Expr::Lit(v),
                depth: 1,
            })
        };
        match tok {
            Tok::Num(n) => leaf(ProbeValue::Number(n)),
            Tok::Str(s) => leaf(ProbeValue::Str(s)),
            Tok::Sym("(") => {
                self.enter()?;
                let inner = self.or()?;
                self.expect(")")?;
                self.nest -= 1;
                Ok(inner)
            }
            Tok::Sym(s) => Err(format!("unexpected '{s}' in expression")),
            Tok::Ident(name) => match name.as_str() {
                "true" => leaf(ProbeValue::Bool(true)),
                "false" => leaf(ProbeValue::Bool(false)),
                "null" => leaf(ProbeValue::Null),
                _ if self.peek_sym() == Some("(") => self.call(&name),
                _ => self.path(name),
            },
        }
    }

    fn call(&mut self, name: &str) -> Result<Parsed, String> {
        let (func, arities) =
            Func::lookup(name).ok_or_else(|| format!("unknown function '{name}'"))?;
        self.expect("(")?;
        self.enter()?;
        let mut args = Vec::new();
        let mut depth = 1;
        if !self.eat(")") {
            loop {
                let arg = self.or()?;
                depth = depth.max(depth_ok(arg.depth + 1)?);
                args.push(arg.expr);
                if self.eat(")") {
                    break;
                }
                self.expect(",")?;
            }
        }
        self.nest -= 1;
        if !arities.contains(&args.len()) {
            return Err(format!(
                "{name}() takes {arities:?} argument(s), got {}",
                args.len()
            ));
        }
        Ok(Parsed {
            expr: Expr::Call(func, args),
            depth,
        })
    }

    fn path(&mut self, root: String) -> Result<Parsed, String> {
        let mut segs = vec![Seg::Key(root)];
        loop {
            if self.eat(".") {
                match self.toks.get(self.pos) {
                    Some(Tok::Ident(k)) => {
                        segs.push(Seg::Key(k.clone()));
                        self.pos += 1;
                    }
                    _ => return Err("expected a key name after '.'".to_owned()),
                }
            } else if self.eat("[") {
                match self.toks.get(self.pos) {
                    Some(Tok::Num(n)) if n.fract() == 0.0 && *n >= 0.0 && *n <= u32::MAX as f64 => {
                        segs.push(Seg::Index(*n as usize));
                    }
                    Some(Tok::Str(k)) => segs.push(Seg::Key(k.clone())),
                    _ => {
                        return Err(
                            "expected a non-negative integer or string literal inside '[...]'"
                                .to_owned(),
                        )
                    }
                }
                self.pos += 1;
                self.expect("]")?;
            } else {
                return Ok(Parsed {
                    expr: Expr::Path(segs),
                    depth: 1,
                });
            }
        }
    }
}

pub(super) fn parse_expr(src: &str) -> Result<Expr, String> {
    let toks = lex(src)?;
    if toks.is_empty() {
        return Err("empty expression".to_owned());
    }
    let mut p = Parser {
        toks,
        pos: 0,
        nest: 0,
    };
    let parsed = p.or()?;
    if p.pos != p.toks.len() {
        return Err(format!("unexpected trailing input at token {}", p.pos));
    }
    Ok(parsed.expr)
}
