//! Shell-style command parsing, loose namespace/prefix resolution, middleware,
//! response formatting, and the built-in `help` and `call` verbs.
//!
//! Ports `packages/glyph3d-core/src/services/orchestration/CommandRouter.js`,
//! together with its response box/table helpers
//! (`packages/glyph3d-core/src/utils/formatResponse.js`), UTF-8 base64 helpers
//! (`packages/glyph3d-core/src/utils/encoding.js`), and relay-token secret
//! redaction (`redactRelaySecrets` / `redactCommandArgs` / `isSecretCommand` from
//! `packages/glyph3d-core/src/services/orchestration/WebSocketBridge.js`).

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

// ── Response formatting (`utils/formatResponse.js`) ──────────────────────────

const BOX_TL: char = '\u{2554}';
const BOX_TR: char = '\u{2557}';
const BOX_BL: char = '\u{255a}';
const BOX_BR: char = '\u{255d}';
const BOX_H: char = '\u{2550}';
const BOX_V: char = '\u{2551}';

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn pad_or_clip(s: &str, width: usize) -> String {
    let n = char_len(s);
    if n >= width {
        s.chars().take(width).collect()
    } else {
        let mut out = String::with_capacity(s.len() + (width - n));
        out.push_str(s);
        for _ in 0..(width - n) {
            out.push(' ');
        }
        out
    }
}

fn pad_end(s: &str, width: usize) -> String {
    let n = char_len(s);
    if n >= width {
        s.to_string()
    } else {
        let mut out = String::with_capacity(s.len() + (width - n));
        out.push_str(s);
        for _ in 0..(width - n) {
            out.push(' ');
        }
        out
    }
}

/// Draw a Unicode double-line box around `lines` with `title` in the top border
/// (`box` in `utils/formatResponse.js`, where `min_width` defaults to `40`).
pub fn format_box<S: AsRef<str>>(title: &str, lines: &[S], min_width: usize) -> String {
    let title_len = char_len(title);
    let max_line = lines
        .iter()
        .map(|l| char_len(l.as_ref()))
        .max()
        .unwrap_or(0);
    let content_width = min_width.saturating_sub(4).max(title_len + 2).max(max_line);
    let inner = content_width + 2;
    let right_bars = inner.saturating_sub(title_len + 3);

    let mut out = Vec::with_capacity(lines.len() + 2);
    out.push(format!(
        "{BOX_TL}{BOX_H}{BOX_H} {title} {}{BOX_TR}",
        std::iter::repeat_n(BOX_H, right_bars).collect::<String>()
    ));
    for line in lines {
        out.push(format!(
            "{BOX_V} {} {BOX_V}",
            pad_or_clip(line.as_ref(), content_width)
        ));
    }
    out.push(format!(
        "{BOX_BL}{}{BOX_BR}",
        std::iter::repeat_n(BOX_H, inner).collect::<String>()
    ));
    out.join("\n")
}

/// Format an aligned plain-text table with a `─` separator rule (`table` in `formatResponse.js`).
pub fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let data_max = rows
                .iter()
                .map(|r| r.get(i).map_or(0, |cell| char_len(cell)))
                .max()
                .unwrap_or(0);
            char_len(h).max(data_max)
        })
        .collect();

    let header_line = headers
        .iter()
        .enumerate()
        .map(|(i, h)| pad_or_clip(h, widths[i]))
        .collect::<Vec<_>>()
        .join("  ");
    let separator = widths
        .iter()
        .map(|w| std::iter::repeat_n('\u{2500}', *w).collect::<String>())
        .collect::<Vec<_>>()
        .join("\u{2500}\u{2500}");
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(header_line);
    lines.push(separator);
    for row in rows {
        let line = widths
            .iter()
            .enumerate()
            .map(|(i, w)| pad_or_clip(row.get(i).map_or("", String::as_str), *w))
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(line);
    }
    lines.join("\n")
}

/// Format key-value pairs with padded `key:` labels (`kvLines` in `formatResponse.js`).
pub fn kv_lines(entries: &[(&str, &str)], key_width: usize) -> Vec<String> {
    entries
        .iter()
        .map(|(k, v)| format!("{} {v}", pad_or_clip(&format!("{k}:"), key_width)))
        .collect()
}

// ── UTF-8 Base64 (`utils/encoding.js`) ───────────────────────────────────────

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode UTF-8 `text` as standard padded Base64 (`encodeBase64` in `encoding.js`).
pub fn encode_base64(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);

        out.push(B64_TABLE[(b0 >> 2) as usize] as char);
        out.push(B64_TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

/// Decode standard or URL-safe Base64 to UTF-8 (`decodeBase64` in `encoding.js`).
pub fn decode_base64(b64: &str) -> Result<String, String> {
    let filtered: Vec<u8> = b64
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c'))
        .collect();
    if filtered.is_empty() {
        return Ok(String::new());
    }

    let pad_count = filtered.iter().rev().take_while(|&&b| b == b'=').count();
    if pad_count > 2 {
        return Err("invalid base64 padding".into());
    }
    let data_len = filtered.len() - pad_count;
    if pad_count > 0 && !filtered.len().is_multiple_of(4) {
        return Err("invalid padded base64 length".into());
    }
    if data_len % 4 == 1 {
        return Err("invalid base64 length".into());
    }
    if filtered[..data_len].contains(&b'=') {
        return Err("unexpected '=' inside base64 payload".into());
    }

    let mut bytes = Vec::with_capacity((data_len * 3) / 4);
    let mut i = 0;
    while i < data_len {
        let rem = data_len - i;
        let v0 = b64_val(filtered[i]).ok_or_else(|| "invalid base64 character".to_string())?;
        let v1 = b64_val(filtered[i + 1]).ok_or_else(|| "invalid base64 character".to_string())?;
        bytes.push((v0 << 2) | (v1 >> 4));
        if rem > 2 {
            let v2 =
                b64_val(filtered[i + 2]).ok_or_else(|| "invalid base64 character".to_string())?;
            bytes.push(((v1 & 0x0f) << 4) | (v2 >> 2));
            if rem > 3 {
                let v3 = b64_val(filtered[i + 3])
                    .ok_or_else(|| "invalid base64 character".to_string())?;
                bytes.push(((v2 & 0x03) << 6) | v3);
            }
        }
        i += 4;
    }

    String::from_utf8(bytes).map_err(|e| format!("invalid UTF-8 in base64 payload: {e}"))
}

// ── Relay secret redaction (`WebSocketBridge.js`) ────────────────────────────

/// Whether every character in `tok` is a valid RFC 7230 token character (`TOKEN_CHARS`).
pub fn is_token_chars(tok: &str) -> bool {
    !tok.is_empty()
        && tok.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                        | b'-'
                )
        })
}

fn is_word_boundary_prev(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(c) => !c.is_ascii_alphanumeric() && c != '_',
    }
}

fn chain_cow<'a>(input: Cow<'a, str>, pass: impl FnOnce(&str) -> Cow<'_, str>) -> Cow<'a, str> {
    match input {
        Cow::Borrowed(s) => match pass(s) {
            Cow::Borrowed(_) => Cow::Borrowed(s),
            Cow::Owned(owned) => Cow::Owned(owned),
        },
        Cow::Owned(s) => match pass(&s) {
            Cow::Borrowed(_) => Cow::Owned(s),
            Cow::Owned(owned) => Cow::Owned(owned),
        },
    }
}

fn redact_token_key_values(input: &str, hash_mode: bool) -> Cow<'_, str> {
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut pos = 0usize;
    if hash_mode {
        while let Some(rel_hash) = input[pos..].find('#') {
            let frag_start = pos + rel_hash;
            let frag_end = input[frag_start..]
                .find(char::is_whitespace)
                .map_or(input.len(), |off| frag_start + off);
            redact_fragment_into(input, frag_start, frag_end, &mut out, &mut copied);
            pos = frag_end;
        }
    } else {
        let bytes = input.as_bytes();
        while let Some(rel) = bytes[pos..]
            .iter()
            .position(|&b| matches!(b, b'?' | b'&' | b';'))
        {
            let key_start = pos + rel + 1;
            if key_start + 6 <= bytes.len()
                && bytes[key_start..key_start + 6].eq_ignore_ascii_case(b"token=")
            {
                let key_end = key_start + 6;
                let tail = &input[key_end..];
                let val_end = tail
                    .find(|c: char| {
                        c.is_whitespace() || matches!(c, '&' | ';' | '"' | '\'' | ')' | ']' | '}')
                    })
                    .unwrap_or(tail.len());
                if val_end > 0 {
                    let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
                    buf.push_str(&input[copied..key_end]);
                    buf.push_str("[REDACTED]");
                    pos = key_end + val_end;
                    copied = pos;
                    continue;
                }
                pos = key_end;
            } else {
                pos = key_start;
            }
        }
    }
    match out {
        None => Cow::Borrowed(input),
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
    }
}

fn redact_fragment_into(
    input: &str,
    frag_start: usize,
    frag_end: usize,
    out: &mut Option<String>,
    copied: &mut usize,
) {
    let frag = &input[frag_start..frag_end];
    let bytes = frag.as_bytes();
    debug_assert_eq!(bytes.first(), Some(&b'#'));
    if bytes.len() < 7 {
        return;
    }
    let mut search = 1usize;
    while let Some(rel) = bytes[search..].iter().position(|&b| b == b'=') {
        let eq = search + rel;
        if eq >= search + 5 {
            let start = eq - 5;
            if bytes[start..=eq].eq_ignore_ascii_case(b"token=")
                && is_word_boundary_prev(frag[..start].chars().next_back())
            {
                let key_end = eq + 1;
                let tail = &frag[key_end..];
                let val_end = tail
                    .find(|c: char| {
                        c.is_whitespace() || matches!(c, '&' | ';' | '"' | '\'' | ')' | ']' | '}')
                    })
                    .unwrap_or(tail.len());
                let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
                buf.push_str(&input[*copied..frag_start + key_end]);
                buf.push_str("[REDACTED]");
                search = key_end + val_end;
                *copied = frag_start + search;
                continue;
            }
        }
        search = eq + 1;
    }
}

fn is_g3d_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
                | b'-'
        )
}

fn redact_g3d_subproto(input: &str) -> Cow<'_, str> {
    const NEEDLE: &str = "g3d-token.";
    const REDACTED: &str = "[REDACTED]";
    let Some(first) = input.find(NEEDLE) else {
        return Cow::Borrowed(input);
    };
    let bytes = input.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut search = first;
    while let Some(rel) = input[search..].find(NEEDLE) {
        let start = search + rel;
        let prev = input[..start].chars().next_back();
        if !is_word_boundary_prev(prev) {
            search = start + NEEDLE.len();
            continue;
        }
        let after = start + NEEDLE.len();
        let mut end = if input[after..].starts_with(REDACTED) {
            let after_redacted = after + REDACTED.len();
            if !bytes
                .get(after_redacted)
                .copied()
                .is_some_and(is_g3d_token_byte)
            {
                search = after_redacted;
                continue;
            }
            after_redacted
        } else {
            after
        };
        while end < bytes.len() && is_g3d_token_byte(bytes[end]) {
            end += 1;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
        buf.push_str(&input[copied..after]);
        buf.push_str(REDACTED);
        copied = end;
        search = end;
    }
    match out {
        None => Cow::Borrowed(input),
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
    }
}

fn redact_bearer(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    if bytes.len() < 8 {
        return Cow::Borrowed(input);
    }
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut search = 0usize;
    while search + 8 <= bytes.len() {
        let Some(rel) = bytes[search..bytes.len() - 7]
            .iter()
            .position(|&b| b == b'b' || b == b'B')
        else {
            break;
        };
        let start = search + rel;
        if bytes[start..start + 6].eq_ignore_ascii_case(b"bearer")
            && is_word_boundary_prev(input[..start].chars().next_back())
        {
            let after = &input[start + 6..];
            let ws_len: usize = after
                .chars()
                .take_while(|c| c.is_whitespace())
                .map(char::len_utf8)
                .sum();
            if ws_len > 0 {
                let tok_part = &after[ws_len..];
                let tok_len: usize = tok_part
                    .chars()
                    .take_while(|c| {
                        !c.is_whitespace()
                            && !matches!(c, '"' | '\'' | '\\' | ',' | ')' | ']' | ';' | '}')
                    })
                    .map(char::len_utf8)
                    .sum();
                if tok_len > 0 {
                    let prefix_end = start + 6 + ws_len;
                    let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
                    buf.push_str(&input[copied..prefix_end]);
                    buf.push_str("[REDACTED]");
                    copied = prefix_end + tok_len;
                    search = copied;
                    continue;
                }
            }
            search = start + 6;
        } else {
            search = start + 1;
        }
    }
    match out {
        None => Cow::Borrowed(input),
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
    }
}

/// Scrub `#token=...` fragments, `?token=...` query leaks, `g3d-token.<tok>` subprotocols,
/// and `Bearer <tok>` tokens from log/error text (`redactRelaySecrets` in `WebSocketBridge.js`),
/// borrowing `text` without allocating when no secret pattern is present.
pub fn redact_relay_secrets_cow(text: &str) -> Cow<'_, str> {
    let s = redact_token_key_values(text, true);
    let s = chain_cow(s, |s| redact_token_key_values(s, false));
    let s = chain_cow(s, redact_g3d_subproto);
    chain_cow(s, redact_bearer)
}

/// Scrub `#token=...` fragments, `?token=...` query leaks, `g3d-token.<tok>` subprotocols,
/// and `Bearer <tok>` tokens from log/error text (`redactRelaySecrets` in `WebSocketBridge.js`).
pub fn redact_relay_secrets(text: &str) -> String {
    redact_relay_secrets_cow(text).into_owned()
}

/// Tokenize a command line on any Unicode whitespace (`char::is_whitespace`), supporting `"..."`
/// quoting, empty quoted tokens (`""`), and `\\`, `\"`, `\n`, `\t` escapes.
///
/// Fails with `Err("unclosed quote")` if a `"` is left open at end of input.
pub fn tokenize_whitespace_line(line: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    let mut saw_quote = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            match ch {
                'n' => current.push('\n'),
                't' => current.push('\t'),
                other => current.push(other),
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
            saw_quote = true;
            continue;
        }
        if ch.is_whitespace() && !in_quote {
            if !current.is_empty() || saw_quote {
                tokens.push(std::mem::take(&mut current));
                saw_quote = false;
            }
            continue;
        }
        current.push(ch);
    }
    if in_quote {
        return Err("unclosed quote".to_string());
    }
    if !current.is_empty() || saw_quote {
        tokens.push(current);
    }
    Ok(tokens)
}

/// Decode a `call <base64>` JSON string-array (or `{cmd, args}`) invocation into its raw argv.
pub fn decode_call_invocation(b64: &str) -> Option<Vec<String>> {
    if b64.is_empty() {
        return None;
    }
    let decoded = decode_base64(b64).ok()?;
    let spec: Value = serde_json::from_str(&decoded).ok()?;
    let items: Vec<Value> = match spec {
        Value::Array(arr) => arr,
        Value::Object(mut map) => {
            let cmd = map.remove("cmd")?;
            if !cmd.is_string() {
                return None;
            }
            let mut v = vec![cmd];
            if let Some(Value::Array(args)) = map.remove("args") {
                v.extend(args);
            }
            v
        }
        _ => return None,
    };
    let head = items.first()?.as_str()?.to_string();
    let mut out = Vec::with_capacity(items.len());
    out.push(head);
    for a in items.into_iter().skip(1) {
        out.push(json_arg_to_string(a));
    }
    Some(out)
}

/// Encode an argv slice as a `call <base64>` wire line whose arguments preserve exact whitespace,
/// quotes, backslashes, and leading `-` characters verbatim.
pub fn encode_call_invocation(argv: &[String]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let json = serde_json::to_string(argv).unwrap_or_else(|_| "[]".to_string());
    let bytes = json.as_bytes();
    let mut b64 = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        b64.push(TABLE[(b0 >> 2) as usize] as char);
        b64.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            b64.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            b64.push('=');
        }
        if i + 2 < bytes.len() {
            b64.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        i += 3;
    }
    format!("call {b64}")
}

fn is_secret_tokens(raw_text: &str, tokens: &[String], depth: usize) -> bool {
    if depth > 3 {
        return false;
    }
    if matches!(redact_relay_secrets_cow(raw_text), Cow::Owned(_)) {
        return true;
    }
    let Some(t0_raw) = tokens.first() else {
        return false;
    };
    let t0 = t0_raw.to_lowercase();
    let t1 = tokens.get(1).map(|s| s.to_lowercase()).unwrap_or_default();

    if t0 == "relay.token"
        || t0 == "wall.token"
        || t0.starts_with("relay.tok")
        || t0.starts_with("wall.tok")
    {
        return true;
    }
    if (t0 == "relay" || t0 == "wall") && (t1 == "token" || t1.starts_with("tok")) {
        return true;
    }

    let connect_args = if t0 == "relay.connect" {
        Some(&tokens[1..])
    } else if t0 == "relay" && t1 == "connect" {
        Some(&tokens[2..])
    } else {
        None
    };
    if let Some(cargs) = connect_args {
        if cargs.len() >= 2 {
            return true;
        }
        if cargs.len() == 1 {
            let a0 = cargs[0].trim();
            let all_digits = !a0.is_empty() && a0.bytes().all(|b| b.is_ascii_digit());
            if !a0.is_empty() && !all_digits && !a0.contains("://") {
                return true;
            }
        }
        return false;
    }

    if t0 == "call" {
        if let Some(b64) = tokens.get(1) {
            if let Some(inner) = decode_call_invocation(b64) {
                let joined = inner.join(" ");
                if is_secret_tokens(&joined, &inner, depth + 1) {
                    return true;
                }
            }
        }
    }
    false
}

/// Whether `line` invokes a secret-bearing command (`relay.token`, `wall.token`,
/// `relay.connect` with a token, or a `call` bundle wrapping one; `isSecretCommand`).
pub fn is_secret_command(line: &str) -> bool {
    let trimmed = line.trim();
    let tokens = tokenize_whitespace_line(trimmed).unwrap_or_else(|_| {
        trimmed
            .split_whitespace()
            .map(|s| s.trim_matches('"').to_string())
            .collect()
    });
    is_secret_tokens(line, &tokens, 0)
}

/// Return a copy of `args` with capability tokens replaced by `"[REDACTED]"`
/// (`redactCommandArgs` in `WebSocketBridge.js`).
pub fn redact_command_args(cmd_name: &str, args: &[String]) -> Vec<String> {
    let cmd = cmd_name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(".")
        .to_lowercase();
    if cmd == "relay.token" || cmd == "wall.token" {
        return vec!["[REDACTED]".to_string(); args.len()];
    }
    if cmd == "relay.connect" {
        return args
            .iter()
            .enumerate()
            .map(|(idx, arg)| {
                if idx >= 1 {
                    return "[REDACTED]".to_string();
                }
                let s0 = arg.trim();
                let all_digits = !s0.is_empty() && s0.bytes().all(|b| b.is_ascii_digit());
                if all_digits || s0.contains("://") {
                    redact_relay_secrets(arg)
                } else {
                    "[REDACTED]".to_string()
                }
            })
            .collect();
    }
    if cmd == "call" {
        if let Some(first) = args.first() {
            if let Some(inner) = decode_call_invocation(first) {
                let joined = inner.join(" ");
                if is_secret_tokens(&joined, &inner, 1) {
                    return vec!["[REDACTED]".to_string(); args.len()];
                }
            }
        }
    }
    args.iter().map(|a| redact_relay_secrets(a)).collect()
}

// ── CommandRouter (`services/orchestration/CommandRouter.js`) ────────────────

/// Dual `{ text, data }` reply returned by every command dispatch on [`CommandRouter`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandReply {
    pub text: String,
    pub data: Option<Value>,
}

impl CommandReply {
    /// Reply with plain `text` and `data: None`.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            data: None,
        }
    }

    /// Reply with `"OK: {message}"` and optional structured `data` (`wallCommands.js`'s `OK`).
    pub fn ok(message: impl AsRef<str>, data: Option<Value>) -> Self {
        Self {
            text: format!("OK: {}", message.as_ref()),
            data,
        }
    }

    /// Reply with `"ERR: {message}"` and `data: None` (`wallCommands.js`'s `ERR`).
    pub fn err(message: impl AsRef<str>) -> Self {
        Self {
            text: format!("ERR: {}", message.as_ref()),
            data: None,
        }
    }

    /// Whether this reply represents an error (`text.starts_with("ERR:")`).
    pub fn is_err(&self) -> bool {
        self.text.starts_with("ERR:")
    }
}

impl From<&str> for CommandReply {
    fn from(s: &str) -> Self {
        Self::text(s)
    }
}

impl From<String> for CommandReply {
    fn from(s: String) -> Self {
        Self::text(s)
    }
}

/// Optional registration metadata for a command (`description`, `usage`, `returns`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegisterMeta<'a> {
    pub description: &'a str,
    pub usage: &'a str,
    pub returns: &'a str,
}

/// Public descriptor of a registered command (`listCommands` / `listNamespace` / `help`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandMeta {
    pub name: String,
    pub description: String,
    pub usage: String,
    pub returns: String,
}

/// Per-call options passed to [`CommandRouter::execute_with_options`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DispatchOptions {
    pub sender: Option<String>,
}

/// Per-dispatch metadata exposed to handlers and middleware (`ctx.sender`, `ctx.cid`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DispatchMeta {
    pub sender: Option<String>,
    pub cid: u64,
}

/// Telemetry record captured for each executed command (`safeArgs` already redacted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchTrace {
    pub command: String,
    pub args: Vec<String>,
    pub status_ok: bool,
    pub cid: u64,
    pub sender: Option<String>,
    pub error: Option<String>,
}

/// Input accepted by [`CommandRouter::execute`]: either a raw command string or a
/// pre-split `[name, ...args]` vector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandInput<'a> {
    Line(&'a str),
    OwnedLine(String),
    Argv(Vec<String>),
}

impl<'a> From<&'a str> for CommandInput<'a> {
    fn from(s: &'a str) -> Self {
        CommandInput::Line(s)
    }
}

impl<'a> From<&'a String> for CommandInput<'a> {
    fn from(s: &'a String) -> Self {
        CommandInput::Line(s.as_str())
    }
}

impl From<String> for CommandInput<'_> {
    fn from(s: String) -> Self {
        CommandInput::OwnedLine(s)
    }
}

impl<'a> From<&'a [&'a str]> for CommandInput<'a> {
    fn from(slice: &'a [&'a str]) -> Self {
        CommandInput::Argv(slice.iter().map(|s| (*s).to_string()).collect())
    }
}

impl<'a, const N: usize> From<[&'a str; N]> for CommandInput<'a> {
    fn from(arr: [&'a str; N]) -> Self {
        CommandInput::Argv(arr.into_iter().map(str::to_string).collect())
    }
}

impl<'a, const N: usize> From<&'a [&'a str; N]> for CommandInput<'a> {
    fn from(arr: &'a [&'a str; N]) -> Self {
        CommandInput::Argv(arr.iter().map(|s| (*s).to_string()).collect())
    }
}

impl<'a> From<&'a [String]> for CommandInput<'a> {
    fn from(slice: &'a [String]) -> Self {
        CommandInput::Argv(slice.to_vec())
    }
}

impl From<Vec<String>> for CommandInput<'_> {
    fn from(v: Vec<String>) -> Self {
        CommandInput::Argv(v)
    }
}

impl<'a> From<&'a Vec<String>> for CommandInput<'a> {
    fn from(v: &'a Vec<String>) -> Self {
        CommandInput::Argv(v.clone())
    }
}

type CustomHandler<C> =
    Box<dyn FnMut(&[String], &mut C, &DispatchMeta) -> Result<CommandReply, String>>;
type MiddlewareFn<C> = Box<dyn FnMut(&str, &[String], &mut C, &DispatchMeta)>;

enum HandlerKind<C> {
    BuiltinCall,
    BuiltinHelp,
    Custom(CustomHandler<C>),
}

struct CommandEntry<C> {
    handler: HandlerKind<C>,
    description: String,
    usage: String,
    returns: String,
}

enum LooseResolution {
    Hit { name: String, args: Vec<String> },
    Miss { typed: String, matches: Vec<String> },
}

fn json_arg_to_string(v: Value) -> String {
    match v {
        Value::String(s) => s,
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Shell-style command router (`CommandRouter` in `CommandRouter.js`), parameterized
/// over the host context `C`.
pub struct CommandRouter<C> {
    pub context: C,
    commands: BTreeMap<String, CommandEntry<C>>,
    middleware: Vec<MiddlewareFn<C>>,
    next_cid: u64,
    traces: Vec<DispatchTrace>,
}

impl<C> CommandRouter<C> {
    /// Create a router holding `context`, pre-populated with the built-in `call` and `help` verbs.
    pub fn new(context: C) -> Self {
        let mut commands = BTreeMap::new();
        commands.insert(
            "call".to_string(),
            CommandEntry {
                handler: HandlerKind::BuiltinCall,
                description:
                    "Invoke any command from a base64-encoded JSON bundle ([name,...args] or {cmd,args})"
                        .to_string(),
                usage: "<base64-json>".to_string(),
                returns: String::new(),
            },
        );
        commands.insert(
            "help".to_string(),
            CommandEntry {
                handler: HandlerKind::BuiltinHelp,
                description: "Map the command bus; help <namespace|verb> for detail".to_string(),
                usage: "[namespace|verb]".to_string(),
                returns: String::new(),
            },
        );
        Self {
            context,
            commands,
            middleware: Vec::new(),
            next_cid: 0,
            traces: Vec::new(),
        }
    }

    /// Whether a verb with the exact name `name` (case-insensitive) is registered.
    pub fn has_command(&self, name: &str) -> bool {
        self.commands.contains_key(&name.to_lowercase())
    }

    /// Register (or replace) a command handler under `name` (normalized to lowercase).
    pub fn register<F>(&mut self, name: &str, meta: RegisterMeta<'_>, handler: F)
    where
        F: FnMut(&[String], &mut C, &DispatchMeta) -> Result<CommandReply, String> + 'static,
    {
        self.commands.insert(
            name.to_lowercase(),
            CommandEntry {
                handler: HandlerKind::Custom(Box::new(handler)),
                description: meta.description.to_string(),
                usage: meta.usage.to_string(),
                returns: meta.returns.to_string(),
            },
        );
    }

    /// Add middleware invoked before every resolved command (`use` in `CommandRouter.js`).
    pub fn use_middleware<M>(&mut self, middleware: M)
    where
        M: FnMut(&str, &[String], &mut C, &DispatchMeta) + 'static,
    {
        self.middleware.push(Box::new(middleware));
    }

    /// Redacted dispatch telemetry records accumulated by this router.
    pub fn traces(&self) -> &[DispatchTrace] {
        &self.traces
    }

    /// Clear accumulated dispatch telemetry records.
    pub fn clear_traces(&mut self) {
        self.traces.clear();
    }

    /// Tokenize `input` using `CommandRouter.parse`'s exact rules:
    /// ASCII `' '` separates tokens outside `"..."`, `"` toggles quoting (so `""` yields an empty
    /// token), and `\n`, `\t`, `\<ch>` escape the following character both inside and outside quotes.
    ///
    /// Returns `Err("unclosed quote")` if `input` ends with an unmatched `"`.
    pub fn parse_line(input: &str) -> Result<Vec<String>, String> {
        let mut tokens = Vec::new();
        let mut current = String::new();
        let mut in_quote = false;
        let mut saw_quote = false;
        let mut escaped = false;

        for ch in input.chars() {
            if escaped {
                match ch {
                    'n' => current.push('\n'),
                    't' => current.push('\t'),
                    other => current.push(other),
                }
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                in_quote = !in_quote;
                saw_quote = true;
                continue;
            }
            if ch == ' ' && !in_quote {
                if !current.is_empty() || saw_quote {
                    tokens.push(std::mem::take(&mut current));
                    saw_quote = false;
                }
                continue;
            }
            current.push(ch);
        }
        if in_quote {
            return Err("unclosed quote".to_string());
        }
        if !current.is_empty() || saw_quote {
            tokens.push(current);
        }
        Ok(tokens)
    }

    /// Instance wrapper matching `router.parse(input)` in JS.
    pub fn parse(&self, input: &str) -> Result<Vec<String>, String> {
        Self::parse_line(input)
    }
}

/// Quote a single verb token so [`CommandRouter::parse_line`] and
/// [`tokenize_whitespace_line`] read it back as one argument.
///
/// Plain tokens pass through bare. Empty strings and tokens containing any
/// whitespace (`char::is_whitespace`, including CR and Unicode whitespace),
/// `"`, or `\` are wrapped in `"..."` with `\\`, `\"`, `\n`, and `\t` escaped.
pub fn quote_verb_token(token: &str) -> String {
    let needs_quotes = token.is_empty()
        || token
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\\'));
    if !needs_quotes {
        return token.to_owned();
    }
    let mut quoted = String::with_capacity(token.len() + 2);
    quoted.push('"');
    for ch in token.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

/// Format a tokenized verb invocation (`[verb, arg1, ...]`) into a single
/// router command line using [`quote_verb_token`] on each token.
pub fn format_verb_line<S: AsRef<str>>(argv: &[S]) -> String {
    argv.iter()
        .map(|part| quote_verb_token(part.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse a single token from `input` using `tokenize_whitespace_line` quoting/escaping rules,
/// returning `(word, untouched_remainder)` starting at the separating whitespace (or end of
/// `input`), `Ok(None)` if `input` is all whitespace, or `Err("unclosed quote")` if that token
/// has an unclosed `"`.
pub fn split_first_verb_word(input: &str) -> Result<Option<(String, &str)>, String> {
    let mut i = 0usize;
    while i < input.len() {
        let ch = input[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        break;
    }
    if i >= input.len() {
        return Ok(None);
    }
    let mut cur = String::new();
    let mut in_quote = false;
    let mut saw_quote = false;
    let mut escaped = false;
    while i < input.len() {
        let c = input[i..].chars().next().unwrap();
        if escaped {
            match c {
                'n' => cur.push('\n'),
                't' => cur.push('\t'),
                other => cur.push(other),
            }
            escaped = false;
            i += c.len_utf8();
            continue;
        }
        if c == '\\' {
            escaped = true;
            i += c.len_utf8();
            continue;
        }
        if c == '"' {
            in_quote = !in_quote;
            saw_quote = true;
            i += c.len_utf8();
            continue;
        }
        if c.is_whitespace() && !in_quote {
            break;
        }
        cur.push(c);
        i += c.len_utf8();
    }
    if in_quote {
        return Err("unclosed quote".to_string());
    }
    if !cur.is_empty() || saw_quote {
        Ok(Some((cur, &input[i..])))
    } else {
        Ok(None)
    }
}

/// Error returned by [`split_before_double_dash`].
#[derive(Debug, PartialEq, Eq)]
pub enum SplitDoubleDashError {
    MissingDelimiter,
    UnclosedQuote,
}

/// Split `after_verb` into `(prefix_words_before_dd, verbatim_tail_after_dd)` at the first
/// unquoted `--` token. Everything after `--` (minus the single separating whitespace character)
/// is returned untouched without quote stripping, backslash unescaping, or whitespace collapsing.
pub fn split_before_double_dash(
    after_verb: &str,
) -> Result<(Vec<String>, &str), SplitDoubleDashError> {
    let mut words = Vec::new();
    let bytes = after_verb.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = after_verb[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        if after_verb[i..].starts_with("--") {
            let after_dd = i + 2;
            if after_dd == after_verb.len() {
                return Ok((words, ""));
            }
            if let Some(next_ch) = after_verb[after_dd..].chars().next() {
                if next_ch.is_whitespace() {
                    return Ok((words, &after_verb[after_dd + next_ch.len_utf8()..]));
                }
            }
        }
        let mut cur = String::new();
        let mut in_quote = false;
        let mut saw_quote = false;
        let mut escaped = false;
        while i < after_verb.len() {
            let c = after_verb[i..].chars().next().unwrap();
            i += c.len_utf8();
            if escaped {
                match c {
                    'n' => cur.push('\n'),
                    't' => cur.push('\t'),
                    other => cur.push(other),
                }
                escaped = false;
                continue;
            }
            if c == '\\' {
                escaped = true;
                continue;
            }
            if c == '"' {
                in_quote = !in_quote;
                saw_quote = true;
                continue;
            }
            if c.is_whitespace() && !in_quote {
                break;
            }
            cur.push(c);
        }
        if in_quote {
            return Err(SplitDoubleDashError::UnclosedQuote);
        }
        if !cur.is_empty() || saw_quote {
            words.push(cur);
        }
    }
    Err(SplitDoubleDashError::MissingDelimiter)
}

/// Parse `<id> [--] <raw tail>` from the raw slice after `wall.friction.resolve`.
///
/// Only `<id>` (and an optional `--` delimiter token immediately after it) is parsed with quote
/// rules; everything after `<id>` (or after `--`) is returned untouched so literal quotes,
/// backslashes, and spacing in the note survive verbatim.
pub fn split_friction_resolve_raw(
    after_verb: &str,
) -> Result<Option<(String, bool, &str)>, String> {
    let Some((id, after_id)) = split_first_verb_word(after_verb)? else {
        return Ok(None);
    };
    let trimmed_rest = after_id.trim_start();
    if let Some(after_dd) = trimmed_rest.strip_prefix("--") {
        if after_dd.is_empty() {
            return Ok(Some((id, true, "")));
        }
        if let Some(next_ch) = after_dd.chars().next() {
            if next_ch.is_whitespace() {
                return Ok(Some((id, true, &after_dd[next_ch.len_utf8()..])));
            }
        }
    }
    let rest_after_sep = after_id
        .chars()
        .next()
        .filter(|c| c.is_whitespace())
        .map_or(after_id, |c| &after_id[c.len_utf8()..]);
    Ok(Some((id, false, rest_after_sep)))
}

/// Verbs whose text after `--` is kept verbatim, with options before it (`wall.decision.answer`
/// and the `wall.practice.*` verbs).
pub fn is_dd_tail_verb(canonical: &str) -> bool {
    matches!(
        canonical,
        "wall.decision.answer"
            | "wall.agent.new"
            | "wall.practice.edit"
            | "wall.practice.propose"
            | "wall.practice.answer"
    )
}

fn match_verbatim_note_head<S: AsRef<str>>(words: &[S]) -> Option<(&'static str, usize)> {
    match words.first()?.as_ref() {
        "wall.decision.answer" => Some(("wall.decision.answer", 1)),
        "wall.friction.resolve" => Some(("wall.friction.resolve", 1)),
        "wall.practice.edit" => Some(("wall.practice.edit", 1)),
        "wall.practice.propose" => Some(("wall.practice.propose", 1)),
        "wall.practice.answer" => Some(("wall.practice.answer", 1)),
        "wall.agent.new" => Some(("wall.agent.new", 1)),
        "wall" => match (
            words.get(1).map(AsRef::as_ref),
            words.get(2).map(AsRef::as_ref),
        ) {
            (Some("decision"), Some("answer")) => Some(("wall.decision.answer", 3)),
            (Some("friction"), Some("resolve")) => Some(("wall.friction.resolve", 3)),
            (Some("practice"), Some("edit")) => Some(("wall.practice.edit", 3)),
            (Some("practice"), Some("propose")) => Some(("wall.practice.propose", 3)),
            (Some("practice"), Some("answer")) => Some(("wall.practice.answer", 3)),
            _ => None,
        },
        _ => None,
    }
}

/// Tokenize a typed palette `wall.*` / `wall ...` command line, allowing literal lone quotes
/// inside the verbatim tail of `wall.decision.answer <id> [--option <key>] -- <text...>` and
/// `wall.friction.resolve <id> [--] <note...>` when the verb head and `<id>` (and prefix tokens
/// before `--`) are well formed.
pub(crate) fn parse_palette_verb_line(line: &str) -> Result<Vec<String>, String> {
    let mut head_words = Vec::with_capacity(3);
    let mut rest = line;
    let mut after_head = [""; 3];
    for slot in &mut after_head {
        match split_first_verb_word(rest) {
            Ok(Some((w, next_rest))) => {
                head_words.push(w);
                *slot = next_rest;
                rest = next_rest;
            }
            Ok(None) | Err(_) => break,
        }
    }

    if let Some((canonical, head_len)) = match_verbatim_note_head(&head_words) {
        let after_verb = after_head[head_len - 1];
        if is_dd_tail_verb(canonical) {
            match split_before_double_dash(after_verb) {
                Ok((pre, tail))
                    if pre
                        .first()
                        .is_some_and(|id| !id.is_empty() && !id.starts_with('-')) =>
                {
                    let mut words = head_words[..head_len].to_vec();
                    words.extend(pre);
                    words.push("--".to_string());
                    words.push(tail.to_string());
                    return Ok(words);
                }
                Err(SplitDoubleDashError::UnclosedQuote) => {
                    return Err("unclosed quote".to_string());
                }
                Ok(_) | Err(SplitDoubleDashError::MissingDelimiter) => {}
            }
        } else if canonical == "wall.friction.resolve" {
            match split_friction_resolve_raw(after_verb) {
                Ok(Some((id, had_dd, tail))) if !id.is_empty() && !id.starts_with('-') => {
                    let mut words = head_words[..head_len].to_vec();
                    words.push(id);
                    if had_dd {
                        words.push("--".to_string());
                    }
                    if !tail.is_empty() {
                        words.push(tail.to_string());
                    }
                    return Ok(words);
                }
                Err(err) => return Err(err),
                Ok(_) => {}
            }
        }
    }

    tokenize_whitespace_line(line)
}

/// Format a palette `PaletteEffect::Run` argv into a command line while keeping the verbatim prose
/// tail of `wall.decision.answer` (after `--`) and `wall.friction.resolve` (after `<id>` or
/// `<id> --`) raw instead of wrapping/escaping it with [`quote_verb_token`].
///
/// Prefix tokens equal to `"--"` before the `wall.decision.answer` delimiter are quoted as `"--"`
/// so downstream [`split_before_double_dash`] does not split early. Multi-line verbatim tails
/// (`\n` or `\r`) are encoded via [`encode_call_invocation`] so downstream decoders receive the
/// exact multi-line argument verbatim.
pub fn format_palette_verb_line<S: AsRef<str>>(argv: &[S]) -> String {
    let encode_owned = |argv: &[S]| {
        let owned: Vec<String> = argv.iter().map(|s| s.as_ref().to_string()).collect();
        encode_call_invocation(&owned)
    };
    if let Some((canonical, head_len)) = match_verbatim_note_head(argv) {
        if is_dd_tail_verb(canonical)
            && argv.len() >= head_len + 3
            && argv[argv.len() - 2].as_ref() == "--"
        {
            let tail = argv[argv.len() - 1].as_ref();
            if tail.contains(['\n', '\r']) {
                return encode_owned(argv);
            }
            let mut prefix_tokens = Vec::with_capacity(argv.len() - 1);
            for part in &argv[..head_len] {
                prefix_tokens.push(quote_verb_token(part.as_ref()));
            }
            for part in &argv[head_len..argv.len() - 2] {
                let s = part.as_ref();
                if s == "--" {
                    prefix_tokens.push("\"--\"".to_string());
                } else {
                    prefix_tokens.push(quote_verb_token(s));
                }
            }
            prefix_tokens.push("--".to_string());
            let prefix = prefix_tokens.join(" ");
            return if tail.is_empty() {
                prefix
            } else {
                format!("{prefix} {tail}")
            };
        } else if canonical == "wall.friction.resolve"
            && argv
                .get(head_len)
                .is_some_and(|id| !id.as_ref().is_empty() && !id.as_ref().starts_with('-'))
        {
            if argv.len() == head_len + 3 && argv[head_len + 1].as_ref() == "--" {
                let tail = argv[head_len + 2].as_ref();
                if tail.contains(['\n', '\r']) {
                    return encode_owned(argv);
                }
                let prefix = format_verb_line(&argv[..=head_len + 1]);
                return if tail.is_empty() {
                    prefix
                } else {
                    format!("{prefix} {tail}")
                };
            } else if argv.len() == head_len + 2 && argv[head_len + 1].as_ref() != "--" {
                let tail = argv[head_len + 1].as_ref();
                if tail.contains(['\n', '\r']) {
                    return encode_owned(argv);
                }
                let prefix = format_verb_line(&argv[..=head_len]);
                return if tail.is_empty() {
                    prefix
                } else {
                    format!("{prefix} {tail}")
                };
            }
        }
    }
    format_verb_line(argv)
}

impl<C> CommandRouter<C> {
    /// Sorted list of all registered commands (`listCommands` in `CommandRouter.js`).
    pub fn list_commands(&self) -> Vec<CommandMeta> {
        self.commands
            .iter()
            .map(|(name, e)| CommandMeta {
                name: name.clone(),
                description: e.description.clone(),
                usage: e.usage.clone(),
                returns: e.returns.clone(),
            })
            .collect()
    }

    /// Commands matching `namespace` or `<namespace>.*` (`listNamespace` in `CommandRouter.js`).
    pub fn list_namespace(&self, namespace: &str) -> Vec<CommandMeta> {
        let ns = namespace.to_lowercase();
        let prefix = format!("{ns}.");
        self.list_commands()
            .into_iter()
            .filter(|c| c.name == ns || c.name.starts_with(&prefix))
            .collect()
    }

    /// Execute a command line or pre-split `[name, ...args]` vector with default options.
    pub fn execute<'a, I: Into<CommandInput<'a>>>(&mut self, input: I) -> CommandReply {
        self.execute_with_options(input, &DispatchOptions::default())
    }

    /// Execute a command line or `[name, ...args]` vector carrying `options` (`sender`).
    pub fn execute_with_options<'a, I: Into<CommandInput<'a>>>(
        &mut self,
        input: I,
        options: &DispatchOptions,
    ) -> CommandReply {
        let (name, args) = match input.into() {
            CommandInput::Argv(argv) => {
                let Some(head) = argv.first().filter(|h| !h.is_empty()) else {
                    return CommandReply::err("empty command");
                };
                (head.to_lowercase(), argv[1..].to_vec())
            }
            CommandInput::Line(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return CommandReply::err("empty command");
                }
                let tokens = match Self::parse_line(trimmed) {
                    Ok(t) => t,
                    Err(err) => return CommandReply::err(err),
                };
                let Some(head) = tokens.first().filter(|h| !h.is_empty()) else {
                    return CommandReply::err("empty command");
                };
                (head.to_lowercase(), tokens[1..].to_vec())
            }
            CommandInput::OwnedLine(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    return CommandReply::err("empty command");
                }
                let tokens = match Self::parse_line(trimmed) {
                    Ok(t) => t,
                    Err(err) => return CommandReply::err(err),
                };
                let Some(head) = tokens.first().filter(|h| !h.is_empty()) else {
                    return CommandReply::err("empty command");
                };
                (head.to_lowercase(), tokens[1..].to_vec())
            }
        };

        if self.commands.contains_key(&name) {
            return self.run_resolved(&name, args, options);
        }

        match self.resolve_loose(&name, &args) {
            LooseResolution::Hit {
                name: resolved,
                args: rest,
            } => self.run_resolved(&resolved, rest, options),
            LooseResolution::Miss { typed, matches } if !matches.is_empty() => CommandReply {
                text: format!(
                    "ERR: ambiguous command '{}'. Matches: {}",
                    redact_relay_secrets_cow(&typed),
                    matches.join(", ")
                ),
                data: Some(json!({ "matches": matches })),
            },
            LooseResolution::Miss { .. } => CommandReply::err(format!(
                "unknown command '{}'. Try 'help'.",
                redact_relay_secrets_cow(&name)
            )),
        }
    }

    /// Execute a batch of command strings sequentially (`executeBatch` in `CommandRouter.js`).
    pub fn execute_batch<S: AsRef<str>>(&mut self, commands: &[S]) -> Vec<CommandReply> {
        commands.iter().map(|c| self.execute(c.as_ref())).collect()
    }

    fn resolve_loose(&self, name: &str, args: &[String]) -> LooseResolution {
        let mut chain = name.to_string();
        let mut best: Option<(String, Vec<String>)> = None;
        for (i, arg) in args.iter().enumerate() {
            chain.push('.');
            chain.push_str(&arg.to_lowercase());
            if self.commands.contains_key(&chain) {
                best = Some((chain.clone(), args[i + 1..].to_vec()));
            }
        }
        if let Some((hit_name, hit_args)) = best {
            return LooseResolution::Hit {
                name: hit_name,
                args: hit_args,
            };
        }

        let by_name: Vec<String> = self
            .commands
            .keys()
            .filter(|k| k.starts_with(name))
            .cloned()
            .collect();
        if by_name.len() == 1 {
            return LooseResolution::Hit {
                name: by_name[0].clone(),
                args: args.to_vec(),
            };
        }
        if let Some(first_arg) = args.first() {
            let joined = format!("{name}.{}", first_arg.to_lowercase());
            let by_joined: Vec<String> = self
                .commands
                .keys()
                .filter(|k| k.starts_with(&joined))
                .cloned()
                .collect();
            if by_joined.len() == 1 {
                return LooseResolution::Hit {
                    name: by_joined[0].clone(),
                    args: args[1..].to_vec(),
                };
            }
            if by_joined.len() > 1 {
                return LooseResolution::Miss {
                    typed: joined,
                    matches: by_joined,
                };
            }
        }
        LooseResolution::Miss {
            typed: name.to_string(),
            matches: by_name,
        }
    }

    fn run_resolved(
        &mut self,
        name: &str,
        args: Vec<String>,
        options: &DispatchOptions,
    ) -> CommandReply {
        self.next_cid += 1;
        let meta = DispatchMeta {
            sender: options.sender.clone(),
            cid: self.next_cid,
        };

        for mw in &mut self.middleware {
            mw(name, &args, &mut self.context, &meta);
        }

        let safe_args = redact_command_args(name, &args);

        enum BuiltinTag {
            Call,
            Help,
        }
        let builtin = match self.commands.get(name).map(|e| &e.handler) {
            Some(HandlerKind::BuiltinCall) => Some(BuiltinTag::Call),
            Some(HandlerKind::BuiltinHelp) => Some(BuiltinTag::Help),
            Some(HandlerKind::Custom(_)) => None,
            None => {
                return CommandReply::err(format!(
                    "unknown command '{}'. Try 'help'.",
                    redact_relay_secrets_cow(name)
                ))
            }
        };

        if let Some(tag) = builtin {
            let reply = match tag {
                BuiltinTag::Help => self.builtin_help(&args),
                BuiltinTag::Call => self.builtin_call(&args, options),
            };
            self.traces.push(DispatchTrace {
                command: name.to_string(),
                args: safe_args,
                status_ok: true,
                cid: meta.cid,
                sender: meta.sender,
                error: None,
            });
            return reply;
        }

        let entry = self
            .commands
            .get_mut(name)
            .expect("verified command exists");
        let HandlerKind::Custom(handler) = &mut entry.handler else {
            unreachable!()
        };
        match handler(&args, &mut self.context, &meta) {
            Ok(reply) => {
                self.traces.push(DispatchTrace {
                    command: name.to_string(),
                    args: safe_args,
                    status_ok: true,
                    cid: meta.cid,
                    sender: meta.sender,
                    error: None,
                });
                reply
            }
            Err(raw_err) => {
                let safe_err = match redact_relay_secrets_cow(&raw_err) {
                    Cow::Borrowed(_) => raw_err,
                    Cow::Owned(redacted) => redacted,
                };
                self.traces.push(DispatchTrace {
                    command: name.to_string(),
                    args: safe_args,
                    status_ok: false,
                    cid: meta.cid,
                    sender: meta.sender,
                    error: Some(safe_err.clone()),
                });
                CommandReply::err(safe_err)
            }
        }
    }

    fn builtin_help(&self, args: &[String]) -> CommandReply {
        let cmds = self.list_commands();

        if !args.is_empty() {
            let q = args.join(".").to_lowercase();
            let matched: Vec<CommandMeta> = cmds
                .iter()
                .filter(|c| c.name.starts_with(&q))
                .cloned()
                .collect();
            if matched.is_empty() {
                return CommandReply::text(format!(
                    "No commands matching '{q}' — bare help maps the namespaces"
                ));
            }
            let exact = cmds.iter().find(|c| c.name == q);
            if exact.is_some() || matched.len() == 1 {
                let c = exact.unwrap_or(&matched[0]);
                let mut lines = vec![if c.description.is_empty() {
                    "(no description)".to_string()
                } else {
                    c.description.clone()
                }];
                if !c.usage.is_empty() {
                    lines.push(String::new());
                    lines.push(format!("usage    {} {}", c.name, c.usage));
                }
                if !c.returns.is_empty() {
                    lines.push(format!("returns  {}", c.returns));
                }
                if exact.is_some() && matched.len() > 1 {
                    lines.push(String::new());
                    lines.push(format!(
                        "deeper: {} more under {q}.* — help {q}.",
                        matched.len() - 1
                    ));
                }
                return CommandReply {
                    text: format_box(&c.name, &lines, 44),
                    data: Some(json!({ "commands": [c] })),
                };
            }

            let mut lines = Vec::new();
            for c in &matched {
                let head = if c.usage.is_empty() {
                    c.name.clone()
                } else {
                    format!("{} {}", c.name, c.usage)
                };
                let head_len = char_len(&head);
                let one = format!("{}{}", pad_end(&head, 30), c.description);
                if head_len <= 30 && char_len(&one) <= 76 {
                    lines.push(one.trim_end().to_string());
                } else if !c.description.is_empty() {
                    lines.push(head);
                    lines.push(format!("  {}", c.description));
                } else {
                    lines.push(head);
                }
            }
            return CommandReply {
                text: format_box(&format!("COMMANDS: {q}*"), &lines, 70),
                data: Some(json!({ "commands": matched })),
            };
        }

        let mut ns: BTreeMap<String, usize> = BTreeMap::new();
        let mut solo: Vec<String> = Vec::new();
        for c in &cmds {
            if let Some(dot) = c.name.find('.') {
                *ns.entry(c.name[..dot].to_string()).or_insert(0) += 1;
            } else {
                solo.push(c.name.clone());
            }
        }

        let mut ns_sorted: Vec<(String, usize)> = ns.iter().map(|(k, v)| (k.clone(), *v)).collect();
        ns_sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let cells: Vec<String> = ns_sorted
            .iter()
            .map(|(name, n)| format!("{name} {n}"))
            .collect();
        let cell_w = cells.iter().map(|s| char_len(s)).max().map_or(1, |m| m + 2);
        let per_row = (64 / cell_w).max(1);
        let mut grid = Vec::new();
        for chunk in cells.chunks(per_row) {
            let row = chunk
                .iter()
                .map(|s| pad_end(s, cell_w))
                .collect::<Vec<_>>()
                .join("");
            grid.push(row.trim_end().to_string());
        }

        solo.sort();
        let mut lines = vec![
            format!("{} verbs · {} namespaces", cmds.len(), ns.len()),
            String::new(),
        ];
        lines.extend(grid);
        lines.push(String::new());
        lines.push(format!("single-word: {}", solo.join(" · ")));
        lines.push(String::new());
        lines.push("help <namespace>   every verb in one namespace".to_string());
        lines.push("help <verb>        one verb in full (usage · returns)".to_string());
        lines.push("the dot is optional — \"grid list\" runs grid.list".to_string());

        let ns_json: serde_json::Map<String, Value> =
            ns.into_iter().map(|(k, v)| (k, json!(v))).collect();
        CommandReply {
            text: format_box("COMMAND BUS", &lines, 70),
            data: Some(json!({
                "count": cmds.len(),
                "namespaces": ns_json,
                "solo": solo,
            })),
        }
    }

    fn builtin_call(&mut self, args: &[String], options: &DispatchOptions) -> CommandReply {
        let Some(first) = args.first() else {
            return CommandReply::err(
                "usage: call <base64-json>  (JSON: [name, ...args] or {cmd, args})",
            );
        };
        let decoded = match decode_base64(first) {
            Ok(s) => s,
            Err(e) => {
                return CommandReply::err(format!("call payload must be base64-encoded JSON: {e}"))
            }
        };
        let spec: Value = match serde_json::from_str(&decoded) {
            Ok(v) => v,
            Err(e) => {
                return CommandReply::err(format!("call payload must be base64-encoded JSON: {e}"))
            }
        };

        let invocation: Vec<Value> = match spec {
            Value::Array(arr) => arr,
            Value::Object(mut map) => match map.remove("cmd") {
                Some(Value::String(cmd)) => {
                    let mut v = vec![Value::String(cmd)];
                    if let Some(Value::Array(a)) = map.remove("args") {
                        v.extend(a);
                    }
                    v
                }
                _ => {
                    return CommandReply::err("call payload must be [name, ...args] or {cmd, args}")
                }
            },
            _ => return CommandReply::err("call payload must be [name, ...args] or {cmd, args}"),
        };

        let Some(Value::String(head)) = invocation.first() else {
            return CommandReply::err("call payload has no command name");
        };
        if head.eq_ignore_ascii_case("call") {
            return CommandReply::err("call cannot wrap call");
        }

        let mut argv = Vec::with_capacity(invocation.len());
        argv.push(head.clone());
        for a in invocation.into_iter().skip(1) {
            argv.push(json_arg_to_string(a));
        }
        self.execute_with_options(argv, options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle(spec: &Value) -> String {
        format!(
            "call {}",
            encode_base64(&serde_json::to_string(spec).unwrap())
        )
    }

    fn probe_router() -> CommandRouter<()> {
        let mut router = CommandRouter::new(());
        router.register("probe", RegisterMeta::default(), |args, (), meta| {
            Ok(CommandReply {
                text: "OK".into(),
                data: Some(json!({ "got": args, "sender": meta.sender })),
            })
        });
        router
    }

    // ── Port of tools/command-call.test.mjs ──────────────────────────────────

    #[test]
    fn bare_router_answers_call() {
        assert!(CommandRouter::new(()).has_command("call"));
    }

    #[test]
    fn bundle_round_trips_every_corpus_input_byte_identical_while_naive_corrupts_gnarly_ones() {
        let corpus: &[(&str, &str)] = &[
            ("plain", "analyzed"),
            ("spaces", "rg -n TODO src/"),
            ("dquotes-pipe", "rg -n \"TODO|FIXME\" src/"),
            ("squotes", "grep -E 'foo|bar' ."),
            ("backslash", "find . -name \\*.js"),
            ("win-path", "C:\\Users\\someone\\x"),
            ("tab", "col1\tcol2"),
            ("newline", "line1\nline2"),
            ("json-blob", "{\"mode\":\"newspaper\",\"n\":3}"),
            ("looks-like-flag", "--mode"),
            ("unicode-emoji", "café ☕ 日本語 — slug 🐌"),
            ("empty", ""),
            ("embedded-quotes", "he said \"hi\" then \\ left"),
            ("git-commit", "git commit -m \"fix: pipe | and quotes\""),
            ("multiline-task", "Map the system.\nReport file:line refs."),
            ("path-with-space", "my notes/draft file.md"),
            (
                "kitchen-sink",
                "awk '{print $1}' | sed \"s/x/y/\" > /tmp/o\tand",
            ),
        ];
        let must_corrupt_naive = [
            "spaces",
            "dquotes-pipe",
            "backslash",
            "json-blob",
            "git-commit",
            "empty",
        ];

        let mut router = probe_router();
        for &(name, text) in corpus {
            let via_bundle = router.execute(bundle(&json!(["probe", text])));
            assert_eq!(
                via_bundle.data.as_ref().and_then(|d| d.get("got")),
                Some(&json!([text])),
                "bundle failed on {name}"
            );

            let naive = router.execute(format!("probe {text}"));
            let survived = naive
                .data
                .as_ref()
                .and_then(|d| d.get("got"))
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.len() == 1 && arr[0].as_str() == Some(text));
            if must_corrupt_naive.contains(&name) {
                assert!(!survived, "{name} unexpectedly survived naive tokenization");
            }
            if name == "plain" {
                assert!(survived);
            }
        }
    }

    #[test]
    fn object_form_several_args_non_string_coerced_and_sender_carried_through() {
        let mut router = probe_router();
        let r = router.execute_with_options(
            bundle(&json!({ "cmd": "probe", "args": ["a b", 3, true, null] })),
            &DispatchOptions {
                sender: Some("ctrl-7".into()),
            },
        );
        assert_eq!(
            r.data,
            Some(json!({ "got": ["a b", "3", "true", "null"], "sender": "ctrl-7" }))
        );
    }

    #[test]
    fn call_refusals_no_payload_bad_base64_bad_shape_no_name_and_call_wrapping_call() {
        let mut router = probe_router();
        assert!(router.execute("call").text.starts_with("ERR: usage: call"));
        assert!(router
            .execute("call !!!notbase64")
            .text
            .starts_with("ERR: call payload must be base64-encoded JSON"));
        assert_eq!(
            router.execute(bundle(&json!({ "args": ["x"] }))).text,
            "ERR: call payload must be [name, ...args] or {cmd, args}"
        );
        assert_eq!(
            router.execute(bundle(&json!([]))).text,
            "ERR: call payload has no command name"
        );
        assert_eq!(
            router.execute(bundle(&json!(["CALL", "x"]))).text,
            "ERR: call cannot wrap call"
        );
    }

    // ── Port of tools/command-help.test.mjs ──────────────────────────────────

    fn sample_help_router() -> CommandRouter<()> {
        let mut r = CommandRouter::new(());
        r.register(
            "grid.list",
            RegisterMeta {
                description: "List grids",
                usage: "",
                returns: "{ grids }",
            },
            |_, (), _| Ok("OK".into()),
        );
        r.register(
            "grid.layout",
            RegisterMeta {
                description: "Lay a grid out",
                usage: "<id> --mode <m>",
                returns: "",
            },
            |_, (), _| Ok("OK".into()),
        );
        r.register(
            "wall.hide",
            RegisterMeta {
                description: "Hide a terminal",
                usage: "<id>",
                returns: "",
            },
            |_, (), _| Ok("OK".into()),
        );
        r
    }

    #[test]
    fn bare_router_answers_help_and_unknown_command_points_there() {
        let mut r = CommandRouter::new(());
        assert!(r.has_command("help"));
        assert_eq!(
            r.execute("nope.nothing").text,
            "ERR: unknown command 'nope.nothing'. Try 'help'."
        );
        assert!(r.execute("help").text.contains("COMMAND BUS"));
    }

    #[test]
    fn bare_help_maps_namespaces_by_weight_and_lists_single_word_verbs() {
        let mut r = sample_help_router();
        let reply = r.execute("help");
        let data = reply.data.unwrap();
        assert_eq!(data["namespaces"], json!({ "grid": 2, "wall": 1 }));
        assert_eq!(data["solo"], json!(["call", "help"]));
        assert_eq!(data["count"], json!(5));
        assert!(reply.text.contains("5 verbs · 2 namespaces"));
        assert!(reply.text.find("grid 2").unwrap() < reply.text.find("wall 1").unwrap());
    }

    #[test]
    fn help_verb_shows_card_with_usage_and_returns_and_dot_is_optional() {
        let mut r = sample_help_router();
        let card = r.execute("help grid.list");
        let names: Vec<&str> = card.data.as_ref().unwrap()["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["grid.list"]);
        assert!(card.text.contains("returns  { grids }"));
        assert_eq!(r.execute("help grid list").text, card.text);
        assert!(r
            .execute("help grid.layout")
            .text
            .contains("usage    grid.layout <id> --mode <m>"));
    }

    #[test]
    fn help_namespace_shows_table_and_miss_says_so() {
        let mut r = sample_help_router();
        let ns = r.execute("help grid");
        let names: Vec<&str> = ns.data.as_ref().unwrap()["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["grid.layout", "grid.list"]);
        assert!(ns.text.contains("COMMANDS: grid*"));
        assert_eq!(
            r.execute("help zzz").text,
            "No commands matching 'zzz' — bare help maps the namespaces"
        );
    }

    // ── Port of tools/command-resolve.test.mjs ───────────────────────────────

    #[test]
    fn command_name_resolution_exact_dot_free_longest_chain_prefix_and_ambiguity() {
        let mut router = CommandRouter::new(());
        for name in [
            "help",
            "select",
            "select.grid",
            "grid.list",
            "grid.layout",
            "camera.frame",
            "camera.frame.bounds",
            "camera.reset",
            "workspace.save",
        ] {
            let owned = name.to_string();
            router.register(name, RegisterMeta::default(), move |args, (), _| {
                Ok(CommandReply {
                    text: "OK".into(),
                    data: Some(json!({ "name": owned, "args": args })),
                })
            });
        }

        let res_line = |router: &mut CommandRouter<()>, input: &str| -> Value {
            let r = router.execute(input);
            r.data
                .filter(|d| d.get("name").is_some())
                .unwrap_or_else(|| json!(r.text))
        };

        // Exact names
        assert_eq!(
            res_line(&mut router, "grid.list"),
            json!({ "name": "grid.list", "args": [] })
        );
        assert_eq!(
            res_line(&mut router, "select grid"),
            json!({ "name": "select", "args": ["grid"] })
        );
        assert_eq!(
            res_line(&mut router, "select.grid 1"),
            json!({ "name": "select.grid", "args": ["1"] })
        );

        // Dot-free spelling & longest chain
        assert_eq!(
            res_line(&mut router, "grid list"),
            json!({ "name": "grid.list", "args": [] })
        );
        assert_eq!(
            res_line(&mut router, "grid layout jellyfish 2"),
            json!({ "name": "grid.layout", "args": ["jellyfish", "2"] })
        );
        assert_eq!(
            res_line(&mut router, "camera frame bounds"),
            json!({ "name": "camera.frame.bounds", "args": [] })
        );
        assert_eq!(
            res_line(&mut router, "camera frame bounds 12"),
            json!({ "name": "camera.frame.bounds", "args": ["12"] })
        );
        assert_eq!(
            res_line(&mut router, "camera frame g3"),
            json!({ "name": "camera.frame", "args": ["g3"] })
        );
        assert_eq!(
            res_line(&mut router, "Camera Frame"),
            json!({ "name": "camera.frame", "args": [] })
        );
        assert_eq!(
            router.execute(["grid", "list"]).data,
            Some(json!({ "name": "grid.list", "args": [] }))
        );
        assert_eq!(
            res_line(&mut router, "grid layout \"jelly fish\""),
            json!({ "name": "grid.layout", "args": ["jelly fish"] })
        );

        // Unambiguous prefix completion
        assert_eq!(
            res_line(&mut router, "worksp"),
            json!({ "name": "workspace.save", "args": [] })
        );
        assert_eq!(
            res_line(&mut router, "worksp 5"),
            json!({ "name": "workspace.save", "args": ["5"] })
        );
        assert_eq!(
            res_line(&mut router, "grid li"),
            json!({ "name": "grid.list", "args": [] })
        );
        assert_eq!(
            res_line(&mut router, "grid li extra"),
            json!({ "name": "grid.list", "args": ["extra"] })
        );
        assert_eq!(
            res_line(&mut router, "camera res 1"),
            json!({ "name": "camera.reset", "args": ["1"] })
        );

        // Ambiguity and unknown misses
        let amb = router.execute("grid l");
        assert!(amb.text.starts_with("ERR: ambiguous"));
        assert_eq!(
            amb.data.unwrap()["matches"],
            json!(["grid.layout", "grid.list"])
        );

        let bare_ns = router.execute("camera");
        assert!(bare_ns.text.starts_with("ERR: ambiguous"));
        assert_eq!(
            bare_ns.data.unwrap()["matches"].as_array().unwrap().len(),
            3
        );

        assert!(router.execute("zzz nope").text.starts_with("ERR: unknown"));
    }

    // ── Port of secret redaction & middleware checks (tools/relay-auth.test.mjs) ──

    #[test]
    fn middleware_runs_before_commands_and_telemetry_redacts_secrets() {
        let scrubbed = redact_relay_secrets(
            "dial http://localhost:8180/#view=1&token=MY_HASH_TOK;x=1 and g3d-token.MY_PROTO_TOK and Bearer MY_BEARER_TOK",
        );
        assert!(!scrubbed.contains("MY_HASH_TOK"));
        assert!(!scrubbed.contains("MY_PROTO_TOK"));
        assert!(!scrubbed.contains("MY_BEARER_TOK"));
        assert!(scrubbed.contains("token=[REDACTED]"));
        assert!(scrubbed.contains("g3d-token.[REDACTED]"));
        assert!(scrubbed.contains("Bearer [REDACTED]"));

        assert_eq!(
            redact_command_args("relay.token", &["SECRET_1".into()]),
            vec!["[REDACTED]"]
        );
        assert_eq!(
            redact_command_args("wall.token", &["SECRET_2".into()]),
            vec!["[REDACTED]"]
        );
        assert_eq!(
            redact_command_args("relay.connect", &["8180".into(), "SECRET_3".into()]),
            vec!["8180", "[REDACTED]"]
        );
        assert_eq!(
            redact_command_args("relay.connect", &["SWAPPED_SECRET_4".into()]),
            vec!["[REDACTED]"]
        );
        assert_eq!(
            redact_command_args(
                "relay.connect",
                &["http://localhost:5180/?relay=8180#token=SECRET_5".into()]
            ),
            vec!["http://localhost:5180/?relay=8180#token=[REDACTED]"]
        );

        assert!(is_secret_command("relay.token abc"));
        assert!(is_secret_command("wall token abc"));
        assert!(is_secret_command("relay.connect 8180 abc"));
        assert!(is_secret_command("relay.connect raw_secret"));
        assert!(is_secret_command(
            "relay.connect http://localhost:8180/#token=abc"
        ));
        assert!(!is_secret_command("relay.connect 8180"));
        assert!(!is_secret_command("relay.connect"));
        assert!(!is_secret_command("grid.list"));

        let mut router = CommandRouter::new((false, 0usize));
        router.use_middleware(|_name, _args, ctx, _meta| {
            ctx.1 += 1;
        });
        router.register("relay.token", RegisterMeta::default(), |_args, ctx, _| {
            if ctx.0 {
                Err("relay.token boom".into())
            } else {
                Ok("OK".into())
            }
        });
        router.register("wall.token", RegisterMeta::default(), |_args, ctx, _| {
            if ctx.0 {
                Err("wall.token boom".into())
            } else {
                Ok("OK".into())
            }
        });
        router.register("relay.connect", RegisterMeta::default(), |_args, ctx, _| {
            if ctx.0 {
                Err("relay.connect boom".into())
            } else {
                Ok("OK".into())
            }
        });

        let secrets = [
            "TOP_SECRET_RELAY_OK_111",
            "TOP_SECRET_WALL_OK_222",
            "TOP_SECRET_WALL_SPACE_333",
            "TOP_SECRET_CONNECT_ARG_444",
            "TOP_SECRET_CONNECT_HASH_555",
            "TOP_SECRET_RELAY_ERR_666",
            "TOP_SECRET_WALL_ERR_777",
            "TOP_SECRET_CONNECT_ERR_888",
        ];

        router.execute(format!("relay.token {}", secrets[0]));
        router.execute(format!("wall.token {}", secrets[1]));
        router.execute(format!("wall token {}", secrets[2]));
        router.execute(format!("relay.connect 8180 {}", secrets[3]));
        router.execute(format!(
            "relay.connect http://localhost:5180/?relay=8180#token={}",
            secrets[4]
        ));

        router.context.0 = true;
        assert!(router
            .execute(format!("relay.token {}", secrets[5]))
            .is_err());
        assert!(router
            .execute(format!("wall.token {}", secrets[6]))
            .is_err());
        assert!(router
            .execute(format!("relay.connect 8180 {}", secrets[7]))
            .is_err());

        assert_eq!(router.context.1, 8);

        assert_eq!(router.traces().len(), 8);
        for trace in router.traces() {
            let joined = format!("{trace:?}");
            for s in secrets {
                assert!(
                    !joined.contains(s),
                    "secret {s} leaked into trace: {joined}"
                );
            }
            assert!(trace.args.iter().any(|a| a.contains("[REDACTED]")));
        }
    }

    #[test]
    fn quote_verb_token_and_format_verb_line_round_trip_table() {
        // Every input class from the D1d audit table (including `""`) must
        // match its exact formatted form and round-trip losslessly through
        // both `CommandRouter::parse_line` and `tokenize_whitespace_line`.
        let cases: &[(&str, &str, &str)] = &[
            ("plain word", "hello", "hello"),
            ("internal single space", "a b", "\"a b\""),
            ("internal double space", "a  b", "\"a  b\""),
            ("leading and trailing space", " a ", "\" a \""),
            ("double quote", "a\"b", "\"a\\\"b\""),
            ("single quote (literal in router)", "it's", "it's"),
            ("backslash", "a\\b", "\"a\\\\b\""),
            ("trailing backslash", "a\\", "\"a\\\\\""),
            ("literal backslash-n two chars", "\\n", "\"\\\\n\""),
            ("hash color", "#ff00aa", "#ff00aa"),
            ("hash prefix", "#note", "#note"),
            ("internal LF", "a\nb", "\"a\\nb\""),
            ("leading LF", "\na", "\"\\na\""),
            ("internal TAB", "a\tb", "\"a\\tb\""),
            ("internal CR", "a\rb", "\"a\rb\""),
            ("non-whitespace Unicode", "café🚀日本語", "café🚀日本語"),
            ("Unicode NBSP", "a\u{00A0}b", "\"a\u{00A0}b\""),
            ("Unicode EM SPACE", "a\u{2003}b", "\"a\u{2003}b\""),
        ];

        for &(label, input, want_quoted) in cases {
            let quoted = quote_verb_token(input);
            assert_eq!(quoted, want_quoted, "{label}: quote_verb_token");

            let line = format_verb_line(&["v", input]);
            assert_eq!(
                line,
                format!("v {want_quoted}"),
                "{label}: format_verb_line"
            );

            assert_eq!(
                CommandRouter::<()>::parse_line(&line).unwrap(),
                vec!["v".to_string(), input.to_string()],
                "{label}: CommandRouter::parse_line round-trip"
            );
            assert_eq!(
                tokenize_whitespace_line(&line).unwrap(),
                vec!["v".to_string(), input.to_string()],
                "{label}: tokenize_whitespace_line round-trip"
            );
        }

        // Empty string: emitted as `""` and preserved as an empty token by both
        // `CommandRouter::parse_line` and `tokenize_whitespace_line`.
        assert_eq!(quote_verb_token(""), "\"\"");
        let empty_line = format_verb_line(&["v", ""]);
        assert_eq!(empty_line, "v \"\"");
        assert_eq!(
            CommandRouter::<()>::parse_line(&empty_line).unwrap(),
            vec!["v", ""]
        );
        assert_eq!(
            tokenize_whitespace_line(&empty_line).unwrap(),
            vec!["v", ""]
        );
        assert_eq!(
            CommandRouter::<()>::parse_line(&format_verb_line(&[""])).unwrap(),
            vec![""]
        );
        assert_eq!(
            tokenize_whitespace_line(&format_verb_line(&[""])).unwrap(),
            vec![""]
        );
    }

    #[test]
    fn parse_line_and_tokenize_preserve_empty_quoted_tokens() {
        let cases: &[(&str, &[&str])] = &[
            // Empty / whitespace-only inputs still yield no tokens.
            ("", &[]),
            ("   ", &[]),
            // Empty quoted token alone, at start, middle, end, and consecutive.
            ("\"\"", &[""]),
            ("v \"\"", &["v", ""]),
            ("\"\" v", &["", "v"]),
            ("a \"\" b", &["a", "", "b"]),
            ("a \"\" \"\" b", &["a", "", "", "b"]),
            // Adjacent quotes without separator stay one token (shell semantics).
            ("\"\"\"\"", &[""]),
            ("a\"\"b", &["ab"]),
            ("\"\"a", &["a"]),
            ("a\"\"", &["a"]),
            // Escaped quotes & backslashes.
            ("v \\\"\\\"", &["v", "\"\""]),
            ("v \"\\\"\"", &["v", "\""]),
            ("v \"\\\\\"", &["v", "\\"]),
            ("v \\", &["v"]),
            // UTF-8 multibyte chars next to quotes.
            ("日本語 \"\"", &["日本語", ""]),
            ("\"\" 🎉", &["", "🎉"]),
            ("日本語\"\"🎉", &["日本語🎉"]),
            ("\"café\" \"\" \"日本語\"", &["café", "", "日本語"]),
            // Non-empty values remain unchanged.
            (
                "wall.config background #203040",
                &["wall.config", "background", "#203040"],
            ),
            (
                "wall.config focusForBot \"bot 1\"",
                &["wall.config", "focusForBot", "bot 1"],
            ),
        ];

        for &(input, expected) in cases {
            let exp: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(
                CommandRouter::<()>::parse_line(input).unwrap(),
                exp,
                "parse_line({input:?})"
            );
            assert_eq!(
                tokenize_whitespace_line(input).unwrap(),
                exp,
                "tokenize_whitespace_line({input:?})"
            );
        }

        // `tokenize_whitespace_line` also splits on non-space whitespace around `""`.
        assert_eq!(
            tokenize_whitespace_line("v\t\"\"\n\"\"").unwrap(),
            vec!["v", "", ""]
        );

        // Unclosed quotes fail loud in both tokenizers and in `CommandRouter::execute`.
        for bad in ["\"", "v \"", "v \"abc", "wall.config focusForBot \""] {
            assert_eq!(
                CommandRouter::<()>::parse_line(bad),
                Err("unclosed quote".to_string()),
                "parse_line({bad:?})"
            );
            assert_eq!(
                tokenize_whitespace_line(bad),
                Err("unclosed quote".to_string()),
                "tokenize_whitespace_line({bad:?})"
            );
        }
        // Secrets inside an unclosed quote are still recognized as secret commands.
        assert!(is_secret_command("wall.token \"SECRET_UNCLOSED"));

        // `execute` rejects unclosed quotes without running anything, and rejects an empty
        // head (`""` / `[""]`) with `ERR: empty command` rather than matching every command.
        let mut router = CommandRouter::new(0usize);
        router.register("demo.set", RegisterMeta::default(), |_args, hits, _| {
            *hits += 1;
            Ok("OK".into())
        });
        let unclosed = router.execute("demo.set \"");
        assert_eq!(unclosed.text, "ERR: unclosed quote");
        assert_eq!(router.context, 0, "unclosed quote must not run any handler");

        let empty_quoted = router.execute("\"\"");
        assert_eq!(empty_quoted.text, "ERR: empty command");
        let empty_argv = router.execute([""]);
        assert_eq!(empty_argv.text, "ERR: empty command");
        assert_eq!(router.context, 0);
    }

    #[test]
    fn palette_keeps_practice_verbs_text_after_double_dash_verbatim() {
        for (line, expected) in [
            (
                "wall.practice.answer 7 decline -- \"not now\"",
                &["wall.practice.answer", "7", "decline", "--", "\"not now\""][..],
            ),
            (
                "wall.practice.answer 7 comment -- fix the 5\" pipe",
                &[
                    "wall.practice.answer",
                    "7",
                    "comment",
                    "--",
                    "fix the 5\" pipe",
                ][..],
            ),
            (
                "wall.practice.propose rules/x.md --why \"too long\" -- cut \"the\" intro",
                &[
                    "wall.practice.propose",
                    "rules/x.md",
                    "--why",
                    "too long",
                    "--",
                    "cut \"the\" intro",
                ][..],
            ),
        ] {
            let parsed = parse_palette_verb_line(line)
                .unwrap_or_else(|e| panic!("expected Ok for `{line}`, got Err({e})"));
            let exp: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(parsed, exp, "parse_palette_verb_line({line:?})");
            assert_eq!(format_palette_verb_line(&parsed), line, "round trip");
        }
    }

    #[test]
    fn palette_verbatim_verbs_handle_first_word_quote_double_dash_prefix_and_multiline() {
        // Bug #1: dotted `wall.friction.resolve <id> <note>` whose FIRST note word contains a
        // lone quote must not fail during 3-word head peeling.
        for (line, expected) in [
            (
                "wall.friction.resolve 14 5\" pipe",
                &["wall.friction.resolve", "14", "5\" pipe"][..],
            ),
            (
                "wall.friction.resolve 14 \"pipe",
                &["wall.friction.resolve", "14", "\"pipe"][..],
            ),
            (
                "wall.friction.resolve 14 foo\"",
                &["wall.friction.resolve", "14", "foo\""][..],
            ),
            (
                "\"wall.friction.resolve\" 14 5\" pipe",
                &["wall.friction.resolve", "14", "5\" pipe"][..],
            ),
        ] {
            let parsed = parse_palette_verb_line(line)
                .unwrap_or_else(|e| panic!("expected Ok for `{line}`, got Err({e})"));
            let exp: Vec<String> = expected.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(parsed, exp, "parse_palette_verb_line({line:?})");
            assert_eq!(
                format_palette_verb_line(&parsed),
                format!("{} {} {}", expected[0], expected[1], expected[2])
            );
        }

        // Bug #2: a literal `"--"` token before the `wall.decision.answer` `--` delimiter must be
        // re-quoted as `"--"` so downstream `split_before_double_dash` does not split early.
        let line = "wall.decision.answer d1 --option \"--\" -- use 5\" pipe";
        let parsed = parse_palette_verb_line(line).expect("quoted `--` option value must parse");
        assert_eq!(
            parsed,
            vec![
                "wall.decision.answer",
                "d1",
                "--option",
                "--",
                "--",
                "use 5\" pipe",
            ]
        );
        let formatted = format_palette_verb_line(&parsed);
        assert_eq!(formatted, line);
        let after_verb = formatted
            .strip_prefix("wall.decision.answer")
            .expect("verb prefix");
        assert_eq!(
            split_before_double_dash(after_verb).unwrap(),
            (
                vec!["d1".to_string(), "--option".to_string(), "--".to_string()],
                "use 5\" pipe"
            )
        );

        // Empty tail after `--` with a literal `"--"` prefix token must not masquerade as tail `"--"`.
        let empty_tail_line = "wall.decision.answer d1 \"--\" --";
        let empty_parsed = parse_palette_verb_line(empty_tail_line).expect("empty tail parses");
        assert_eq!(format_palette_verb_line(&empty_parsed), empty_tail_line);

        // Risk #3: multi-line verbatim tails encode via `call <base64>` instead of `format_verb_line`
        // escaping (`"line1\\nline2"`), so downstream `DecodedVerb::Argv` preserves exact newlines.
        for argv in [
            vec!["wall.decision.answer", "d1", "--", "line1\nline2"],
            vec![
                "wall.decision.answer",
                "d1",
                "--option",
                "--",
                "--",
                "line1\r\nline2",
            ],
            vec!["wall.friction.resolve", "14", "--", "line1\nline2"],
            vec!["wall.friction.resolve", "14", "line1\nline2"],
        ] {
            let encoded = format_palette_verb_line(&argv);
            let b64 = encoded
                .strip_prefix("call ")
                .unwrap_or_else(|| panic!("expected `call <b64>` for {argv:?}, got `{encoded}`"));
            let decoded = decode_call_invocation(b64).expect("valid call payload");
            let exp: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(decoded, exp);
        }
    }

    #[test]
    fn redact_relay_secrets_cow_borrows_clean_and_near_miss_inputs() {
        let clean_inputs = [
            "",
            "grid.list",
            "plain status message with numbers 12345",
            "Unicode café 🚀 日本語",
            "my_token=abc",
            "#my_token=abc",
            "#atoken=abc",
            "#1token=abc",
            "#other=1",
            "#",
            "?other=1&my_token=abc;foo=bar",
            "?token=",
            "?token=&foo=1",
            "?token= bar",
            "g3d-token",
            "xg3d-token.secret",
            "_g3d-token.secret",
            "G3D-TOKEN.secret",
            "g3d-token.[REDACTED]",
            "g3d-token.[REDACTED] next",
            "g3d-token.[REDACTED] trailing",
            "bearer",
            "bearer ",
            "bearer   ",
            "bearer \"quoted\"",
            "mybearer secret",
            "_bearer secret",
            "http://localhost:8180/?relay=8180#view=1",
        ];

        for input in clean_inputs {
            let cow = redact_relay_secrets_cow(input);
            assert!(
                matches!(cow, Cow::Borrowed(b) if std::ptr::eq(b, input)),
                "expected Cow::Borrowed for {input:?}, got {cow:?}"
            );
            assert_eq!(redact_relay_secrets(input), input);
        }

        // Already-redacted `g3d-token.[REDACTED]` must not trigger `is_secret_command`.
        assert!(!is_secret_command("echo g3d-token.[REDACTED]"));
        assert!(!is_secret_command("echo g3d-token.[REDACTED] next"));
        assert!(!is_secret_command("echo bearer"));
        assert!(!is_secret_command("echo my_token=abc"));
    }

    #[test]
    fn redact_relay_secrets_parity_across_all_secret_forms() {
        let cases = [
            // Hash fragment tokens (including case-insensitive, empty value, Unicode, delimiters).
            ("#token=abc", "#token=[REDACTED]"),
            ("#TOKEN=abc", "#TOKEN=[REDACTED]"),
            ("#Token=abc", "#Token=[REDACTED]"),
            ("#token=", "#token=[REDACTED]"),
            ("#token=&x=1", "#token=[REDACTED]&x=1"),
            (
                "http://localhost:8180/#view=1&token=SECRET;x=1",
                "http://localhost:8180/#view=1&token=[REDACTED]];x=1",
            ),
            (
                "#a=1#token=s1 #other=2 #Token=s2",
                "#a=1#token=[REDACTED] #other=2 #Token=[REDACTED]",
            ),
            ("#cafétoken=s1&x=2", "#cafétoken=[REDACTED]&x=2"),
            ("#token=café🚀&x=2", "#token=[REDACTED]&x=2"),
            ("#token=a)rest", "#token=[REDACTED])rest"),
            // Query / param delimiter tokens.
            ("?token=abc", "?token=[REDACTED]"),
            ("?TOKEN=abc&x=1", "?TOKEN=[REDACTED]&x=1"),
            ("&Token=abc;y=2", "&Token=[REDACTED];y=2"),
            (";token=abc\"end", ";token=[REDACTED]\"end"),
            ("?token=&token=abc", "?token=&token=[REDACTED]"),
            ("?a=1&token=café&b=2", "?a=1&token=[REDACTED]&b=2"),
            // g3d-token. subprotocol tokens.
            ("g3d-token.abc123", "g3d-token.[REDACTED]"),
            (
                "g3d-token.a!#$%&'*+.^_`|~-z next",
                "g3d-token.[REDACTED] next",
            ),
            ("g3d-token.", "g3d-token.[REDACTED]"),
            ("g3d-token. foo", "g3d-token.[REDACTED] foo"),
            (
                "g3d-token.[REDACTED] and g3d-token.SECRET",
                "g3d-token.[REDACTED] and g3d-token.[REDACTED]",
            ),
            (
                "g3d-token.SECRET and g3d-token.[REDACTED]",
                "g3d-token.[REDACTED] and g3d-token.[REDACTED]",
            ),
            (
                "g3d-token.[REDACTED]SECRET_KEY_123",
                "g3d-token.[REDACTED]",
            ),
            (
                "g3d-token.[REDACTED].SECRET_KEY_123",
                "g3d-token.[REDACTED]",
            ),
            (
                "g3d-token.[REDACTED].SECRET_KEY_123 next",
                "g3d-token.[REDACTED] next",
            ),
            ("🚀g3d-token.SECRET🚀", "🚀g3d-token.[REDACTED]🚀"),
            (
                "xg3d-token.nope g3d-token.YES",
                "xg3d-token.nope g3d-token.[REDACTED]",
            ),
            // Bearer tokens (case-insensitive, Unicode whitespace/tokens, word boundaries).
            ("Bearer SECRET", "Bearer [REDACTED]"),
            ("bearer   SECRET, next", "bearer   [REDACTED], next"),
            ("BEARER\tSECRET;done", "BEARER\t[REDACTED];done"),
            ("Bearer\u{00A0}SECRET", "Bearer\u{00A0}[REDACTED]"),
            ("bEaReR café🚀)", "bEaReR [REDACTED])"),
            ("🚀Bearer SECRET", "🚀Bearer [REDACTED]"),
            (
                "bearer \"bearer SECRET\"",
                "bearer \"bearer [REDACTED]\"",
            ),
            ("mybearer skip Bearer REAL", "mybearer skip Bearer [REDACTED]"),
            ("bearer bearer next", "bearer [REDACTED] next"),
            // Combined multi-pass inputs.
            (
                "http://host/?token=Q1 http://host/#token=H1 g3d-token.G1 Bearer B1",
                "http://host/?token=[REDACTED] http://host/#token=[REDACTED] g3d-token.[REDACTED] Bearer [REDACTED]",
            ),
            (
                "http://host/?token=Q1#token=H1 g3d-token.G1 Bearer B1",
                "http://host/?token=[REDACTED]] g3d-token.[REDACTED] Bearer [REDACTED]",
            ),
        ];

        for (input, expected) in cases {
            let cow = redact_relay_secrets_cow(input);
            assert!(
                matches!(cow, Cow::Owned(_)),
                "expected Cow::Owned for secret input {input:?}"
            );
            assert_eq!(
                cow.as_ref(),
                expected,
                "redact_relay_secrets_cow({input:?})"
            );
            assert_eq!(
                redact_relay_secrets(input),
                expected,
                "redact_relay_secrets({input:?})"
            );
            assert!(
                is_secret_command(&format!("echo {input}")),
                "expected is_secret_command to flag {input:?}"
            );
        }
    }
}
