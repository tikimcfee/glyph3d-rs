//! Real-binary integration tests for the single zero-idle `glyph-appbox` binary:
//! - `serve --exit-when-idle` exits cleanly after idle grace and unlinks its socket.
//! - `run` auto-starts `glyph-appbox serve --exit-when-idle` on cold start, delivers the request
//!   once, and `--no-autostart` refuses to spawn when stopped.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use glyph_appboxd::config::daemon_socket_path;

struct DaemonGroupGuard {
    group: String,
    child: Option<Child>,
}

impl Drop for DaemonGroupGuard {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
            .args(["--group", &self.group, "stop", "--daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(mut c) = self.child.take() {
            if c.try_wait().ok().flatten().is_none() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

#[test]
fn serve_exit_when_idle_stops_cleanly_and_removes_socket() {
    let group = format!("zi-{}", std::process::id());
    let sock = daemon_socket_path(&group).expect("socket path");
    let _ = std::fs::remove_file(&sock);

    let child = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
        .args([
            "--group",
            &group,
            "serve",
            "--exit-when-idle",
            "--idle-grace-secs",
            "1",
            "--startup-grace-secs",
            "10",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn glyph-appbox serve");
    let mut guard = DaemonGroupGuard {
        group: group.clone(),
        child: Some(child),
    };

    // Wait for daemon socket readiness via real `glyph-appbox status`.
    let ready_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
            .args(["--group", &group, "--json", "status"])
            .output()
            .expect("run status");
        assert!(out.status.success());
        let body = String::from_utf8_lossy(&out.stdout);
        if body.contains("\"pid\"") {
            break;
        }
        assert!(
            Instant::now() < ready_deadline,
            "daemon never became ready: {body}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // With zero tracked guest processes and zero relays, the daemon MUST exit cleanly after 1s grace.
    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let mut exit_status = None;
    while Instant::now() < exit_deadline {
        if let Some(st) = guard.child.as_mut().unwrap().try_wait().unwrap() {
            exit_status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let st = exit_status.expect("glyph-appbox serve --exit-when-idle did not exit cleanly");
    assert!(st.success(), "expected exit 0, got {st}");
    assert!(
        !sock.exists(),
        "daemon socket was not cleaned up on idle exit"
    );

    // `status` now reports running=false cleanly with exit 0.
    let after = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
        .args(["--group", &group, "--json", "status"])
        .output()
        .expect("run status after exit");
    assert!(after.status.success());
    let body = String::from_utf8_lossy(&after.stdout);
    assert!(
        body.contains("\"running\": false") || body.contains("\"running\":false"),
        "expected running=false after idle exit, got: {body}"
    );
}

#[test]
fn run_autostarts_zero_idle_daemon_and_no_autostart_refuses_when_stopped() {
    let group = format!("za-{}", std::process::id());
    let _guard = DaemonGroupGuard {
        group: group.clone(),
        child: None,
    };
    let sock = daemon_socket_path(&group).expect("socket path");
    let _ = std::fs::remove_file(&sock);

    let cfg_dir = PathBuf::from(format!("/tmp/abx-cfg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cfg_dir);
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "stage_group = \"{group}\"\ndata_dir = \"{}\"\nkernel_path = \"{}\"\n",
            cfg_dir.join("data").display(),
            cfg_dir.join("missing-kernel").display()
        ),
    )
    .unwrap();

    // 1. `--no-autostart` MUST fail without spawning a daemon.
    let no_auto = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--group",
            &group,
            "run",
            "--no-autostart",
            "--",
            "/bin/true",
        ])
        .output()
        .expect("run --no-autostart");
    assert!(!no_auto.status.success());
    assert!(!sock.exists(), "--no-autostart unexpectedly started daemon");

    // 2. Default `run` auto-starts `glyph-appbox serve --exit-when-idle`, reaches the daemon,
    //    and surfaces the daemon's real validation error (missing kernel image).
    let auto = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--group",
            &group,
            "run",
            "--",
            "/bin/true",
        ])
        .output()
        .expect("run with autostart");
    assert!(!auto.status.success());
    let stderr = String::from_utf8_lossy(&auto.stderr);
    assert!(
        stderr.contains("Linux kernel image not found"),
        "expected daemon error from auto-started serve, got stderr={stderr}"
    );
    assert!(
        sock.exists(),
        "expected auto-started daemon socket to be live"
    );

    // 3. `status` confirms the auto-started daemon is alive, then `stop --daemon` shuts it down.
    let status = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
        .args(["--group", &group, "--json", "status"])
        .output()
        .expect("status");
    assert!(status.status.success());
    let st_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        st_out.contains("\"pid\"")
            && (st_out.contains("\"running\": true") || st_out.contains("\"running\":true")),
        "status: {st_out}"
    );

    let stop = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
        .args(["--group", &group, "stop", "--daemon"])
        .output()
        .expect("stop --daemon");
    assert!(stop.status.success());

    let _ = std::fs::remove_dir_all(&cfg_dir);
}

#[test]
fn serve_exits_cleanly_and_removes_socket_on_sigterm() {
    let group = format!("zt-{}", std::process::id());
    let sock = daemon_socket_path(&group).expect("socket path");
    let _ = std::fs::remove_file(&sock);

    let child = Command::new(env!("CARGO_BIN_EXE_glyph-appbox"))
        .args(["--group", &group, "serve"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn glyph-appbox serve");
    let pid = child.id();
    let mut guard = DaemonGroupGuard {
        group: group.clone(),
        child: Some(child),
    };

    let ready_deadline = Instant::now() + Duration::from_secs(5);
    while !sock.exists() && Instant::now() < ready_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(sock.exists(), "serve socket never appeared");

    // SAFETY: `pid` is the live child process we just spawned.
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert_eq!(rc, 0, "SIGTERM send failed");

    let exit_deadline = Instant::now() + Duration::from_secs(5);
    let mut status = None;
    while Instant::now() < exit_deadline {
        if let Some(st) = guard.child.as_mut().unwrap().try_wait().unwrap() {
            status = Some(st);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let st = status.expect("serve did not exit cleanly after SIGTERM");
    assert!(
        st.success(),
        "expected clean exit 0 after SIGTERM, got {st}"
    );
    assert!(!sock.exists(), "socket remained after SIGTERM cleanup");
}
