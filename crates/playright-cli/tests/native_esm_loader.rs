//! Spec modules load as native ESM on Node (type stripping, no transpiler). Code that works
//! under `@playwright/test`, whose loader transpiles TypeScript, must still load here
//! (issue #7):
//!
//! 1. `__dirname` / `__filename` in a spec or a helper it imports;
//! 2. `import data from './data.json'` without `with { type: 'json' }`.
//!
//! None of these specs opens a page; they only exercise module loading.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon.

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
        let base = std::env::temp_dir().join(format!("pr-esm-{name}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let runtime_dir = base.join("runtime");
        let project_dir = base.join("project");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        std::fs::create_dir_all(&project_dir).unwrap();
        let env = Self { runtime_dir, project_dir };
        env.write(
            "playright.config.ts",
            "import { defineConfig } from '@crewkit/playright';\nexport default defineConfig({ testDir: './e2e', workers: 1 });\n",
        );
        env
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.project_dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut cmd = StdCommand::new(env!("CARGO_BIN_EXE_playright"));
        cmd.args(args)
            .current_dir(&self.project_dir)
            .env("PLAYRIGHT_RUNTIME_DIR", &self.runtime_dir)
            .env(
                "PLAYRIGHT_TEST_PKG_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../packages/test"),
            )
            // The bug is Node's: Bun gives ESM `__dirname` and attribute-less JSON imports.
            .env("PLAYRIGHT_JS_RUNTIME", "node")
            .env_remove("PLAYRIGHT_SESSION")
            .env_remove("AGENT_SESSION_ID")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("CODEX_THREAD_ID")
            .env_remove("PLAYRIGHT_HEADED");
        cmd.output().expect("failed to execute playright")
    }

    fn text(out: &Output) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    }

    /// Runs `playright test --json` and returns the parsed report and the full output.
    fn test_json(&self) -> (Value, String) {
        let out = self.run(&["test", "--json"]);
        let text = Self::text(&out);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let start = stdout
            .find("{\n  \"stats\"")
            .unwrap_or_else(|| panic!("no JSON report:\n{text}"));
        let report = serde_json::from_str(&stdout[start..])
            .unwrap_or_else(|e| panic!("bad JSON report: {e}\n{text}"));
        (report, text)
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

fn assert_all_passed(report: &Value, text: &str, titles: &[&str]) {
    let tests = report["tests"].as_array().unwrap_or_else(|| panic!("{text}"));
    for title in titles {
        let r = tests
            .iter()
            .find(|t| t["title"] == *title)
            .unwrap_or_else(|| panic!("no result titled {title:?}:\n{text}"));
        assert_eq!(r["status"], "passed", "{title}: {r:#}\n{text}");
    }
}

#[test]
fn test_dirname_and_filename_work_in_specs_and_helpers() {
    let env = RunnerEnv::new("dirname");
    // The issue's reproduction: a helper using `__dirname`, imported by a spec.
    env.write(
        "e2e/paths.ts",
        "import path from \"node:path\";\n\nexport const results = path.join(__dirname, \"../results\");\nexport const self = __filename;\n",
    );
    env.write(
        "e2e/dirname.spec.ts",
        r#"import { expect, test } from "@crewkit/playright";
import path from "node:path";
import { results, self } from "./paths";

test("a spec importing a helper that uses __dirname", async () => {
  expect(results).toBe(path.join(path.dirname(self), "../results"));
  expect(path.basename(self)).toBe("paths.ts");
});

test("a spec using __dirname itself", async () => {
  expect(path.basename(__dirname)).toBe("e2e");
  expect(__filename).toBe(path.join(__dirname, "dirname.spec.ts"));
});
"#,
    );
    let (report, text) = env.test_json();
    assert_all_passed(
        &report,
        &text,
        &["a spec importing a helper that uses __dirname", "a spec using __dirname itself"],
    );
}

#[test]
fn test_modules_declaring_their_own_dirname_still_load() {
    let env = RunnerEnv::new("own-dirname");
    // The usual ESM idiom: declaring the names again must not be a redeclaration error.
    env.write(
        "e2e/own.ts",
        "import path from 'node:path';\nimport { fileURLToPath } from 'node:url';\n\nconst __filename = fileURLToPath(import.meta.url);\nconst __dirname = path.dirname(__filename);\nexport const own = path.join(__dirname, 'own.ts');\n",
    );
    // Only one of the two declared: the other one is still provided.
    env.write(
        "e2e/half.ts",
        "import path from 'node:path';\nimport { fileURLToPath } from 'node:url';\n\nlet __filename = fileURLToPath(import.meta.url);\nexport const half = path.join(__dirname, path.basename(__filename));\n",
    );
    env.write(
        "e2e/own.spec.ts",
        r#"import { expect, test } from "@crewkit/playright";
import { own } from "./own";
import { half } from "./half";

test("a helper declaring __dirname itself", async () => {
  expect(own).toMatch(/[\\/]e2e[\\/]own\.ts$/);
  expect(half).toMatch(/[\\/]e2e[\\/]half\.ts$/);
});
"#,
    );
    let (report, text) = env.test_json();
    assert_all_passed(&report, &text, &["a helper declaring __dirname itself"]);
}

#[test]
fn test_json_imports_work_with_or_without_the_import_attribute() {
    let env = RunnerEnv::new("json");
    env.write("e2e/data.json", "{ \"greeting\": \"hello\" }\n");
    env.write("e2e/fixtures/users.json", "[{ \"name\": \"ada\" }]\n");
    // The issue's reproduction, plus a JSON import from a helper.
    env.write(
        "e2e/users.ts",
        "import users from './fixtures/users.json';\nexport const firstUser = users[0].name;\n",
    );
    env.write(
        "e2e/json.spec.ts",
        r#"import { expect, test } from "@crewkit/playright";
import data from "./data.json";
import same from "./data.json" with { type: "json" };
import { firstUser } from "./users";

test("a spec importing JSON", async () => {
  expect(data.greeting).toBe("hello");
  expect(firstUser).toBe("ada");
});

test("a spec importing JSON with the attribute", async () => {
  expect(same).toBe(data);
});
"#,
    );
    let (report, text) = env.test_json();
    assert_all_passed(
        &report,
        &text,
        &["a spec importing JSON", "a spec importing JSON with the attribute"],
    );
}

#[test]
fn test_config_using_dirname_loads_and_failure_lines_stay_put() {
    let env = RunnerEnv::new("config");
    env.write(
        "playright.config.ts",
        "import path from 'node:path';\nimport { defineConfig } from '@crewkit/playright';\nexport default defineConfig({ testDir: path.join(__dirname, 'e2e'), workers: 1 });\n",
    );
    env.write(
        "e2e/lines.spec.ts",
        r#"import { expect, test } from "@crewkit/playright";

const here = __dirname;

test("a failure on line 6", async () => {
  expect(here).toBe("elsewhere");
});
"#,
    );
    let (report, text) = env.test_json();
    let tests = report["tests"].as_array().unwrap_or_else(|| panic!("{text}"));
    assert_eq!(tests.len(), 1, "{text}");
    let r = &tests[0];
    assert_eq!(r["status"], "failed", "{r:#}\n{text}");
    assert_eq!(r["line"], 5, "the test's own line: {r:#}");
    let location = r["errorLocation"].to_string();
    assert!(location.contains("lines.spec.ts:6"), "error located on line 6: {r:#}\n{text}");
}
