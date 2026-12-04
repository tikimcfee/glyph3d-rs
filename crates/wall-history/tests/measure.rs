//! Measurements, run by hand: `cargo test --release -p wall-history --test
//! measure -- --ignored --nocapture`. A 200-terminal wall, 20 groups.

use std::time::Instant;

use wall_core::wall::{TerminalAppeared, Wall, WallOptions};
use wall_history::LinearHistory;

fn big_wall(history: bool) -> Wall {
    let mut wall = Wall::in_memory(WallOptions::default());
    for i in 0..200 {
        wall.terminal_appeared(TerminalAppeared::adopted(format!("t{i}"), 80, 24));
        wall.run(format!("wall.rename t{i} terminal-number-{i}").as_str());
    }
    for g in 0..20 {
        let ids: Vec<String> = (0..10).map(|k| format!("t{}", g * 10 + k)).collect();
        wall.run(format!("wall.group {}", ids.join(" ")).as_str());
    }
    if history {
        wall.set_history(Box::new(LinearHistory::new()));
    }
    wall
}

#[test]
#[ignore = "a measurement, run by hand"]
fn measure_projection_cost_and_step_size() {
    const N: u32 = 2000;
    for history in [false, true] {
        let mut wall = big_wall(history);
        let t0 = Instant::now();
        for _ in 0..N {
            wall.run("wall.snap");
        }
        let per_read = t0.elapsed() / N;
        let t0 = Instant::now();
        for i in 0..N {
            wall.run(format!("terminal.move t{} {} 0", i % 200, i).as_str());
        }
        let per_move = t0.elapsed() / N;
        println!("history={history}: read-only verb {per_read:?}, move verb {per_move:?}");
    }
    let wall = big_wall(false);
    let json = serde_json::to_vec(&wall.store().groups()).unwrap().len();
    println!("groups json {json} B");
}

#[test]
#[ignore = "a measurement, run by hand"]
fn measure_snapshot_bytes() {
    use wall_core::history::{LayoutProjection, TermLayout};
    let wall = big_wall(false);
    let mut p = LayoutProjection::default();
    for i in 0..200 {
        p.terminals.insert(
            format!("t{i}"),
            TermLayout {
                x: 1.5,
                y: -2.5,
                cols: 80,
                rows: 24,
                name: Some(format!("terminal-number-{i}")),
                hidden: false,
            },
        );
    }
    p.groups = wall.store().groups().clone();
    let heap: usize = p
        .terminals
        .iter()
        .map(|(k, t)| {
            k.capacity()
                + t.name.as_ref().map_or(0, String::capacity)
                + std::mem::size_of::<TermLayout>()
                + 48
        })
        .sum();
    let groups_json = serde_json::to_vec(&p.groups).unwrap().len();
    println!(
        "one snapshot: ~{} B terminals (heap+nodes) + ~{groups_json} B groups (as JSON, about its heap); 500 steps share neighbours' snapshots, so ~{} KB at most",
        heap,
        (heap + groups_json) * 501 / 1024
    );
}
