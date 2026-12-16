//! Navigation and page state against the core's fixture: no window, no GPU.

use crate::nav::{Key, Outcome};
use crate::pages::{Item, Row, Tab};
use crate::{draw, App};

fn selected_item(app: &App) -> Option<Item> {
    let rows = app.rows();
    app.nav.selected(&rows).and_then(|i| rows[i].item())
}

#[test]
fn number_keys_pick_pages_and_each_page_keeps_its_cursor() {
    let mut app = App::fixture();
    assert_eq!(app.nav.tab(), Tab::Agents);
    app.key(Key::Down);
    app.key(Key::Down);
    let agent = selected_item(&app);
    app.key(Key::Char('2'));
    assert_eq!(app.nav.tab(), Tab::Tasks);
    assert!(matches!(selected_item(&app), Some(Item::Task(_))));
    app.key(Key::Char('5'));
    assert_eq!(app.nav.tab(), Tab::Sessions);
    app.key(Key::Char('1'));
    assert_eq!(selected_item(&app), agent);
}

#[test]
fn the_cursor_skips_headings_and_stops_at_the_ends() {
    let mut app = App::fixture();
    let rows = app.rows();
    assert!(
        matches!(rows[0], Row::Heading { .. }),
        "agents start with a host heading"
    );
    // The first selectable row is chosen even though the cursor starts on a heading.
    assert!(selected_item(&app).is_some());
    app.key(Key::Up);
    let top = app.nav.selected(&rows);
    assert_eq!(top, rows.iter().position(|r| r.item().is_some()));
    app.key(Key::End);
    let last = rows.iter().rposition(|r| r.item().is_some());
    assert_eq!(app.nav.selected(&rows), last);
    app.key(Key::Down);
    assert_eq!(app.nav.selected(&rows), last);
    for _ in 0..rows.len() {
        app.key(Key::Up);
        let i = app.nav.selected(&rows).unwrap();
        assert!(rows[i].item().is_some());
    }
}

#[test]
fn search_narrows_rows_and_escape_clears_it() {
    let mut app = App::fixture();
    let all = app.rows().len();
    for k in [
        Key::Char('/'),
        Key::Char('w'),
        Key::Char('a'),
        Key::Char('i'),
        Key::Char('t'),
    ] {
        app.key(k);
    }
    assert!(app.nav.searching);
    let some = app.rows();
    assert!(
        !some.is_empty() && some.len() < all,
        "{} of {all}",
        some.len()
    );
    // Typing goes to the field, not to page keys.
    app.key(Key::Char('1'));
    assert_eq!(app.nav.filter.text, "wait1");
    app.key(Key::Backspace);
    app.key(Key::Enter);
    assert!(!app.nav.searching);
    assert_eq!(app.nav.filter.text, "wait");
    app.key(Key::Escape);
    assert_eq!(app.nav.filter.text, "");
    assert_eq!(app.rows().len(), all);
}

#[test]
fn the_host_filter_cycles_through_every_host_and_back_to_all() {
    let mut app = App::fixture();
    let hosts: Vec<String> = app
        .model
        .view
        .hosts
        .iter()
        .map(|h| h.host.clone())
        .collect();
    assert!(hosts.len() > 1);
    for h in &hosts {
        app.key(Key::Char('h'));
        assert_eq!(app.nav.filter.host.as_ref(), Some(h));
        for row in app.rows() {
            if let Some(Item::Agent { host, .. }) = row.item() {
                assert_eq!(&app.model.view.hosts[host].host, h);
            }
        }
    }
    app.key(Key::Char('h'));
    assert_eq!(app.nav.filter.host, None);
}

#[test]
fn approving_asks_first_and_only_for_an_agent_waiting_for_a_person() {
    let mut app = App::fixture();
    // An agent that isn't waiting: no confirmation, a note why.
    let rows = app.rows();
    let idle = rows.iter().position(|r| match r.item() {
        Some(Item::Agent { host, agent }) => !crate::nav::is_waiting(&app.model.view, host, agent),
        _ => false,
    });
    app.nav.select_row(&rows, idle.unwrap());
    app.key(Key::Char('a'));
    assert!(app.nav.confirm.is_none());
    assert!(app.nav.status.contains("waiting"));

    let waiting = rows.iter().position(|r| match r.item() {
        Some(Item::Agent { host, agent }) => crate::nav::is_waiting(&app.model.view, host, agent),
        _ => false,
    });
    app.nav
        .select_row(&rows, waiting.expect("the fixture has a waiting agent"));
    app.key(Key::Char('d'));
    let c = app.nav.confirm.clone().expect("deny asks first");
    assert!(c.question.starts_with("Deny "));
    assert!(
        c.command.line().starts_with("agent deny "),
        "{}",
        c.command.line()
    );
    // Escape cancels without running anything.
    app.key(Key::Escape);
    assert!(app.nav.confirm.is_none());
    assert!(app.nav.status.contains("nothing was sent"));
    // Enter never opens or confirms an answer; `a` opens it, only `y` confirms.
    app.key(Key::Enter);
    assert!(app.nav.confirm.is_none());
    app.key(Key::Char('a'));
    let rows = app.rows();
    for k in [Key::Enter, Key::Char('a'), Key::Char(' ')] {
        assert_eq!(app.nav.key(k, &rows, &app.model.view), Outcome::Same);
    }
    assert!(!Key::Enter.repeats() && !Key::Char('y').repeats() && Key::Down.repeats());
    let out = app.nav.key(Key::Char('y'), &rows, &app.model.view);
    assert!(matches!(out, Outcome::Run(c) if c.line().starts_with("agent approve ")));
}

#[test]
fn a_prompt_that_changes_under_the_dialog_closes_it_and_sends_nothing() {
    let mut app = App::fixture();
    let rows = app.rows();
    let waiting = rows
        .iter()
        .position(|r| match r.item() {
            Some(Item::Agent { host, agent }) => {
                crate::nav::is_waiting(&app.model.view, host, agent)
            }
            _ => false,
        })
        .unwrap();
    let Some(Item::Agent { host, agent }) = rows[waiting].item() else {
        unreachable!()
    };
    app.nav.select_row(&rows, waiting);
    app.key(Key::Char('a'));
    assert!(app.nav.confirm.is_some());
    // The agent moved on to another prompt before the person confirmed.
    app.model.view.hosts[host].agents[agent].detail = "permission: Bash: something else".into();
    let rows = app.rows();
    assert_eq!(
        app.nav.key(Key::Char('y'), &rows, &app.model.view),
        Outcome::Redraw
    );
    assert!(app.nav.confirm.is_none());
    assert_eq!(app.nav.status, crate::nav::PROMPT_CHANGED);
    // The same check runs on every sync, before any key.
    app.key(Key::Char('a'));
    app.model.view.hosts[host].agents[agent].status = "processing".into();
    app.nav.check_prompt(&app.model.view);
    assert!(app.nav.confirm.is_none());
}

#[test]
fn the_selection_follows_its_agent_when_one_above_it_goes() {
    let mut app = App::fixture();
    app.key(Key::End);
    let before = selected_item(&app);
    let Some(Item::Agent { host, agent }) = before else {
        panic!("an agent")
    };
    let name = app.model.view.hosts[host].agents[agent].name.clone();
    // The first agent of the first host is cleaned up.
    let now = app.model.read_at.unwrap();
    let mut view = app.model.view.clone();
    view.hosts[0].agents.remove(0);
    app.model.set_view(view, now);
    let Some(Item::Agent { host, agent }) = selected_item(&app) else {
        panic!("an agent")
    };
    assert_eq!(app.model.view.hosts[host].agents[agent].name, name);
}

#[test]
fn q_quits_but_not_while_typing_a_filter() {
    let mut app = App::fixture();
    app.key(Key::Char('/'));
    assert!(!app.key(Key::Char('q')));
    app.key(Key::Enter);
    assert!(app.key(Key::Char('q')));
}

#[test]
fn clicks_pick_pages_rows_and_answer_the_confirmation() {
    let mut app = App::fixture();
    app.click("tab:2");
    assert_eq!(app.nav.tab(), Tab::Friction);
    let rows = app.rows();
    let last = rows.iter().rposition(|r| r.item().is_some()).unwrap();
    app.click(&format!("item:{}", rows[last].id().unwrap()));
    assert_eq!(app.nav.selected(&rows), Some(last));
    app.click("host");
    assert!(app.nav.filter.host.is_some());
}

#[test]
fn every_page_draws_rows_and_a_detail_and_keeps_the_selection_in_view() {
    let mut app = App::fixture();
    for tab in Tab::ALL {
        app.nav.select_tab(tab);
        assert!(!app.rows().is_empty(), "{tab:?} has rows");
        app.key(Key::End);
        let dl = app.draw((1600.0, 1000.0), 0.6);
        let rows = app.rows();
        let sel = app.nav.selected(&rows).unwrap();
        assert!(
            dl.hit_boxes
                .iter()
                .any(|h| rows[sel].id().is_none_or(|id| h.id == format!("item:{id}"))),
            "{tab:?}: the selected row {sel} is drawn"
        );
    }
    assert_eq!(draw::first_row(0, 100, 20), 0);
    assert_eq!(draw::first_row(99, 100, 20), 80);
    assert_eq!(draw::first_row(5, 3, 20), 0);
}

#[test]
fn wide_windows_put_the_detail_beside_the_list_and_narrow_ones_under_it() {
    let wide = draw::Layout::new((1600.0, 1000.0), true);
    let [lx, ly, lw, _] = wide.list;
    let d = wide.detail.unwrap();
    assert!(d[0] >= lx + lw && d[1] == ly, "beside: {wide:?}");
    assert!(d[0] + d[2] <= 1600.0);

    let narrow = draw::Layout::new((720.0, 960.0), true);
    assert!(narrow.rail_w < wide.rail_w);
    let [_, ly, _, lh] = narrow.list;
    let d = narrow.detail.unwrap();
    assert!(d[1] >= ly + lh && d[1] + d[3] <= 960.0, "under: {narrow:?}");

    let usage = draw::Layout::new((1600.0, 1000.0), false);
    assert!(usage.detail.is_none() && usage.list[2] > wide.list[2]);
}

#[test]
fn narrow_lists_drop_whole_columns_least_important_first() {
    assert_eq!(draw::fitting_columns(Tab::Agents, 200), vec![0, 1, 2, 3, 4]);
    // Too narrow for tokens: it goes first, then context, then model.
    assert_eq!(draw::fitting_columns(Tab::Agents, 80), vec![0, 1, 2, 3]);
    assert_eq!(draw::fitting_columns(Tab::Agents, 70), vec![0, 1, 2]);
    assert_eq!(draw::fitting_columns(Tab::Agents, 50), vec![0, 1]);
    // The flexible last column always keeps at least 12 characters, or nothing more drops.
    assert_eq!(draw::fitting_columns(Tab::Tasks, 10), vec![0, 2, 4]);
}

#[test]
fn dates_read_like_the_usage_page() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-20T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let line = draw::friendly_dates("since    2026-11-20T01:00:00Z", now);
    assert!(line.starts_with("since    Nov "), "{line}");
    assert!(line.ends_with("(5h ago)"), "{line}");
    assert_eq!(draw::friendly_dates("no dates here", now), "no dates here");
}

#[test]
fn enter_opens_an_agents_terminal_or_says_plainly_why_not() {
    let mut app = App::fixture();
    let rows = app.rows();
    let view = app.model.view.clone();
    let find = |pred: &dyn Fn(&agent_manager_core::AgentRow, usize) -> bool| {
        rows.iter().position(|r| match r.item() {
            Some(Item::Agent { host, agent }) => pred(&view.hosts[host].agents[agent], host),
            _ => false,
        })
    };
    // Enter on an agent asks to open it; outside Stage the footer says why it can't.
    let live = find(&|a, h| h == 0 && a.live && a.status != "ended" && !a.session.is_empty());
    app.nav.select_row(&rows, live.expect("a live local agent"));
    assert!(!app.key(Key::Enter));
    assert!(
        app.nav.status.contains("inside Stage"),
        "{}",
        app.nav.status
    );
    assert!(app.nav.confirm.is_none(), "Enter never opens an answer");
    // An ended agent, and one on another host.
    let ended = find(&|a, _| a.status == "ended").unwrap();
    app.nav.select_row(&rows, ended);
    app.key(Key::Enter);
    assert!(app.nav.status.contains("has ended"), "{}", app.nav.status);
    let remote = find(&|_, h| h != 0).unwrap();
    app.nav.select_row(&rows, remote);
    app.key(Key::Enter);
    assert!(
        app.nav.status.contains("only this host"),
        "{}",
        app.nav.status
    );
    // The group and terminal come from the agent's record.
    let Some(Item::Agent { host, agent }) = rows[live.unwrap()].item() else {
        unreachable!()
    };
    let a = &view.hosts[host].agents[agent];
    assert_eq!(
        crate::stage::terminal_of(&view, host, agent),
        Ok((a.namespace.clone(), a.session.clone()))
    );
}
