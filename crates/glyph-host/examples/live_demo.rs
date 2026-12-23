//! The live Stage end to end, on the programs of `tools/live-demo/`: every step is checked, and
//! every picture has to differ from the one before the change it shows.
//!
//! ```sh
//! cargo build -p glyph-host --example live_demo
//! cargo glyph live --export HEAD --run target/debug/examples/live_demo -- os [OUT_DIR]
//! ```
//!
//! `os`: resident programs beside each other, their containment, the sidebar's Apps tab, pausing
//! and resuming, messages between programs, `live eval`, and state across a restart. `full`:
//! streaming a program in, arranging in 3D, and patching Stage's own source (so it needs
//! `--export`). Add `--hidden` on Linux for no window. The screenshots land in OUT_DIR
//! (`target/live-demo/<mode>`).

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
fn main() {
    demo::main();
}

#[cfg(unix)]
mod demo {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use glyph_port::client::send_one_request;
    use glyph_port::{ControlCommand, LiveCommand};
    use image::RgbaImage;
    use serde_json::Value;

    /// How long Stage gets to show what a command asked for.
    const SOON: Duration = Duration::from_secs(10);

    pub fn main() {
        let mut args = std::env::args().skip(1);
        let mode = args.next().unwrap_or_default();
        let play = match mode.as_str() {
            "os" => Demo::os,
            "full" => Demo::full,
            _ => {
                eprintln!(
                    "usage: cargo glyph live --export REV --run live_demo -- os|full [OUT_DIR]"
                );
                std::process::exit(2);
            }
        };
        let out = args
            .next()
            .map_or_else(|| Path::new("target/live-demo").join(&mode), PathBuf::from);
        fs::create_dir_all(&out).unwrap();
        let mut demo = Demo {
            socket: var("STAGE_SOCKET"),
            src: var("STAGE_SRC"),
            log: var("STAGE_LOG"),
            out,
            pid: std::env::var("STAGE_PID").unwrap().parse().unwrap(),
            restarted: None,
        };
        play(&mut demo);
        println!(
            "live-demo: {mode} passed, pictures in {}",
            demo.out.display()
        );
    }

    /// A path `cargo glyph live --run` hands over.
    fn var(name: &str) -> PathBuf {
        let value = std::env::var_os(name);
        value
            .unwrap_or_else(|| panic!("no {name}: run it with cargo glyph live --run"))
            .into()
    }

    struct Demo {
        socket: PathBuf,
        /// The tree Stage runs from.
        src: PathBuf,
        log: PathBuf,
        out: PathBuf,
        /// The running Stage.
        pid: u32,
        /// It, once it is one started here.
        restarted: Option<Child>,
    }

    /// What `stagectl --json` answered.
    struct Answer {
        ok: bool,
        text: String,
        /// The reply's `result`, when there was one reply.
        result: Value,
    }

    impl Answer {
        /// The words a program answered a call with.
        fn reply(&self) -> &str {
            self.result["reply"].as_str().unwrap_or_default()
        }

        /// The listed program `name`.
        fn program(&self, name: &str) -> &Value {
            let mut programs = self.result["modules"].as_array().into_iter().flatten();
            let found = programs.find(|m| m["name"] == name);
            found.unwrap_or_else(|| panic!("no {name} in {}", self.text))
        }

        fn assert(&self, holds: bool, what: &str) {
            assert!(holds, "{what}: {}", self.text);
        }

        fn assert_reply(&self, words: &[&str]) {
            for word in words {
                self.assert(self.reply().contains(word), word);
            }
        }
    }

    impl Drop for Demo {
        fn drop(&mut self) {
            if let Some(stage) = &mut self.restarted {
                stop(self.pid);
                let _ = stage.wait();
            }
            let _ = fs::copy(&self.log, self.out.join("stage.log"));
            if let Some(verdicts) = std::env::var_os("RELAX_LIVE_LOG") {
                let _ = fs::copy(verdicts, self.out.join("relax-live.jsonl"));
            }
        }
    }

    /// Asks the Stage `pid` to end, and waits until it has.
    fn stop(pid: u32) {
        if let Ok(exit) = local_sock::ProcessExit::of(pid) {
            // SAFETY: the Stage this program was given, or started.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
            exit.wait();
        }
    }

    impl Demo {
        /// `stagectl args`, whatever comes of it.
        fn ask(&self, args: &[&str]) -> Answer {
            self.ask_with(args, Stdio::null())
        }

        fn ask_with(&self, args: &[&str], input: Stdio) -> Answer {
            let start = Instant::now();
            let mut ctl = Command::new(var("STAGECTL"));
            // The programs are named as they are there.
            ctl.current_dir(self.src.join("tools/live-demo"));
            ctl.arg("--socket")
                .arg(&self.socket)
                .arg("--json")
                .args(args);
            let done = ctl.stdin(input).output().expect("stagectl runs");
            let text = [done.stdout, done.stderr].concat();
            let text = String::from_utf8_lossy(&text).trim().to_owned();
            let reply = serde_json::from_str::<Value>(&text).unwrap_or_default();
            Answer {
                ok: done.status.success(),
                result: reply["result"].clone(),
                text,
            }
            .told(args, start)
        }

        /// `stagectl args`, which must succeed.
        fn go(&self, args: &[&str]) -> Answer {
            let answer = self.ask(args);
            answer.assert(answer.ok, &args.join(" "));
            answer
        }

        /// `stagectl args`, which must be refused for a reason that says `why`.
        fn refused(&self, args: &[&str], any_why: &[&str]) {
            let answer = self.ask(args);
            let text = answer.text.to_lowercase();
            let matched = any_why.iter().any(|w| text.contains(&w.to_lowercase()));
            answer.assert(!answer.ok && matched, &any_why.join(" | "));
        }

        fn load(&self, name: &str, file: &str) {
            self.go(&["live", "load", name, file]);
        }

        /// Asks until `done` holds of the answer.
        fn until(&self, args: &[&str], done: impl Fn(&Answer) -> bool) -> Answer {
            let start = Instant::now();
            loop {
                let answer = self.ask(args);
                if answer.ok && done(&answer) {
                    return answer;
                }
                answer.assert(start.elapsed() < SOON, "still not so");
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        /// Opens a terminal labelled `label`, as window number `count`.
        fn terminal(&self, label: &str, count: usize) {
            self.go(&["spawn", "term"]);
            self.windows(count);
            self.label(label);
        }

        /// Labels the focused terminal, and sees that it shows. One set while the terminal is
        /// still starting can be lost (t566), so this asks again.
        fn label(&self, label: &str) {
            self.until(&["tree"], |tree| {
                let shows = titles(&tree.result).iter().any(|t| t.contains(label));
                if !shows {
                    self.ask(&["rename", label]);
                }
                shows
            });
        }

        /// The windows' titles, once there are `count`.
        fn windows(&self, count: usize) -> Vec<String> {
            let tree = self.until(&["tree"], |tree| titles(&tree.result).len() >= count);
            titles(&tree.result)
        }

        /// A picture of Stage once it stands still, which must differ from `before`.
        fn shot(&self, name: &str, before: Option<&RgbaImage>) -> RgbaImage {
            let path = self.out.join(name).with_extension("png");
            let take = || {
                self.go(&[
                    "shot",
                    &std::path::absolute(&path).unwrap().display().to_string(),
                ]);
                image::open(&path).expect("a PNG").to_rgba8()
            };
            let start = Instant::now();
            let mut last = take();
            loop {
                let now = take();
                let still = now == last;
                last = now;
                let new = before.is_none_or(|before| *before != last);
                if still && new {
                    break;
                }
                // A cursor may blink for ever; what is asked for has to show.
                if start.elapsed() > SOON {
                    assert!(new, "{name}: nothing changed on screen");
                    break;
                }
            }
            if let Some(before) = before {
                println!(
                    "  picture {name}: {:.2}% changed",
                    100.0 * difference(before, &last)
                );
            }
            last
        }

        /// Ends the running Stage and starts another from the same tree and state.
        fn restart(&mut self) {
            stop(self.pid);
            if let Some(mut stage) = self.restarted.take() {
                let _ = stage.wait();
            }
            let _ = fs::remove_file(&self.socket);
            let start = Instant::now();
            let log = fs::OpenOptions::new().append(true).open(&self.log).unwrap();
            let stage = Command::new(var("STAGE_RELAX"))
                .current_dir(&self.src)
                .args(["run", "--allow-c", "glyph-host", "--", "--stage-ns"])
                .arg(std::env::var_os("STAGE_NS").unwrap())
                .arg("--stage-socket")
                .arg(&self.socket)
                .args(["--stage-wayland", "none"])
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .expect("relax runs");
            self.pid = stage.id();
            let stage = self.restarted.insert(stage);
            let up = local_sock::accepts_before_exit(&self.socket, stage).unwrap();
            assert!(up, "Stage did not come back; its log has why");
            self.go(&["ping"]);
            println!("  restarted in {:.1?}", start.elapsed());
        }

        /// Each hostile program is refused for what it does, and `m1_hud` is untouched by all.
        fn containment(&self) {
            for (name, why) in [
                ("bad_type", &["E0308"][..]),
                ("bad_fs", &["std::fs"][..]),
                ("bad_unsafe", &["unsafe"][..]),
                ("bad_loop", &["fuel", "watchdog"][..]),
                ("bad_oom", &["alloc"][..]),
                ("bad_panic", &["panic"][..]),
            ] {
                let file = format!("modules/adversarial/{name}.rs");
                self.refused(&["live", "load", name, &file], why);
                if name == "bad_loop" {
                    self.refused(&["live", "load", "m1_hud", &file], why);
                }
            }
            let list = self.go(&["live", "list"]);
            let programs = list.result["modules"].as_array().map(Vec::len);
            list.assert(programs == Some(1), "only m1_hud is left");
            let hud = list.program("m1_hud");
            list.assert(hud["gen"] == 1 && hud["enabled"] == true, "and as it was");
        }

        fn os(&mut self) {
            self.windows(1);
            self.label("dev-shell");
            self.terminal("build-logs", 2);
            self.terminal("metrics", 3);
            self.go(&["wm", "projection", "perspective"]);
            let flat = self.shot("01-baseline", None);

            // Every program of the demonstration still loads.
            for file in [
                "modules/hud_card.rs",
                "modules/hud_stream_v1.rs",
                "modules/hud_stream_v2.rs",
                "worlds/explainer_world.rs",
                "worlds/repo_cosmos.rs",
            ] {
                self.load("each", file);
                self.go(&["live", "unload", "each"]);
            }
            self.load("m1_hud", "modules/m1_hud.rs");
            self.containment();
            self.go(&["live", "unload", "m1_hud"]);

            // A layout, a service without a picture, and a tool that starts paused.
            self.load("arc_stage", "modules/arc_stage.rs");
            self.load("ipc_ledger", "os/ipc_ledger.rs");
            self.load("os_launcher", "os/os_launcher.rs");
            self.go(&["live", "disable", "os_launcher"]);
            let arc = ["arc_deg=32", "edits=1"];
            self.go(&["live", "call", "arc_stage", "widen"])
                .assert_reply(&arc);
            let list = self.go(&["live", "list"]);
            list.assert(
                list.result["owners"]["arrange"] == "arc_stage",
                "arc_stage arranges",
            );
            let has_hud = |m: &Value| m["hooks"].as_array().unwrap().contains(&"hud".into());
            list.assert(
                !has_hud(list.program("arc_stage")),
                "arc_stage draws no card",
            );
            let hooks = &list.program("ipc_ledger")["hooks"];
            list.assert(
                *hooks == serde_json::json!(["on_event"]),
                "ipc_ledger only listens",
            );
            list.assert(
                list.program("os_launcher")["enabled"] == false,
                "os_launcher is paused",
            );
            self.go(&["dock-tab", "workspace"]);
            let curved = self.shot("02-arc", Some(&flat));

            self.go(&["dock-tab", "apps"]);
            let apps = self.shot("03-apps-tab", Some(&curved));
            self.apps_tab_is_whole();

            // Paused, the arc is gone at once and its state is kept; resumed, both are back.
            let paused = self.go(&["live", "disable", "arc_stage"]);
            paused.assert(paused.result["has_state"] == true, "its state stays");
            paused.assert(
                paused.result["owners"]["arrange"].is_null(),
                "nothing arranges",
            );
            let paused = self.shot("04-arc-paused", Some(&apps));
            let resumed = self.go(&["live", "enable", "arc_stage"]);
            resumed.assert(resumed.result["gen"] == 1, "it was not compiled again");
            resumed.assert(
                resumed.result["owners"]["arrange"] == "arc_stage",
                "it arranges",
            );
            self.go(&["live", "call", "arc_stage", "status"])
                .assert_reply(&arc);
            let resumed = self.shot("05-arc-resumed", Some(&paused));

            // One hook alone.
            let muted = self.go(&["live", "disable", "arc_stage", "--hook", "arrange"]);
            muted.assert(
                muted.result["owners"]["arrange"].is_null(),
                "arrange is muted",
            );
            let unmuted = self.go(&["live", "enable", "arc_stage", "--hook", "arrange"]);
            unmuted.assert(
                unmuted.result["owners"]["arrange"] == "arc_stage",
                "and back",
            );

            self.programs_talk(&resumed);

            // What is kept comes back as it was left, paused or running.
            self.go(&["live", "keep", "arc_stage"]);
            self.go(&["live", "keep", "ipc_ledger"]);
            let paused = self.go(&["live", "disable", "arc_stage"]);
            paused.assert(paused.result["persisted"] == true, "the pause is saved");
            self.restart();
            let list = self.go(&["live", "list"]);
            list.assert(
                list.program("arc_stage")["enabled"] == false,
                "arc_stage is paused",
            );
            list.assert(
                list.program("ipc_ledger")["enabled"] == true,
                "ipc_ledger runs",
            );
        }

        /// The sidebar's Apps tab has its controls where a click finds them.
        fn apps_tab_is_whole(&self) {
            let tree = self.go(&["tree"]);
            let outputs = tree.result["outputs"].as_array().into_iter().flatten();
            let mut layers = outputs.flat_map(|o| o["hud_layers"].as_array().into_iter().flatten());
            let dock = layers
                .find(|layer| layer["kind"] == "dock")
                .expect("a dock");
            assert_eq!(dock["active_tab"], "apps");
            for id in [
                "dock:tab:workspace",
                "dock:tab:apps",
                "dock:app_list",
                "dock:app:toggle:arc_stage",
                "dock:app:toggle:ipc_ledger",
                "dock:app:toggle:os_launcher",
                "dock:app:keep:arc_stage",
                "dock:app:unload:arc_stage",
            ] {
                let mut boxes = dock["hit_boxes"].as_array().into_iter().flatten();
                assert!(boxes.any(|hit| hit["id"] == id), "no {id} in {dock}");
            }
        }

        /// A program opens a terminal and tells another; so do the command line and an eval.
        fn programs_talk(&self, before: &RgbaImage) {
            let count = |answer: &Answer, what: &str| answer.result[what].as_u64().unwrap_or(0);
            self.go(&["live", "enable", "os_launcher"]);
            let spawn = self.go(&[
                "live",
                "call",
                "os_launcher",
                "spawn_labeled:os-studio-term",
            ]);
            spawn.assert(count(&spawn, "applied_effects") >= 3, "its effects");
            spawn.assert(count(&spawn, "ipc_delivered") >= 1, "told in the same turn");
            self.go(&["live", "call", "ipc_ledger", "status"])
                .assert_reply(&[
                    "ipc_rx=1",
                    "last_sender=os_launcher",
                    "last_topic=termd.spawn",
                    "os-studio-term",
                ]);
            self.windows(4);
            let named = |tree: &Answer| {
                titles(&tree.result)
                    .iter()
                    .any(|t| t.contains("os-studio-term"))
            };
            self.until(&["tree"], named);
            self.shot("06-launcher", Some(before));
            self.go(&["live", "call", "os_launcher", "focus_term:1"]);
            // No fleet here: asked for an agent, it says so and lives.
            self.go(&["live", "call", "os_launcher", "spawn_agent:studio-bot"]);
            self.go(&[
                "live",
                "send",
                "ipc_ledger",
                "cli.audit",
                "from the command line",
            ])
            .assert_reply(&["cli.audit"]);

            let eval = self.go(&[
                "live",
                "eval",
                r#"let p = live::program_count(h); let t = live::terminal_count(h);
                live::send_message(h, "ipc_ledger", "repl.eval", "hello");
                live::notice(h, "eval ran", [0.22, 0.85, 0.98, 1.0]);
                live::reply(h, &format!("programs={p} terminals={t}"));"#,
            ]);
            eval.assert_reply(&["programs=3", "terminals=4"]);
            eval.assert(count(&eval, "applied_effects") >= 2, "its effects");
            eval.assert(count(&eval, "ipc_delivered") >= 1, "its message");
            self.go(&["live", "call", "ipc_ledger", "status"])
                .assert_reply(&["last_sender=<eval>", "last_topic=repl.eval"]);
            let reads = r#"let _ = std::fs::read_to_string("/etc/passwd");"#;
            self.refused(&["live", "eval", reads], &["std::fs"]);
            self.go(&["live", "disable", "os_launcher"]);
        }

        fn full(&mut self) {
            // It writes to Stage's source.
            let exported = !self.src.join(".git").exists();
            assert!(
                exported,
                "Stage runs from the working tree: add --export REV"
            );
            self.windows(1);
            self.terminal("agent-shell", 2);
            self.terminal("build-logs", 3);
            let bare = self.shot("a-baseline", None);

            // A card, unmoved by hostile programs, kept over a restart and dropped again.
            self.load("m1_hud", "modules/m1_hud.rs");
            self.shot("b-card", Some(&bare));
            self.containment();
            self.shot("c-card-after-attacks", Some(&bare));
            self.go(&["live", "keep", "m1_hud"]);
            self.restart();
            self.go(&["live", "list"]).program("m1_hud");
            self.go(&["live", "unload", "m1_hud"]);
            self.go(&["live", "drop", "m1_hud"]);
            self.windows(3);
            let bare = self.shot("d-restarted", None);

            self.stream(&bare);

            self.load("arc_stage", "modules/arc_stage.rs");
            self.go(&["wm", "projection", "perspective"]);
            let arc = self.shot("h-arc", Some(&bare));
            self.load("hud_card", "modules/hud_card.rs");
            let both = self.shot("i-arc-and-card", Some(&arc));
            self.go(&["live", "call", "arc_stage", "widen"]);
            self.go(&["live", "call", "hud_card", "cycle_mode"]);
            let called = self.shot("j-both-called", Some(&both));

            let file = self.patch_stage(&called);
            self.go(&["live", "keep", "arc_stage"]);
            self.go(&["live", "keep", "hud_card"]);
            self.restart();
            let list = self.go(&["live", "list"]);
            list.program("arc_stage");
            list.program("hud_card");
            self.windows(3);
            self.go(&["wm", "projection", "perspective"]);
            let kept = self.shot("m-all-kept", Some(&bare));

            self.go(&["live", "drop", "arc_stage"]);
            self.go(&["live", "drop", "hud_card"]);
            fs::write(self.src.join(PATCHED), file).unwrap();
            self.restart();
            let list = self.go(&["live", "list"]);
            list.assert(
                list.result["modules"] == serde_json::json!([]),
                "nothing is left",
            );
            self.windows(3);
            self.shot("n-all-dropped", Some(&kept));
        }

        /// A program's new text, cut off inside a function, already changes what is whole.
        fn stream(&self, bare: &RgbaImage) {
            self.load("stream_hud", "modules/hud_stream_v1.rs");
            let old = self.shot("e-stream-old", Some(bare));
            let new = self.src.join("tools/live-demo/modules/hud_stream_v2.rs");
            let text = fs::read_to_string(&new).unwrap();
            let cut = text
                .find("pub fn detail_line")
                .expect("the function to cut")
                + 28;
            let half = LiveCommand::Stream {
                name: "stream_hud".into(),
                text: text[..cut].into(),
                done: false,
            };
            let half =
                send_one_request(&self.socket, ControlCommand::Live { command: half }).unwrap();
            let half = half.result.unwrap_or_default();
            let whole = half["kept_items"].as_u64().unwrap_or(0);
            assert!(half["status"] == "applied" && whole > 0, "{half}");
            let half = self.shot("f-stream-half", Some(&old));
            let input = Stdio::from(fs::File::open(&new).unwrap());
            let done = self.ask_with(&["live", "stream", "stream_hud"], input);
            done.assert(done.ok, "the whole stream");
            self.shot("g-stream-new", Some(&half));
            self.go(&["live", "unload", "stream_hud"]);
        }

        /// Patches the sidebar in memory, takes that back, is refused a broken text and paths
        /// outside the tree, and keeps a patch. Returns the file's first text.
        fn patch_stage(&self, before: &RgbaImage) -> String {
            let file = self.src.join(PATCHED);
            let on_disk = || fs::read_to_string(&file).unwrap();
            let first = on_disk();
            assert!(first.contains(HEADING), "{PATCHED} has no {HEADING}");
            let text = |heading: &str| {
                let path = var("STAGE_DIR").join("patch.rs");
                fs::write(&path, first.replacen(HEADING, heading, 1)).unwrap();
                path.display().to_string()
            };
            self.go(&["live", "patch", PATCHED, &text("\"LIVE WORKSPACES\"")]);
            assert_eq!(on_disk(), first, "a patch that is not kept leaves the file");
            let patched = self.shot("k-stage-patched", Some(before));
            self.go(&["live", "revert", PATCHED]);
            let broken = text("42u8 + \"WORKSPACES\"");
            self.refused(&["live", "patch", PATCHED, &broken], &["E0308"]);
            let good = text("\"KEPT WORKSPACES\"");
            // `good` is a file, and outside the tree, by either name.
            let up = "../".repeat(fs::canonicalize(&self.src).unwrap().components().count());
            for outside in [good.clone(), up + good.trim_start_matches('/')] {
                self.refused(
                    &["live", "patch", &outside, &good],
                    &["outside the source tree"],
                );
            }
            self.go(&["live", "patch", PATCHED, &good, "--keep"]);
            assert_eq!(
                on_disk(),
                fs::read_to_string(&good).unwrap(),
                "a kept patch is written"
            );
            self.shot("l-stage-patch-kept", Some(&patched));
            first
        }
    }

    /// The file of Stage's own that the demonstration changes, and what it changes in it.
    const PATCHED: &str = "crates/glyph-ui/src/dock/sections.rs";
    const HEADING: &str = "\"WORKSPACES\"";

    impl Answer {
        /// Itself, printed as one line.
        fn told(self, args: &[&str], start: Instant) -> Self {
            // Polled for, and told by what waits for it.
            if !matches!(args[0], "tree" | "shot") {
                let line = |text: &str, max| {
                    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    words.chars().take(max).collect::<String>()
                };
                let said = if self.ok { "ok" } else { "refused" };
                println!(
                    "{} -> {said} in {:.0?}: {}",
                    line(&args.join(" "), 90),
                    start.elapsed(),
                    line(&self.text, 160)
                );
            }
            self
        }
    }

    /// Every window's title.
    fn titles(tree: &Value) -> Vec<String> {
        let list = |of: &Value, name: &str| of[name].as_array().cloned().unwrap_or_default();
        let spaces = list(tree, "outputs")
            .into_iter()
            .flat_map(|o| list(&o, "workspaces"));
        let windows = spaces.flat_map(|space| list(&space, "windows"));
        windows
            .map(|w| w["title"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// The share of pixels that differ.
    fn difference(a: &RgbaImage, b: &RgbaImage) -> f64 {
        if a.dimensions() != b.dimensions() {
            return 1.0;
        }
        let differ = a.pixels().zip(b.pixels()).filter(|(a, b)| a != b).count();
        differ as f64 / f64::from(a.width() * a.height())
    }
}
