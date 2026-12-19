use bevy_ecs::prelude::{ChildOf, Entity};
use bevy_transform::prelude::Transform;
use glam::{Quat, Vec3};

use crate::layout_stack::LayoutController;
use crate::text_scene::StagedText;
use agent_scene::agent_transcript::events::ToolStatus;
use agent_scene::agent_transcript::{AgentSession, TranscriptEvent, TranscriptEventKind};
use agent_scene::revision::{FileRevision, RevisionEngine};
use agent_scene::spatial_scene::GlyphGroupBinding;
use glyph_font::{text_display_cols, Face, FamilyId, FontAtlas};
use glyph_layout::layout::GlyphArena;
use glyph_layout::repo::{RepoLayoutMode, RepoParams};
use glyph_scene_data::{GlyphInstance, GroupRow};
use glyph_text::text::{pack_rgba8, CELL_HEIGHT_WORLD, LINE_HEIGHT_FACTOR};

/// The transcript text palette: `[agent_text]` in config/defaults.toml.
/// Colour says WHICH KIND of event a card is: the card's banner carries the
/// kind's hue (`[agent_cards.banners]`) and every section heading inside the
/// page takes its kind's text accent, so a run of edits reads as a run of one
/// colour while scrolling the deck. Titles stay white — they overlap their
/// banner, and same-hue text on it loses contrast. Everything else uses a few
/// neutral roles (body, meta, muted, rule, diff).
fn pal() -> &'static glyph_config::AgentTextSettings {
    &glyph_config::settings().agent_text
}

/// Wrap prose into lines with a maximum column width, breaking at spaces when possible.
/// Uses character counts and Unicode scalar boundaries rather than byte slicing to avoid panics.
fn wrap_prose(text: &str, max_cols: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_cols = 0;
        for word in trimmed.split_whitespace() {
            let word_cols = word.chars().count();
            if cur.is_empty() {
                if word_cols > max_cols {
                    // Split oversized word across lines safely by characters
                    let mut chunk = String::new();
                    let mut chunk_cols = 0;
                    for ch in word.chars() {
                        if chunk_cols >= max_cols {
                            out.push(chunk);
                            chunk = String::new();
                            chunk_cols = 0;
                        }
                        chunk.push(ch);
                        chunk_cols += 1;
                    }
                    if !chunk.is_empty() {
                        cur = chunk;
                        cur_cols = chunk_cols;
                    }
                } else {
                    cur.push_str(word);
                    cur_cols = word_cols;
                }
            } else if cur_cols + 1 + word_cols <= max_cols {
                cur.push(' ');
                cur.push_str(word);
                cur_cols += 1 + word_cols;
            } else {
                out.push(cur);
                cur = String::new();
                cur_cols = 0;
                if word_cols > max_cols {
                    let mut chunk = String::new();
                    let mut chunk_cols = 0;
                    for ch in word.chars() {
                        if chunk_cols >= max_cols {
                            out.push(chunk);
                            chunk = String::new();
                            chunk_cols = 0;
                        }
                        chunk.push(ch);
                        chunk_cols += 1;
                    }
                    if !chunk.is_empty() {
                        cur = chunk;
                        cur_cols = chunk_cols;
                    }
                } else {
                    cur.push_str(word);
                    cur_cols = word_cols;
                }
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

/// Normalize text ensuring literal escaped newlines are converted to actual linebreaks.
pub fn normalize_multiline_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('\n') && text.contains("\\n") {
        std::borrow::Cow::Owned(
            text.replace("\\r\\n", "\n")
                .replace("\\n", "\n")
                .replace("\\r", "\n")
                .replace("\\t", "\t")
                .replace("\\\"", "\"")
                .replace("\\\\", "\\"),
        )
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// The recipe a text block is staged as: its start position's y and z as
/// the origin, its line height, no wrap and no pages. (Its group row is
/// the block's view's, written into the item table by the view registry.)
///
/// One item per block (2026-10-11), so the Derived field — which keeps each
/// glyph's x and derives y and z in the vertex stage from `item_table[item]`
/// (`glyph_field_derived::derive::derive_yz`) — lands every glyph where the
/// record's absolute position puts it. With `line_height_lo` 0 and
/// a row count whose product with the line height is exact, the shader's
/// `fma` and the stager's `start_y - row * line_h` round the same exact
/// value once each, so the two agree bit for bit
/// (`derived_positions_match_the_staged_ones` holds them).
pub(crate) fn block_item(start_pos: [f32; 3], line_h: f32) -> glyph_field::ItemParamsGpu {
    glyph_field::ItemParamsGpu {
        line_height: line_h,
        origin_y: start_pos[1],
        origin_z: start_pos[2],
        ..Default::default()
    }
}

/// One text block as staged, before it becomes a view: its group row, its
/// recipe and its length. The slots, segment and extent are its group's
/// (`record_group` measures them), so the view is finished once the
/// segments are built.
struct StagedBlock {
    group_row: u32,
    recipe: glyph_field::ItemParamsGpu,
    byte_len: u32,
}

/// World-space monospace cell advance for `family` inside `font_atlas`.
fn family_cell_width(font_atlas: &FontAtlas, family: FamilyId) -> f32 {
    let fm = font_atlas.family_metrics(family);
    let em_height = fm.extents.em_height().max(1.0) as f32;
    (fm.advance_fu.max(1) as f32 / em_height) * CELL_HEIGHT_WORLD
}

/// Lay out colored text lines into glyph instances via [`FontAtlas::resolve_text_into`]
/// (gaining full grapheme-cluster ZWJ/VS16/emoji/CJK/box-drawing support on agent cards),
/// and record the block (`block_item`, its group row) for its view.
#[expect(
    clippy::too_many_arguments,
    reason = "the text, its placement box, live FontAtlas/family, and the three outputs it appends to"
)]
fn layout_colored_lines(
    font_atlas: &mut FontAtlas,
    family: FamilyId,
    lines: &[(String, [u8; 3])],
    start_pos: [f32; 3],
    max_cols: usize,
    max_lines: usize,
    group_id: u32,
    instances: &mut Vec<GlyphInstance>,
    blocks: &mut Vec<StagedBlock>,
    codepoints_decoded: &mut usize,
) {
    let cell_w = family_cell_width(font_atlas, family);
    let line_h = CELL_HEIGHT_WORLD * LINE_HEIGHT_FACTOR;
    // The block's buffer: its lines as staged, a newline after each.
    let byte_len = lines
        .iter()
        .take(max_lines)
        .map(|(line, _)| line.len() as u32 + 1)
        .sum();
    blocks.push(StagedBlock {
        group_row: group_id,
        recipe: block_item(start_pos, line_h),
        byte_len,
    });

    let mut resolved = Vec::new();
    for (row, (line, color)) in lines.iter().take(max_lines).enumerate() {
        *codepoints_decoded += line.chars().count();
        let packed = pack_rgba8(*color, 255);
        let mut base_col = 0u32;
        for (seg_idx, seg) in line.split('\t').enumerate() {
            if seg_idx > 0 {
                base_col = (base_col + 4) & !3;
            }
            if base_col as usize >= max_cols {
                break;
            }
            resolved.clear();
            let seg_cols = font_atlas.resolve_text_into(family, Face::Regular, seg, &mut resolved);
            for g in &resolved {
                let col = base_col + g.col_offset;
                if col as usize >= max_cols {
                    break;
                }
                let advance = cell_w * f32::from(g.span_cols.max(1));
                instances.push(GlyphInstance {
                    pos: [
                        start_pos[0] + col as f32 * cell_w,
                        start_pos[1] - row as f32 * line_h,
                        start_pos[2],
                    ],
                    glyph_id: g.slot,
                    row: row as u32,
                    col,
                    color: packed,
                    group_id,
                    advance,
                    height: CELL_HEIGHT_WORLD,
                    flags: 0,
                    _pad: 0,
                });
            }
            base_col = base_col.saturating_add(seg_cols);
        }
    }
}

/// Format the fixed header lines for the Left Page (Spec / Metadata) of an Atomic Beat Card.
fn format_beat_left_header(event: &TranscriptEvent) -> Vec<(String, [u8; 3])> {
    let (tag, subtitle) = match &event.kind {
        TranscriptEventKind::UserPrompt { .. } => ("USER REQUEST", "Interactive Input • Mind"),
        TranscriptEventKind::Thinking { .. } => ("INTERNAL REASONING", "Chain of Thought • Mind"),
        TranscriptEventKind::FileRead { .. } => ("FILE READ", "Inspection • Workspace Spec"),
        TranscriptEventKind::FileEdit { .. } => ("FILE EDIT", "Source Mutation • Spec & Hunks"),
        TranscriptEventKind::FileWrite { .. } => {
            ("FILE WRITE", "New File Creation • Workspace Spec")
        }
        TranscriptEventKind::Command { .. } => {
            ("COMMAND CONSOLE", "Shell Execution • Process Spec")
        }
        TranscriptEventKind::ToolInvocation { .. } if event.kind.is_noise() => {
            ("BOOKKEEPING TOOL", "Agent Housekeeping • Invocation Spec")
        }
        TranscriptEventKind::ToolInvocation { .. } => {
            ("TOOL INVOCATION", "Agent Action • Invocation Spec")
        }
        TranscriptEventKind::AssistantResponse { .. } => {
            ("ASSISTANT RESPONSE", "Agent Dialogue • Outgoing Message")
        }
        TranscriptEventKind::System { .. } => ("HARNESS RECORD", "Session Bookkeeping • System"),
    };

    vec![
        (format!("BEAT {}: {tag}", event.index + 1), pal().title),
        (
            format!("{} • {subtitle}", event.turn_label()),
            pal().subtitle,
        ),
        (
            "─────────────────────────────────────────────────────────────".to_string(),
            pal().rule,
        ),
    ]
}

/// A tool status's colour: ok and still running read as fine, the rest as trouble.
fn status_color(status: ToolStatus) -> [u8; 3] {
    match status {
        ToolStatus::Ok | ToolStatus::Background => pal().ok,
        ToolStatus::Pending => pal().muted,
        ToolStatus::Error | ToolStatus::Interrupted => pal().error,
    }
}

/// Format the body lines for the Left Page (Spec / Metadata) of an Atomic Beat Card.
fn format_beat_left_body(event: &TranscriptEvent) -> Vec<(String, [u8; 3])> {
    let mut lines = Vec::new();

    match &event.kind {
        TranscriptEventKind::UserPrompt {
            prompt,
            origin,
            command,
            images,
        } => {
            lines.push(("[ USER REQUEST SPEC ]".to_string(), pal().kinds.user_prompt));
            lines.push((format!("  From: {}", origin.label()), pal().emphasis));
            if let Some(command) = command {
                lines.push((format!("  Command: {command}"), pal().meta));
            }
            if *images > 0 {
                lines.push((format!("  Images: {images}"), pal().meta));
            }
            lines.push((
                format!(
                    "  Length: {} chars │ {} lines",
                    prompt.len(),
                    prompt.lines().count()
                ),
                pal().meta,
            ));
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push(("[ PROMPT OVERVIEW ]".to_string(), pal().kinds.user_prompt));
            for l in wrap_prose(prompt, 72).into_iter().take(20) {
                lines.push((format!("  {l}"), pal().body));
            }
        }
        TranscriptEventKind::Thinking { redacted: true, .. } => {
            lines.push(("[ REASONING METRICS ]".to_string(), pal().kinds.thinking));
            lines.push((
                "  Redacted: the harness kept the block's signature, not its text".to_string(),
                pal().muted,
            ));
        }
        TranscriptEventKind::Thinking { thought, .. } => {
            lines.push(("[ REASONING METRICS ]".to_string(), pal().kinds.thinking));
            let word_count = thought.split_whitespace().count();
            lines.push((
                format!(
                    "  Length: {} chars │ {} words │ {} lines",
                    thought.len(),
                    word_count,
                    thought.lines().count()
                ),
                pal().meta,
            ));
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push(("[ THOUGHT SUMMARY ]".to_string(), pal().kinds.thinking));
            for l in wrap_prose(thought, 72).into_iter().take(20) {
                lines.push((format!("  {l}"), pal().body));
            }
        }
        TranscriptEventKind::FileRead {
            file_path,
            action_record,
            content,
            first_line,
        } => {
            lines.push(("[ FILE READ SPEC ]".to_string(), pal().kinds.file_read));
            lines.push((format!("  Target: {file_path}"), pal().emphasis));
            if !action_record.summary.is_empty() {
                lines.push((format!("  Summary: {}", action_record.summary), pal().meta));
            }
            if let Some(c) = content {
                lines.push((
                    format!(
                        "  Content Size: {} lines │ {} bytes",
                        c.lines().count(),
                        c.len()
                    ),
                    pal().meta,
                ));
            }
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push(("[ ACTION METADATA ]".to_string(), pal().kinds.file_read));
            lines.push((format!("  Tool ID: {}", action_record.tool_id), pal().meta));
            let kind = match (&action_record.file, content) {
                (Some(f), Some(c)) if !f.is_whole() => {
                    format!(
                        "  Kind: Read lines {}-{} into context",
                        first_line,
                        first_line + c.lines().count().saturating_sub(1)
                    )
                }
                _ => "  Kind: Inspect / Read whole file into context".to_string(),
            };
            lines.push((kind, pal().meta));
        }
        TranscriptEventKind::FileEdit {
            file_path,
            action_record,
            post_edit_content,
        } => {
            lines.push(("[ FILE EDIT SPEC ]".to_string(), pal().kinds.file_edit));
            lines.push((format!("  Target: {file_path}"), pal().emphasis));
            if !action_record.summary.is_empty() {
                lines.push((format!("  Summary: {}", action_record.summary), pal().meta));
            }
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push(("[ DIFF STATISTICS ]".to_string(), pal().kinds.file_edit));
            let count = |c: char| -> usize {
                action_record
                    .hunks
                    .iter()
                    .map(|h| h.lines.iter().filter(|l| l.starts_with(c)).count())
                    .sum()
            };
            let (added, removed) = action_record
                .added_removed
                .unwrap_or_else(|| (count('+'), count('-')));
            lines.push((
                format!(
                    "  +{added} additions │ -{removed} deletions │ {} hunks",
                    action_record.hunks.len()
                ),
                pal().meta,
            ));
            if let Some(ref post) = post_edit_content {
                lines.push((
                    format!(
                        "  Post-Edit File Size: {} lines │ {} bytes",
                        post.lines().count(),
                        post.len()
                    ),
                    pal().meta,
                ));
            }
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push(("[ HUNKS OVERVIEW ]".to_string(), pal().kinds.file_edit));
            for (hi, hunk) in action_record.hunks.iter().enumerate().take(6) {
                lines.push((
                    format!(
                        "  Hunk #{}: -{},{} +{},{}",
                        hi + 1,
                        hunk.old_start,
                        hunk.old_lines,
                        hunk.new_start,
                        hunk.new_lines
                    ),
                    pal().diff_hunk,
                ));
            }
        }
        TranscriptEventKind::FileWrite {
            file_path,
            action_record,
            content,
        } => {
            lines.push(("[ FILE WRITE SPEC ]".to_string(), pal().kinds.file_write));
            lines.push((format!("  Created: {file_path}"), pal().emphasis));
            if !action_record.summary.is_empty() {
                lines.push((format!("  Summary: {}", action_record.summary), pal().meta));
            }
            if let Some(c) = content {
                lines.push((
                    format!("  Size: {} lines │ {} bytes", c.lines().count(), c.len()),
                    pal().meta,
                ));
            }
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push(("[ ACTION METADATA ]".to_string(), pal().kinds.file_write));
            lines.push((format!("  Tool ID: {}", action_record.tool_id), pal().meta));
            lines.push((
                "  Kind: Write new file to workspace".to_string(),
                pal().meta,
            ));
        }
        TranscriptEventKind::Command {
            name,
            command_line,
            output,
            status,
        } => {
            lines.push(("[ COMMAND SPEC ]".to_string(), pal().kinds.command));
            lines.push((format!("  Tool: {name}"), pal().emphasis));
            let status_str = match status {
                ToolStatus::Ok => "SUCCESS (0)",
                ToolStatus::Error => "FAILED (Non-zero exit)",
                ToolStatus::Pending => "PENDING (no result recorded)",
                ToolStatus::Interrupted => "INTERRUPTED",
                ToolStatus::Background => "RUNNING IN BACKGROUND",
            };
            let status_color = status_color(*status);
            lines.push((format!("  Status: {status_str}"), status_color));
            if let Some(out) = output {
                lines.push((
                    format!(
                        "  Output Captured: {} lines │ {} bytes",
                        out.lines().count(),
                        out.len()
                    ),
                    pal().meta,
                ));
            }
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push(("[ COMMAND LINE ]".to_string(), pal().kinds.command));
            for l in wrap_prose(&format!("$ {command_line}"), 72) {
                lines.push((format!("  {l}"), pal().body));
            }
        }
        TranscriptEventKind::ToolInvocation {
            name,
            action,
            detail,
            input,
            output,
            status,
            sub_sessions,
        } => {
            let accent = if event.kind.is_noise() {
                pal().kinds.noise
            } else {
                pal().kinds.tool_invocation
            };
            lines.push(("[ TOOL INVOCATION SPEC ]".to_string(), accent));
            lines.push((format!("  Tool: {name} ({action})"), pal().emphasis));
            lines.push((
                format!("  Status: {}", status.label().to_uppercase()),
                status_color(*status),
            ));
            if !detail.is_empty() {
                let first = detail.lines().next().unwrap_or("");
                lines.push((
                    format!(
                        "  Detail: {}",
                        agent_scene::agent_transcript::types::truncate_with_ellipsis(first, 60)
                    ),
                    pal().meta,
                ));
            }
            for s in sub_sessions {
                lines.push((format!("  Started session: {s}"), pal().meta));
            }
            if let Some(out) = output {
                lines.push((
                    format!(
                        "  Response Size: {} lines │ {} bytes",
                        out.lines().count(),
                        out.len()
                    ),
                    pal().meta,
                ));
            }
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push(("[ INPUT ARGUMENTS ]".to_string(), accent));
            let input_str = serde_json::to_string_pretty(input).unwrap_or_default();
            for l in input_str.lines().take(20) {
                lines.push((format!("  {l}"), pal().body));
            }
        }
        TranscriptEventKind::AssistantResponse { message, is_final } => {
            lines.push((
                "[ ASSISTANT MESSAGE SPEC ]".to_string(),
                pal().kinds.assistant_response,
            ));
            if *is_final {
                lines.push(("  The turn's closing reply".to_string(), pal().emphasis));
            }
            lines.push((
                format!(
                    "  Length: {} chars │ {} lines",
                    message.len(),
                    message.lines().count()
                ),
                pal().meta,
            ));
            lines.push((
                "─────────────────────────────────────────────────────────────".to_string(),
                pal().rule,
            ));
            lines.push((
                "[ MESSAGE SUMMARY ]".to_string(),
                pal().kinds.assistant_response,
            ));
            for l in wrap_prose(message, 72).into_iter().take(20) {
                lines.push((format!("  {l}"), pal().body));
            }
        }
        TranscriptEventKind::System { subtype, text } => {
            lines.push(("[ HARNESS RECORD ]".to_string(), pal().kinds.system));
            lines.push((format!("  Subtype: {subtype}"), pal().emphasis));
            lines.push((
                format!(
                    "  Length: {} chars │ {} lines",
                    text.len(),
                    text.lines().count()
                ),
                pal().meta,
            ));
        }
    }

    lines
}

/// Format the fixed header lines for the Right Page (Artifact / Payload) of an Atomic Beat Card.
fn format_beat_right_header(event: &TranscriptEvent) -> Vec<(String, [u8; 3])> {
    let (tag, subtitle) = match &event.kind {
        TranscriptEventKind::UserPrompt { .. } => ("USER PROMPT PAYLOAD", "Raw User Prompt Text"),
        TranscriptEventKind::Thinking { .. } => {
            ("FULL CHAIN OF THOUGHT", "Internal Model Deliberation")
        }
        TranscriptEventKind::FileRead { .. } => ("FILE SNAPSHOT", "Scale-presented whole file"),
        TranscriptEventKind::FileEdit { .. } => (
            "FILE ARTIFACT & DIFF",
            "Edited lines highlighted in context",
        ),
        TranscriptEventKind::FileWrite { .. } => ("CREATED FILE ARTIFACT", "Complete file content"),
        TranscriptEventKind::Command { .. } => {
            ("TERMINAL CONSOLE OUTPUT", "Stdout / Stderr Stream Capture")
        }
        TranscriptEventKind::ToolInvocation { .. } => {
            ("TOOL RESULT PAYLOAD", "Execution Output / Response")
        }
        TranscriptEventKind::AssistantResponse { .. } => {
            ("ASSISTANT MESSAGE BODY", "Complete conversational response")
        }
        TranscriptEventKind::System { .. } => ("HARNESS RECORD TEXT", "What the harness recorded"),
    };

    vec![
        (format!("ARTIFACT: {tag}"), pal().title),
        (
            format!("Beat {} • {subtitle}", event.index + 1),
            pal().subtitle,
        ),
        (
            "─────────────────────────────────────────────────────────────".to_string(),
            pal().rule,
        ),
    ]
}

/// Format the body lines for the Right Page (Artifact / Payload) of an Atomic Beat Card.
fn format_beat_right_body(
    event: &TranscriptEvent,
    revision_engine: &RevisionEngine,
) -> Vec<(String, [u8; 3])> {
    let mut lines = Vec::new();

    match &event.kind {
        TranscriptEventKind::UserPrompt { prompt, .. } => {
            for l in wrap_prose(prompt, 72) {
                lines.push((l, pal().body));
            }
        }
        TranscriptEventKind::Thinking { thought, .. } => {
            for l in wrap_prose(thought, 72) {
                lines.push((l, pal().body));
            }
        }
        TranscriptEventKind::FileRead {
            file_path,
            content,
            first_line,
            ..
        } => {
            let text_opt = content.as_deref().or_else(|| {
                revision_engine
                    .history(file_path)
                    .and_then(|h| h.get(0))
                    .map(|r| r.text.as_str())
            });
            if let Some(raw_text) = text_opt {
                let text = normalize_multiline_text(raw_text);
                for (line_idx, l) in text.lines().take(5000).enumerate() {
                    lines.push((format!("{:4} │ {}", line_idx + first_line, l), pal().body));
                }
            } else {
                lines.push((
                    "  (File content read into agent context)".to_string(),
                    pal().muted,
                ));
            }
        }
        TranscriptEventKind::FileEdit {
            file_path,
            action_record,
            post_edit_content,
        } => {
            // 1. Diff Hunks
            if !action_record.hunks.is_empty() {
                lines.push(("[ UNIFIED DIFF HUNKS ]".to_string(), pal().kinds.file_edit));
                for hunk in &action_record.hunks {
                    lines.push((
                        format!(
                            "@@ -{},{} +{},{} @@",
                            hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
                        ),
                        pal().diff_hunk,
                    ));
                    for hl in &hunk.lines {
                        if hl.starts_with('+') {
                            lines.push((hl.clone(), pal().diff_add));
                        } else if hl.starts_with('-') {
                            lines.push((hl.clone(), pal().diff_remove));
                        } else {
                            lines.push((hl.clone(), pal().diff_context));
                        }
                    }
                }
                lines.push((
                    "─────────────────────────────────────────────────────────────".to_string(),
                    pal().rule,
                ));
            }

            // 2. Full post-edit file with edited lines highlighted
            let text_opt = post_edit_content.as_deref().or_else(|| {
                revision_engine
                    .history(file_path)
                    .and_then(|h| h.revision_for_turn(event.turn_index))
                    .map(|r| r.text.as_str())
            });

            if let Some(raw_text) = text_opt {
                let text = normalize_multiline_text(raw_text);
                lines.push((
                    "[ FULL FILE WITH HIGHLIGHTED EDITS ]".to_string(),
                    pal().kinds.file_edit,
                ));
                let mut added_lines = std::collections::HashSet::new();
                for hunk in &action_record.hunks {
                    let mut cur = hunk.new_start;
                    for hl in &hunk.lines {
                        if hl.starts_with('+') {
                            added_lines.insert(cur);
                            cur += 1;
                        } else if !hl.starts_with('-') {
                            cur += 1;
                        }
                    }
                }

                for (line_idx, l) in text.lines().take(5000).enumerate() {
                    let line_no = line_idx + 1;
                    if added_lines.contains(&line_no) {
                        lines.push((format!("{:4} +│ {}", line_no, l), pal().diff_add));
                    } else {
                        lines.push((format!("{:4}  │ {}", line_no, l), pal().body));
                    }
                }
            } else {
                lines.push((
                    "  (Post-edit snapshot not recorded)".to_string(),
                    pal().muted,
                ));
            }
        }
        TranscriptEventKind::FileWrite {
            file_path, content, ..
        } => {
            let text_opt = content.as_deref().or_else(|| {
                revision_engine
                    .history(file_path)
                    .and_then(|h| h.revision_for_turn(event.turn_index))
                    .map(|r| r.text.as_str())
            });
            if let Some(raw_text) = text_opt {
                let text = normalize_multiline_text(raw_text);
                for (line_idx, l) in text.lines().take(5000).enumerate() {
                    lines.push((format!("{:4} │ {}", line_idx + 1, l), pal().body));
                }
            } else {
                lines.push(("  (Empty file created)".to_string(), pal().muted));
            }
        }
        TranscriptEventKind::Command { output, status, .. } => {
            if let Some(raw_out) = output {
                let out = normalize_multiline_text(raw_out);
                let color = if *status == ToolStatus::Error {
                    pal().error
                } else {
                    pal().body
                };
                for l in out.lines().take(5000) {
                    lines.push((l.to_string(), color));
                }
            } else {
                lines.push((
                    "  (Command produced no stdout/stderr output)".to_string(),
                    pal().muted,
                ));
            }
        }
        TranscriptEventKind::ToolInvocation { output, status, .. } => {
            if let Some(raw_out) = output {
                let out = normalize_multiline_text(raw_out);
                let color = if *status == ToolStatus::Error {
                    pal().error
                } else {
                    pal().body
                };
                for l in out.lines().take(5000) {
                    lines.push((l.to_string(), color));
                }
            } else {
                lines.push((
                    "  (Tool completed with no response payload)".to_string(),
                    pal().muted,
                ));
            }
        }
        TranscriptEventKind::AssistantResponse { message, .. } => {
            for l in wrap_prose(message, 72) {
                lines.push((l, pal().body));
            }
        }
        TranscriptEventKind::System { text, .. } => {
            if text.is_empty() {
                lines.push(("  (The record carries no text)".to_string(), pal().muted));
            }
            for l in wrap_prose(text, 72) {
                lines.push((l, pal().body));
            }
        }
    }

    lines
}

/// Helper to extract clean shortened path for card display.
pub fn format_short_file_name(file_path: &str) -> String {
    let parts: Vec<&str> = file_path.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() > 2 {
        parts[parts.len() - 2..].join("/")
    } else if let Some(last) = parts.last() {
        last.to_string()
    } else {
        file_path.to_string()
    }
}

/// Format the single crisp header line for a Workdesk File Revision Card ($R_k$).
///
/// Clean, atomic identifier: no redundant turn numbers, no synthetic summaries, no extra rules.
fn format_revision_card_header(rev: &FileRevision, file_path: &str) -> Vec<(String, [u8; 3])> {
    let (action_str, color) = match rev.action {
        agent_scene::spatial_scene::workdesk::FileActionKind::Edit => {
            ("Edit", pal().kinds.file_edit)
        }
        agent_scene::spatial_scene::workdesk::FileActionKind::Write => {
            ("Write", pal().kinds.file_write)
        }
        agent_scene::spatial_scene::workdesk::FileActionKind::Read => {
            ("Read", pal().kinds.file_read)
        }
    };
    let short_name = format_short_file_name(file_path);
    vec![(
        format!("R{} • {action_str} • {short_name}", rev.revision_index),
        color,
    )]
}

/// Format the body lines for a Workdesk File Revision Card ($R_k$).
///
/// Whole-chunk singular page: renders the entire file (or read portion)
/// with edited/added lines highlighted in context (+│ in green/amber ink).
/// Scaling is applied to the child glyph field to fit wholly within the page.
fn format_revision_card_body(rev: &FileRevision) -> Vec<(String, [u8; 3])> {
    let mut lines = Vec::new();

    let norm_text = normalize_multiline_text(&rev.text);
    if !norm_text.is_empty() {
        // Collect line numbers that were added or modified in this revision
        let mut added_lines = std::collections::HashSet::new();
        for hunk in &rev.hunks {
            let mut cur = hunk.new_start;
            for hl in &hunk.lines {
                if hl.starts_with('+') {
                    added_lines.insert(cur);
                    cur += 1;
                } else if !hl.starts_with('-') {
                    cur += 1;
                }
            }
        }

        // Render whole file / chunk with highlighted edits
        for (line_idx, l) in norm_text.lines().take(5000).enumerate() {
            let line_no = line_idx + 1;
            if added_lines.contains(&line_no) {
                lines.push((format!("{:4} +│ {}", line_no, l), pal().diff_add));
            } else {
                lines.push((format!("{:4}  │ {}", line_no, l), pal().body));
            }
        }
    } else if !rev.hunks.is_empty() {
        // Diff-only fallback if full snapshot text is unavailable
        for hunk in &rev.hunks {
            lines.push((
                format!(
                    "@@ -{},{} +{},{} @@",
                    hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
                ),
                pal().diff_hunk,
            ));
            for hl in &hunk.lines {
                if hl.starts_with('+') {
                    lines.push((hl.clone(), pal().diff_add));
                } else if hl.starts_with('-') {
                    lines.push((hl.clone(), pal().diff_remove));
                } else {
                    lines.push((hl.clone(), pal().diff_context));
                }
            }
        }
    } else {
        lines.push(("  (Empty file)".to_string(), pal().muted));
    }

    lines
}

/// Stage an Agent Session and its Workdesk into a visual 3D scene with custom layout options.
pub fn stage_agent_session_with_options(
    mut font_atlas: Option<&mut FontAtlas>,
    family: FamilyId,
    session: AgentSession,
    revision_engine: RevisionEngine,
    layout_options: agent_scene::spatial_scene::CarrelLayoutOptions,
) -> StagedText {
    let params = RepoParams {
        layout_mode: RepoLayoutMode::Carrel,
        ..Default::default()
    };
    let mut controller = LayoutController::new(params);

    controller.spawn_agent_carrel_session_with_options(
        session.clone(),
        revision_engine.clone(),
        layout_options,
    );

    // Dynamic bounding volume enclosing the carrel (Deck + Workdesk):
    let (bounds_min, bounds_max) = if let Some(carrel_e) = controller.active_carrel {
        if let Some((min, max)) = controller.scene.world_bounds(carrel_e) {
            let pad_x = ((max[0] - min[0]) * 0.08).max(25.0);
            let pad_y = ((max[1] - min[1]) * 0.08).max(25.0);
            let pad_z = ((max[2] - min[2]) * 0.1).max(20.0);
            (
                [min[0] - pad_x, min[1] - pad_y, min[2] - pad_z],
                [max[0] + pad_x, max[1] + pad_y, max[2] + pad_z],
            )
        } else {
            ([-200.0, -160.0, -100.0], [350.0, 40.0, 100.0])
        }
    } else {
        ([-200.0, -160.0, -100.0], [350.0, 40.0, 100.0])
    };

    // Focus camera directly on the active front workstation (Deck on left, Workdesk on right)
    // rather than the entire deep multi-turn Z-splay.
    let focus_bounds = Some(([50.0, -10.0], [175.0, 60.0]));

    let mut raw_instances = Vec::new();
    // One view per text block, in staging order (`block_item`).
    let mut blocks: Vec<StagedBlock> = Vec::new();
    let mut codepoints_decoded = 0;

    let cell_w = font_atlas
        .as_deref()
        .map(|a| family_cell_width(a, family))
        .unwrap_or(0.60);
    let line_h = CELL_HEIGHT_WORLD * LINE_HEIGHT_FACTOR;

    let mut next_gid = 1u32;

    // The Workdesk stack title labels (staged last, below) each sit at their
    // stack's own position. They shared group 0 until 2026-10-11; an item
    // has one origin and a group at load has one item, so each label now
    // has its own group (identity, as group 0 is). Their ids are reserved
    // FIRST so the cull's segments — one per group, drawn in group order —
    // still draw the labels before the cards, as group 0 did.
    let mut stack_query = controller.scene.world.query::<(
        &agent_scene::spatial_scene::FileRevisionStack,
        &bevy_transform::prelude::GlobalTransform,
    )>();
    let stacks: Vec<(agent_scene::spatial_scene::FileRevisionStack, glam::Vec3)> = stack_query
        .iter(&controller.scene.world)
        .map(|(s, g)| (s.clone(), g.translation()))
        .collect();
    let label_gid_base = next_gid;
    next_gid += stacks.len() as u32;

    #[derive(Clone, Copy)]
    struct GroupInfo {
        slot_base: u32,
        slot_count: u32,
        local_min: [f32; 3],
        local_max: [f32; 3],
    }

    let mut group_info: Vec<Option<GroupInfo>> = Vec::new();
    let record_group =
        |gid: u32, instances: &[GlyphInstance], base: u32, info: &mut Vec<Option<GroupInfo>>| {
            let count = (instances.len() as u32).saturating_sub(base);
            let (min, max) = if count > 0 {
                let mut min_x = f32::INFINITY;
                let mut min_y = f32::INFINITY;
                let mut min_z = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                let mut max_z = f32::NEG_INFINITY;
                for inst in &instances[base as usize..] {
                    min_x = min_x.min(inst.pos[0]);
                    min_y = min_y.min(inst.pos[1] - inst.height);
                    min_z = min_z.min(inst.pos[2]);
                    max_x = max_x.max(inst.pos[0] + inst.advance);
                    max_y = max_y.max(inst.pos[1]);
                    max_z = max_z.max(inst.pos[2]);
                }
                ([min_x, min_y, min_z], [max_x, max_y, max_z])
            } else {
                ([0.0, 0.0, 0.0], [0.0, 0.0, 0.0])
            };
            let idx = gid as usize;
            if idx >= info.len() {
                info.resize_with(idx + 1, || None);
            }
            info[idx] = Some(GroupInfo {
                slot_base: base,
                slot_count: count,
                local_min: min,
                local_max: max,
            });
        };

    // 1. Turn Deck Turn Cards: Left (Mind) and Right (Impact) Pages
    let mut turn_query = controller
        .scene
        .world
        .query::<(&agent_scene::spatial_scene::AgentTurnCard, Entity)>();
    let turn_cards: Vec<(agent_scene::spatial_scene::AgentTurnCard, Entity)> = turn_query
        .iter(&controller.scene.world)
        .map(|(c, e)| (c.clone(), e))
        .collect();

    let events = session.linearize_events(Some(&revision_engine));

    for (card, _card_e) in turn_cards {
        let (left_hdr, left_body, right_hdr, right_body) =
            if let Some(event) = events.get(card.event_index) {
                (
                    format_beat_left_header(event),
                    format_beat_left_body(event),
                    format_beat_right_header(event),
                    format_beat_right_body(event, &revision_engine),
                )
            } else {
                continue;
            };

        let unscaled_h = (left_body.len() as f32 * line_h).max(1.0);
        let max_cols = left_body
            .iter()
            .map(|(l, _)| text_display_cols(l) as usize)
            .max()
            .unwrap_or(1);
        let unscaled_w = (max_cols as f32 * cell_w).max(1.0);
        let s_y = 31.5 / unscaled_h;
        let s_x = 51.0 / unscaled_w;
        let s_left = s_y.min(s_x).clamp(0.005, 1.0);

        let left_hdr_gid = next_gid;
        next_gid += 1;
        controller.scene.world.spawn((
            Transform::from_translation(Vec3::new(-25.5, -2.0, 0.2)),
            ChildOf(card.left_page),
            GlyphGroupBinding {
                group_id: left_hdr_gid,
                tint: [1.0, 1.0, 1.0, 1.0],
            },
        ));

        let left_body_gid = next_gid;
        next_gid += 1;
        controller.scene.world.spawn((
            Transform {
                translation: Vec3::new(-25.5, -7.0, 0.2),
                scale: Vec3::new(s_left, s_left, 1.0),
                rotation: Quat::IDENTITY,
            },
            ChildOf(card.left_page),
            GlyphGroupBinding {
                group_id: left_body_gid,
                tint: [1.0, 1.0, 1.0, 1.0],
            },
        ));

        let base_lh = raw_instances.len() as u32;
        if let Some(atlas) = font_atlas.as_deref_mut() {
            layout_colored_lines(
                atlas,
                family,
                &left_hdr,
                [0.0, 0.0, 0.0],
                80,
                4,
                left_hdr_gid,
                &mut raw_instances,
                &mut blocks,
                &mut codepoints_decoded,
            );
        }
        record_group(left_hdr_gid, &raw_instances, base_lh, &mut group_info);

        let base_lb = raw_instances.len() as u32;
        if let Some(atlas) = font_atlas.as_deref_mut() {
            layout_colored_lines(
                atlas,
                family,
                &left_body,
                [0.0, 0.0, 0.0],
                usize::MAX,
                usize::MAX,
                left_body_gid,
                &mut raw_instances,
                &mut blocks,
                &mut codepoints_decoded,
            );
        }
        record_group(left_body_gid, &raw_instances, base_lb, &mut group_info);

        // Right Page
        let unscaled_h = (right_body.len() as f32 * line_h).max(1.0);
        let max_cols = right_body
            .iter()
            .map(|(l, _)| text_display_cols(l) as usize)
            .max()
            .unwrap_or(1);
        let unscaled_w = (max_cols as f32 * cell_w).max(1.0);
        let s_y = 31.5 / unscaled_h;
        let s_x = 51.0 / unscaled_w;
        let s_right = s_y.min(s_x).clamp(0.005, 1.0);

        let right_hdr_gid = next_gid;
        next_gid += 1;
        controller.scene.world.spawn((
            Transform::from_translation(Vec3::new(-25.5, -2.0, 0.2)),
            ChildOf(card.right_page),
            GlyphGroupBinding {
                group_id: right_hdr_gid,
                tint: [1.0, 1.0, 1.0, 1.0],
            },
        ));

        let right_body_gid = next_gid;
        next_gid += 1;
        controller.scene.world.spawn((
            Transform {
                translation: Vec3::new(-25.5, -7.0, 0.2),
                scale: Vec3::new(s_right, s_right, 1.0),
                rotation: Quat::IDENTITY,
            },
            ChildOf(card.right_page),
            GlyphGroupBinding {
                group_id: right_body_gid,
                tint: [1.0, 1.0, 1.0, 1.0],
            },
        ));

        let base_rh = raw_instances.len() as u32;
        if let Some(atlas) = font_atlas.as_deref_mut() {
            layout_colored_lines(
                atlas,
                family,
                &right_hdr,
                [0.0, 0.0, 0.0],
                80,
                4,
                right_hdr_gid,
                &mut raw_instances,
                &mut blocks,
                &mut codepoints_decoded,
            );
        }
        record_group(right_hdr_gid, &raw_instances, base_rh, &mut group_info);

        let base_rb = raw_instances.len() as u32;
        if let Some(atlas) = font_atlas.as_deref_mut() {
            layout_colored_lines(
                atlas,
                family,
                &right_body,
                [0.0, 0.0, 0.0],
                usize::MAX,
                usize::MAX,
                right_body_gid,
                &mut raw_instances,
                &mut blocks,
                &mut codepoints_decoded,
            );
        }
        record_group(right_body_gid, &raw_instances, base_rb, &mut group_info);
    }

    // 2. Workdesk File Revision Cards ($R_k$)
    let mut rev_query = controller
        .scene
        .world
        .query::<(Entity, &agent_scene::spatial_scene::FileRevisionCard)>();
    let rev_cards: Vec<(Entity, agent_scene::spatial_scene::FileRevisionCard)> = rev_query
        .iter(&controller.scene.world)
        .map(|(e, c)| (e, c.clone()))
        .collect();

    for (card_e, card) in rev_cards {
        if let Some(history) = revision_engine.history(&card.file_path) {
            if let Some(rev) = history.get(card.revision_index) {
                let header_lines = format_revision_card_header(rev, &card.file_path);
                let body_lines = format_revision_card_body(rev);

                let unscaled_h = (body_lines.len() as f32 * line_h).max(1.0);
                let max_cols = body_lines
                    .iter()
                    .map(|(l, _)| text_display_cols(l) as usize)
                    .max()
                    .unwrap_or(1);
                let unscaled_w = (max_cols as f32 * cell_w).max(1.0);

                let s_y = 32.5 / unscaled_h;
                let s_x = 51.0 / unscaled_w;
                let scale = s_y.min(s_x).clamp(0.005, 1.0);

                let header_gid = next_gid;
                next_gid += 1;
                controller.scene.world.spawn((
                    Transform::from_translation(Vec3::new(2.0, -1.8, 0.2)),
                    ChildOf(card_e),
                    GlyphGroupBinding {
                        group_id: header_gid,
                        tint: [1.0, 1.0, 1.0, 1.0],
                    },
                ));

                let body_gid = next_gid;
                next_gid += 1;
                controller.scene.world.spawn((
                    Transform {
                        translation: Vec3::new(2.0, -4.5, 0.2),
                        scale: Vec3::new(scale, scale, 1.0),
                        rotation: Quat::IDENTITY,
                    },
                    ChildOf(card_e),
                    GlyphGroupBinding {
                        group_id: body_gid,
                        tint: [1.0, 1.0, 1.0, 1.0],
                    },
                ));

                let base_h = raw_instances.len() as u32;
                if let Some(atlas) = font_atlas.as_deref_mut() {
                    layout_colored_lines(
                        atlas,
                        family,
                        &header_lines,
                        [0.0, 0.0, 0.0],
                        80,
                        4,
                        header_gid,
                        &mut raw_instances,
                        &mut blocks,
                        &mut codepoints_decoded,
                    );
                }
                record_group(header_gid, &raw_instances, base_h, &mut group_info);

                let base_b = raw_instances.len() as u32;
                if let Some(atlas) = font_atlas.as_deref_mut() {
                    layout_colored_lines(
                        atlas,
                        family,
                        &body_lines,
                        [0.0, 0.0, 0.0],
                        usize::MAX,
                        usize::MAX,
                        body_gid,
                        &mut raw_instances,
                        &mut blocks,
                        &mut codepoints_decoded,
                    );
                }
                record_group(body_gid, &raw_instances, base_b, &mut group_info);
            }
        }
    }

    // 3. Workdesk Stack Title Labels (stacks queried from ECS above; one
    // group and item per label, ids reserved before the cards)
    if let Some(atlas) = font_atlas {
        for (i, (stack, trans)) in stacks.into_iter().enumerate() {
            let rev_count = revision_engine
                .history(&stack.file_path)
                .map(|h| h.revisions.len())
                .unwrap_or(stack.revision_count);
            let short_name = format_short_file_name(&stack.file_path);
            let label = format!("{} (R{})", short_name, rev_count);
            let label_gid = label_gid_base + i as u32;
            let base_label = raw_instances.len() as u32;
            layout_colored_lines(
                atlas,
                family,
                &[(label, pal().emphasis)],
                [trans.x + 1.0, trans.y + 2.0, trans.z + 0.2],
                55,
                1,
                label_gid,
                &mut raw_instances,
                &mut blocks,
                &mut codepoints_decoded,
            );
            record_group(label_gid, &raw_instances, base_label, &mut group_info);
        }
    }

    // Update global transforms for all child glyph fields
    controller.scene.update_transforms();

    let glyphs_emitted = raw_instances.len();

    // Synchronize all ECS groups into the GPU group buffer
    let max_gid = controller
        .scene
        .world
        .query::<&GlyphGroupBinding>()
        .iter(&controller.scene.world)
        .map(|b| b.group_id)
        .max()
        .unwrap_or(0);
    // Every allocated id has a row: the label groups carry no ECS binding.
    let total_groups = ((max_gid + 1).max(next_gid)) as usize;
    let mut groups = vec![GroupRow::identity([0.0, 0.0, 0.0]); total_groups.max(1)];
    controller.scene.sync_all_to_group_rows(&mut groups);

    // Build per-group SegCull segments so frustum culling actively culls off-screen cards
    let mut segments = Vec::with_capacity(total_groups);
    for (gid, g) in groups.iter().enumerate().take(total_groups) {
        let off = [g.cols[0][0], g.cols[0][1], g.cols[0][2]];
        let sc = [
            if g.cols[3][0].abs() > 1e-6 {
                g.cols[3][0]
            } else {
                1.0
            },
            if g.cols[3][1].abs() > 1e-6 {
                g.cols[3][1]
            } else {
                1.0
            },
            if g.cols[3][2].abs() > 1e-6 {
                g.cols[3][2]
            } else {
                1.0
            },
        ];
        if let Some(Some(data)) = group_info.get(gid) {
            if data.slot_count > 0 {
                let w_min = [
                    data.local_min[0] * sc[0] + off[0] - glyph_scene_data::SEG_CULL_PAD_MIN[0],
                    data.local_min[1] * sc[1] + off[1] - glyph_scene_data::SEG_CULL_PAD_MIN[1],
                    data.local_min[2] * sc[2] + off[2] - 0.2,
                ];
                let w_max = [
                    data.local_max[0] * sc[0] + off[0] + glyph_scene_data::SEG_CULL_PAD_MAX[0],
                    data.local_max[1] * sc[1] + off[1] + glyph_scene_data::SEG_CULL_PAD_MAX[1],
                    data.local_max[2] * sc[2] + off[2] + 0.2,
                ];
                let tint = [g.cols[2][0], g.cols[2][1], g.cols[2][2], 0.7];
                segments.push(glyph_scene_data::SegCull {
                    min: w_min,
                    max: w_max,
                    slot_base: data.slot_base,
                    slot_count: data.slot_count,
                    tint,
                    blocks: Vec::new(),
                });
                continue;
            }
        }
        segments.push(glyph_scene_data::SegCull {
            min: off,
            max: off,
            slot_base: 0,
            slot_count: 0,
            tint: [0.0; 4],
            blocks: Vec::new(),
        });
    }

    // Each block's view: its group row and recipe, and — since its group
    // holds only it — its group's slot range, extent and segment (segments
    // are one per group row, in group order, so segment `g` is row `g`'s).
    let views = glyph_scene_data::views::Views::new(
        blocks
            .iter()
            .enumerate()
            .map(|(block, b)| {
                let info = group_info
                    .get(b.group_row as usize)
                    .copied()
                    .flatten()
                    .expect("every staged block's group was measured");
                glyph_scene_data::views::View {
                    buffer: block as u32,
                    bytes: 0..b.byte_len,
                    recipe: b.recipe,
                    group_row: b.group_row,
                    segment: b.group_row,
                    slots: info.slot_base..info.slot_base + info.slot_count,
                    local_min: info.local_min,
                    local_max: info.local_max,
                }
            })
            .collect(),
    );

    let instances = GlyphArena::from_vec(raw_instances);

    StagedText {
        instances,
        groups,
        bounds_min,
        bounds_max,
        codepoints_decoded,
        glyphs_emitted,
        missing_or_bitmap: 0,
        focus_bounds,
        segments,
        pick: None,
        controller: Some(controller),
        views,
        trie: None,
    }
}

/// Stage an Agent Session and its Workdesk into a visual 3D scene with default options.
pub fn stage_agent_session(
    font_atlas: Option<&mut FontAtlas>,
    family: FamilyId,
    session: AgentSession,
    revision_engine: RevisionEngine,
) -> StagedText {
    stage_agent_session_with_options(
        font_atlas,
        family,
        session,
        revision_engine,
        agent_scene::spatial_scene::CarrelLayoutOptions::default(),
    )
}
