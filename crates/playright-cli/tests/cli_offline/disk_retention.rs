//! Use real producers, isolated runtimes, and the public CLI. No downloads needed.
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static GC_DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

use playright_daemon::config::{PlayRightConfig, RuntimePaths};
use playright_daemon::retention::{self, Kind};
use serde_json::Value;

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        let seq = GC_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(format!("/tmp/pr-gc-{}-{seq}-{id:x}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let env = Self(dir);
        env.paths().ensure_dirs().unwrap();
        env
    }

    fn paths(&self) -> RuntimePaths {
        RuntimePaths::from_root(self.0.join("rt"))
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_playright"));
        cmd.current_dir(&self.0)
            .env("PLAYRIGHT_RUNTIME_DIR", self.paths().runtime_dir)
            .env("HOME", &self.0)
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1");
        cmd
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.command().arg("--json").args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn sdk(&self) {
        let dir = self.0.join("node_modules/@crewkit");
        fs::create_dir_all(&dir).unwrap();
        symlink(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packages/test"),
            dir.join("playright"),
        )
        .unwrap();
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let p = self.paths();
        if p.socket_path.exists() || p.pid_path.exists() {
            let _ = self.command().args(["daemon", "stop"]).output();
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn doctor_and_dry_run_match_collection_and_protect_running_suites() {
    let env = TestDir::new();
    env.sdk();
    let p = env.paths();
    fs::write(
        &p.config_path,
        "[retention.results]\nmax_age_days=0\n[retention.logs]\nmax_mb=0\n",
    )
    .unwrap();
    let target = env.0.join("results.json");
    retention::write(&p, Kind::Results, &target, b"report").unwrap();
    let mut log = retention::open_log(&p).unwrap();
    log.write_all(b"logs").unwrap();
    let run = retention::begin_run(&p).unwrap();
    let preview = env.json(&["gc", "--dry-run"]);
    assert_eq!(preview["bytes"], 10);
    assert_eq!(preview["reclaimable_bytes"], 4);
    drop(run);
    let preview = env.json(&["gc", "--dry-run"]);
    assert_eq!(preview["reclaimable_bytes"], 10);
    assert_eq!(preview["reclaimed_bytes"], 0);
    assert_eq!(preview["kinds"]["results"]["bytes"], 6);
    assert_eq!(env.json(&["doctor"])["disk"], preview);
    assert_eq!(fs::read(&target).unwrap(), b"report");
    assert_eq!(env.json(&["gc"])["reclaimed_bytes"], 10);
    assert!(!target.exists());
    log.write_all(b"new").unwrap();
    assert_eq!(fs::read(&p.log_path).unwrap(), b"new");
    assert_eq!(env.json(&["gc"])["reclaimed_bytes"], 3);
    assert_eq!(env.json(&["gc"])["reclaimed_bytes"], 0);
    assert!(!p.socket_path.exists());
}

#[test]
fn cap_evicts_oldest_first_and_keeps_unrelated_files() {
    let env = TestDir::new();
    let p = env.paths();
    let first = p.frames_dir.join("old.webp");
    let last = p.frames_dir.join("new.webp");
    let other = p.frames_dir.join("mine.webp");
    let cfg: PlayRightConfig = {
        fs::write(&p.config_path, "[daemon]\nframe_cache_max_mb=1\n").unwrap();
        PlayRightConfig::load(&p)
    };
    retention::write(&p, Kind::Frames, &first, &vec![0; 1024 * 1024]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    retention::write(&p, Kind::Frames, &last, b"last").unwrap();
    fs::write(&other, b"mine").unwrap();
    assert!(retention::write(&p, Kind::Frames, &other, b"no").is_err());
    assert_eq!(
        retention::collect(&p, &cfg, false).unwrap().reclaimed_bytes,
        1024 * 1024
    );
    assert!(!first.exists());
    assert_eq!(fs::read(&other).unwrap(), b"mine");
    assert!(last.exists());
}

#[test]
fn replacements_edits_symlinks_and_user_files_never_become_candidates() {
    let env = TestDir::new();
    let p = env.paths();
    fs::write(&p.config_path, "[retention.results]\nmax_mb=0\n").unwrap();
    let protected = p.profiles_dir.join("user.json");
    fs::write(&protected, b"reserved").unwrap();
    for name in [
        "attachment-edited",
        "attachment-replaced",
        "attachment-link",
        "attachment-hardlink",
    ] {
        let path = env.0.join(name);
        retention::write(&p, Kind::Results, &path, b"generated").unwrap();
        match name {
            "attachment-edited" => fs::write(path, b"changed").unwrap(),
            "attachment-replaced" => {
                fs::write(env.0.join("user"), b"mine").unwrap();
                fs::rename(env.0.join("user"), path).unwrap();
            }
            "attachment-link" => {
                fs::remove_file(&path).unwrap();
                symlink(&protected, path).unwrap();
            }
            _ => fs::hard_link(path, env.0.join("copy")).unwrap(),
        }
    }
    let dir = p.frames_dir.join("session");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("untracked"), b"mine").unwrap();
    retention::write(&p, Kind::Frames, &dir.join("frame.webp"), b"managed").unwrap();
    retention::close_frames(&p, "session");
    assert!(!dir.join("frame.webp").exists());
    assert!(dir.join("untracked").exists());
    assert_eq!(env.json(&["gc", "--dry-run"])["reclaimable_bytes"], 0);
    assert_eq!(env.json(&["gc"])["reclaimed_bytes"], 0);
    for name in [
        "attachment-edited",
        "attachment-replaced",
        "attachment-link",
        "attachment-hardlink",
    ] {
        assert!(env.0.join(name).exists());
    }
    assert_eq!(fs::read(protected).unwrap(), b"reserved");
}

#[test]
fn private_trees_survive_while_owned_and_symlinks_are_not_followed() {
    let env = TestDir::new();
    let p = env.paths();
    fs::write(
        &p.config_path,
        "[retention.profiles]\nmax_mb=0\n[retention.downloads]\nmax_mb=0\n",
    )
    .unwrap();
    let mine = env.0.join("outside");
    fs::write(&mine, b"mine").unwrap();
    for kind in [Kind::Profiles, Kind::Downloads] {
        let tree = retention::browser_dir(&p, kind).unwrap();
        symlink(&mine, tree.join("link")).unwrap();
        assert_eq!(env.json(&["gc"])["reclaimed_bytes"], 0);
        assert!(tree.exists());
        retention::discard(&p, &tree, kind);
        assert!(!tree.exists());
        assert!(mine.exists());
    }
}

#[test]
fn run_start_collects_owned_reports_and_body_attachments_only() {
    let env = TestDir::new();
    env.sdk();
    let p = env.paths();
    fs::write(&p.config_path, "[retention.results]\nmax_age_days=0\n").unwrap();
    let dir = env.0.join("test-results");
    fs::create_dir_all(&dir).unwrap();
    let stale = dir.join("junit.xml");
    retention::write(&p, Kind::Results, &stale, b"old").unwrap();
    let mine = dir.join("user.txt");
    fs::write(&mine, b"mine").unwrap();
    fs::create_dir_all(env.0.join("tests")).unwrap();
    fs::write(
        env.0.join("tests/gc.spec.ts"),
        r#"
import { test } from '@crewkit/playright';
test('evidence', async ({}, info) => {
  await info.attach('body', { body: 'hello' });
  await info.attach('reference', { path: 'test-results/user.txt' });
});
"#,
    )
    .unwrap();
    let result = env.json(&["test"]);
    assert_eq!(result["stats"]["passed"], 1, "{result}");
    assert!(!stale.exists());
    let generated = dir.join("results.json");
    let size = generated.metadata().unwrap().len();
    let plan = env.json(&["gc", "--dry-run"]);
    assert_eq!(
        plan["kinds"]["results"]["reclaimable_bytes"],
        size + 5,
        "{plan}"
    );
    assert_eq!(env.json(&["gc"])["kinds"]["results"]["removed"], 2);
    assert_eq!(fs::read(mine).unwrap(), b"mine");
    assert!(!generated.exists());
}

#[test]
fn killing_a_run_releases_its_lock_and_scratch_space() {
    // The child exits without unwinding. Keep it in this fixture's private runtime.
    if std::env::var_os("PR_RETENTION_CHILD").is_some() {
        let paths = RuntimePaths::resolve().unwrap();
        let _run = retention::begin_run(&paths).unwrap();
        let downloads = retention::browser_dir(&paths, Kind::Downloads).unwrap();
        let scratch = retention::ScratchDir::new(&paths, &paths.runtime_dir).unwrap();
        for dir in [downloads, scratch.path.clone()] {
            fs::write(dir.join("data"), b"interrupted").unwrap();
        }
        fs::write(paths.runtime_dir.join("ready"), []).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(15));
        return;
    }
    let env = TestDir::new();
    let p = env.paths();
    let unknown = p.runtime_dir.join(".staging-unrelated");
    fs::create_dir(&unknown).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "disk_retention::killing_a_run_releases_its_lock_and_scratch_space",
            "--test-threads=1",
        ])
        .env("PR_RETENTION_CHILD", "1")
        .env("PLAYRIGHT_RUNTIME_DIR", &p.runtime_dir)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..200 {
        if p.runtime_dir.join("ready").exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let before = retention::collect(&p, &PlayRightConfig::default(), true);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(p.runtime_dir.join("ready").exists());
    assert_eq!(before.unwrap().reclaimable_bytes, 0);
    let plan = env.json(&["gc", "--dry-run"]);
    for kind in ["downloads", "temp"] {
        assert_eq!(plan["kinds"][kind]["candidates"], 1, "{plan}");
    }
    assert_eq!(env.json(&["gc"])["reclaimed_bytes"], plan["bytes"]);
    assert_eq!(env.json(&["gc"])["bytes"], 0);
    assert!(unknown.exists());
}

#[test]
fn idle_daemon_reclaims_stale_data_without_a_test_or_daemon_exit() {
    let env = TestDir::new();
    let p = env.paths();
    fs::write(&p.config_path, "[retention.results]\nmax_mb=0\n").unwrap();
    let result = env.0.join("results.json");
    let start_out = env
        .command()
        .env("PLAYRIGHT_RETENTION_IDLE_MS", "100")
        .env("PLAYRIGHT_SWEEP_INTERVAL_MS", "25")
        .args(["--json", "daemon", "start"])
        .output()
        .unwrap();
    assert!(
        start_out.status.success(),
        "daemon start failed: {}",
        String::from_utf8_lossy(&start_out.stderr)
    );
    retention::write(&p, Kind::Results, &result, b"stale").unwrap();
    for _ in 0..200 {
        if !result.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(!result.exists());
    assert!(p.socket_path.exists());
}

#[test]
fn preserve_legacy_outputs_and_do_not_apply_an_invalid_policy() {
    let env = TestDir::new();
    let p = env.paths();
    fs::write(&p.log_path, b"old log").unwrap();
    retention::open_log(&p).unwrap().write_all(b"new").unwrap();
    let old = p.frames_dir.join("0001.webp");
    fs::write(&old, b"legacy").unwrap();
    let fresh = retention::artifact(&p, Kind::Frames, &old, b"new").unwrap();
    assert_ne!(old, fresh);
    fs::write(&p.config_path, "[retention.frames]\nmax_mb = 'oops'\n").unwrap();
    assert!(!env.command().arg("gc").output().unwrap().status.success());
    assert!(fresh.exists());
    fs::write(
        &p.config_path,
        "[retention.frames]\nmax_mb=0\n[retention.logs]\nmax_mb=0\n",
    )
    .unwrap();
    assert_eq!(env.json(&["gc"])["reclaimed_bytes"], 6);
    assert_eq!(fs::read(&old).unwrap(), b"legacy");
    assert_eq!(fs::read(&p.log_path).unwrap(), b"old log");
    assert!(!fresh.exists());
}
