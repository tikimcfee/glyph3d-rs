//! Sample views of every primitive, for looking at the kit in a backend (`wall.kit`).

use crate::{
    Action, ActivityBar, ActivityItem, Badge, Block, Choice, Detail, Fact, Icon, Intent, ListView,
    MenuEntry, Modal, Panel, PanelBody, Row, SearchField, Section, Shell, StatusBar, StatusItem,
    Toast, Tone, Toolbar,
};

fn kit(page: &str) -> Intent {
    Intent::verb(["wall.kit", page])
}

fn agent(name: &str, dot: Tone, doing: &str, model: &str, meta: &str) -> Row {
    Row {
        id: name.to_owned(),
        dot: Some(dot),
        title: name.to_owned(),
        subtitle: Some(if doing.is_empty() {
            model.to_owned()
        } else {
            format!("{doing} · {model}")
        }),
        meta: Some(meta.to_owned()),
        actions: vec![
            Action::new("attach", "Attach", kit("detail")).icon(Icon::Attach),
            Action::new("reveal", "Show on wall", kit("detail")).icon(Icon::Reveal),
        ],
        open: Some(kit("detail")),
        ..Row::default()
    }
}

/// A shell showing `page`: `list` (the agents list), `detail` (one agent), or `modal`.
pub fn gallery(page: &str) -> Shell {
    let views = [
        (
            "agents",
            Icon::Agents,
            "Agents",
            Some(Badge::new("1", Tone::Warn)),
        ),
        ("terminals", Icon::Terminals, "Terminals", None),
        (
            "tasks",
            Icon::Tasks,
            "Tasks",
            Some(Badge::new("4", Tone::Neutral)),
        ),
        ("decisions", Icon::Decisions, "Decisions", None),
        ("sessions", Icon::Sessions, "Sessions", None),
        ("practice", Icon::Practice, "Practice", None),
    ];
    let activity = ActivityBar {
        wide: page == "detail",
        toggle: Some(kit(page)),
        top: views
            .into_iter()
            .map(|(id, icon, label, badge)| ActivityItem {
                id: id.to_owned(),
                icon,
                label: label.to_owned(),
                badge,
                active: id == "agents",
                intent: kit("list"),
            })
            .collect(),
        bottom: vec![
            ActivityItem {
                id: "settings".to_owned(),
                icon: Icon::Settings,
                label: "Settings".to_owned(),
                badge: None,
                active: false,
                intent: kit("modal"),
            },
            ActivityItem {
                id: "help".to_owned(),
                icon: Icon::Help,
                label: "Help".to_owned(),
                badge: None,
                active: false,
                intent: kit("list"),
            },
        ],
    };
    let list = ListView {
        toolbar: Toolbar {
            search: Some(SearchField {
                id: "filter".to_owned(),
                value: String::new(),
                placeholder: "Filter agents".to_owned(),
                intent: kit("list"),
            }),
            segments: vec![
                Choice {
                    id: "attention".to_owned(),
                    label: "Needs you first".to_owned(),
                    on: true,
                    intent: kit("list"),
                },
                Choice {
                    id: "order".to_owned(),
                    label: "In order".to_owned(),
                    on: false,
                    intent: kit("list"),
                },
            ],
            actions: vec![Action::new("new", "New agent", kit("modal")).icon(Icon::Add)],
        },
        sections: vec![
            Section {
                id: "needs-you".to_owned(),
                title: "Needs you".to_owned(),
                count: Some(1),
                toggle: Some(kit("list")),
                rows: vec![Row {
                    badge: Some(Badge::new("Bash", Tone::Warn)),
                    actions: vec![
                        Action::new("approve", "Approve", kit("list"))
                            .icon(Icon::Check)
                            .tone(Tone::Ok),
                        Action::new("deny", "Deny", kit("list"))
                            .icon(Icon::Cross)
                            .tone(Tone::Error),
                    ],
                    selected: true,
                    ..agent(
                        "wall-ui-lead",
                        Tone::Warn,
                        "cargo nextest run",
                        "opus 5.5",
                        "now",
                    )
                }],
                ..Section::default()
            },
            Section {
                id: "hub".to_owned(),
                title: "hub".to_owned(),
                count: Some(4),
                toggle: Some(kit("list")),
                rows: vec![
                    agent(
                        "hub-lead",
                        Tone::Info,
                        "reviewing t247 diff",
                        "opus 5.5",
                        "2m",
                    ),
                    agent(
                        "rmuxai-lead-actions",
                        Tone::Info,
                        "editing bus_control.rs",
                        "gemini neon",
                        "now",
                    ),
                    agent("rmuxai-lead", Tone::Idle, "", "opus 5.5", "14m"),
                    agent("dream-lead", Tone::Idle, "", "fable 5.2", "1h"),
                ],
                ..Section::default()
            },
            Section {
                id: "m2".to_owned(),
                title: "laptop".to_owned(),
                count: Some(2),
                collapsed: true,
                toggle: Some(kit("list")),
                ..Section::default()
            },
        ],
        empty: None,
    };
    let detail = Detail {
        back: Some(kit("list")),
        title: "wall-ui-lead".to_owned(),
        subtitle: Some("claude · opus 5.5 · hub".to_owned()),
        dot: Some(Tone::Warn),
        badge: Some(Badge::new("waiting", Tone::Warn)),
        actions: vec![
            Action::new("attach", "Attach", kit("list"))
                .icon(Icon::Attach)
                .primary(),
            Action::new("reveal", "Show on wall", kit("list")).icon(Icon::Reveal),
            Action::new("more", "More", kit("modal")).icon(Icon::More),
        ],
        blocks: vec![
            Block::Callout {
                tone: Tone::Warn,
                title: "Wants to run Bash".to_owned(),
                body: Some("cargo nextest run -p wall-core -p wall-ui".to_owned()),
                mono: true,
                actions: vec![
                    Action::new("approve", "Approve", kit("detail"))
                        .tone(Tone::Ok)
                        .primary(),
                    Action::new("deny", "Deny", kit("detail")).tone(Tone::Error),
                ],
            },
            Block::Facts(vec![
                Fact::new("Folder", "~/dev/glyph3d-rs-kit1").mono(),
                Fact::new("Started", "today 09:52"),
                Fact::new("Parent", "hub-lead-arch"),
                Fact::new("Task", "hub-t118"),
            ]),
            Block::Rows {
                title: "Tasks".to_owned(),
                rows: vec![Row {
                    id: "t118".to_owned(),
                    dot: Some(Tone::Info),
                    title: "New agent from the wall".to_owned(),
                    subtitle: Some("hub-t118 · in progress".to_owned()),
                    open: Some(kit("detail")),
                    ..Row::default()
                }],
                empty: None,
            },
            Block::Text {
                title: Some("Last said".to_owned()),
                body:
                    "Both commits are in. Recording progress on t118, then reporting to its lead."
                        .to_owned(),
                mono: false,
            },
        ],
    };
    let status = StatusBar {
        left: vec![
            StatusItem {
                id: "mode".to_owned(),
                icon: Some(Icon::Mode),
                text: "live".to_owned(),
                dot: Some(Tone::Warn),
                tooltip: Some("Edits in the tree patch into this wall".to_owned()),
                menu: vec![
                    MenuEntry {
                        label: "Restart".to_owned(),
                        detail: Some("boot the tree again".to_owned()),
                        tone: Tone::Neutral,
                        intent: kit("list"),
                    },
                    MenuEntry {
                        label: "Finish".to_owned(),
                        detail: Some("build, install, and run compiled".to_owned()),
                        tone: Tone::Neutral,
                        intent: kit("list"),
                    },
                ],
                ..StatusItem::default()
            },
            StatusItem {
                id: "termd".to_owned(),
                dot: Some(Tone::Ok),
                text: "termd · 12 terminals".to_owned(),
                ..StatusItem::default()
            },
            StatusItem {
                id: "bus".to_owned(),
                icon: Some(Icon::Bus),
                dot: Some(Tone::Ok),
                text: "bus · 3 hosts".to_owned(),
                ..StatusItem::default()
            },
        ],
        right: vec![
            StatusItem {
                id: "attention".to_owned(),
                icon: Some(Icon::Bell),
                dot: Some(Tone::Warn),
                text: "1 needs you".to_owned(),
                intent: Some(kit("list")),
                ..StatusItem::default()
            },
            StatusItem {
                id: "palette".to_owned(),
                icon: Some(Icon::Search),
                text: "Super+K".to_owned(),
                intent: Some(kit("list")),
                ..StatusItem::default()
            },
        ],
    };
    let wide = page == "detail";
    Shell {
        activity,
        panel: Some(Panel {
            id: "agents".to_owned(),
            title: "Agents".to_owned(),
            actions: vec![Action::new("close", "Close", kit("close")).icon(Icon::Close)],
            body: if wide {
                PanelBody::Detail(detail)
            } else {
                PanelBody::List(list)
            },
            wide,
            width: None,
            resize: None,
        }),
        status,
        toasts: vec![Toast {
            id: "spawn".to_owned(),
            tone: Tone::Error,
            title: "new agent rev: name taken".to_owned(),
            body: Some("an agent named rev already runs on hub".to_owned()),
            actions: vec![Action::new("dismiss", "Dismiss", kit(page))],
        }],
        modal: (page == "modal").then(|| Modal {
            id: "confirm".to_owned(),
            title: "Clean up rmuxai-lead?".to_owned(),
            blocks: vec![Block::Text {
                title: None,
                body: "Its terminal closes and its session ends. Its transcript stays.".to_owned(),
                mono: false,
            }],
            actions: vec![
                Action::new("cancel", "Cancel", kit("list")),
                Action::new("cleanup", "Clean up", kit("list"))
                    .tone(Tone::Error)
                    .primary(),
            ],
            dismiss: kit("list"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_gallery_page_has_a_panel_and_only_the_detail_page_is_wide() {
        for page in ["list", "detail", "modal"] {
            let shell = gallery(page);
            let panel = shell.panel.expect("a panel");
            assert_eq!(panel.wide, page == "detail");
            assert_eq!(shell.modal.is_some(), page == "modal");
        }
    }
}
