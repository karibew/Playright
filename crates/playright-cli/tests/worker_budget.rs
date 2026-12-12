//! Two real runners with one daemon. Keep the first worker busy until SIGKILL.
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf, Vec<Child>);

impl Fixture {
    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_playright"));
        cmd.current_dir(&self.0)
            .env("PLAYRIGHT_RUNTIME_DIR", self.0.join("rt"))
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            .env("PLAYRIGHT_MAX_WORKERS", "1")
            .env("PLAYRIGHT_SKIP_BROWSER_DOWNLOAD", "1")
            .stdin(Stdio::null());
        cmd
    }

    fn start(&mut self, name: &str) {
        let child = self
            .command()
            .args(["test", "--workers=4"])
            .env("RUN_NAME", name)
            .stderr(fs::File::create(self.0.join(name)).unwrap())
            .spawn()
            .unwrap();
        self.1.push(child);
    }

    fn wait_for(&mut self, index: usize, file: &str, value: &str) {
        let deadline = Instant::now() + Duration::from_secs(40);
        while !fs::read_to_string(self.0.join(file))
            .unwrap_or_default()
            .contains(value)
        {
            assert!(
                self.1[index].try_wait().unwrap().is_none() && Instant::now() < deadline,
                "missing {value} in {file}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for child in &mut self.1 {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = self.command().args(["daemon", "stop"]).output();
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn queued_runner_inherits_slot_after_sigkill() {
    let id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut env = Fixture(PathBuf::from(format!("/tmp/pr-budget-{id:x}")), vec![]);
    fs::create_dir_all(env.0.join("tests")).unwrap();
    fs::create_dir(env.0.join("rt")).unwrap();
    fs::write(env.0.join("rt/config.toml"), "[daemon]\nmax_workers = 2\n").unwrap();
    fs::write(
        env.0.join("tests/run.spec.ts"),
        r#"import {test} from '@crewkit/playright';
import {appendFileSync} from 'node:fs';
test('lease', async () => {
  appendFileSync('workers', process.env.RUN_NAME + '\n');
  if (process.env.RUN_NAME === 'first') await new Promise(resolve => setTimeout(resolve, 20000));
});
"#,
    )
    .unwrap();
    env.start("first");
    env.wait_for(0, "workers", "first");
    env.start("second");
    env.wait_for(1, "second", "waiting for worker slots");
    assert_eq!(
        fs::read_to_string(env.0.join("workers")).unwrap(),
        "first\n"
    );
    env.1[0].kill().unwrap();
    env.1[0].wait().unwrap();
    assert!(env.1[1].wait().unwrap().success());
    assert_eq!(
        fs::read_to_string(env.0.join("workers")).unwrap(),
        "first\nsecond\n"
    );
}
