//! `{{expr}}` template string interpolation and compiled telemetry [`ProbeRule`] alerts.

use serde::{Deserialize, Serialize};

use super::expr_eval::ProbeExpr;
use super::schema::{
    validate_identifier, ColorRef, MAX_INTERP_OUTPUT_BYTES, MAX_INTERP_SEGMENTS,
    MAX_TEMPLATE_STR_BYTES,
};
use crate::theme::ThemeTokens;

/// One piece of a split template string.
#[derive(Clone, Debug, PartialEq)]
enum Piece {
    Lit(String),
    Expr(ProbeExpr),
}

/// Split `template` into literal text and parsed `{{expr}}` segments.
///
/// Escapes: `\{`, `\}` and `\\` produce a literal `{`, `}` and `\`; any other backslash is kept.
/// A lone `{` or `}` is literal; `}}` outside an expression is an error.
fn split_template(template: &str) -> Result<Vec<Piece>, String> {
    if template.len() > MAX_TEMPLATE_STR_BYTES {
        return Err(format!(
            "template string length {} exceeds cap {MAX_TEMPLATE_STR_BYTES}",
            template.len()
        ));
    }
    let mut pieces = Vec::new();
    let mut lit = String::new();
    let mut segments = 0;
    let mut rest = template;
    while let Some(c) = rest.chars().next() {
        if c == '\\' {
            match rest[1..].chars().next() {
                Some(e @ ('{' | '}' | '\\')) => {
                    lit.push(e);
                    rest = &rest[2..];
                }
                _ => {
                    lit.push('\\');
                    rest = &rest[1..];
                }
            }
        } else if rest.starts_with("{{") {
            segments += 1;
            if segments > MAX_INTERP_SEGMENTS {
                return Err(format!(
                    "template has more than {MAX_INTERP_SEGMENTS} {{{{expr}}}} segments"
                ));
            }
            let body = &rest[2..];
            let end = find_close(body).ok_or_else(|| "unclosed '{{' in template".to_owned())?;
            let src = &body[..end];
            if src.trim().is_empty() {
                return Err("empty '{{}}' in template".to_owned());
            }
            let expr = ProbeExpr::parse(src).map_err(|e| format!("in '{{{{{src}}}}}': {e}"))?;
            if !lit.is_empty() {
                pieces.push(Piece::Lit(std::mem::take(&mut lit)));
            }
            pieces.push(Piece::Expr(expr));
            rest = &body[end + 2..];
        } else if rest.starts_with("}}") {
            return Err("stray '}}' in template (escape as '\\}\\}')".to_owned());
        } else {
            lit.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    if !lit.is_empty() {
        pieces.push(Piece::Lit(lit));
    }
    Ok(pieces)
}

/// Byte offset of the first `}}` in `body` outside a quoted string literal.
fn find_close(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' {
                    i += 1;
                } else if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'}' && bytes.get(i + 1) == Some(&b'}') {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Validate all `{{expr}}` interpolations inside a template string.
pub fn validate_template_str(template: &str) -> Result<(), String> {
    split_template(template).map(|_| ())
}

fn interpolate_pieces(pieces: &[Piece], data: &serde_json::Value) -> Result<String, String> {
    let mut out = String::new();
    for piece in pieces {
        match piece {
            Piece::Lit(s) => {
                let next_len = out.len().saturating_add(s.len());
                if next_len > MAX_INTERP_OUTPUT_BYTES {
                    return Err(format!(
                        "interpolated string length {next_len} exceeds cap {MAX_INTERP_OUTPUT_BYTES}"
                    ));
                }
                out.push_str(s);
            }
            Piece::Expr(e) => {
                let s = e.eval(data)?.to_display_string();
                let next_len = out.len().saturating_add(s.len());
                if next_len > MAX_INTERP_OUTPUT_BYTES {
                    return Err(format!(
                        "interpolated string length {next_len} exceeds cap {MAX_INTERP_OUTPUT_BYTES}"
                    ));
                }
                out.push_str(&s);
            }
        }
    }
    Ok(out)
}

/// Interpolate every `{{expr}}` segment in `template` against `data` (each segment gets its own
/// [`MAX_EXPR_STEPS`](super::MAX_EXPR_STEPS) budget; `null` renders as `-`).
pub fn interpolate_template_str(
    template: &str,
    data: &serde_json::Value,
) -> Result<String, String> {
    let pieces = split_template(template)?;
    interpolate_pieces(&pieces, data)
}

/// Alert severity for a live [`ProbeRule`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeSeverity {
    Info,
    #[default]
    Warn,
    Error,
}

impl ProbeSeverity {
    /// Canonical lowercase severity label (`"info"`, `"warn"`, `"error"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    /// Default status-bar/HUD pill color for this severity.
    #[must_use]
    pub const fn default_color(self, theme: &ThemeTokens) -> [f32; 4] {
        match self {
            Self::Info => theme.accent.0,
            Self::Warn => [0.98, 0.72, 0.28, 1.0],
            Self::Error => theme.border_urgent.0,
        }
    }
}

/// Live telemetry alert rule registered via `ControlCommand::UpsertProbe`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRule {
    pub id: String,
    pub expr: String,
    pub label: String,
    #[serde(default)]
    pub severity: ProbeSeverity,
    #[serde(default)]
    pub color: Option<ColorRef>,
}

impl ProbeRule {
    /// Validate identifier, expression syntax, label interpolations, and optional color ref.
    pub fn compile(self) -> Result<CompiledProbe, String> {
        validate_identifier(&self.id)?;
        let expr = ProbeExpr::parse(&self.expr)?;
        let label_pieces = split_template(&self.label)?;
        if let Some(ref color) = self.color {
            color.validate()?;
        }
        Ok(CompiledProbe {
            rule: self,
            expr,
            label_pieces,
        })
    }
}

/// Pre-validated [`ProbeRule`] paired with its parsed [`ProbeExpr`] and pre-parsed label pieces.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledProbe {
    rule: ProbeRule,
    expr: ProbeExpr,
    label_pieces: Vec<Piece>,
}

/// Evaluation outcome of one [`CompiledProbe`] against an `Inspect` JSON snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeEval {
    pub active: bool,
    pub label: String,
    pub color: [f32; 4],
    pub error: Option<String>,
}

impl CompiledProbe {
    /// Access the underlying [`ProbeRule`].
    #[must_use]
    pub fn rule(&self) -> &ProbeRule {
        &self.rule
    }

    /// Evaluate the probe predicate and interpolate its display label.
    #[must_use]
    pub fn evaluate(&self, data: &serde_json::Value, theme: &ThemeTokens) -> ProbeEval {
        let color = self
            .rule
            .color
            .as_ref()
            .and_then(|c| c.resolve(theme).ok())
            .unwrap_or_else(|| self.rule.severity.default_color(theme));
        match self.expr.eval_bool(data) {
            Ok(active) => match interpolate_pieces(&self.label_pieces, data) {
                Ok(label) => ProbeEval {
                    active,
                    label,
                    color,
                    error: None,
                },
                Err(e) => ProbeEval {
                    active,
                    label: self.rule.label.clone(),
                    color,
                    error: Some(e),
                },
            },
            Err(e) => ProbeEval {
                active: false,
                label: self.rule.label.clone(),
                color,
                error: Some(e),
            },
        }
    }
}

/// Serializable status record for one registered probe (`ListProbes` / `Inspect`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeStatus {
    pub id: String,
    pub active: bool,
    pub label: String,
    pub severity: ProbeSeverity,
    pub trigger_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}
