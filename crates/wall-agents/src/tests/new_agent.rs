//! Starting an agent from the wall over the bus (t118): the hosts' rosters reach the wall from
//! the opt-in `roster` slice while a menu is open, and a start becomes the bus's `spawn` op;
//! a refusal lands nowhere and says why.

use agent_wire::{RosterPickDefault, RosterView, RosterViewEntry};
use wall_core::new_agent::{AgentPlace, NewAgentRequest};

use super::*;

fn roster_rig(offer: bool) -> Rig {
    let mut hub = host_view("hub", vec![agent_row("claude-1", "idle")]);
    hub.roster = Some(RosterView {
        harnesses: vec!["claude".into(), "agy".into()],
        entries: vec![RosterViewEntry {
            key: "claude/sonnet".into(),
            harness: "claude".into(),
            model: "sonnet".into(),
            available: true,
            ..RosterViewEntry::default()
        }],
        recommended: Some(RosterPickDefault {
            key: "claude/sonnet".into(),
            harness: "claude".into(),
            model: Some("sonnet".into()),
            ..RosterPickDefault::default()
        }),
        ..RosterView::default()
    });
    let rig = Rig::with_bus("hub", view_of("hub", vec![hub]), HostFilter::All, |bus| {
        bus.offer_roster(offer);
    });
    rig.wait_up();
    rig
}

fn request(name: &str) -> NewAgentRequest {
    NewAgentRequest {
        name: name.into(),
        host: String::new(),
        harness: "claude".into(),
        model: "sonnet".into(),
        effort: String::new(),
        dir: "/src/app".into(),
        task: String::new(),
        message: "read the brief".into(),
        place: AgentPlace::At(wall_core::geom::Point::new(10.0, 20.0)),
    }
}

#[test]
fn an_open_menu_reads_the_rosters_and_a_start_asks_the_bus_to_spawn() {
    let mut rig = roster_rig(true);
    assert!(!rig.wall.starts_agents(), "nothing read yet");
    // Nothing shows the fleet; an open menu wants it, rosters and all.
    let _ = rig
        .wall
        .context_menu(30.0, 30.0, wall_core::input::Mods::default());
    rig.pump_until("the rosters", |r| r.wall.starts_agents());
    let roster = rig.wall.fleet_data().roster.clone().expect("rosters");
    let hub = roster
        .iter()
        .find(|h| h.host == "hub")
        .expect("hub's roster");
    assert_eq!(hub.harnesses, ["claude", "agy"]);
    assert_eq!(
        hub.suggested_names.get("claude").map(String::as_str),
        Some("claude-2"),
        "claude-1 is taken: rmuxai's rule suggests the next"
    );
    assert_eq!(
        hub.recommended.as_ref().map(|p| p.model.as_str()),
        Some("sonnet")
    );

    rig.agents.spawn_agent(&mut rig.wall, request("rev"));
    let asked = rig
        .bus
        .wait_requests("the spawn", |reqs| reqs.iter().any(|r| r.rpc == "spawn"));
    let spawn = asked.iter().find(|r| r.rpc == "spawn").unwrap();
    assert_eq!(spawn.payload["name"], "rev");
    assert_eq!(spawn.payload["backend"], "claude");
    assert_eq!(spawn.payload["model"], "sonnet");
    assert_eq!(spawn.payload["cwd"], "/src/app");
    assert_eq!(spawn.payload["message"], "read the brief");
    assert!(
        spawn.payload.get("host").is_none(),
        "this host: no host named"
    );
}

#[test]
fn a_refused_spawn_reaches_the_wall_and_an_older_bus_is_never_asked_for_rosters() {
    let mut rig = roster_rig(true);
    rig.bus.set_reply("spawn", Err("rev already exists".into()));
    assert!(!rig.wall.run("wall.agent.new rev harness=claude").is_err());
    // The wall's effect goes to the agents host, as the app routes it.
    for effect in rig.wall.drain_effects() {
        if let wall_core::model::WallEffect::SpawnAgent { request } = effect {
            rig.agents.spawn_agent(&mut rig.wall, request);
        }
    }
    rig.pump_until("the refusal", |r| {
        r.wall
            .notice()
            .is_some_and(|n| n.contains("rev already exists"))
    });

    // What rmuxai's own checks refuse never reaches the bus.
    let mut bad = request("rev2");
    bad.dir = "relative/dir".into();
    rig.agents.spawn_agent(&mut rig.wall, bad);
    assert!(rig
        .wall
        .notice()
        .is_some_and(|n| n.contains("new agent rev2")));
    assert_eq!(rig.bus.requests_of("spawn").len(), 1);

    let mut older = roster_rig(false);
    let _ = older
        .wall
        .context_menu(30.0, 30.0, wall_core::input::Mods::default());
    older.wait_fleet();
    assert!(!older.wall.starts_agents());
    assert!(older.bus.requests_of("view").iter().all(|r| {
        !r.payload["only"]
            .as_array()
            .is_some_and(|a| a.iter().any(|s| s == "roster"))
    }));
}
