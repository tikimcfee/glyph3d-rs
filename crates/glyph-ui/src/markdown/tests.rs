//! Unit tests for Markdown block scanning, rich inline parsing, grapheme-safe wrapping, GFM
//! tables, and guide/plain-text layout.

use super::wrap::wrap_literal_line_with_links;
use super::*;
use crate::display_width::{display_width, grapheme_clusters};
use crate::links::{FileRefTarget, LinkKind};

#[test]
fn inline_spans_preserve_markdown_links_autolinks_and_strip_unsafe_schemes() {
    let raw = "Read [Stage Guide](docs/stage-guide.md#L10), visit https://example.org, \
               edit `src/main.rs:42`, and ignore [xss](javascript:alert(1)).";
    let (text, _styles, links) = parse_rich_inline(raw);
    let targets: Vec<(&str, &LinkKind)> = links
        .iter()
        .map(|l| {
            (
                slice_chars(&text, l.char_start, l.char_end).unwrap_or(""),
                &l.target,
            )
        })
        .collect();
    assert_eq!(targets.len(), 3);
    assert_eq!(targets[0].0, "Stage Guide");
    assert_eq!(
        targets[0].1,
        &LinkKind::FileRef(FileRefTarget {
            path: "docs/stage-guide.md".to_owned(),
            line: Some(10),
            col: None,
            end_line: None,
            host: None,
        })
    );
    assert_eq!(
        targets[1],
        (
            "https://example.org",
            &LinkKind::WebUrl("https://example.org".to_owned())
        )
    );
    assert_eq!(targets[2].0, "src/main.rs:42");
    // Unsafe javascript: link was neutralized to plain text without target.
    assert!(text.contains("and ignore xss."));
    assert!(!text.contains("javascript:"));
    assert!(links
        .iter()
        .all(|l| slice_chars(&text, l.char_start, l.char_end) != Some("xss")));

    // An unclosed `[` earlier in the line must not swallow a following `[label](url)`.
    let (unbal_text, _, unbal_links) =
        parse_rich_inline("arr[0 see [Docs](https://example.org/docs)!");
    assert!(unbal_links.iter().any(|l| {
        slice_chars(&unbal_text, l.char_start, l.char_end) == Some("Docs")
            && l.target == LinkKind::WebUrl("https://example.org/docs".to_owned())
    }));
}

#[test]
fn layout_markdown_snippet_preserves_file_ref_raw_target_and_distinct_adjacent_links() {
    let lines = layout_markdown_snippet(
        "Compare [One](https://example.org) [Two](https://example.org) and [Guide](docs/stage-guide.md#L10).",
        600.0,
        13.0,
    );
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].links.len(), 3);
    assert_eq!(lines[0].links[0].raw, "https://example.org");
    assert_eq!(lines[0].links[1].raw, "https://example.org");
    assert_eq!(lines[0].links[2].raw, "docs/stage-guide.md:10");
    assert_eq!(
        lines[0]
            .text
            .chars()
            .skip(lines[0].links[0].char_start)
            .take(lines[0].links[0].char_end - lines[0].links[0].char_start)
            .collect::<String>(),
        "One"
    );
    assert_eq!(
        lines[0]
            .text
            .chars()
            .skip(lines[0].links[1].char_start)
            .take(lines[0].links[1].char_end - lines[0].links[1].char_start)
            .collect::<String>(),
        "Two"
    );
}

#[test]
fn wrapped_markdown_links_project_char_spans_across_line_breaks() {
    let md = "Open [Stage Reference Document](https://example.org/docs) right now.";
    let sections = parse_guide_markdown(md);
    assert_eq!(sections.len(), 1);
    let lines = layout_guide_section(&sections[0], 170.0, 13.0);
    assert!(lines.len() >= 2, "expected wrapping into >=2 lines");
    let link_chunks: Vec<String> = lines
        .iter()
        .flat_map(|l| {
            l.links.iter().map(|sp| {
                l.text
                    .chars()
                    .skip(sp.char_start)
                    .take(sp.char_end - sp.char_start)
                    .collect::<String>()
            })
        })
        .collect();
    assert!(!link_chunks.is_empty());
    assert_eq!(link_chunks.join(" "), "Stage Reference Document");
}

#[test]
fn plain_text_layout_tracks_line_numbers_and_autolinks() {
    let src = "fn main() {\n    // see https://example.org/help\n    let _ = 1;\n}\n";
    let lines = layout_plain_text(src, 520.0, 13.0);
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0].source_line, Some(1));
    assert_eq!(lines[1].source_line, Some(2));
    assert_eq!(lines[1].links.len(), 1);
    assert_eq!(
        lines[1].links[0].target,
        LinkKind::WebUrl("https://example.org/help".to_owned())
    );
    assert_eq!(
        lines[1]
            .text
            .chars()
            .skip(lines[1].links[0].char_start)
            .take(lines[1].links[0].char_end - lines[1].links[0].char_start)
            .collect::<String>(),
        "https://example.org/help"
    );
}

#[test]
fn wrap_chars_and_links_never_split_grapheme_clusters_and_respect_display_columns() {
    let sample = "👨‍👩‍👧👍🏽❤️❤︎🇺🇸🇯🇵e\u{0301}漢語";
    let expected_clusters: Vec<&str> = grapheme_clusters(sample)
        .map(|(cluster, _)| cluster)
        .collect();
    for width in [1, 2, 3, 4, 5, 7] {
        let wrapped = wrap_chars(sample, width);
        assert!(!wrapped.is_empty());
        let rejoined: String = wrapped.concat();
        assert_eq!(rejoined, sample, "width={width} lost or mutated text");
        // Every wrapped line must re-segment into a contiguous run of whole original clusters.
        let line_clusters: Vec<&str> = wrapped
            .iter()
            .flat_map(|line| grapheme_clusters(line).map(|(c, _)| c))
            .collect();
        assert_eq!(
            line_clusters, expected_clusters,
            "width={width} split a grapheme cluster: {wrapped:?}"
        );
        if width >= 2 {
            for line in &wrapped {
                assert!(
                    display_width(line) <= width,
                    "width={width}: line {line:?} has display_width {}",
                    display_width(line)
                );
            }
        }
    }

    // Wrapped link with wide emoji & combining marks preserves exact scalar link offsets.
    let md = "👨‍👩‍👧 e\u{0301} [漢語Guide](https://example.org/u) 🇺🇸";
    let (clean, _, links) = parse_rich_inline(md);
    let wrapped = wrap_text_with_links(&clean, &links, 7);
    assert!(wrapped.len() >= 2);
    let recovered: Vec<String> = wrapped
        .iter()
        .flat_map(|(line, ls)| {
            ls.iter().map(|sp| {
                line.chars()
                    .skip(sp.char_start)
                    .take(sp.char_end - sp.char_start)
                    .collect::<String>()
            })
        })
        .collect();
    assert_eq!(recovered.concat(), "漢語Guide");

    // Literal code-line wrapping never splits clusters either.
    let literal = "👨‍👩‍👧👍🏽🇺🇸🇯🇵https://example.org/x";
    let lit_wrapped = wrap_literal_line_with_links(literal, 9, "  ");
    assert!(lit_wrapped.len() >= 2);
    let lit_clusters: Vec<&str> = lit_wrapped
        .iter()
        .enumerate()
        .flat_map(|(idx, (line, _))| {
            let body = if idx == 0 {
                line.as_str()
            } else {
                line.strip_prefix("  ").unwrap_or(line.as_str())
            };
            grapheme_clusters(body).map(|(c, _)| c)
        })
        .collect();
    let expected_lit: Vec<&str> = grapheme_clusters(literal).map(|(c, _)| c).collect();
    assert_eq!(lit_clusters, expected_lit);
    for (line, _) in &lit_wrapped {
        assert!(
            display_width(line) <= 9,
            "literal line overflowed: {line:?}"
        );
    }
}

#[test]
fn parse_rich_inline_extracts_bold_code_strike_italic_and_links() {
    let (text, styles, links) =
        parse_rich_inline("**Bold** `code` ~~old~~ *(note)* [docs](https://example.org)");
    assert_eq!(text, "Bold code old (note) docs");
    assert!(styles.iter().any(|s| {
        s.kind == StyledRunKind::Bold
            && slice_chars(&text, s.char_start, s.char_end) == Some("Bold")
    }));
    assert!(styles.iter().any(|s| {
        s.kind == StyledRunKind::Code
            && slice_chars(&text, s.char_start, s.char_end) == Some("code")
    }));
    assert!(styles.iter().any(|s| {
        s.kind == StyledRunKind::Strike
            && slice_chars(&text, s.char_start, s.char_end) == Some("old")
    }));
    assert_eq!(links.len(), 1);
    assert_eq!(
        slice_chars(&text, links[0].char_start, links[0].char_end),
        Some("docs")
    );
}

#[test]
fn wrap_rich_text_remaps_style_and_link_spans_across_lines() {
    let (text, styles, links) =
        parse_rich_inline("Check **super important** [reference](https://example.org/r) now");
    let lines = wrap_rich_text(&text, &styles, &links, 14);
    assert!(lines.len() >= 3);
    let bold_parts: Vec<&str> = lines
        .iter()
        .flat_map(|l| {
            l.styles
                .iter()
                .filter(|s| s.kind == StyledRunKind::Bold)
                .filter_map(|s| slice_chars(&l.text, s.char_start, s.char_end))
        })
        .collect();
    assert_eq!(bold_parts.join(" "), "super important");
    let link_parts: Vec<&str> = lines
        .iter()
        .flat_map(|l| {
            l.links
                .iter()
                .filter_map(|sp| slice_chars(&l.text, sp.char_start, sp.char_end))
        })
        .collect();
    assert_eq!(link_parts.concat(), "reference");

    // Wide CJK and ZWJ emoji respect display-column width and never split grapheme clusters.
    let (cjk_text, cjk_styles, cjk_links) = parse_rich_inline("**日本語のテキスト** 👨‍👩‍👧‍👦 family");
    let cjk_lines = wrap_rich_text(&cjk_text, &cjk_styles, &cjk_links, 6);
    assert!(cjk_lines.len() >= 4);
    for line in &cjk_lines {
        assert!(
            display_width(&line.text) <= 6,
            "wrapped rich line {:?} exceeded 6 display cols ({})",
            line.text,
            display_width(&line.text)
        );
    }
    assert!(
        cjk_lines.iter().any(|l| l.text.contains("👨‍👩‍👧‍👦")),
        "ZWJ family cluster must stay intact: {:?}",
        cjk_lines.iter().map(|l| &l.text).collect::<Vec<_>>()
    );
}

#[test]
fn gfm_table_row_respects_code_spans_and_escaped_pipes() {
    assert_eq!(
        split_gfm_table_row(r"| `a | b` | c \| d | plain |"),
        vec!["`a | b`", "c | d", "plain"]
    );
    // Even backslashes before `|` do not escape the pipe (matches trailing-pipe parity).
    assert_eq!(split_gfm_table_row(r"| a\\| b |"), vec![r"a\\", "b"]);
    // Unmatched backtick never swallows subsequent column separators (e.g. keybind docs).
    assert_eq!(
        split_gfm_table_row("| ` | toggle console |"),
        vec!["`", "toggle console"]
    );
    assert!(has_unescaped_pipe("| ` | toggle console |"));
    assert!(has_unescaped_pipe("a | b"));
    assert!(has_unescaped_pipe(r"a\\|b"));
    assert!(!has_unescaped_pipe(r"`a | b` and c \| d"));
}

#[test]
fn gfm_separator_row_parses_alignments_and_detects_streaming() {
    assert_eq!(
        parse_gfm_separator_row("| :--- | :---: | ---: | --- |"),
        Some(vec![
            TableAlign::Left,
            TableAlign::Center,
            TableAlign::Right,
            TableAlign::Left,
        ])
    );
    assert_eq!(parse_gfm_separator_row("| a | b |"), None);
    assert!(is_streaming_gfm_separator("|---"));
    assert!(is_streaming_gfm_separator("| --- | :--"));
    assert!(!is_streaming_gfm_separator("| foo | bar |"));
}

/// Promise: feeding any Markdown document into [`MarkdownBlockScanner`] in arbitrary UTF-8
/// chunks (including splitting `\r\n`, fences, tables, quotes, HTML comments, and multibyte
/// UTF-8 lines) yields the exact same [`MarkdownBlockEvent`] sequence and source line ranges
/// as whole-document scanning, and never panics.
///
/// Method: `glyph_verify::check` ShortLex PBT comparing chunked streaming vs whole-document
/// scanning over Tape-assembled Markdown documents and arbitrary UTF-8 split boundaries.
#[test]
fn streaming_block_scanner_matches_whole_document_parse_for_any_chunking() {
    const FRAGMENTS: &[&str] = &[
        "",
        "# Top Heading",
        "## Section Two",
        "### Subheading **bold**",
        "---",
        "***",
        "___",
        "```rust",
        "```",
        "fn main() { println!(\"hi\"); }",
        "| Col A | Col B |",
        "| :--- | ---: |",
        "|---",
        "| `a | b` | **val** |",
        "> Quoted line with [link](https://example.org)",
        ">",
        "- bullet item",
        "  - [x] nested done",
        "- [ ] todo item",
        "1. ordered item",
        "<!-- comment -->",
        "<!-- multi-line",
        "still comment -->",
        "Plain prose with **bold**, `code`, ~~old~~, *(it)*, 日本語 👨‍👩‍👧‍👦.",
        "orphan | pipe | without | sep",
    ];

    let verdict = glyph_verify::check(
        &glyph_verify::TrialOptions {
            name: "markdown_chunk_independence".to_owned(),
            seed: 0x3c_0001,
            trials: 160,
            shrink_replays: 256,
            ..glyph_verify::TrialOptions::default()
        },
        |tape| {
            let strip_comments = tape.bool();
            let line_count = tape.uint_span(0, 14) as usize;
            let mut doc = String::new();
            for i in 0..line_count {
                let frag = FRAGMENTS[tape.pick(FRAGMENTS.len() as u64) as usize];
                doc.push_str(frag);
                if i + 1 < line_count || tape.bool() {
                    match tape.pick(3) {
                        0 => doc.push('\n'),
                        1 => doc.push_str("\r\n"),
                        _ => {
                            doc.push('\r');
                            doc.push('\n');
                        }
                    }
                }
            }

            // Reference: whole-document scan.
            let whole = if strip_comments {
                let mut s = MarkdownBlockScanner::with_html_comments_stripped();
                s.push_str(&doc);
                s.finish()
            } else {
                scan_markdown_blocks(&doc)
            };

            // Chunked stream: split at arbitrary UTF-8 char boundaries drawn from `tape`.
            let char_bounds: Vec<usize> = doc
                .char_indices()
                .map(|(b, _)| b)
                .chain(std::iter::once(doc.len()))
                .collect();
            let mut streamed_scanner = if strip_comments {
                MarkdownBlockScanner::with_html_comments_stripped()
            } else {
                MarkdownBlockScanner::new()
            };
            let mut streamed = Vec::new();
            let mut pos = 0usize;
            while pos + 1 < char_bounds.len() {
                let rem = char_bounds.len() - 1 - pos;
                let step = tape.uint_span(1, rem.min(7) as u64) as usize;
                let next = (pos + step).min(char_bounds.len() - 1);
                let chunk = &doc[char_bounds[pos]..char_bounds[next]];
                streamed_scanner.push_str(chunk);
                if tape.bool() {
                    streamed.extend(streamed_scanner.drain_events());
                }
                pos = next;
            }
            streamed.extend(streamed_scanner.finish());

            if streamed != whole {
                tape.show("doc", format!("{doc:?}"));
                return false;
            }

            // Verify source line ranges are strictly well-formed and non-overlapping.
            let mut prev_end = 0usize;
            for ev in &whole {
                if ev.line_start >= ev.line_end || ev.line_start < prev_end {
                    tape.show("bad_span", format!("{ev:?}"));
                    return false;
                }
                prev_end = ev.line_end;
            }
            true
        },
    );
    verdict.assert_ok();
}

/// Promise: both `parse_guide_markdown` and `scan_markdown_blocks` recognize the same core
/// constructs (headings, rules, code fences, GFM tables, lists, and rich inline links) over
/// shared source documents.
///
/// Method: shared-fixture comparison across `scan_markdown_blocks` and `parse_guide_markdown`.
#[test]
fn guide_and_chat_scanner_agree_on_shared_markdown_constructs() {
    let md = "\
## Shared Section
### Details
---
| Key | Action |
| :--- | ---: |
| `Mod+O` | **Overview** |
- [x] Done with [Guide](https://example.org/g)
1. First step
```rust
let x = 1;
```
Body line with **bold** and `src/main.rs:10`.
";
    let events = scan_markdown_blocks(md);
    assert!(events.iter().any(|e| matches!(
        &e.block,
        MarkdownBlock::Heading { level: 2, text } if text == "Shared Section"
    )));
    assert!(events
        .iter()
        .any(|e| matches!(e.block, MarkdownBlock::Rule)));
    assert!(events.iter().any(|e| matches!(
        &e.block,
        MarkdownBlock::Table { headers, aligns, rows }
            if headers == &["Key", "Action"]
                && aligns == &[TableAlign::Left, TableAlign::Right]
                && rows.len() == 1
    )));
    assert!(events.iter().any(|e| matches!(
        &e.block,
        MarkdownBlock::ListItem {
            marker: MarkdownListMarker::Checkbox(true),
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        &e.block,
        MarkdownBlock::CodeBlock { lang, lines } if lang == "rust" && lines == &["let x = 1;"]
    )));

    let sections = parse_guide_markdown(md);
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].title, "Shared Section");
    assert!(sections[0]
        .blocks
        .iter()
        .any(|b| matches!(b, GuideBlock::Subheading(s) if s == "Details")));
    assert!(sections[0]
        .blocks
        .iter()
        .any(|b| matches!(b, GuideBlock::Rule)));
    assert!(sections[0]
        .blocks
        .iter()
        .any(|b| matches!(b, GuideBlock::Table { headers, rows } if headers == &["Key", "Action"] && rows == &[vec!["Mod+O", "Overview"]])));
    assert!(sections[0]
        .blocks
        .iter()
        .any(|b| matches!(b, GuideBlock::Bullet { marker, .. } if marker == "[x]")));
    assert!(sections[0]
        .blocks
        .iter()
        .any(|b| matches!(b, GuideBlock::CodeBlock { lang, lines } if lang == "rust" && lines == &["let x = 1;"])));
    assert!(sections[0]
        .block_links
        .iter()
        .flatten()
        .any(|l| l.raw == "https://example.org/g"));
    assert!(sections[0]
        .block_links
        .iter()
        .flatten()
        .any(|l| l.raw == "src/main.rs:10"));
}

/// Promise: [`MarkdownBlockScanner`] and [`parse_rich_inline`] obey every exact block and
/// inline rule of our dialect — CRLF stripping, repeated separator skipping inside table
/// bodies, non-exact closing fences, unclosed EOF fences, quote termination of tables,
/// trailing pipe lines at EOF, tab indentation, streaming partial separator guards, 7-hash
/// non-headings, multi-line quotes, 1–4 digit ordered lists, `+ ` wrapped prose vs standalone
/// bullets, bold unsafe-link labels, and live `Clone` snapshots.
///
/// Method: table-driven assertions pinning exact `Vec<MarkdownBlockEvent>` (blocks and
/// `line_start..line_end` spans) and `parse_rich_inline` styles.
#[test]
fn block_scanner_exact_events_and_line_spans_cover_all_dialect_rules() {
    // 1. CRLF stripping across headings, code, and prose (no `\r` leaked).
    assert_eq!(
        scan_markdown_blocks("# Hi\r\n```rs\r\nlet a = 1;\r\n```   \r\nend\r\n"),
        vec![
            MarkdownBlockEvent {
                line_start: 0,
                line_end: 1,
                block: MarkdownBlock::Heading {
                    level: 1,
                    text: "Hi".to_owned(),
                },
            },
            MarkdownBlockEvent {
                line_start: 1,
                line_end: 4,
                block: MarkdownBlock::CodeBlock {
                    lang: "rs".to_owned(),
                    lines: vec!["let a = 1;".to_owned()],
                },
            },
            MarkdownBlockEvent {
                line_start: 4,
                line_end: 5,
                block: MarkdownBlock::ParagraphLine("end".to_owned()),
            },
        ]
    );

    // 2. Unclosed fence at EOF emits CodeBlock with exact span; Clone previews open blocks.
    let mut live = MarkdownBlockScanner::new();
    live.push_str("```py\nprint(1)\n");
    assert_eq!(
        live.clone().finish(),
        vec![MarkdownBlockEvent {
            line_start: 0,
            line_end: 2,
            block: MarkdownBlock::CodeBlock {
                lang: "py".to_owned(),
                lines: vec!["print(1)".to_owned()],
            },
        }]
    );
    live.push_str("```\n");
    assert_eq!(live.finish()[0].line_end, 3);

    // 3. Table body drops repeated separators, stops on `> quote` even when the quote contains
    //    a pipe (`|`), and emits multi-line quote.
    assert_eq!(
        scan_markdown_blocks("| A | B |\n|---|---|\n|---|---|\n| 1 | 2 |\n> q1 | pipe\n> q2\n"),
        vec![
            MarkdownBlockEvent {
                line_start: 0,
                line_end: 4,
                block: MarkdownBlock::Table {
                    headers: vec!["A".to_owned(), "B".to_owned()],
                    aligns: vec![TableAlign::Left, TableAlign::Left],
                    rows: vec![vec!["1".to_owned(), "2".to_owned()]],
                },
            },
            MarkdownBlockEvent {
                line_start: 4,
                line_end: 6,
                block: MarkdownBlock::Quote {
                    lines: vec!["q1 | pipe".to_owned(), "q2".to_owned()],
                },
            },
        ]
    );

    // 4. Trailing pipe line at EOF without separator is preserved as ParagraphLine (no loss).
    assert_eq!(
        scan_markdown_blocks("| orphan | pipe |"),
        vec![MarkdownBlockEvent {
            line_start: 0,
            line_end: 1,
            block: MarkdownBlock::ParagraphLine("| orphan | pipe |".to_owned()),
        }]
    );

    // 5. Streaming partial separator (`| --- | :`, rejected by `parse_gfm_separator_row` but
    //    accepted by `is_streaming_gfm_separator`) triggers ONLY when header starts with `|`.
    assert_eq!(
        scan_markdown_blocks("| A | B |\n| --- | :"),
        vec![MarkdownBlockEvent {
            line_start: 0,
            line_end: 2,
            block: MarkdownBlock::Table {
                headers: vec!["A".to_owned(), "B".to_owned()],
                aligns: vec![TableAlign::Left, TableAlign::Left],
                rows: Vec::new(),
            },
        }]
    );
    assert_eq!(
        scan_markdown_blocks("a | b\n| --- | :"),
        vec![
            MarkdownBlockEvent {
                line_start: 0,
                line_end: 1,
                block: MarkdownBlock::ParagraphLine("a | b".to_owned()),
            },
            MarkdownBlockEvent {
                line_start: 1,
                line_end: 2,
                block: MarkdownBlock::ParagraphLine("| --- | :".to_owned()),
            },
        ]
    );

    // 6. Tab indent == 2 spaces (indent 1), 7 `#` is prose, 4-digit vs 9-digit ordered list,
    //    wrapped `+ ` stays prose while standalone `+ ` is a bullet.
    assert_eq!(
        scan_markdown_blocks(
            "\t- tabbed\n####### seven\n9999. ok\n123456789. too_many\nmodules\n+ 3D worlds\n\n+ standalone\n"
        ),
        vec![
            MarkdownBlockEvent {
                line_start: 0,
                line_end: 1,
                block: MarkdownBlock::ListItem {
                    marker: MarkdownListMarker::Bullet,
                    indent: 1,
                    text: "tabbed".to_owned(),
                },
            },
            MarkdownBlockEvent {
                line_start: 1,
                line_end: 2,
                block: MarkdownBlock::ParagraphLine("####### seven".to_owned()),
            },
            MarkdownBlockEvent {
                line_start: 2,
                line_end: 3,
                block: MarkdownBlock::ListItem {
                    marker: MarkdownListMarker::Ordered("9999.".to_owned()),
                    indent: 0,
                    text: "ok".to_owned(),
                },
            },
            MarkdownBlockEvent {
                line_start: 3,
                line_end: 4,
                block: MarkdownBlock::ParagraphLine("123456789. too_many".to_owned()),
            },
            MarkdownBlockEvent {
                line_start: 4,
                line_end: 5,
                block: MarkdownBlock::ParagraphLine("modules".to_owned()),
            },
            MarkdownBlockEvent {
                line_start: 5,
                line_end: 6,
                block: MarkdownBlock::ParagraphLine("+ 3D worlds".to_owned()),
            },
            MarkdownBlockEvent {
                line_start: 6,
                line_end: 7,
                block: MarkdownBlock::Blank,
            },
            MarkdownBlockEvent {
                line_start: 7,
                line_end: 8,
                block: MarkdownBlock::ListItem {
                    marker: MarkdownListMarker::Bullet,
                    indent: 0,
                    text: "standalone".to_owned(),
                },
            },
        ]
    );

    // 7. Bold preserved on an unsafe-link label (`**[xss](javascript:alert(1))**`).
    let (text, styles, links) = parse_rich_inline("**[xss](javascript:alert(1))**");
    assert_eq!(text, "xss");
    assert!(links.is_empty());
    assert_eq!(
        styles,
        vec![WrappedStyleSpan {
            char_start: 0,
            char_end: 3,
            kind: StyledRunKind::Bold,
        }]
    );
}

#[test]
fn rich_inline_supports_italics_double_underscores_multi_backticks_nesting_and_escapes() {
    // 1. `*italic*` and `_italic_` emit Italic spans while `snake_case_ident` stays untouched.
    let (text, styles, _) =
        parse_rich_inline("Use *star* and _under_ with snake_case_ident and __strong__.");
    assert_eq!(text, "Use star and under with snake_case_ident and strong.");
    assert!(styles.iter().any(|s| {
        s.kind == StyledRunKind::Italic
            && slice_chars(&text, s.char_start, s.char_end) == Some("star")
    }));
    assert!(styles.iter().any(|s| {
        s.kind == StyledRunKind::Italic
            && slice_chars(&text, s.char_start, s.char_end) == Some("under")
    }));
    assert!(styles.iter().any(|s| {
        s.kind == StyledRunKind::Bold
            && slice_chars(&text, s.char_start, s.char_end) == Some("strong")
    }));

    // 2. `***bold italic***` applies both Bold and Italic spans.
    let (bi_text, bi_styles, _) = parse_rich_inline("***urgent***");
    assert_eq!(bi_text, "urgent");
    assert!(bi_styles.iter().any(|s| s.kind == StyledRunKind::Bold));
    assert!(bi_styles.iter().any(|s| s.kind == StyledRunKind::Italic));

    // 3. Multi-backtick code spans strip one balanced outer space and preserve inner backticks.
    let (code_text, code_styles, _) = parse_rich_inline("Run `` `a | b` `` inside prose.");
    assert_eq!(code_text, "Run `a | b` inside prose.");
    assert!(code_styles.iter().any(|s| {
        s.kind == StyledRunKind::Code
            && slice_chars(&code_text, s.char_start, s.char_end) == Some("`a | b`")
    }));

    // 4. Bold containing code with `**` closes on the outer `**`, not inside the code span.
    let (nest_text, nest_styles, _) = parse_rich_inline("**bold `a ** b` end**");
    assert_eq!(nest_text, "bold a ** b end");
    assert!(nest_styles.iter().any(|s| {
        s.kind == StyledRunKind::Code
            && slice_chars(&nest_text, s.char_start, s.char_end) == Some("a ** b")
    }));
    assert!(nest_styles.iter().any(|s| {
        s.kind == StyledRunKind::Bold
            && slice_chars(&nest_text, s.char_start, s.char_end) == Some("bold a ** b end")
    }));

    // 5. Link labels preserve nested Code and Bold styles alongside clickable link spans.
    let (lk_text, lk_styles, lk_links) = parse_rich_inline(
        "See [`my_fn`](https://example.org/a) and [**Docs**](https://example.org/b).",
    );
    assert_eq!(lk_text, "See my_fn and Docs.");
    assert_eq!(lk_links.len(), 2);
    assert!(lk_styles.iter().any(|s| {
        s.kind == StyledRunKind::Code
            && slice_chars(&lk_text, s.char_start, s.char_end) == Some("my_fn")
    }));
    assert!(lk_styles.iter().any(|s| {
        s.kind == StyledRunKind::Bold
            && slice_chars(&lk_text, s.char_start, s.char_end) == Some("Docs")
    }));

    // 6. CommonMark punctuation backslash escapes suppress emphasis without eating non-punct.
    let (esc_text, esc_styles, _) = parse_rich_inline(r"Keep \_not italic\_ and \#1 and C:\Users");
    assert_eq!(esc_text, r"Keep _not italic_ and #1 and C:\Users");
    assert!(esc_styles.is_empty());
}

#[test]
fn fenced_code_blocks_support_four_backticks_tildes_indented_fences_and_tab_expansion() {
    let md = "\
````markdown
```rust
let x = 1;
```
````
~~~sh
echo hi
~~~
    ```rs
    fn indented() {
        \tlet v = 1;
    }
    ```
```inline``` in prose
";
    let events = scan_markdown_blocks(md);
    let codes: Vec<(&str, &[String])> = events
        .iter()
        .filter_map(|e| match &e.block {
            MarkdownBlock::CodeBlock { lang, lines } => Some((lang.as_str(), lines.as_slice())),
            _ => None,
        })
        .collect();
    assert_eq!(codes.len(), 3);
    assert_eq!(codes[0].0, "markdown");
    assert_eq!(codes[0].1, &["```rust", "let x = 1;", "```"]);
    assert_eq!(codes[1].0, "sh");
    assert_eq!(codes[1].1, &["echo hi"]);
    assert_eq!(codes[2].0, "rs");
    assert_eq!(codes[2].1, &["fn indented() {", "    \tlet v = 1;", "}"]);

    // Inline multi-backtick code span at line start stays a paragraph, not a code fence.
    assert!(events.iter().any(|e| matches!(
        &e.block,
        MarkdownBlock::ParagraphLine(s) if s == "```inline``` in prose"
    )));

    // Tab expansion aligns to 4-column stops and wraps accurately.
    assert_eq!(expand_tabs("\tab\tc", 4), "    ab  c");
    let wrapped = wrap_literal_line_cols("\t12345678", 8);
    assert_eq!(wrapped, vec!["    1234", "5678"]);
}
