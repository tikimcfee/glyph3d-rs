//! Guard tracked repository files against private host names, accounts, and non-generic home
//! paths using the local untracked `push-scan` patterns file (or `PUSH_SCAN_PATTERNS`).
//!
//! No real host or personal names live in this test or anywhere in the repository; when no local
//! patterns file is present, the workspace check skips with a notice while the synthetic test
//! still proves the scanner catches hits and honors exclusions.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("glyph crate lives under repo root")
        .to_path_buf()
}

fn glyph_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_glyph"))
}

struct ScratchRepo(PathBuf);

impl ScratchRepo {
    fn new(tag: &str) -> Self {
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("g3d-priv-guard-{tag}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch repo dir");
        Self(dir)
    }
}

impl Drop for ScratchRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_bounded(cmd: &mut Command, timeout: Duration) -> Output {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn subprocess");
    let deadline = Instant::now() + timeout;
    loop {
        if child.try_wait().expect("poll subprocess").is_some() {
            return child.wait_with_output().expect("collect subprocess output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("subprocess timed out after {timeout:?}: {cmd:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn git_ok(dir: &Path, args: &[&str]) {
    let out = run_bounded(
        Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "noreply@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "noreply@example.com"),
        Duration::from_secs(15),
    );
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn tracked_files_contain_no_private_names() {
    let out = run_bounded(
        Command::new(glyph_bin())
            .arg("private-names")
            .arg("--root")
            .arg(repo_root()),
        Duration::from_secs(30),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tracked files matched private-name guard:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("clean (") || stdout.contains("skipped ("),
        "guard must print either clean count or skip notice; got:\n{stdout}"
    );
}

#[test]
fn private_names_guard_fails_on_synthetic_hit_and_skips_when_absent() {
    let repo = ScratchRepo::new("synth");
    git_ok(&repo.0, &["init", "-q"]);
    fs::create_dir_all(repo.0.join("src")).unwrap();
    fs::create_dir_all(repo.0.join("out")).unwrap();
    fs::create_dir_all(repo.0.join("crates/wall-ui")).unwrap();

    // Build synthetic private-looking strings piecewise so this test file itself stays clean.
    let bad_home_mac = concat!("/", "Users", "/alice/work");
    let bad_home_lin = concat!("/", "home", "/alice/work");
    fs::write(
        repo.0.join("src/fixture.rs"),
        format!(
            "const HOST: &str = \"secret-host-42\";\nconst MAC: &str = \"{bad_home_mac}\";\nconst LIN: &str = \"{bad_home_lin}\";\n"
        ),
    )
    .unwrap();
    // Excluded paths: historical `out/` and manifest `pixi.toml`. `crates/wall-ui/` is scanned
    // (its exclusion ended with the second part of the scrub).
    fs::write(repo.0.join("out/history.md"), "secret-host-42\n").unwrap();
    fs::write(repo.0.join("pixi.toml"), "authors = [\"secret-host-42\"]\n").unwrap();
    fs::write(
        repo.0.join("crates/wall-ui/panel.rs"),
        "const PENDING: &str = \"secret-host-42\";\n",
    )
    .unwrap();
    git_ok(
        &repo.0,
        &[
            "add",
            "src/fixture.rs",
            "out/history.md",
            "pixi.toml",
            "crates/wall-ui/panel.rs",
        ],
    );
    git_ok(&repo.0, &["commit", "-q", "-m", "fixture"]);

    let pat_dir = ScratchRepo::new("pats");
    let pat_file = pat_dir.0.join("patterns.txt");
    fs::write(&pat_file, "# comment\n\nsecret-host-42\n").unwrap();

    // 1. Must fail loud on private pattern + non-generic home paths in tracked files,
    //    print only `file:line (kind)` (never echo the matched private text), honor the
    //    `out/` and `pixi.toml` exclusions, and scan `crates/wall-ui/`.
    let fail = run_bounded(
        Command::new(glyph_bin())
            .arg("private-names")
            .arg("--root")
            .arg(&repo.0)
            .arg("--patterns")
            .arg(&pat_file),
        Duration::from_secs(30),
    );
    let fail_stderr = String::from_utf8_lossy(&fail.stderr);
    let fail_stdout = String::from_utf8_lossy(&fail.stdout);
    assert_eq!(
        fail.status.code(),
        Some(1),
        "guard must exit 1 on synthetic hits; stdout:\n{fail_stdout}\nstderr:\n{fail_stderr}"
    );
    assert!(
        fail_stderr.contains("src/fixture.rs:1 ")
            && fail_stderr.contains("src/fixture.rs:2 ")
            && fail_stderr.contains("src/fixture.rs:3 ")
            && fail_stderr.contains("crates/wall-ui/panel.rs:1 "),
        "guard must report all four synthetic hits:\n{fail_stderr}"
    );
    assert!(
        !fail_stderr.contains("secret-host-42")
            && !fail_stderr.contains("alice")
            && !fail_stdout.contains("secret-host-42")
            && !fail_stdout.contains("alice"),
        "guard must never echo matched private text:\nstdout:\n{fail_stdout}\nstderr:\n{fail_stderr}"
    );
    for excluded in ["out/history.md", "pixi.toml"] {
        assert!(
            !fail_stderr.contains(excluded),
            "excluded path {excluded} must not be reported:\n{fail_stderr}"
        );
    }

    // 2. Scrubbing to neutral host + `/home/user` makes the guard pass cleanly.
    fs::write(
        repo.0.join("src/fixture.rs"),
        "const HOST: &str = \"host-a\";\nconst HOME: &str = \"/home/user/work\";\n",
    )
    .unwrap();
    fs::write(
        repo.0.join("crates/wall-ui/panel.rs"),
        "const PENDING: &str = \"host-a\";\n",
    )
    .unwrap();
    let pass = run_bounded(
        Command::new(glyph_bin())
            .arg("private-names")
            .arg("--root")
            .arg(&repo.0)
            .arg("--patterns")
            .arg(&pat_file),
        Duration::from_secs(30),
    );
    let pass_stdout = String::from_utf8_lossy(&pass.stdout);
    assert!(
        pass.status.success() && pass_stdout.contains("clean (2 tracked files scanned)"),
        "clean repo must pass with scanned count; stdout:\n{pass_stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&pass.stderr)
    );

    // 3. An explicit `PUSH_SCAN_PATTERNS` pointing to a missing file must fail (exit 2),
    //    not silently skip.
    let missing_pat = pat_dir.0.join("does-not-exist.txt");
    let missing = run_bounded(
        Command::new(glyph_bin())
            .arg("private-names")
            .arg("--root")
            .arg(&repo.0)
            .env("PUSH_SCAN_PATTERNS", &missing_pat),
        Duration::from_secs(30),
    );
    assert_eq!(
        missing.status.code(),
        Some(2),
        "explicit missing PUSH_SCAN_PATTERNS must exit 2; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&missing.stdout),
        String::from_utf8_lossy(&missing.stderr)
    );

    // 4. A broken regex in the patterns file must fail with error (exit 2), never fail open,
    //    and never echo the raw pattern text from the file.
    let bad_pat_file = pat_dir.0.join("bad.txt");
    fs::write(&bad_pat_file, "[unclosed-regex\n").unwrap();
    let bad_rx = run_bounded(
        Command::new(glyph_bin())
            .arg("private-names")
            .arg("--root")
            .arg(&repo.0)
            .arg("--patterns")
            .arg(&bad_pat_file),
        Duration::from_secs(30),
    );
    let bad_stderr = String::from_utf8_lossy(&bad_rx.stderr);
    let bad_stdout = String::from_utf8_lossy(&bad_rx.stdout);
    assert_eq!(
        bad_rx.status.code(),
        Some(2),
        "bad regex in patterns file must exit 2 (not fail open); stdout:\n{bad_stdout}\nstderr:\n{bad_stderr}"
    );
    assert!(
        !bad_stderr.contains("unclosed-regex") && !bad_stdout.contains("unclosed-regex"),
        "bad regex error must not echo raw private pattern text:\nstdout:\n{bad_stdout}\nstderr:\n{bad_stderr}"
    );

    // 5. Only when the default patterns path is absent does the guard skip with a notice (exit 0).
    let empty_home = ScratchRepo::new("empty-home");
    let skip = run_bounded(
        Command::new(glyph_bin())
            .arg("private-names")
            .arg("--root")
            .arg(&repo.0)
            .env("HOME", &empty_home.0)
            .env_remove("PUSH_SCAN_PATTERNS"),
        Duration::from_secs(30),
    );
    let skip_stdout = String::from_utf8_lossy(&skip.stdout);
    assert!(
        skip.status.success() && skip_stdout.contains("skipped ("),
        "missing default patterns file must skip with notice; stdout:\n{skip_stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&skip.stderr)
    );

    // 6. Unset/empty HOME must never resolve a CWD-relative `.config/push-scan/patterns.txt`.
    let cwd_trap = ScratchRepo::new("cwd-home-trap");
    fs::create_dir_all(cwd_trap.0.join(".config/push-scan")).unwrap();
    fs::write(
        cwd_trap.0.join(".config/push-scan/patterns.txt"),
        "host-a\n",
    )
    .unwrap();
    for home_val in [None, Some("")] {
        let mut cmd = Command::new(glyph_bin());
        cmd.current_dir(&cwd_trap.0)
            .arg("private-names")
            .arg("--root")
            .arg(&repo.0)
            .env_remove("PUSH_SCAN_PATTERNS");
        match home_val {
            Some(v) => {
                cmd.env("HOME", v);
            }
            None => {
                cmd.env_remove("HOME");
            }
        }
        let res = run_bounded(&mut cmd, Duration::from_secs(30));
        let out = String::from_utf8_lossy(&res.stdout);
        assert!(
            res.status.success() && out.contains("skipped ("),
            "unset/empty HOME must skip instead of loading CWD-relative patterns; home={home_val:?} stdout:\n{out}\nstderr:\n{}",
            String::from_utf8_lossy(&res.stderr)
        );
    }

    // 7. Tracked symlinks (both valid and broken): scan the symlink target string without
    //    following external files or skipping broken symlinks.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let outside = ScratchRepo::new("outside-target");
        let outside_file = outside.0.join("secret-host-42-file.txt");
        fs::write(&outside_file, "clean body\n").unwrap();
        // Valid symlink whose target path contains a private name (body is clean).
        symlink(&outside_file, repo.0.join("src/valid_link")).unwrap();
        // Broken symlink whose target path contains a non-generic home path.
        let broken_target = format!("{bad_home_lin}/missing");
        symlink(&broken_target, repo.0.join("src/broken_link")).unwrap();
        // Clean symlink pointing outside to a file with private body: must NOT follow outside.
        let outside_secret_body = outside.0.join("neutral.txt");
        fs::write(&outside_secret_body, "secret-host-42\n").unwrap();
        symlink(&outside_secret_body, repo.0.join("src/neutral_link")).unwrap();
        git_ok(
            &repo.0,
            &[
                "add",
                "src/valid_link",
                "src/broken_link",
                "src/neutral_link",
            ],
        );

        let link_scan = run_bounded(
            Command::new(glyph_bin())
                .arg("private-names")
                .arg("--root")
                .arg(&repo.0)
                .arg("--patterns")
                .arg(&pat_file),
            Duration::from_secs(30),
        );
        let link_err = String::from_utf8_lossy(&link_scan.stderr);
        assert_eq!(
            link_scan.status.code(),
            Some(1),
            "symlink target hits must exit 1; stderr:\n{link_err}"
        );
        assert!(
            link_err.contains("src/valid_link:1 (private pattern)"),
            "valid symlink target must be scanned:\n{link_err}"
        );
        assert!(
            link_err.contains("src/broken_link:1 (non-generic home path)"),
            "broken symlink target must be scanned:\n{link_err}"
        );
        assert!(
            !link_err.contains("src/neutral_link"),
            "symlink must not follow outside target file body:\n{link_err}"
        );
        assert!(
            !link_err.contains("secret-host-42") && !link_err.contains("alice"),
            "symlink scan must never echo matched private text:\n{link_err}"
        );
    }

    // 8. Wrapper script `tools/check-private-names.sh` honors `--root <target>` (scanning
    //    the target repo rather than compile-time `CARGO_MANIFEST_DIR`).
    let wrapper_out = run_bounded(
        Command::new("bash")
            .arg(repo_root().join("tools/check-private-names.sh"))
            .arg("--root")
            .arg(&repo.0)
            .arg("--patterns")
            .arg(&pat_file),
        Duration::from_secs(60),
    );
    assert_eq!(
        wrapper_out.status.code(),
        Some(1),
        "wrapper must scan target --root repo (not workspace root); stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&wrapper_out.stdout),
        String::from_utf8_lossy(&wrapper_out.stderr)
    );
}
