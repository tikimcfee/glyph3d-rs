//! 128-bit BLAKE3 structural + nominal state-ABI guard and ABA-proof generational handle
//! registry for live resident programs (`glyph-live-api` / `LiveRuntime`).
//!
//! Prevents hot-reloaded resident modules from silently reusing an existing arena `Inst` across
//! a drifted `struct State` (or helper `struct`/`enum`/`union`/`type` or `#[repr(...)]`) layout,
//! and binds every loaded resident module instance to an ABA-proof [`HotHandle`] that retires on
//! reload/unload.

use glyph_live_api::LIVE_API_ABI_DIGEST;
use glyph_plugin_abi::{AbiDigest, AbiSchemaHasher, ClaimOutcome, HotHandle, HotTable};

/// Decision reached when evaluating whether an in-place live patch may safely reuse an existing
/// resident module's opaque arena `Inst`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatePatchDecision {
    /// State layout ABI is unchanged (or no live `Inst` is being carried forward).
    PreserveInst,
    /// State layout ABI drifted or could not be verified; caller must perform a clean reload.
    ReloadRequired { reason: String },
}

/// Decide whether an in-place live patch may safely carry `Inst` across generations.
#[must_use]
pub fn evaluate_state_patch(
    prev_abi: Option<AbiDigest>,
    next_abi: Option<AbiDigest>,
    had_inst: bool,
    next_uses_state: bool,
) -> StatePatchDecision {
    if !had_inst || !next_uses_state {
        return StatePatchDecision::PreserveInst;
    }
    match (prev_abi, next_abi) {
        (Some(prev), Some(next)) if prev == next => StatePatchDecision::PreserveInst,
        (Some(prev), Some(next)) => StatePatchDecision::ReloadRequired {
            reason: format!("state ABI digest changed ({prev} -> {next}); forcing clean reload"),
        },
        (prev, next) => StatePatchDecision::ReloadRequired {
            reason: format!(
                "state ABI digest unavailable across stateful patch ({prev:?} -> {next:?}); forcing clean reload"
            ),
        },
    }
}

/// Compute a 128-bit BLAKE3 structural + nominal ABI digest for the stateful types declared at
/// module scope in `source` (bound to `module_name`, the root state type name, `LIVE_API_ABI_DIGEST`,
/// every top-level `struct`/`enum`/`union`/`type` definition, and attached `#[repr(...)]`
/// attributes).
///
/// Returns `None` for stateless modules (no `fn init() -> Box<...>` and no top-level `struct State`).
/// Comments, formatting, and edits strictly inside function bodies do not alter the digest.
#[must_use]
pub fn source_state_abi_digest(module_name: &str, source: &str) -> Option<AbiDigest> {
    let tokens = tokenize_rust_lite(source);
    let init_state_type = extract_init_box_type(&tokens);
    let type_items = extract_top_level_type_items(&tokens);

    let root_name = if let Some(ty) = init_state_type {
        ty
    } else if type_items.iter().any(|item| item.name == "State") {
        "State".to_owned()
    } else {
        return None;
    };

    let mut hasher = AbiSchemaHasher::new();
    hasher.tag("glyph-live-state:v1");
    hasher.scalar(LIVE_API_ABI_DIGEST.lo);
    hasher.scalar(LIVE_API_ABI_DIGEST.hi);
    hasher.tag(&root_name);
    for item in &type_items {
        hasher.tag(&item.kind);
        hasher.tag(&item.name);
        for repr in &item.reprs {
            hasher.tag(repr);
        }
        hasher.tag(&item.normalized_body);
    }
    let nominal = format!("{module_name}::{root_name}");
    Some(hasher.finish_bound(&nominal))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TypeItem {
    kind: String,
    name: String,
    reprs: Vec<String>,
    normalized_body: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Punct(char),
    Literal(String),
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Lightweight, panic-free Rust tokenizer stripping comments and whitespace while preserving
/// identifiers, punctuation, attributes, strings, char literals, and nested block comments.
fn tokenize_rust_lite(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string literal: `r"..."`, `r#"..."#`, `br"..."`, `br#"..."#`
        if b == b'r' || (b == b'b' && i + 1 < len && bytes[i + 1] == b'r') {
            if let Some(end) = scan_raw_string(bytes, i) {
                out.push(Tok::Literal(src[i..end].to_owned()));
                i = end;
                continue;
            }
        }
        // Byte string literal `b"..."`
        if b == b'b' && i + 1 < len && bytes[i + 1] == b'"' {
            let end = scan_quoted(bytes, i + 1, b'"');
            out.push(Tok::Literal(src[i..end].to_owned()));
            i = end;
            continue;
        }
        // String literal `"..."`
        if b == b'"' {
            let end = scan_quoted(bytes, i, b'"');
            out.push(Tok::Literal(src[i..end].to_owned()));
            i = end;
            continue;
        }
        // Byte char literal `b'x'`
        if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
            let end = scan_quoted(bytes, i + 1, b'\'');
            out.push(Tok::Literal(src[i..end].to_owned()));
            i = end;
            continue;
        }
        // Char literal `'x'` / `'\n'` vs lifetime `'a`
        if b == b'\'' {
            if let Some(end) = scan_char_literal(src, i) {
                out.push(Tok::Literal(src[i..end].to_owned()));
                i = end;
                continue;
            }
            out.push(Tok::Punct('\''));
            i += 1;
            continue;
        }
        // Raw identifier `r#ident`
        if b == b'r' && i + 2 < len && bytes[i + 1] == b'#' && is_ident_start(bytes[i + 2]) {
            let start = i;
            i += 2;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            out.push(Tok::Ident(src[start..i].to_owned()));
            continue;
        }
        // Identifier or keyword
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            out.push(Tok::Ident(src[start..i].to_owned()));
            continue;
        }
        // Numeric literal (array lengths `[u8; 64]`, repr alignments `align(16)`)
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok::Literal(src[start..i].to_owned()));
            continue;
        }
        // Single ASCII/UTF-8 punctuation
        let ch = src[i..].chars().next().unwrap_or('\0');
        out.push(Tok::Punct(ch));
        i += ch.len_utf8();
    }
    out
}

fn scan_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if bytes.get(i) == Some(&b'b') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'r') {
        return None;
    }
    i += 1;
    let mut hashes = 0usize;
    while i < bytes.len() && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if bytes.get(i) != Some(&b'"') {
        return None;
    }
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0usize;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return Some(i + 1 + hashes);
            }
        }
        i += 1;
    }
    Some(bytes.len())
}

fn scan_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_char_literal(src: &str, start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    if bytes.get(start) != Some(&b'\'') {
        return None;
    }
    let next = *bytes.get(start + 1)?;
    if next == b'\\' {
        let mut i = start + 2;
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            if bytes[i] == b'\n' || i - start > 16 {
                return None;
            }
            i += 1;
        }
        return None;
    }
    let ch = src[start + 1..].chars().next()?;
    let after = start + 1 + ch.len_utf8();
    if bytes.get(after) == Some(&b'\'') {
        Some(after + 1)
    } else {
        None
    }
}

/// Find top-level `fn init(...) -> ... Box<StateType>` and return `StateType`.
fn extract_init_box_type(tokens: &[Tok]) -> Option<String> {
    let mut brace_depth = 0usize;
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            Tok::Punct('{') => brace_depth += 1,
            Tok::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            Tok::Ident(kw)
                if brace_depth == 0
                    && kw == "fn"
                    && matches!(tokens.get(i + 1), Some(Tok::Ident(name)) if name == "init")
                    && matches!(tokens.get(i + 2), Some(Tok::Punct('('))) =>
            {
                let mut j = skip_balanced(tokens, i + 2, '(', ')');
                // Expect `->`
                if matches!(tokens.get(j), Some(Tok::Punct('-')))
                    && matches!(tokens.get(j + 1), Some(Tok::Punct('>')))
                {
                    j += 2;
                    // Scan until `{` or `;` for `Box < ... >`
                    while j < tokens.len()
                        && !matches!(tokens[j], Tok::Punct('{') | Tok::Punct(';'))
                    {
                        if matches!(&tokens[j], Tok::Ident(id) if id == "Box")
                            && matches!(tokens.get(j + 1), Some(Tok::Punct('<')))
                        {
                            let end = skip_balanced(tokens, j + 1, '<', '>');
                            if end > j + 2 {
                                let inner = format_tokens(&tokens[j + 2..end - 1]);
                                if !inner.is_empty() {
                                    return Some(inner);
                                }
                            }
                        }
                        j += 1;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Extract all module-scope `struct`, `enum`, `union`, and `type` declarations with any attached
/// `#[repr(...)]` attributes.
fn extract_top_level_type_items(tokens: &[Tok]) -> Vec<TypeItem> {
    let mut items = Vec::new();
    let mut pending_reprs: Vec<String> = Vec::new();
    let mut brace_depth = 0usize;
    let mut i = 0usize;

    while i < tokens.len() {
        if brace_depth > 0 {
            match tokens[i] {
                Tok::Punct('{') => brace_depth += 1,
                Tok::Punct('}') => brace_depth -= 1,
                _ => {}
            }
            i += 1;
            continue;
        }

        // Outer attribute `#[...]`
        if matches!(tokens[i], Tok::Punct('#'))
            && matches!(tokens.get(i + 1), Some(Tok::Punct('[')))
        {
            let end = skip_balanced(tokens, i + 1, '[', ']');
            if matches!(tokens.get(i + 2), Some(Tok::Ident(attr)) if attr == "repr") {
                pending_reprs.push(format_tokens(&tokens[i..end]));
            }
            i = end;
            continue;
        }

        // Skip `pub` / `pub(...)` visibility prefix without clearing `pending_reprs`.
        if matches!(&tokens[i], Tok::Ident(kw) if kw == "pub") {
            i += 1;
            if matches!(tokens.get(i), Some(Tok::Punct('('))) {
                i = skip_balanced(tokens, i, '(', ')');
            }
            continue;
        }

        if let Tok::Ident(kw) = &tokens[i] {
            if matches!(kw.as_str(), "struct" | "enum" | "union" | "type") {
                let kind = kw.clone();
                let reprs = core::mem::take(&mut pending_reprs);
                let name = match tokens.get(i + 1) {
                    Some(Tok::Ident(n)) => n.clone(),
                    _ => {
                        i += 1;
                        continue;
                    }
                };
                let start = i;
                let mut j = i + 2;
                while j < tokens.len() {
                    match tokens[j] {
                        Tok::Punct('{') => {
                            j = skip_balanced(tokens, j, '{', '}');
                            break;
                        }
                        Tok::Punct(';') => {
                            j += 1;
                            break;
                        }
                        _ => j += 1,
                    }
                }
                items.push(TypeItem {
                    kind,
                    name,
                    reprs,
                    normalized_body: format_tokens(&tokens[start..j]),
                });
                i = j;
                continue;
            }
        }

        // Any other top-level item clears pending attributes.
        pending_reprs.clear();
        if matches!(tokens[i], Tok::Punct('{')) {
            brace_depth += 1;
        }
        i += 1;
    }

    items
}

fn skip_balanced(tokens: &[Tok], start: usize, open: char, close: char) -> usize {
    if !matches!(tokens.get(start), Some(Tok::Punct(c)) if *c == open) {
        return start;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < tokens.len() {
        if let Tok::Punct(c) = tokens[i] {
            if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
        }
        i += 1;
    }
    tokens.len()
}

fn format_tokens(tokens: &[Tok]) -> String {
    let mut out = String::new();
    for (idx, tok) in tokens.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        match tok {
            Tok::Ident(s) | Tok::Literal(s) => out.push_str(s),
            Tok::Punct(c) => out.push(*c),
        }
    }
    out
}

/// Metadata stored inside [`LiveModuleRegistry`]'s ABA-proof generational slot for one loaded
/// resident program instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveModuleSlot {
    pub name: String,
    pub gen: u64,
    pub state_abi: Option<AbiDigest>,
}

/// ABA-proof generational handle registry tracking live resident module instances across loads,
/// in-place patches, reloads, and unloads.
pub struct LiveModuleRegistry {
    table: HotTable,
}

impl LiveModuleRegistry {
    /// Create a registry sized for `capacity` simultaneous live resident module instances.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            table: HotTable::with_capacity(capacity),
        }
    }

    /// Mint a fresh ABA-proof [`HotHandle`] for a loaded resident module generation.
    pub fn register(
        &self,
        name: impl Into<String>,
        gen: u64,
        state_abi: Option<AbiDigest>,
    ) -> Result<HotHandle, String> {
        let slot = LiveModuleSlot {
            name: name.into(),
            gen,
            state_abi,
        };
        let tag = state_abi.unwrap_or(LIVE_API_ABI_DIGEST);
        self.table
            .insert_pinned(slot, tag)
            .map_err(|_| "live module generational handle table exhausted".to_owned())
    }

    /// Verify `handle` is still live, belongs to `expected_name`, and matches `expected_state_abi`,
    /// returning its generation number.
    #[must_use]
    pub fn validate(
        &self,
        handle: HotHandle,
        expected_name: &str,
        expected_state_abi: Option<AbiDigest>,
    ) -> ClaimOutcome<u64> {
        let tag = expected_state_abi.unwrap_or(LIVE_API_ABI_DIGEST);
        match self.table.try_with::<LiveModuleSlot, _>(handle, tag, |s| {
            (s.name == expected_name && s.state_abi == expected_state_abi).then_some(s.gen)
        }) {
            ClaimOutcome::Claimed(Some(gen)) => ClaimOutcome::Claimed(gen),
            ClaimOutcome::Claimed(None) | ClaimOutcome::Invalid => ClaimOutcome::Invalid,
            ClaimOutcome::Busy => ClaimOutcome::Busy,
        }
    }

    /// Retire `handle` on unload or replacement so every stale copy fails validation forever.
    pub fn retire(&self, handle: HotHandle, state_abi: Option<AbiDigest>) -> bool {
        let tag = state_abi.unwrap_or(LIVE_API_ABI_DIGEST);
        self.table.try_drop::<LiveModuleSlot>(handle, tag)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_STATEFUL: &str = r#"
use glyph_live_api::{self as live, Host, LiveCtx};

pub struct State {
    pub count: u64,
    pub label: String,
}

pub fn init() -> Box<State> {
    Box::new(State { count: 0, label: String::from("ok") })
}

pub fn hud(state: &State, h: Host<LiveCtx>) {
    live::canvas_text(h, 0.0, 0.0, &state.label, 14.0, [1.0; 4]);
}
"#;

    #[test]
    fn body_and_comment_edits_preserve_state_abi_digest() {
        let edited = r#"
use glyph_live_api::{self as live, Host, LiveCtx};

// Extra comment /* nested /* comment */ */
pub struct State {
    pub count: u64, /* inline comment */
    pub label: String,
}

pub fn init() -> Box<State> {
    Box::new(State { count: 42, label: String::from("updated init") })
}

pub fn hud(state: &State, h: Host<LiveCtx>) {
    struct LocalOnly { x: u128 }
    let _ = LocalOnly { x: 1 };
    live::canvas_text(h, 12.0, 24.0, &state.label, 18.0, [0.5; 4]);
}
"#;
        let d1 = source_state_abi_digest("counter", BASE_STATEFUL).expect("stateful");
        let d2 = source_state_abi_digest("counter", edited).expect("stateful");
        assert_eq!(d1, d2);
        assert_eq!(
            evaluate_state_patch(Some(d1), Some(d2), true, true),
            StatePatchDecision::PreserveInst
        );
    }

    #[test]
    fn field_type_order_repr_and_nested_struct_drift_force_reload() {
        let base = source_state_abi_digest("counter", BASE_STATEFUL).unwrap();

        // 1. Field type drift (`u64` -> `u32`).
        let retyped = BASE_STATEFUL.replace("pub count: u64,", "pub count: u32,");
        let d_retyped = source_state_abi_digest("counter", &retyped).unwrap();
        assert_ne!(base, d_retyped);
        assert!(matches!(
            evaluate_state_patch(Some(base), Some(d_retyped), true, true),
            StatePatchDecision::ReloadRequired { .. }
        ));

        // 2. Added field.
        let added =
            BASE_STATEFUL.replace("pub label: String,", "pub label: String, pub extra: bool,");
        assert_ne!(base, source_state_abi_digest("counter", &added).unwrap());

        // 3. Reordered fields.
        let reordered = BASE_STATEFUL.replace(
            "pub count: u64,\n    pub label: String,",
            "pub label: String,\n    pub count: u64,",
        );
        assert_ne!(
            base,
            source_state_abi_digest("counter", &reordered).unwrap()
        );

        // 4. Added `#[repr(C)]` attribute.
        let repr_c = BASE_STATEFUL.replace("pub struct State", "#[repr(C)]\npub struct State");
        assert_ne!(base, source_state_abi_digest("counter", &repr_c).unwrap());

        // 5. Distinct module name with identical struct layout gets distinct nominal digest.
        let other_mod = source_state_abi_digest("other_mod", BASE_STATEFUL).unwrap();
        assert_ne!(base, other_mod);

        // 6. Nested helper struct drift flips digest too.
        let with_inner_a = format!("struct Inner {{ a: u32 }}\n{BASE_STATEFUL}");
        let with_inner_b = format!("struct Inner {{ a: u64 }}\n{BASE_STATEFUL}");
        assert_ne!(
            source_state_abi_digest("counter", &with_inner_a).unwrap(),
            source_state_abi_digest("counter", &with_inner_b).unwrap()
        );
    }

    #[test]
    fn stateless_module_returns_none_and_custom_box_type_is_detected() {
        let stateless = "pub fn hud(h: Host<LiveCtx>) { let _ = h; }";
        assert_eq!(source_state_abi_digest("stateless", stateless), None);
        assert_eq!(
            evaluate_state_patch(None, None, false, false),
            StatePatchDecision::PreserveInst
        );

        let custom_a = "pub struct MyState { v: u32 } pub fn init() -> Box<MyState> { Box::new(MyState { v: 0 }) }";
        let custom_b = "pub struct OtherState { v: u32 } pub fn init() -> Box<OtherState> { Box::new(OtherState { v: 0 }) }";
        let da = source_state_abi_digest("m", custom_a).unwrap();
        let db = source_state_abi_digest("m", custom_b).unwrap();
        assert_ne!(da, db, "distinct nominal state struct names must differ");
    }

    #[test]
    fn live_module_registry_retires_stale_handles_and_rejects_abi_drift() {
        let reg = LiveModuleRegistry::with_capacity(8);
        let d1 = source_state_abi_digest("counter", BASE_STATEFUL).unwrap();
        let d2 = AbiDigest::from_words(d1.lo ^ 1, d1.hi);

        let h1 = reg.register("counter", 1, Some(d1)).unwrap();
        assert_eq!(
            reg.validate(h1, "counter", Some(d1)),
            ClaimOutcome::Claimed(1)
        );
        assert_eq!(reg.validate(h1, "counter", Some(d2)), ClaimOutcome::Invalid);
        assert_eq!(reg.validate(h1, "other", Some(d1)), ClaimOutcome::Invalid);

        assert!(reg.retire(h1, Some(d1)));
        assert_eq!(reg.validate(h1, "counter", Some(d1)), ClaimOutcome::Invalid);

        // New generation reuses the slot with bumped generation; h1 stays invalid.
        let h2 = reg.register("counter", 2, Some(d2)).unwrap();
        assert_eq!(h2.slot_index(), h1.slot_index());
        assert_eq!(h2.slot_gen(), h1.slot_gen() + 1);
        assert_eq!(reg.validate(h1, "counter", Some(d1)), ClaimOutcome::Invalid);
        assert_eq!(
            reg.validate(h2, "counter", Some(d2)),
            ClaimOutcome::Claimed(2)
        );
    }
}
