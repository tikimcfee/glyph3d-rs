//! 128-bit BLAKE3 structural + nominal state-ABI guard and ABA-proof generational handle
//! registry for live resident programs (`glyph-live-api` / `LiveRuntime`).
//!
//! Prevents hot-reloaded resident modules from silently reusing an existing arena `Inst` across
//! drifted state layouts (including `struct`/`enum`/`union`/`type`, `const`/`static`/`const fn`
//! array-length inputs, inline `mod` type items, `macro_rules!`, `#[repr(...)]`, `#[cfg_attr]`,
//! and `fn init` return types), failing closed whenever an existing `Inst` cannot be proved
//! ABI-identical. Also binds every loaded resident module instance to an ABA-proof [`HotHandle`]
//! that tracks generation/state-ABI updates and retires deterministically on reload/unload.

use glyph_live_api::LIVE_API_ABI_DIGEST;
use glyph_plugin_abi::{AbiDigest, AbiSchemaHasher, ClaimOutcome, HotHandle, HotTable};

/// Decision reached when evaluating whether an in-place live patch may safely reuse an existing
/// resident module's opaque arena `Inst`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatePatchDecision {
    /// State layout ABI is verified unchanged (or no live `Inst` is being carried forward).
    PreserveInst,
    /// State layout ABI drifted or could not be verified; caller must perform a clean reload.
    ReloadRequired { reason: String },
}

/// Decide whether an in-place live patch may safely carry `Inst` across generations.
///
/// Fails closed: whenever `had_inst` is `true`, both `prev_abi` and `next_abi` MUST be `Some`
/// and identical for `PreserveInst` to be returned.
#[must_use]
pub fn evaluate_state_patch(
    prev_abi: Option<AbiDigest>,
    next_abi: Option<AbiDigest>,
    had_inst: bool,
) -> StatePatchDecision {
    if !had_inst {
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

/// Compute a 128-bit BLAKE3 structural + nominal ABI digest over every layout-relevant token
/// outside non-`const` function bodies in `source`, bound to `module_name`, the `init` return
/// type (or `State`), and `LIVE_API_ABI_DIGEST`.
///
/// Covers `struct`, `enum`, `union`, `type`, `const`, `static`, `const fn`, inline `mod` items,
/// `macro_rules!`, `use`, `#[repr(...)]`, `#[cfg_attr(...)]`, and `fn init`'s return type.
/// Comments, formatting, and edits strictly inside non-`const` `fn` items/bodies do not alter
/// the digest.
///
/// Returns `None` only for stateless modules (no depth-0 `fn init(...)` and no depth-0
/// `struct State`).
#[must_use]
pub fn source_state_abi_digest(module_name: &str, source: &str) -> Option<AbiDigest> {
    let tokens = tokenize_rust_lite(source);
    let root_name = find_state_root_name(&tokens)?;

    let mut hasher = AbiSchemaHasher::new();
    hasher.tag("glyph-live-state:v2");
    hasher.scalar(LIVE_API_ABI_DIGEST.lo);
    hasher.scalar(LIVE_API_ABI_DIGEST.hi);
    hasher.tag(&root_name);
    hash_layout_items(&tokens, &mut hasher);

    let nominal = format!("{module_name}::{root_name}");
    Some(hasher.finish_bound(&nominal))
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
/// identifiers, punctuation, attributes, raw/byte strings, escaped char literals, and nested
/// block comments.
fn tokenize_rust_lite(src: &str) -> Vec<Tok> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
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
        // Raw string literal: `r"..."`, `r#"..."#`, `br"..."`, `br#"..."#`, `cr"..."`, `cr#"..."#`
        if b == b'r' || ((b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'r') {
            if let Some(end) = scan_raw_string(bytes, i) {
                out.push(Tok::Literal(src[i..end].to_owned()));
                i = end;
                continue;
            }
        }
        // Byte/C string literal `b"..."` / `c"..."`
        if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'"' {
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
        // Byte char literal `b'x'` / `b'\''`
        if b == b'b' && i + 1 < len && bytes[i + 1] == b'\'' {
            let end = scan_quoted(bytes, i + 1, b'\'');
            out.push(Tok::Literal(src[i..end].to_owned()));
            i = end;
            continue;
        }
        // Char literal `'x'` / `'\''` / `'\x41'` / `'\u{1F600}'` vs lifetime `'a`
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
        // Numeric literal
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(Tok::Literal(src[start..i].to_owned()));
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or('\0');
        out.push(Tok::Punct(ch));
        i += ch.len_utf8();
    }
    out
}

fn scan_raw_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if matches!(bytes.get(i), Some(b'b' | b'c')) {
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
        let esc = *bytes.get(start + 2)?;
        if esc == b'x' {
            // `'\xNN'`
            if bytes.get(start + 5) == Some(&b'\'')
                && bytes.get(start + 3).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(start + 4).is_some_and(u8::is_ascii_hexdigit)
            {
                return Some(start + 6);
            }
            return None;
        }
        if esc == b'u' && bytes.get(start + 3) == Some(&b'{') {
            // `'\u{...}'`
            let mut i = start + 4;
            let mut digits = 0usize;
            while i < bytes.len() && bytes[i] != b'}' {
                if bytes[i].is_ascii_hexdigit() {
                    digits += 1;
                } else if bytes[i] != b'_' {
                    return None;
                }
                i += 1;
                if i - start > 18 {
                    return None;
                }
            }
            if digits > 0 && bytes.get(i) == Some(&b'}') && bytes.get(i + 1) == Some(&b'\'') {
                return Some(i + 2);
            }
            return None;
        }
        // Single-byte escape: `'\''`, `'\\'`, `'\n'`, `'\r'`, `'\t'`, `'\0'`, `'\"'`, etc.
        if bytes.get(start + 3) == Some(&b'\'') {
            return Some(start + 4);
        }
        return None;
    }
    if next == b'\'' || next == b'\n' || next == b'\r' {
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

/// Return the nominal root state type name for a stateful module:
/// - If depth-0 `fn init(...) -> Ret` is present, extract `T` from `Box<T>` when visible or the
///   normalized return type `Ret` (so `type B = Box<Counter>; fn init() -> B` still yields `Some`).
/// - Otherwise, if depth-0 `struct State` is present, return `"State"`.
/// - Otherwise return `None` (stateless module).
fn find_state_root_name(tokens: &[Tok]) -> Option<String> {
    let mut brace_depth = 0usize;
    let mut has_state_struct = false;
    let mut i = 0usize;

    while i < tokens.len() {
        match &tokens[i] {
            Tok::Punct('{') => brace_depth += 1,
            Tok::Punct('}') => brace_depth = brace_depth.saturating_sub(1),
            Tok::Ident(kw) if brace_depth == 0 && kw == "struct" => {
                if matches!(tokens.get(i + 1), Some(Tok::Ident(name)) if name == "State") {
                    has_state_struct = true;
                }
            }
            Tok::Ident(kw)
                if brace_depth == 0
                    && kw == "fn"
                    && matches!(tokens.get(i + 1), Some(Tok::Ident(name)) if name == "init")
                    && matches!(tokens.get(i + 2), Some(Tok::Punct('('))) =>
            {
                let mut j = skip_balanced(tokens, i + 2, '(', ')');
                if matches!(tokens.get(j), Some(Tok::Punct('-')))
                    && matches!(tokens.get(j + 1), Some(Tok::Punct('>')))
                {
                    j += 2;
                    let ret_start = j;
                    while j < tokens.len()
                        && !matches!(tokens[j], Tok::Punct('{') | Tok::Punct(';'))
                    {
                        j += 1;
                    }
                    let ret_slice = &tokens[ret_start..j];
                    if let Some(inner) = extract_box_inner(ret_slice) {
                        return Some(inner);
                    }
                    let ret_text = format_tokens(ret_slice);
                    if !ret_text.is_empty() {
                        return Some(ret_text);
                    }
                }
                return Some("init".to_owned());
            }
            _ => {}
        }
        i += 1;
    }

    has_state_struct.then(|| "State".to_owned())
}

fn extract_box_inner(ret_tokens: &[Tok]) -> Option<String> {
    let mut i = 0usize;
    while i < ret_tokens.len() {
        if matches!(&ret_tokens[i], Tok::Ident(id) if id == "Box")
            && matches!(ret_tokens.get(i + 1), Some(Tok::Punct('<')))
        {
            let end = skip_balanced(ret_tokens, i + 1, '<', '>');
            if end > i + 2 {
                let inner = format_tokens(&ret_tokens[i + 2..end - 1]);
                if !inner.is_empty() {
                    return Some(inner);
                }
            }
        }
        i += 1;
    }
    None
}

/// Recursively hash every layout-relevant token in an item list (`mod` / `impl` / `trait` / file
/// root), skipping ONLY non-`const` `fn` items (keeping `fn init`'s signature minus its body, and
/// keeping `const fn` intact because it can evaluate array lengths).
fn hash_layout_items(tokens: &[Tok], hasher: &mut AbiSchemaHasher) {
    let mut i = 0usize;
    while i < tokens.len() {
        let item_start = i;

        // Gather outer attributes `#[...]` and inner attributes `#![...]`.
        let mut attr_end = i;
        while attr_end < tokens.len() {
            if matches!(tokens[attr_end], Tok::Punct('#')) {
                if matches!(tokens.get(attr_end + 1), Some(Tok::Punct('['))) {
                    attr_end = skip_balanced(tokens, attr_end + 1, '[', ']');
                    continue;
                }
                if matches!(tokens.get(attr_end + 1), Some(Tok::Punct('!')))
                    && matches!(tokens.get(attr_end + 2), Some(Tok::Punct('[')))
                {
                    attr_end = skip_balanced(tokens, attr_end + 2, '[', ']');
                    continue;
                }
            }
            break;
        }

        // Advance past visibility (`pub`, `pub(...)`) and qualifiers (`default`, `async`, `unsafe`,
        // `const`, `extern "..."`) to find the item's leading keyword.
        let mut kw_idx = attr_end;
        let mut is_const = false;
        while kw_idx < tokens.len() {
            match &tokens[kw_idx] {
                Tok::Ident(w) if w == "pub" => {
                    kw_idx += 1;
                    if matches!(tokens.get(kw_idx), Some(Tok::Punct('('))) {
                        kw_idx = skip_balanced(tokens, kw_idx, '(', ')');
                    }
                }
                Tok::Ident(w) if w == "const" => {
                    // Distinguish `const fn` (qualifier) from `const FOO: ...` (item).
                    if matches!(tokens.get(kw_idx + 1), Some(Tok::Ident(next)) if matches!(next.as_str(), "fn" | "unsafe" | "extern"))
                    {
                        is_const = true;
                        kw_idx += 1;
                    } else {
                        break;
                    }
                }
                Tok::Ident(w) if matches!(w.as_str(), "default" | "async" | "unsafe") => {
                    kw_idx += 1;
                }
                Tok::Ident(w) if w == "extern" => {
                    kw_idx += 1;
                    if matches!(tokens.get(kw_idx), Some(Tok::Literal(_))) {
                        kw_idx += 1;
                    }
                }
                _ => break,
            }
        }

        match tokens.get(kw_idx) {
            // Non-`const` `fn`: keep `fn init`'s signature (so return-type drift forces reload),
            // drop every other non-`const` `fn` (hooks, helpers, methods) and its body.
            Some(Tok::Ident(kw)) if kw == "fn" && !is_const => {
                let is_init =
                    matches!(tokens.get(kw_idx + 1), Some(Tok::Ident(name)) if name == "init");
                let mut j = kw_idx + 1;
                while j < tokens.len() && !matches!(tokens[j], Tok::Punct('{') | Tok::Punct(';')) {
                    j += 1;
                }
                if is_init {
                    hasher.tag("init_sig");
                    hash_token_slice(&tokens[kw_idx..j], hasher);
                }
                if matches!(tokens.get(j), Some(Tok::Punct('{'))) {
                    i = skip_balanced(tokens, j, '{', '}');
                } else if j < tokens.len() {
                    i = j + 1;
                } else {
                    i = j;
                }
            }
            // Container items (`mod`, `impl`, `trait`): hash their header + attributes, then
            // recursively hash their `{ ... }` interior so nested structs/consts/types are
            // included while nested non-`const` methods/functions are skipped.
            Some(Tok::Ident(kw)) if matches!(kw.as_str(), "mod" | "impl" | "trait") => {
                let mut j = kw_idx + 1;
                while j < tokens.len() && !matches!(tokens[j], Tok::Punct('{') | Tok::Punct(';')) {
                    j += 1;
                }
                if matches!(tokens.get(j), Some(Tok::Punct('{'))) {
                    let close = skip_balanced(tokens, j, '{', '}');
                    hasher.tag(kw);
                    hash_token_slice(&tokens[item_start..j], hasher);
                    if close > j + 1 {
                        hash_layout_items(&tokens[j + 1..close - 1], hasher);
                    }
                    hasher.tag("end_block");
                    i = close;
                } else {
                    let end = (j + 1).min(tokens.len());
                    hasher.tag("item");
                    hash_token_slice(&tokens[item_start..end], hasher);
                    i = end;
                }
            }
            // Any other item (`struct`, `enum`, `union`, `type`, `const`, `static`, `const fn`,
            // `macro_rules!`, `use`, macro invocation): hash all its tokens + attributes verbatim.
            Some(_) => {
                let end = scan_generic_item_end(tokens, kw_idx);
                hasher.tag("item");
                hash_token_slice(&tokens[item_start..end], hasher);
                i = end.max(item_start + 1);
            }
            None => {
                // Trailing inner attributes at EOF.
                if attr_end > item_start {
                    hasher.tag("attrs");
                    hash_token_slice(&tokens[item_start..attr_end], hasher);
                }
                break;
            }
        }
    }
}

fn scan_generic_item_end(tokens: &[Tok], start: usize) -> usize {
    let mut j = start;
    while j < tokens.len() {
        match tokens[j] {
            Tok::Punct('{') => return skip_balanced(tokens, j, '{', '}'),
            Tok::Punct('(') => {
                j = skip_balanced(tokens, j, '(', ')');
                if matches!(tokens.get(j), Some(Tok::Punct(';'))) {
                    return j + 1;
                }
            }
            Tok::Punct('[') => {
                j = skip_balanced(tokens, j, '[', ']');
                if matches!(tokens.get(j), Some(Tok::Punct(';'))) {
                    return j + 1;
                }
            }
            Tok::Punct(';') => return j + 1,
            _ => j += 1,
        }
    }
    tokens.len()
}

fn hash_token_slice(tokens: &[Tok], hasher: &mut AbiSchemaHasher) {
    hasher.scalar(tokens.len() as u64);
    for tok in tokens {
        match tok {
            Tok::Ident(s) => {
                hasher.tag("I");
                hasher.tag(s);
            }
            Tok::Literal(s) => {
                hasher.tag("L");
                hasher.tag(s);
            }
            Tok::Punct(c) => {
                let mut buf = [0u8; 4];
                hasher.tag("P");
                hasher.tag(c.encode_utf8(&mut buf));
            }
        }
    }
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
///
/// The backing [`HotTable`] is tagged with [`LIVE_API_ABI_DIGEST`] (the fixed host slot ABI),
/// while per-module `(name, gen, state_abi)` live inside [`LiveModuleSlot`] and are updated
/// atomically on in-place patches — so [`Self::retire`] can never desync or leak a slot.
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
        self.table
            .insert_pinned(slot, LIVE_API_ABI_DIGEST)
            .map_err(|_| "live module generational handle table exhausted".to_owned())
    }

    /// Update the tracked `(gen, state_abi)` for an existing live handle after an in-place patch.
    pub fn update_generation(
        &self,
        handle: HotHandle,
        gen: u64,
        state_abi: Option<AbiDigest>,
    ) -> bool {
        matches!(
            self.table
                .try_with_mut::<LiveModuleSlot, _>(handle, LIVE_API_ABI_DIGEST, |slot| {
                    slot.gen = gen;
                    slot.state_abi = state_abi;
                }),
            ClaimOutcome::Claimed(())
        )
    }

    /// Verify `handle` is still live and matches `(expected_name, expected_gen, expected_state_abi)`.
    #[must_use]
    pub fn validate(
        &self,
        handle: HotHandle,
        expected_name: &str,
        expected_gen: u64,
        expected_state_abi: Option<AbiDigest>,
    ) -> ClaimOutcome<()> {
        match self
            .table
            .try_with::<LiveModuleSlot, _>(handle, LIVE_API_ABI_DIGEST, |s| {
                s.name == expected_name
                    && s.gen == expected_gen
                    && s.state_abi == expected_state_abi
            }) {
            ClaimOutcome::Claimed(true) => ClaimOutcome::Claimed(()),
            ClaimOutcome::Claimed(false) | ClaimOutcome::Invalid => ClaimOutcome::Invalid,
            ClaimOutcome::Busy => ClaimOutcome::Busy,
        }
    }

    /// Retire `handle` on unload or replacement so every stale copy fails validation forever.
    pub fn retire(&self, handle: HotHandle) -> bool {
        self.table
            .try_drop::<LiveModuleSlot>(handle, LIVE_API_ABI_DIGEST)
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

impl State {
    fn helper(&self) -> u64 {
        self.count + 1
    }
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

impl State {
    #[inline]
    fn helper(&self) -> u64 {
        let quote = '\'';
        let _ = (quote, '{', "}");
        self.count * 2
    }
    fn brand_new_method(&mut self) {
        self.count += 1;
    }
}

pub fn init() -> Box<State> {
    Box::new(State { count: 42, label: String::from("updated init") })
}

pub fn hud(state: &State, h: Host<LiveCtx>) {
    struct LocalOnly { x: u128 }
    let _ = LocalOnly { x: 1 };
    live::canvas_text(h, 12.0, 24.0, &state.label, 18.0, [0.5; 4]);
}

pub fn on_tick(state: &mut State, _h: Host<LiveCtx>) {
    state.count += 1;
}
"#;
        let d1 = source_state_abi_digest("counter", BASE_STATEFUL).expect("stateful");
        let d2 = source_state_abi_digest("counter", edited).expect("stateful");
        assert_eq!(d1, d2);
        assert_eq!(
            evaluate_state_patch(Some(d1), Some(d2), true),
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
            evaluate_state_patch(Some(base), Some(d_retyped), true),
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
    fn const_mod_macro_cfg_attr_alias_and_escaped_char_drift_are_caught() {
        // 1. `const N` array length drift.
        let const_a = "const N: usize = 4; pub struct State { buf: [u8; N] } pub fn init() -> Box<State> { Box::new(State { buf: [0; N] }) }";
        let const_b = "const N: usize = 4096; pub struct State { buf: [u8; N] } pub fn init() -> Box<State> { Box::new(State { buf: [0; N] }) }";
        assert_ne!(
            source_state_abi_digest("m", const_a).unwrap(),
            source_state_abi_digest("m", const_b).unwrap()
        );

        // 2. Helper struct inside inline `mod types { ... }`.
        let mod_a = "mod types { pub struct Inner { pub x: u32 } } pub struct State { i: types::Inner } pub fn init() -> Box<State> { todo!() }";
        let mod_b = "mod types { pub struct Inner { pub x: [u64; 8] } } pub struct State { i: types::Inner } pub fn init() -> Box<State> { todo!() }";
        assert_ne!(
            source_state_abi_digest("m", mod_a).unwrap(),
            source_state_abi_digest("m", mod_b).unwrap()
        );

        // 3. `macro_rules!` expanding to a field type.
        let mac_a = "macro_rules! t { () => { u8 }; } pub struct State { v: t!() } pub fn init() -> Box<State> { todo!() }";
        let mac_b = "macro_rules! t { () => { u64 }; } pub struct State { v: t!() } pub fn init() -> Box<State> { todo!() }";
        assert_ne!(
            source_state_abi_digest("m", mac_a).unwrap(),
            source_state_abi_digest("m", mac_b).unwrap()
        );

        // 4. `#[cfg_attr(all(), repr(C, packed))]` added.
        let cfg_a = "pub struct State { a: u8, b: u64 } pub fn init() -> Box<State> { todo!() }";
        let cfg_b = "#[cfg_attr(all(), repr(C, packed))] pub struct State { a: u8, b: u64 } pub fn init() -> Box<State> { todo!() }";
        assert_ne!(
            source_state_abi_digest("m", cfg_a).unwrap(),
            source_state_abi_digest("m", cfg_b).unwrap()
        );

        // 5. Type-aliased `init` return (`type B = Box<Counter>; fn init() -> B`).
        let alias_a = "pub struct Counter { v: u8 } type B = Box<Counter>; pub fn init() -> B { Box::new(Counter { v: 0 }) }";
        let alias_b = "pub struct Counter { v: [u64; 64] } type B = Box<Counter>; pub fn init() -> B { Box::new(Counter { v: [0; 64] }) }";
        let da = source_state_abi_digest("m", alias_a).expect("aliased init must be detected");
        let db = source_state_abi_digest("m", alias_b).expect("aliased init must be detected");
        assert_ne!(da, db);

        // 6. Earlier fn body containing `('\'', '{')` must not desync tokenizer before `State`.
        let esc_a = "fn early() -> (char, char) { ('\\'', '{') }\npub struct State { v: u8 }\npub fn init() -> Box<State> { Box::new(State { v: 0 }) }";
        let esc_b = "fn early() -> (char, char) { ('\\'', '{') }\npub struct State { v: [u64; 64] }\npub fn init() -> Box<State> { Box::new(State { v: [0; 64] }) }";
        assert_ne!(
            source_state_abi_digest("m", esc_a).expect("esc_a must find State"),
            source_state_abi_digest("m", esc_b).expect("esc_b must find State")
        );

        // 7. `const fn` used for array size is preserved in the digest.
        let cfn_a = "const fn sz() -> usize { 4 } pub struct State { a: [u8; sz()] } pub fn init() -> Box<State> { todo!() }";
        let cfn_b = "const fn sz() -> usize { 16 } pub struct State { a: [u8; sz()] } pub fn init() -> Box<State> { todo!() }";
        assert_ne!(
            source_state_abi_digest("m", cfn_a).unwrap(),
            source_state_abi_digest("m", cfn_b).unwrap()
        );

        // 8. Fail-closed: `had_inst == true` with either digest `None` forces reload.
        assert!(matches!(
            evaluate_state_patch(None, None, true),
            StatePatchDecision::ReloadRequired { .. }
        ));
        assert!(matches!(
            evaluate_state_patch(Some(da), None, true),
            StatePatchDecision::ReloadRequired { .. }
        ));
        assert!(matches!(
            evaluate_state_patch(None, Some(da), true),
            StatePatchDecision::ReloadRequired { .. }
        ));
    }

    #[test]
    fn stateless_module_returns_none_and_custom_box_type_is_detected() {
        let stateless = "pub fn hud(h: Host<LiveCtx>) { let _ = h; }";
        assert_eq!(source_state_abi_digest("stateless", stateless), None);
        assert_eq!(
            evaluate_state_patch(None, None, false),
            StatePatchDecision::PreserveInst
        );

        let custom_a = "pub struct MyState { v: u32 } pub fn init() -> Box<MyState> { Box::new(MyState { v: 0 }) }";
        let custom_b = "pub struct OtherState { v: u32 } pub fn init() -> Box<OtherState> { Box::new(OtherState { v: 0 }) }";
        let da = source_state_abi_digest("m", custom_a).unwrap();
        let db = source_state_abi_digest("m", custom_b).unwrap();
        assert_ne!(da, db, "distinct nominal state struct names must differ");
    }

    #[test]
    fn live_module_registry_updates_and_retires_without_leaking_slots() {
        let reg = LiveModuleRegistry::with_capacity(16);
        let d1 = source_state_abi_digest("counter", BASE_STATEFUL).unwrap();
        let d2 = AbiDigest::from_words(d1.lo ^ 1, d1.hi);

        let h1 = reg.register("counter", 1, Some(d1)).unwrap();
        assert_eq!(
            reg.validate(h1, "counter", 1, Some(d1)),
            ClaimOutcome::Claimed(())
        );
        assert_eq!(
            reg.validate(h1, "counter", 2, Some(d1)),
            ClaimOutcome::Invalid
        );
        assert_eq!(
            reg.validate(h1, "counter", 1, Some(d2)),
            ClaimOutcome::Invalid
        );
        assert_eq!(
            reg.validate(h1, "other", 1, Some(d1)),
            ClaimOutcome::Invalid
        );

        // In-place update keeps handle live with new gen + state_abi and retires cleanly.
        assert!(reg.update_generation(h1, 2, Some(d2)));
        assert_eq!(
            reg.validate(h1, "counter", 2, Some(d2)),
            ClaimOutcome::Claimed(())
        );
        assert!(reg.retire(h1));
        assert_eq!(
            reg.validate(h1, "counter", 2, Some(d2)),
            ClaimOutcome::Invalid
        );

        // 200 register -> update(different state_abi) -> retire cycles on a 16-slot registry
        // must never leak or exhaust slots.
        let mut prev_gen = h1.slot_gen();
        for i in 0..200u64 {
            let tag_a = AbiDigest::from_words(d1.lo ^ i, d1.hi);
            let tag_b = AbiDigest::from_words(d1.lo ^ (i + 1000), d1.hi);
            let h = reg.register("counter", i + 1, Some(tag_a)).unwrap();
            assert_eq!(h.slot_index(), 1);
            assert_eq!(h.slot_gen(), prev_gen + 1);
            prev_gen = h.slot_gen();
            assert!(reg.update_generation(h, i + 2, Some(tag_b)));
            assert_eq!(
                reg.validate(h, "counter", i + 2, Some(tag_b)),
                ClaimOutcome::Claimed(())
            );
            assert!(reg.retire(h));
        }
    }
}
