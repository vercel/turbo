//! A task script whose shell expansion budget runs out must not lose a known
//! sibling-package input. The fixture is the budget exhaustion: a generator
//! copies a sibling fixture through stdin to a static output, and a jest test
//! consumes that output. Changing only the fixture must still select the test.
// Test code: helpers outside `#[test]` functions unwrap and expect as the tests do.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{path::Path, process::Command};

use crate::support;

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
    write(r, "turbo.json", r#"{"tasks":{"generate":{},"test":{}}}"#);
    write(
        r,
        "packages/fixtures/package.json",
        r#"{"name":"@acme/fixtures","version":"1.0.0"}"#,
    );
    write(r, "packages/fixtures/data.json", "{\"value\":1}\n");
    let mut script = format!("A={}", "x".repeat(4096));
    // The first 16 expansions fill the 64 KiB argument budget; the 17th
    // exhausts it. The generated output redirect must stay known.
    for _ in 0..17 {
        script.push_str("; echo $A");
    }
    script.push_str("; O=dist/out.js; node gen.js < ../fixtures/data.json > $O");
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
    write(r, "turbo.json", r#"{"tasks":{"generate":{},"test":{}}}"#);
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
    script.push_str("F=../fixtures/data.json\nD=dist\nO=$D/out.js\ncat $F > $O\n");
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

#[test]
fn an_exhausted_recovery_budget_keeps_output_arguments() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"]}"#,
    );
    write(r, "turbo.json", r#"{"tasks":{"generate":{},"test":{}}}"#);
    let mut script = format!("A={}", "x".repeat(4096));
    // Exhaust the main argument budget, then the recovery budget, while the
    // output path variable remains short enough to resolve.
    for _ in 0..17 {
        script.push_str("; echo $A");
    }
    for _ in 0..17 {
        script.push_str("; B=$A");
    }
    script.push_str("; D=dist; O=$D/out.js; esbuild src/index.js --outfile=$O");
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
    write(r, "packages/app/src/index.js", "export const value = 1;\n");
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
        selected(r, "packages/app/src/index.js"),
        ["apps/web/lib/entry.test.js"]
    );
}

#[test]
fn an_inline_command_over_the_word_limit_keeps_its_output_redirect() {
    let plain = "x".repeat(70_000);
    let scripts = [
        format!(
            "CMD=\"node gen.js --pad={plain} < ../fixtures/data.json > dist/out.js\"; bash -c \
             \"$CMD\""
        ),
        format!(
            "A={plain}; bash -c \"node gen.js --pad=$A < ../fixtures/data.json > dist/out.js\""
        ),
    ];
    for script in scripts {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(
            r,
            "package.json",
            r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"]}"#,
        );
        write(r, "turbo.json", r#"{"tasks":{"generate":{},"test":{}}}"#);
        write(
            r,
            "packages/fixtures/package.json",
            r#"{"name":"@acme/fixtures","version":"1.0.0"}"#,
        );
        write(r, "packages/fixtures/data.json", "{\"value\":1}\n");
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
            "require('node:fs').writeFileSync('dist/out.js', 'module.exports = { value: 1 \
             };\\n');\n",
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
}

#[test]
fn a_rejected_command_assignment_keeps_its_output_redirect() {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"]}"#,
    );
    write(r, "turbo.json", r#"{"tasks":{"generate":{},"test":{}}}"#);
    write(
        r,
        "packages/fixtures/package.json",
        r#"{"name":"@acme/fixtures","version":"1.0.0"}"#,
    );
    write(r, "packages/fixtures/data.json", "{\"value\":1}\n");
    // The second expansion of PAD crosses the 64 KiB recovery-word cap while
    // assigning CMD. The rejected command template must keep its literal
    // redirect so importers of the generated file still link to the generator.
    let pad = "x".repeat(40_000);
    let script = format!(
        "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > dist/out.js\"; \
         bash -c \"$CMD\""
    );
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

fn assert_generated_output_links_consumer(label: &str, script: &str) {
    assert_generated_output_links_consumer_changed(label, script, "packages/fixtures/data.json");
}

fn assert_generated_output_links_consumer_changed(label: &str, script: &str, changed: &str) {
    assert_generated_output_links_consumer_at(
        label,
        script,
        changed,
        "packages/app/dist/out.js",
        "../../../packages/app/dist/out.js",
    );
}

fn assert_generated_output_links_consumer_at(
    label: &str,
    script: &str,
    changed: &str,
    generated: &str,
    require_spec: &str,
) {
    let d = tempfile::tempdir().unwrap();
    let r = d.path();
    write(
        r,
        "package.json",
        r#"{"name":"root","private":true,"workspaces":["packages/*","apps/*"]}"#,
    );
    write(r, "turbo.json", r#"{"tasks":{"generate":{},"test":{}}}"#);
    write(
        r,
        "packages/fixtures/package.json",
        r#"{"name":"@acme/fixtures","version":"1.0.0"}"#,
    );
    write(r, "packages/fixtures/data.json", "{\"value\":1}\n");
    if changed.starts_with("packages/fixtures/") && changed != "packages/fixtures/data.json" {
        write(r, changed, "{\"value\":1}\n");
    }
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
    write(r, "packages/app/src/index.js", "export const value = 1;\n");
    write(
        r,
        "packages/app/gen.js",
        "require('node:fs').writeFileSync('dist/out.js', 'module.exports = { value: 1 };\\n');\n",
    );
    if generated.starts_with("packages/shared/") {
        write(
            r,
            "packages/shared/package.json",
            r#"{"name":"@acme/shared","version":"1.0.0"}"#,
        );
    }
    write(r, generated, "module.exports = { value: 1 };\n");
    write(
        r,
        "apps/web/package.json",
        r#"{"name":"web","private":true,"scripts":{"test":"jest"}}"#,
    );
    write(r, "apps/web/jest.config.js", "module.exports = {};\n");
    write(
        r,
        "apps/web/lib/entry.test.js",
        &format!(
            "const {{ value }} = require('{require_spec}');\ntest('value', () => \
             expect(value).toBe(1));\n"
        ),
    );
    write(
        r,
        ".github/workflows/ci.yml",
        "on: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: pnpm \
         --filter @acme/app generate\n      - run: pnpm --filter web test\n",
    );
    assert_eq!(
        selected(r, changed),
        ["apps/web/lib/entry.test.js"],
        "{label}"
    );
}

#[test]
fn nested_default_and_copied_command_assignments_keep_output_redirects() {
    let pad = "x".repeat(40_000);
    let word_pad = "x".repeat(4_200);
    let scripts = [
        format!(
            "CMD=\"node gen.js --pad={word_pad} < ../fixtures/data.json > dist/out.js\"; \
             FALLBACK=fallback; bash -c \"${{CMD:-${{FALLBACK}}}}\""
        ),
        format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > dist/out.js\"; \
             NEXT=\"$CMD\"; bash -c \"$NEXT\""
        ),
        format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; NEXT1=\"$CMD\"; \
             NEXT2=\"$NEXT1\"; bash -c \"$NEXT2\""
        ),
        format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > dist/out.js\"; NEXT=\"$CMD\"; \
             CMD=\"node gen.js --pad=$PAD$PAD > dist/other.js\"; bash -c \"$NEXT\""
        ),
    ];
    for (i, script) in scripts.iter().enumerate() {
        assert_generated_output_links_consumer(&format!("script {i}"), script);
    }

    let scripts = [
        format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > dist/out.js\"; \
             args=(bash -c \"$CMD\"); CMD=true; \"${{args[@]}}\""
        ),
        format!(
            "PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD < ../fixtures/data.json > dist/out.js\"; \
             CMD=unused bash -c \"$CMD\""
        ),
    ];
    for (i, script) in scripts.iter().enumerate() {
        assert_generated_output_links_consumer(&format!("array/prefix script {i}"), script);
    }
}

#[test]
fn unset_function_cleanup_preserves_output_variable_links() {
    assert_generated_output_links_consumer(
        "unset -f output variable",
        "OUT=dist/out.js; unset -f OUT; node gen.js < ../fixtures/data.json > $OUT",
    );
}

#[test]
fn exhausted_argument_budget_keeps_short_output_redirect_links() {
    let pad = "x".repeat(4096);
    for suffix in ["O=dist/out.js;", "D=dist; O=$D/out.js;"] {
        let mut script = format!("A={pad}; ");
        for _ in 0..144 {
            script.push_str("B=$A; ");
        }
        script.push_str(&format!(
            "{suffix} node gen.js < ../fixtures/data.json > $O"
        ));
        assert_generated_output_links_consumer("exhausted argument budget output", &script);
    }
}

#[test]
fn repeated_ignored_commands_keep_large_command_output_links() {
    let command = format!(
        "node gen.js --pad={} < ../fixtures/data.json > dist/out.js",
        "x".repeat(70_000)
    );
    let mut script = format!("CMD='{command}'; ");
    for _ in 0..80 {
        script.push_str("echo \"$CMD\"; ");
    }
    script.push_str("bash -c \"$CMD\"");
    assert_generated_output_links_consumer("repeated ignored command snapshots", &script);
}

#[test]
fn explicit_unset_default_keeps_output_links() {
    assert_generated_output_links_consumer(
        "explicit unset default",
        r#"unset OUT; sh -c "node gen.js < ../fixtures/data.json > ${OUT:-dist}/out.js""#,
    );
    assert_generated_output_links_consumer(
        "explicit unset nested default",
        "F=../fixtures/data.json; unset OUT; cat < ${OUT:-$F} > dist/out.js",
    );
    assert_generated_output_links_consumer(
        "explicit unset default argument",
        "unset F; D=../fixtures/data.json; cat ${F:-$D} > dist/out.js",
    );
    assert_generated_output_links_consumer_at(
        "quoted default fixture with spaces",
        r#"unset F; sh -c "cat ${F:-'../fixtures/data file.json'} > dist/out.js""#,
        "packages/fixtures/data file.json",
        "packages/app/dist/out.js",
        "../../../packages/app/dist/out.js",
    );
    assert_generated_output_links_consumer_at(
        "quoted default node fixture with spaces",
        r#"unset F; sh -c "node gen.js < ${F:-'../fixtures/data file.json'} > dist/out.js""#,
        "packages/fixtures/data file.json",
        "packages/app/dist/out.js",
        "../../../packages/app/dist/out.js",
    );
    assert_generated_output_links_consumer(
        "subshell unset state",
        r#"OUT=../fixtures; (unset OUT); node gen.js < "$OUT/data.json" > dist/out.js"#,
    );
    assert_generated_output_links_consumer(
        "pipeline unset state",
        r#"OUT=../fixtures; unset OUT | cat; node gen.js < "$OUT/data.json" > dist/out.js"#,
    );
    assert_generated_output_links_consumer(
        "brace group pipeline reassignment",
        r#"OUT=../stale; node gen.js | { OUT=../fixtures; cat "$OUT/data.json" > dist/out.js; }"#,
    );
    assert_generated_output_links_consumer(
        "background unset state",
        r#"OUT=../fixtures; unset OUT & node gen.js < "$OUT/data.json" > dist/out.js"#,
    );
    assert_generated_output_links_consumer(
        "background and-list state",
        r#"OUT=../fixtures; unset OUT && OUT=../other & node gen.js < "$OUT/data.json" > dist/out.js"#,
    );
    assert_generated_output_links_consumer_at(
        "empty default with spaces",
        r#"A=; node gen.js < "${A:-../fixtures/a b.txt}" > dist/out.js"#,
        "packages/fixtures/a b.txt",
        "packages/app/dist/out.js",
        "../../../packages/app/dist/out.js",
    );
}

#[test]
fn array_overflow_keeps_literal_output_links() {
    assert_generated_output_links_consumer(
        "array overflow output summary",
        "cmd=(node gen.js --outfile=dist/out.js); cmd+=(-a); cmd+=(-b); cmd+=(-c); cmd+=(-d); \
         \"${cmd[@]}\" < ../fixtures/data.json",
    );
}

#[test]
fn output_recovery_budget_exhaustion_still_selects_consumers() {
    let pad = "x".repeat(4096);
    let mut script = format!("A={pad}; ");
    for _ in 0..209 {
        script.push_str("B=$A; ");
    }
    script.push_str("O=dist/out.js; node gen.js < ../fixtures/data.json > $O");
    assert_generated_output_links_consumer("output recovery fallback", &script);
}

#[test]
fn repeated_command_snapshot_reuse_keeps_output_links() {
    let noop = format!("echo {}", "x".repeat(40_960 - 5));
    let command = format!(
        "node gen.js --pad={} < ../fixtures/data.json > dist/out.js",
        "x".repeat(60_000)
    );
    let mut script = format!("NOOP='{noop}'; CMD='{command}'; ");
    for _ in 0..120 {
        script.push_str("bash -c \"$NOOP\"; ");
    }
    script.push_str("bash -c \"$CMD\"");
    assert_generated_output_links_consumer("snapshot reuse", &script);
}

#[test]
fn array_copy_budget_exhaustion_keeps_output_links() {
    let pad = "x".repeat(4096);
    let mut script = format!("PAD={pad}; noise=(echo \"$PAD\"); ");
    for _ in 0..256 {
        script.push_str("\"${noise[@]}\"; ");
    }
    script.push_str(
        "build=(esbuild src/index.js --outfile=dist/out.js \"--define:PAD=$PAD\"); \"${build[@]}\"",
    );
    assert_generated_output_links_consumer_changed(
        "array copy budget output",
        &script,
        "packages/app/src/index.js",
    );
}

#[test]
fn single_quoted_unresolved_substitution_stays_dynamic() {
    assert_generated_output_links_consumer(
        "single-quoted substitution",
        r#"OUT=$(mktemp); bash -c "node gen.js < ../fixtures/data.json > '$OUT'""#,
    );
}

#[test]
fn partial_array_copy_keeps_all_output_summaries() {
    let pad = "x".repeat(4096);
    let define = "y".repeat(2000);
    let mut script = format!("PAD={pad}; noise=(echo \"$PAD\"); ");
    for _ in 0..255 {
        script.push_str("\"${noise[@]}\"; ");
    }
    script.push_str(&format!(
        "cmd=(esbuild src/index.js --outfile=dist/first.js \"--define:PAD={define}\"); \
         cmd=(esbuild src/index.js --outfile=dist/out.js \"--define:PAD={define}\"); \
         \"${{cmd[@]}}\""
    ));
    assert_generated_output_links_consumer_changed(
        "partial array copy output",
        &script,
        "packages/app/src/index.js",
    );
}

#[test]
fn dropped_array_alternative_marks_unknown_outputs() {
    let pad = "x".repeat(4096);
    let define = "y".repeat(2000);
    let mut script = format!("PAD={pad}; noise=(echo \"$PAD\"); ");
    for _ in 0..255 {
        script.push_str("\"${noise[@]}\"; ");
    }
    script.push_str(&format!(
        "cmd=(esbuild src/index.js --outfile=dist/first.js '--define:PAD={define}'); cmd=(bash -c \
         'cat src/index.js > dist/out.js; : <{define}>'); \"${{cmd[@]}}\""
    ));
    assert_generated_output_links_consumer_changed(
        "dropped array alternative unknown output",
        &script,
        "packages/app/src/index.js",
    );
}

#[test]
fn unknown_capped_output_covers_sibling_package() {
    let pad = "x".repeat(40_000);
    let mut script =
        format!("PAD={pad}; CMD=\"node gen.js --pad=$PAD$PAD > ../shared/generated.js\"; ");
    for _ in 0..33 {
        script.push_str("CMD=\"$CMD\"; ");
    }
    script.push_str("bash -c \"$CMD\"");
    assert_generated_output_links_consumer_at(
        "sibling unknown output",
        &script,
        "packages/app/src/index.js",
        "packages/shared/generated.js",
        "../../../packages/shared/generated.js",
    );
}

#[test]
fn apostrophe_quote_tracking_keeps_unknown_output_links() {
    for script in [
        r#"X=$(mktemp -d); sh -c "echo \"don't\" > $X/out.js""#,
        r#"X=$(mktemp -d); sh -c "echo don\'t > $X/out.js""#,
    ] {
        assert_generated_output_links_consumer_changed(
            "apostrophe quote tracking",
            script,
            "packages/app/src/index.js",
        );
    }
}
