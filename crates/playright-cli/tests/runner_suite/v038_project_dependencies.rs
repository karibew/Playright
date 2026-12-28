//! `--grep` and line filters with project `dependencies` (issue #24), as in Playwright
//! (`createRootSuite` / `buildProjectsClosure`): every project is filtered first; a project
//! left with tests pulls in, whole and once, every project it depends on; a project left with
//! none pulls in nothing.
//!
//! Run with `--test-threads=1` (as CI does): every test starts its own daemon.

use serde_json::Value;

use crate::common;

struct RunnerEnv(common::RunnerEnv);

impl RunnerEnv {
    fn new(name: &str) -> Self {
        Self(common::RunnerEnv::with_shared_daemon("pr-v038", name))
    }

    fn write(&self, rel: &str, content: &str) {
        self.0.write(rel, content);
    }

    /// Runs `playright test … --json` and returns the `[project] title` of every test that ran
    /// (sorted), with the run's output for assertion messages.
    fn ran(&self, args: &[&str]) -> (Vec<String>, String) {
        let (report, text) = self.0.test_json_with_text(args);
        let mut ran: Vec<String> = report["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                assert_eq!(t["status"], "passed", "{args:?}: {t:#}");
                format!("[{}] {}", t["projectName"].as_str().unwrap(), t["title"].as_str().unwrap())
            })
            .collect();
        ran.sort();
        (ran, text)
    }

    /// Runs `playright test --list … --json` and returns the `[project] title` of every listed
    /// test (sorted), with the command's output for assertion messages.
    fn listed(&self, args: &[&str]) -> (Vec<String>, String) {
        let mut full = vec!["test", "--list"];
        full.extend_from_slice(args);
        full.push("--json");
        let out = self.0.run(&full);
        let text = common::RunnerEnv::text(&out);
        assert!(out.status.success(), "--list failed for {args:?}:\n{text}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let report: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("bad --list JSON for {args:?}: {e}\n{text}"));
        let mut items: Vec<String> = report["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                format!("[{}] {}", t["projectName"].as_str().unwrap(), t["title"].as_str().unwrap())
            })
            .collect();
        items.sort();
        (items, text)
    }
}

fn spec(titles: &[&str]) -> String {
    // Line 1 sits away from the first test (line 11), out of reach of a `file:line` target.
    let mut s = String::from("import { test, expect } from '@crewkit/playright';\n");
    s.push_str(&"// filler\n".repeat(8));
    for t in titles {
        s.push_str(&format!("\ntest('{t}', async () => {{\n  expect(1).toBe(1);\n}});\n"));
    }
    s
}

#[test]
fn test_grep_runs_a_dependency_only_for_projects_with_selected_tests() {
    let env = RunnerEnv::new("deps");
    // A chain: `c` depends on `b`, which depends on `a`.
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './specs',
  workers: 1,
  projects: [
    { name: 'a', testMatch: /a\.spec\.ts$/ },
    { name: 'b', testMatch: /b\.spec\.ts$/, dependencies: ['a'] },
    { name: 'c', testMatch: /c\.spec\.ts$/, dependencies: ['b'] },
  ],
});
"#,
    );
    env.write("specs/a.spec.ts", &spec(&["alpha one", "alpha two", "alpha parent"]));
    env.write("specs/b.spec.ts", &spec(&["beta one", "beta two"]));
    env.write("specs/c.spec.ts", &spec(&["gamma one", "gamma two"]));
    let all_a = ["[a] alpha one", "[a] alpha parent", "[a] alpha two"];

    // The issue: only a test of `a` matches. Nothing depends on it being run whole.
    let (ran, text) = env.ran(&["--grep", "alpha parent"]);
    assert_eq!(ran, ["[a] alpha parent"], "{text}");

    // A match in the middle of the chain: what it depends on runs whole, its dependent not at all.
    let (ran, text) = env.ran(&["--grep", "beta one"]);
    assert_eq!(ran, [&all_a[..], &["[b] beta one"]].concat(), "{text}");

    // A match at the end: the whole chain before it runs whole.
    let (ran, text) = env.ran(&["--grep", "gamma two"]);
    assert_eq!(
        ran,
        [&all_a[..], &["[b] beta one", "[b] beta two", "[c] gamma two"]].concat(),
        "{text}"
    );

    // A project matched directly and needed by a selected project runs whole, once.
    let (ran, text) = env.ran(&["--grep", "one"]);
    assert_eq!(
        ran,
        [&all_a[..], &["[b] beta one", "[b] beta two", "[c] gamma one"]].concat(),
        "{text}"
    );

    // No match anywhere: nothing runs, the dependencies included.
    let (ran, text) = env.ran(&["--grep", "nothing matches this"]);
    assert!(ran.is_empty(), "{ran:?}\n{text}");

    // `--project` keeps its dependencies as candidates, each filtered like any other project.
    let (ran, text) = env.ran(&["--project", "b", "--grep", "alpha parent"]);
    assert_eq!(ran, ["[a] alpha parent"], "{text}");
    let (ran, text) = env.ran(&["--project", "b", "--grep", "beta two"]);
    assert_eq!(ran, [&all_a[..], &["[b] beta two"]].concat(), "{text}");

    // A line that holds no test of the file selects nothing: its dependency does not run.
    let (ran, text) = env.ran(&["specs/b.spec.ts:1"]);
    assert!(ran.is_empty(), "{ran:?}\n{text}");
    // A line that does pulls the dependency in, whole.
    let (ran, text) = env.ran(&["specs/b.spec.ts:15"]);
    assert_eq!(ran, [&all_a[..], &["[b] beta two"]].concat(), "{text}");
}

#[test]
fn test_list_agrees_with_run_on_grep_invert_for_dependencies() {
    let env = RunnerEnv::new("list-grep-invert");
    env.write(
        "playright.config.ts",
        r#"import { defineConfig } from '@crewkit/playright';
export default defineConfig({
  testDir: './specs',
  workers: 1,
  projects: [
    { name: 'setup', testMatch: /setup\.spec\.ts$/ },
    { name: 'app', testMatch: /app\.spec\.ts$/, dependencies: ['setup'] },
  ],
});
"#,
    );
    env.write("specs/setup.spec.ts", &spec(&["setup login", "setup seed"]));
    env.write("specs/app.spec.ts", &spec(&["app home", "app checkout"]));

    // Issue #117: `--grep-invert setup` excludes setup's own titles, but `app` still has
    // selected tests so `setup` runs unfiltered. `--list` must agree with the run.
    let (ran, ran_text) = env.ran(&["--grep-invert", "setup"]);
    let (listed, list_text) = env.listed(&["--grep-invert", "setup"]);
    let expected = [
        "[app] app checkout",
        "[app] app home",
        "[setup] setup login",
        "[setup] setup seed",
    ];
    assert_eq!(ran, expected, "{ran_text}");
    assert_eq!(listed, ran, "list disagreed with run:\nlist:\n{list_text}\nrun:\n{ran_text}");

    // When `--grep-invert` empties the dependent project, the dependency is NOT expanded
    // unfiltered: both `--list` and the run filter `setup` normally.
    let (ran, ran_text) = env.ran(&["--grep-invert", "app"]);
    let (listed, list_text) = env.listed(&["--grep-invert", "app"]);
    assert_eq!(ran, ["[setup] setup login", "[setup] setup seed"], "{ran_text}");
    assert_eq!(listed, ran, "list disagreed with run:\nlist:\n{list_text}\nrun:\n{ran_text}");

    // Excluding everything empties both `--list` and the run.
    let (ran, ran_text) = env.ran(&["--grep-invert", "setup|app"]);
    let (listed, list_text) = env.listed(&["--grep-invert", "setup|app"]);
    assert!(ran.is_empty(), "{ran:?}\n{ran_text}");
    assert_eq!(listed, ran, "list disagreed with run:\nlist:\n{list_text}\nrun:\n{ran_text}");

    // Positive `--grep` targeting the dependent project also agrees between `--list` and run.
    let (ran, ran_text) = env.ran(&["--grep", "checkout"]);
    let (listed, list_text) = env.listed(&["--grep", "checkout"]);
    assert_eq!(
        ran,
        ["[app] app checkout", "[setup] setup login", "[setup] setup seed"],
        "{ran_text}"
    );
    assert_eq!(listed, ran, "list disagreed with run:\nlist:\n{list_text}\nrun:\n{ran_text}");
}

#[test]
fn unnamed_projects_keep_distinct_files_repeats_and_dependencies() {
    let env = RunnerEnv::new("unnamed");
    env.write(
        "playright.config.ts",
        r#"export default {
  testDir: './specs',
  workers: 1,
  projects: [
    { testMatch: /a\.spec\.ts$/, dependencies: ['setup'] },
    { name: 'setup', testMatch: /setup\.spec\.ts$/ },
    { testMatch: /b\.spec\.ts$/, repeatEach: 2 },
  ],
};"#,
    );
    env.write("specs/setup.spec.ts", &spec(&["prepare"]));
    env.write("specs/a.spec.ts", &spec(&["first"]));
    env.write("specs/b.spec.ts", &spec(&["second"]));
    let (ran, text) = env.ran(&[]);
    assert_eq!(ran, ["[] first", "[] second", "[] second", "[setup] prepare"], "{text}");
    let (ran, text) = env.ran(&["--project", "setup"]);
    assert_eq!(ran, ["[setup] prepare"], "{text}");
}

#[test]
fn unnamed_projects_filter_and_write_artifacts_independently() {
    let env = RunnerEnv::new("unnamed-grep");
    env.write(
        "playright.config.ts",
        r#"export default {
  testDir: './specs',
  workers: 1,
  projects: [{ grep: /alpha|shared/ }, { grep: /beta|shared/ }],
};"#,
    );
    env.write(
        "specs/filters.spec.ts",
        r#"import { test } from '@crewkit/playright';
import fs from 'node:fs';
test('alpha', () => {});
test('beta', () => {});
test('shared', ({}, info) => fs.appendFileSync('paths.txt', info.outputDir + '\n'));
"#,
    );
    let (ran, text) = env.ran(&[]);
    assert_eq!(ran, ["[] alpha", "[] beta", "[] shared", "[] shared"], "{text}");
    let paths = std::fs::read_to_string(env.0.project_dir.join("paths.txt")).unwrap();
    assert_eq!(paths.lines().collect::<std::collections::HashSet<_>>().len(), 2);
}

#[test]
fn unnamed_projects_select_their_own_dependencies() {
    let env = RunnerEnv::new("unnamed-deps");
    env.write(
        "playright.config.ts",
        r#"export default {
  testDir: './specs',
  workers: 1,
  projects: [
    { name: 'setup', testMatch: /setup\.spec\.ts$/ },
    { testMatch: /a\.spec\.ts$/, grep: /alpha/, dependencies: ['setup'] },
    { testMatch: /b\.spec\.ts$/, grep: /beta/, dependencies: ['setup'] },
  ],
};"#,
    );
    env.write("specs/setup.spec.ts", &spec(&["prepare"]));
    env.write("specs/a.spec.ts", &spec(&["alpha"]));
    env.write("specs/b.spec.ts", &spec(&["beta"]));
    let (ran, text) = env.ran(&["specs/a.spec.ts", "specs/b.spec.ts"]);
    assert_eq!(ran, ["[] alpha", "[] beta", "[setup] prepare"], "{text}");
}
