# The chrome's ten most visible rough spots (2026-12-26)

A record, not current state: what the chrome looked like at `772a4ad3` plus the UI gallery, read
off the gallery's own pictures. Nothing here is fixed by the commit that adds this file.

The pictures: `ui_gallery`'s eight scenes, theme `dark`, 1440x900, at 1x and 2x
(`cargo glyph gpu-run cargo run -p glyph-host --example ui_gallery -- --scene all --scale 1,2
--crop`), plus `dock-workspace` and `palette-browse` in `tokyo_night`, `catppuccin_mocha` and
`gruvbox_dark`. Positions quoted in pixels are logical, from that run's `manifest.json`. Line
numbers are of this revision.

One picture is cited by file below and is committed beside this note:
`out/ui-chrome-roughness-2026-12-26/context-menu__dark__2x__crop.png`. It was drawn again for
that purpose, by the same command for that one scene, on the branch that landed the gallery
(`crates/glyph-ui/src/context_menu.rs`, the dock's drawing under it and the compositor's
shaders are as they were at `772a4ad3`). The other scenes are named, not cited as files: the
command above draws them.

Ordered by how soon the eye lands on them.

1. **The context menu is see-through.**
   `out/ui-chrome-roughness-2026-12-26/context-menu__dark__2x__crop.png`: the dock rows under
   the card (`RUN`, `WAIT`, `ERROR`, `stop`, a cwd) read through it as ghost text, and the urgent
   row tints it red. The card is filled with `theme.bg_panel` as it is (alpha 0.96 in `dark`);
   the HUD blends in linear light, so 4% of bright text over a dark card is plainly readable. The
   dock and the palette card force alpha 1 for this reason; the menu does not.
   `crates/glyph-ui/src/context_menu.rs:144`.

2. **Text is measured at 0.6 em and drawn at 0.54.** Every width estimate uses one constant,
   wider than Monaspace Neon's advance, so whatever is placed from a text's estimated width is
   off, more the longer the text. Carets stand apart from the text they follow
   (`palette-rename`: 13 px after `api gateway logs`; `spawn-agent`, the NAME field). Labels sit
   left of centre in their pills with a fatter right pad (the palette's `Shift+Super+D` keycap:
   6 px left, 14 px right). Right-aligned text stops short of its edge (the dock's cwd column,
   `8 / 41`, `click 2×`). `crates/glyph-ui/src/draw.rs:148` (`TEXT_ADVANCE`); the carets at
   `crates/glyph-ui/src/palette.rs:567` and `crates/glyph-ui/src/spawn_modal/painter.rs:298`.

3. **A status pill cuts the status and keeps the name.** `dock-workspace`: the agent whose
   terminal title does not name it gets the pill `cedar: IDLE`, capped at 52 px and cut from the
   right: it shows `cedar:`. The row's cwd is dropped to make room for it.
   `crates/glyph-ui/src/dock/lists.rs:833` (the cap), `:1084` (`tag`); the label is built by
   `format_agent_badge` in `crates/glyph-host/src/fleet_bridge.rs`.

4. **Text that does not fit is cut mid-word, with no ellipsis.** `cargo watch -x 'next` (a dock
   row), `nvim src/dock/lists` and `cargo watch -x 'nex` (tabs), `atlas: refactor … and it` (a
   title), `· fuel exhausted in on_even` and `world, ~tick · 1.` (Apps rows), the Apps summary
   and its boot error. These are the strict audit's sixteen pinned `text_overflow` findings
   (`PINNED_OVERFLOW` in `crates/glyph-ui/src/gallery/tests.rs`). `UiText::max_width` drops the
   glyphs past it (`crates/glyph-compose/src/batch.rs:1064`); only the dock's cwd has a
   shortening of its own (`shorten_path`, `crates/glyph-ui/src/dock/lists.rs:78`).

5. **The GROUPS tree is indented backwards.** `dock-workspace`: a machine's name starts at
   x = 37.6, its groups' names at 34.6, their terminals' titles at 30. Each level's text is left
   of its parent's. The machine header, the top level, is also the quietest line of the three:
   10.5 px capitals against 11.5 px below it. `crates/glyph-ui/src/dock/lists.rs:15` to `:17`
   (the indents), `:535` (the machine's name in `tag_style`), `:904` (`group_title`).

6. **The right edge of a dock row is ragged, and its buttons come in three looks.** Pills are as
   wide as their text (`RUN` 27, `WAIT` 33, `ERROR` 40, `@build` 46, the cut `cedar:` 52), so
   pills and the cwd before them start at a different x on every row and nothing forms a column.
   At the row's end: `+` in a filled 16 px square, `stop` in a 34 px pill, `×` bare except on the
   focused row. The `×` and the fold chevrons are the smallest ink in the dock (at 1x a chevron
   is a 4 px blob and the `…` of a shortened path reads as an underscore).
   `crates/glyph-ui/src/dock/lists.rs:1084` (`tag`), `:1037` (`end_button`), `:630`, `:842`.

7. **The spawn modal mixes its chips.** `spawn-agent`: host pills are borderless fills; harness
   pills are fills, but `+ custom`, `Auto (--pick)` and an unavailable harness are outlines; a
   *recent* model chip gets an accent outline and reads as selected beside the one that is
   (`large` and `large-preview`); effort is six equal segments across the card; the two toggles
   are outlined pills with an ASCII `[✓]`; `Refresh` floats on the HARNESS caption's row. Six
   control heights in one card (20, 22, 24, 26, 28, 30). The model's text field repeats the
   selected chip. `crates/glyph-ui/src/spawn_modal/agent.rs:310` (recent), `:65` (Refresh),
   `crates/glyph-ui/src/spawn_modal/painter.rs:454` (the checkbox).

8. **A title bar opens with `glyph.terminal`.** `titlebars`: every terminal's bar spends its
   first 120 px on the app id, in the accent colour when focused, brighter than the title. Four
   type sizes share a 24 px bar (13 title, 12 tabs, 11 pills, 12.96 for the `×`). Tabs are equal
   widths whatever they say: `zsh: glyph-ui` has room to spare beside two cut neighbours. The
   close button has three looks (a filled square, a red outlined square, a bare `×`).
   `crates/glyph-ui/src/chrome/title_bar.rs:239`, `:279`, `:381`.

9. **The palette's search rows have two ragged columns, in a card that does not shrink.**
   `palette-search`: category tags and keycaps are each as wide as their text and right-aligned
   one after the other, so a tag's left and right edges both move from row to row (left edges at
   765, 746, 733 ...). Eight hits leave a third of the fixed 520 px card empty; only the
   rename prompt is compact. `palette-browse`: the placeholder starts under the caret, which is
   drawn through its first letter. `crates/glyph-ui/src/palette.rs:723` to `:761` (the badges),
   `:566` (the caret), `:233` (`palette_card_geometry`, the height).

10. **The dock's top is placeholder-grade and its rhythm uneven.** `dock-workspace`: the title
    reads `:: STAGE output-1`, the flip and collapse buttons are `->` and `<<`. A `Workspace`
    tab sits directly above a `WORKSPACES` heading. Workspace pills are 22 px high with 4 px
    gaps, the controls under them 24 px with 5 px gaps. `OTHER WINDOWS` is a 14.5 px heading
    row, `GROUPS` a 20 px one shared with two pills, and the dividers above them are spaced
    differently (9 px, and 6 + 7). `crates/glyph-ui/src/dock/sections.rs:12` to `:14`, `:77`;
    `crates/glyph-ui/src/dock/painter.rs:12`; `crates/glyph-ui/src/dock/lists.rs:244`
    (`group_list`).

Seen too, below the ten: the urgent row's red fill swallows its amber `WAIT` pill; an agent in
`error` gets the neutral grey pill (the fixture copies the host's `status_pill`, which maps a
status it does not know to it); "selected" is drawn four ways (a dock or palette row: a fill and
a left bar; a context-menu row or a spawn chip: a fill and an outline; a title-bar tab: a fill
alone; a dock tab: a fill and an underline).
