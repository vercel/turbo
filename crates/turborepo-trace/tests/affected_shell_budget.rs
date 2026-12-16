//! A task script whose shell expansion budget runs out must not lose a known
//! sibling-package input. The fixture is the budget exhaustion: a generator
//! copies a sibling fixture through stdin to a static output, and a jest test
//! consumes that output. Changing only the fixture must still select the test.
// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::{path::Path, process::Command};

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn selected(root: &Path, changed: &str) -> Vec<String> {
    let args = [
        "affected",
        "--tests",
        "jest",
        "--format",
        "selection",
        "--mode",
        "enforce",
        "--changed",
        changed,
    ];
    let o = Command::new(support::harness())
        .args(args)
        .current_dir(root)
        .output()
        .expect("run the harness");
    assert!(
        o.status.success(),
        "harness {args:?} failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let mut entries = Vec::new();
    for pkg in v["packages"].as_array().into_iter().flatten() {
        for s in pkg["selected"].as_array().into_iter().flatten() {
            let path = s["path"].as_str().or(s.as_str()).unwrap();
            entries.push(path.to_owned());
        }
    }
    entries.sort();
    entries
}

#[test]
fn an_exhausted_expansion_budget_keeps_a_sibling_fixture_input() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"]}"#,
    );
    write(
        r,
        "turbo.json",
        r#"{"tasks":{"generate":{"outputs":["dist/**"]},"test":{}}}"#,
    );
    write(
        r,
        "packages/fixtures/package.json",
        r#"{"name":"@acme/fixtures","version":"1.0.0"}"#,
    );
    write(r, "packages/fixtures/data.json", "{\"value\":1}\n");
    let mut script = format!("A={}", "x".repeat(4096));
    // The first 16 expansions fill the 64 KiB argument budget; the 17th
    // exhausts it. Paths in the remaining redirections stay known through
    // their own budget, including the generated output.
    script.push_str("; echo");
    for _ in 0..17 {
        script.push_str(" $A");
    }
    script.push_str("; F=../fixtures/data.json; O=dist/out.js; node gen.js < $F > $O");
    let package = serde_json::json!({
        "name": "@acme/app",
        "version": "1.0.0",
        "scripts": { "generate": script }
    });
    write(
        r,
        "packages/app/package.json",
        &serde_json::to_string(&package).unwrap(),
    );
    write(
        r,
        "packages/app/gen.js",
        "require('node:fs').writeFileSync('dist/out.js', 'module.exports = { value: 1 };\\n');\n",
    );
    write(
        r,
        "packages/app/dist/out.js",
        "module.exports = { value: 1 };\n",
    );
    write(
        r,
        "apps/web/package.json",
        r#"{"name":"web","private":true,"scripts":{"test":"jest"}}"#,
    );
    write(r, "apps/web/jest.config.js", "module.exports = {};\n");
    write(
        r,
        "apps/web/lib/entry.test.js",
        "const { value } = require('../../../packages/app/dist/out.js');\ntest('value', () => \
         expect(value).toBe(1));\n",
    );
    write(
        r,
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: pnpm \
         --filter @acme/app generate\n      - run: pnpm --filter web test\n",
    );
    assert_eq!(
        selected(r, "packages/fixtures/data.json"),
        ["apps/web/lib/entry.test.js"]
    );
}

#[test]
fn an_exhausted_nested_script_budget_keeps_a_sibling_fixture_input() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"]}"#,
    );
    write(
        r,
        "turbo.json",
        r#"{"tasks":{"generate":{"outputs":["dist/**"]},"test":{}}}"#,
    );
    write(
        r,
        "packages/fixtures/package.json",
        r#"{"name":"@acme/fixtures","version":"1.0.0"}"#,
    );
    write(r, "packages/fixtures/data.json", "{\"value\":1}\n");
    write(
        r,
        "packages/app/package.json",
        &serde_json::to_string(&serde_json::json!({
            "name": "@acme/app",
            "version": "1.0.0",
            "scripts": { "generate": "bash gen.sh" }
        }))
        .unwrap(),
    );
    let mut script = format!("A={}\n", "x".repeat(4096));
    // The first 16 expansions fill the 64 KiB argument budget; the 17th
    // exhausts it. The command reads a sibling fixture through a dynamic
    // argument, so the nested parse must widen its fallback to the repository.
    script.push_str(&format!("echo {}\n", "$A ".repeat(17)));
    script.push_str("F=../fixtures/data.json\nO=dist/out.js\ncat $F > $O\n");
    write(r, "packages/app/gen.sh", &script);
    write(
        r,
        "packages/app/dist/out.js",
        "module.exports = { value: 1 };\n",
    );
    write(
        r,
        "apps/web/package.json",
        r#"{"name":"web","private":true,"scripts":{"test":"jest"}}"#,
    );
    write(r, "apps/web/jest.config.js", "module.exports = {};\n");
    write(
        r,
        "apps/web/lib/entry.test.js",
        "const { value } = require('../../../packages/app/dist/out.js');\ntest('value', () => \
         expect(value).toBe(1));\n",
    );
    write(
        r,
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: pnpm \
         --filter @acme/app generate\n      - run: pnpm --filter web test\n",
    );
    assert_eq!(
        selected(r, "packages/fixtures/data.json"),
        ["apps/web/lib/entry.test.js"]
    );
}
