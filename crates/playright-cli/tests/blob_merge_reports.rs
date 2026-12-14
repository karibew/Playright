//! Integration tests for issue #69: `blob` reporter and `playright merge-reports`.
//!
//! None of these specs opens a page. Run with `--test-threads=1`, as CI does.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command as StdCommand, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

static ENV_COUNTER: AtomicU64 = AtomicU64::new(1);

struct RunnerEnv {
    runtime_dir: PathBuf,
    project_dir: PathBuf,
}

impl RunnerEnv {
    fn new(name: &str) -> Self {
        let id = ENV_COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("pr-blob-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        Self { runtime_dir, project_dir }
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn command(&self, args: &[&str]) -> StdCommand {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            .env("PLAYRIGHT_MAX_HOT_TABS", "4")
            .env("PLAYRIGHT_FREEZE_SECS", "600")
            .env("PLAYRIGHT_HIBERNATE_SECS", "600")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED")
            .env_remove("PLAYWRIGHT_BLOB_OUTPUT_DIR")
            .env_remove("PLAYWRIGHT_BLOB_OUTPUT_NAME")
            .env_remove("PLAYWRIGHT_BLOB_OUTPUT_FILE")
            .env_remove("PLAYWRIGHT_JSON_OUTPUT_NAME")
            .env_remove("PLAYWRIGHT_JUNIT_OUTPUT_NAME");
        if let Ok(runtime) = std::env::var("PLAYRIGHT_TEST_JS_RUNTIME") {
            cmd.env("PLAYRIGHT_JS_RUNTIME", runtime);
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("failed to execute playright")
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }
}

impl Drop for RunnerEnv {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        if let Some(parent) = self.runtime_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

fn spec(title: &str) -> String {
    format!(
        "import {{ test, expect }} from '@crewkit/playright';\ntest('{title}', async () => {{ expect(1).toBe(1); }});\n"
    )
}

#[test]
fn test_blob_reporter_writes_shard_aware_zips_and_merges_into_all_reporters() {
    let env = RunnerEnv::new("shd");
    for name in ["a", "b", "c", "d", "e"] {
        env.write(&format!("tests/{name}.spec.ts"), &spec(&format!("test {name}")));
    }

    for (idx, shard) in [(1, "1/3"), (2, "2/3"), (3, "3/3")] {
        let out = env.run(&["test", "--shard", shard, "--reporter=blob"]);
        assert!(out.status.success(), "shard {shard} failed:\n{}", RunnerEnv::text(&out));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("not supported"),
            "blob reporter must not warn unsupported:\n{stderr}"
        );
        let blob_path = env.project_dir.join(format!("blob-report/report-{idx}.zip"));
        assert!(blob_path.exists(), "missing blob archive {}", blob_path.display());
        let bytes = std::fs::read(&blob_path).unwrap();
        assert_eq!(&bytes[0..4], b"PK\x03\x04", "expected ZIP magic header");
    }

    // Stop the daemon and verify `merge-reports` runs completely offline without starting it.
    let _ = env.run(&["daemon", "stop"]);
    let sock_path = env.runtime_dir.join("playrightd.sock");
    let _ = std::fs::remove_file(&sock_path);

    // 1. JSON via --reporter=json
    let out = env.run(&["merge-reports", "--reporter=json", "blob-report"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(!sock_path.exists(), "merge-reports must not start playrightd");
    let report: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\n{}", RunnerEnv::text(&out)));
    assert_eq!(report["stats"]["passed"], 5);
    assert_eq!(report["stats"]["failed"], 0);
    assert_eq!(report["stats"]["skipped"], 0);
    let titles: BTreeSet<String> = report["tests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["title"].as_str().unwrap().to_string())
        .collect();
    let expected: BTreeSet<String> = ["test a", "test b", "test c", "test d", "test e"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(titles, expected);

    // 2. JSON via global --json flag
    let out = env.run(&["merge-reports", "--json", "blob-report"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    let report2: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report2["stats"]["passed"], 5);

    // 3. `list` reporter prints all 5 per-test lines and summary.
    let out = env.run(&["merge-reports", "--reporter=list", "blob-report"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    let list_stdout = String::from_utf8_lossy(&out.stdout);
    for (i, name) in ["a", "b", "c", "d", "e"].iter().enumerate() {
        let needle = format!("✓  {} ", i + 1);
        assert!(list_stdout.contains(&needle), "missing line '{needle}':\n{list_stdout}");
        assert!(
            list_stdout.contains(&format!("test {name}")),
            "missing test {name}:\n{list_stdout}"
        );
    }
    assert!(list_stdout.contains("5 passed ("), "{list_stdout}");

    // 4. `junit` reporter
    let out = env.run(&["merge-reports", "--reporter=junit", "blob-report"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    let junit_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(junit_stdout.contains("<testsuite tests=\"5\" failures=\"0\" skipped=\"0\""), "{junit_stdout}");
    for name in ["a", "b", "c", "d", "e"] {
        assert!(junit_stdout.contains(&format!("name=\"test {name}\"")), "{junit_stdout}");
    }

    // 5. `terminal` reporter (and default when --reporter is omitted)
    let out = env.run(&["merge-reports", "blob-report"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    let term_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(term_stdout.contains("5 passed, 0 failed, 0 skipped"), "{term_stdout}");
}

#[test]
fn test_blob_reporter_config_and_env_options() {
    let env = RunnerEnv::new("opt");
    env.write("tests/only.spec.ts", &spec("single test"));

    // 1. Default unsharded writes blob-report/report.zip
    let out = env.run(&["test", "--reporter=blob"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(env.project_dir.join("blob-report/report.zip").exists());

    // 2. Config outputDir + fileName
    env.write(
        "dir-name.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({\n\
           testDir: './tests',\n\
           reporter: [['blob', { outputDir: 'custom-blobs', fileName: 'shard-a.zip' }]],\n\
         });\n",
    );
    let out = env.run(&["test", "--config", "dir-name.config.ts"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(env.project_dir.join("custom-blobs/shard-a.zip").exists());

    // 3. Config outputFile overrides outputDir
    env.write(
        "explicit-file.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({\n\
           testDir: './tests',\n\
           reporter: [['blob', { outputDir: 'ignored', outputFile: 'explicit/out.zip' }]],\n\
         });\n",
    );
    let out = env.run(&["test", "--config", "explicit-file.config.ts"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(env.project_dir.join("explicit/out.zip").exists());
    assert!(!env.project_dir.join("ignored").exists());

    // 4. Environment variables PLAYWRIGHT_BLOB_OUTPUT_DIR + PLAYWRIGHT_BLOB_OUTPUT_NAME
    let out = env
        .command(&["test", "--reporter=blob"])
        .env("PLAYWRIGHT_BLOB_OUTPUT_DIR", "env-blobs")
        .env("PLAYWRIGHT_BLOB_OUTPUT_NAME", "from-env.zip")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(env.project_dir.join("env-blobs/from-env.zip").exists());

    // 5. PLAYWRIGHT_BLOB_OUTPUT_FILE overrides DIR/NAME
    let out = env
        .command(&["test", "--reporter=blob"])
        .env("PLAYWRIGHT_BLOB_OUTPUT_FILE", "env-file/direct.zip")
        .env("PLAYWRIGHT_BLOB_OUTPUT_DIR", "ignored-env")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    assert!(env.project_dir.join("env-file/direct.zip").exists());
}

#[test]
fn test_blob_merge_handles_failures_flaky_empty_shard_and_exit_code() {
    let env = RunnerEnv::new("mix");
    env.write(
        "playright.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({\n\
           testDir: './e2e',\n\
           workers: 1,\n\
           retries: 1,\n\
           reporter: 'blob',\n\
         });\n",
    );
    env.write(
        "e2e/a_pass_flaky.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
test('clean pass', async () => { expect(1).toBe(1); });
test('flaky once', async ({}, testInfo) => { expect(testInfo.retry).toBe(1); });
"#,
    );
    env.write(
        "e2e/b_fail.spec.ts",
        r#"import { test, expect } from '@crewkit/playright';
test('always fails', async () => { expect('got').toBe('want'); });
"#,
    );

    // 2 files across 3 shards: shard 1 passes (with flaky), shard 2 fails, shard 3 is empty.
    let s1 = env.run(&["test", "--shard=1/3"]);
    assert!(s1.status.success(), "shard 1/3 should pass:\n{}", RunnerEnv::text(&s1));
    let s2 = env.run(&["test", "--shard=2/3"]);
    assert_eq!(s2.status.code(), Some(1), "shard 2/3 should fail:\n{}", RunnerEnv::text(&s2));
    let s3 = env.run(&["test", "--shard=3/3"]);
    assert!(s3.status.success(), "empty shard 3/3 should exit 0:\n{}", RunnerEnv::text(&s3));

    for idx in 1..=3 {
        assert!(
            env.project_dir.join(format!("blob-report/report-{idx}.zip")).exists(),
            "missing shard {idx} blob"
        );
    }

    // `merge-reports` exits 0 on successful merge even with failed tests (Playwright semantics).
    let list_out = env.run(&["merge-reports", "--reporter=list", "blob-report"]);
    assert_eq!(list_out.status.code(), Some(0), "{}", RunnerEnv::text(&list_out));
    let stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(stdout.contains("clean pass"), "{stdout}");
    assert!(stdout.contains("flaky once (retry #1)"), "{stdout}");
    assert!(stdout.contains("always fails"), "{stdout}");
    assert!(stdout.contains("1 failed"), "{stdout}");
    assert!(stdout.contains("1 flaky"), "{stdout}");
    assert!(stdout.contains("1 passed ("), "{stdout}");

    // `github` reporter emits ::error for failure and ::warning for flaky test.
    let gh_out = env.run(&["merge-reports", "--reporter=github", "blob-report"]);
    assert_eq!(gh_out.status.code(), Some(0), "{}", RunnerEnv::text(&gh_out));
    let gh_stdout = String::from_utf8_lossy(&gh_out.stdout);
    assert!(gh_stdout.contains("::error "), "missing ::error:\n{gh_stdout}");
    assert!(gh_stdout.contains("::warning "), "missing ::warning:\n{gh_stdout}");
    assert!(gh_stdout.contains("always fails"), "{gh_stdout}");
    assert!(gh_stdout.contains("Flaky test: passed on retry #1"), "{gh_stdout}");

    // `junit` reporter includes failure element.
    let junit_out = env.run(&["merge-reports", "--reporter=junit", "blob-report"]);
    assert_eq!(junit_out.status.code(), Some(0), "{}", RunnerEnv::text(&junit_out));
    let junit_stdout = String::from_utf8_lossy(&junit_out.stdout);
    assert!(junit_stdout.contains("<testsuite tests=\"3\" failures=\"1\" skipped=\"0\""), "{junit_stdout}");
    assert!(junit_stdout.contains("<failure message="), "{junit_stdout}");
}

#[test]
fn test_merge_reports_with_config_and_error_cases() {
    let env = RunnerEnv::new("cfg");
    env.write("tests/a.spec.ts", &spec("alpha"));

    let out = env.run(&["test", "--reporter=blob"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));

    // `-c` config file specifying json outputFile.
    env.write(
        "merge.config.ts",
        "import { defineConfig } from '@crewkit/playright';\n\
         export default defineConfig({\n\
           reporter: [['json', { outputFile: 'merged/report.json' }]],\n\
         });\n",
    );
    let out = env.run(&["merge-reports", "-c", "merge.config.ts", "blob-report"]);
    assert!(out.status.success(), "{}", RunnerEnv::text(&out));
    let merged_json_path = env.project_dir.join("merged/report.json");
    assert!(merged_json_path.exists(), "expected merged/report.json");
    let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&merged_json_path).unwrap()).unwrap();
    assert_eq!(parsed["stats"]["passed"], 1);

    // Missing directory -> non-zero exit.
    let missing = env.run(&["merge-reports", "does-not-exist"]);
    assert!(!missing.status.success(), "missing dir should fail");
    assert!(
        RunnerEnv::text(&missing).contains("does not exist"),
        "{}",
        RunnerEnv::text(&missing)
    );

    // Empty directory -> non-zero exit.
    std::fs::create_dir_all(env.project_dir.join("empty-blobs")).unwrap();
    let empty = env.run(&["merge-reports", "empty-blobs"]);
    assert!(!empty.status.success(), "empty dir should fail");
    assert!(
        RunnerEnv::text(&empty).contains("no blob report files"),
        "{}",
        RunnerEnv::text(&empty)
    );

    // Corrupt zip file -> non-zero exit.
    env.write("corrupt-blobs/report-1.zip", "not a valid zip");
    let corrupt = env.run(&["merge-reports", "corrupt-blobs"]);
    assert!(!corrupt.status.success(), "corrupt zip should fail");
    assert!(
        RunnerEnv::text(&corrupt).contains("invalid blob zip archive"),
        "{}",
        RunnerEnv::text(&corrupt)
    );
}
