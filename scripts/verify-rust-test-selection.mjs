// Opt-in end-to-end check. From the repo root with the pinned nightly:
//   cargo build --locked -p turbo --bin turbo
//   node scripts/verify-rust-test-selection.mjs [path/to/turbo]
// Replay HEAD, not local edits, with the supplied binary. The temporary clone
// keeps the caller's source files, Git index, and trace cache out of the test.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  writeFileSync
} from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, resolve, sep } from "node:path";

import {
  cargoShardArgs,
  runnableCrates,
  selectionFromDryRun,
  SKIP
} from "./partition-rust-tests.mjs";

const windows = process.platform === "win32";
const shards = process.platform === "darwin" ? 2 : 3;
const binary = realpathSync(
  process.argv[2] ?? `target/debug/turbo${windows ? ".exe" : ""}`
);
const root = realpathSync(mkdtempSync(join(tmpdir(), "rust-selection-")));
const env = {
  ...process.env,
  TURBO_SCM_BASE: "HEAD",
  TURBO_CACHE: "local:rw",
  TURBO_TELEMETRY_DISABLED: "1"
};
delete env.TURBO_SCM_HEAD;

function run(program, ...args) {
  return execFileSync(program, args, {
    cwd: root,
    env,
    encoding: "utf8",
    maxBuffer: 1 << 28,
    stdio: ["ignore", "pipe", "inherit"]
  });
}

function plan(...args) {
  return JSON.parse(
    run(
      "cargo",
      "test",
      "--locked",
      "--offline",
      "-Z",
      "unstable-options",
      "--unit-graph",
      ...args
    )
  );
}

function target(unit) {
  return `${unit.pkg_id} ${unit.target.kind} ${unit.target.name} (${unit.mode})`;
}

// Use only dep-info from this check, never a glob of stale build outputs.
// rustc writes an empty Make rule for every input, including embedded files.
function compilerInputs() {
  console.log("Collecting compiler inputs with cargo check...");
  const messages = run(
    "cargo",
    "check",
    "--locked",
    "-p",
    "turbo",
    "--tests",
    "--quiet",
    "--message-format=json-render-diagnostics"
  );
  const inputs = new Map();
  for (const line of messages.trim().split("\n")) {
    const artifact = JSON.parse(line);
    if (artifact.reason !== "compiler-artifact") continue;
    const source = artifact.target.src_path;
    if (!source.startsWith(root + sep)) continue;
    const metadata = artifact.filenames.find((name) => name.endsWith(".rmeta"));
    if (!metadata) continue;
    const stem = basename(metadata, ".rmeta").replace(/^lib/, "");
    const depInfo = readFileSync(join(dirname(metadata), `${stem}.d`), "utf8");
    const files = inputs.get(source) ?? new Set();
    for (const rule of depInfo.split(/\r?\n/)) {
      if (rule.endsWith(":")) {
        files.add(resolve(root, rule.slice(0, -1).replaceAll("\\ ", " ")));
      }
    }
    assert(files.has(source), `Missing crate root in ${stem}.d`);
    inputs.set(source, files);
  }
  return inputs;
}

// Follow Cargo's unit edges, including build scripts, binary dependencies and
// doctests. Only integration targets and ordinary libraries below have a
// matching compiler invocation in `cargo check -p turbo --tests`.
function requiredTargets(graph, inputs, path, readers) {
  const affected = new Set();
  const readerPaths = readers.map((reader) => resolve(root, reader));
  const file = resolve(root, path);
  for (const [index, unit] of graph.units.entries()) {
    const source = unit.target.src_path;
    if (
      source === file ||
      inputs.get(source)?.has(file) ||
      readerPaths.includes(source)
    ) {
      affected.add(index);
    }
  }
  let previous;
  do {
    previous = affected.size;
    for (const [index, unit] of graph.units.entries()) {
      if (unit.dependencies.some((dep) => affected.has(dep.index))) {
        affected.add(index);
      }
    }
  } while (previous !== affected.size);
  for (const reader of readerPaths) {
    assert(
      graph.roots.some((i) => graph.units[i].target.src_path === reader),
      `Unknown fixture reader: ${reader}`
    );
  }
  const required = graph.roots
    .filter((i) => affected.has(i))
    .map((i) => target(graph.units[i]));
  assert(
    required.length,
    `No reference targets for ${path}. Check the case and compiler inputs.`
  );
  return required;
}

const plans = new Map();
function selectedTargets(crates) {
  const dry = JSON.parse(
    run(
      binary,
      "--skip-infer",
      "run",
      "test",
      "--filter=turborepo-crates",
      "--dry=json"
    )
  );
  const selection = selectionFromDryRun(dry, crates);
  assert(
    selection.crates.length < crates.length,
    "Unexpected full-workspace fallback"
  );
  const selected = new Set();
  for (let shard = 1; shard <= shards; shard++) {
    const commands = cargoShardArgs({
      ...selection,
      shard,
      total: shards,
      windows
    });
    if (commands === SKIP) continue;
    for (const command of commands.split("\n")) {
      if (!plans.has(command)) {
        const { roots, units } = plan(...command.split(" "));
        plans.set(
          command,
          roots.map((i) => target(units[i]))
        );
      }
      for (const id of plans.get(command)) selected.add(id);
    }
  }
  return selected;
}

function replay() {
  run(
    "git",
    "clone",
    "--quiet",
    "--local",
    "--single-branch",
    resolve(import.meta.dirname, ".."),
    "."
  );
  console.log(
    `Checking ${run("git", "rev-parse", "--short", "HEAD").trim()} with ${binary}`
  );
  run(binary, "--skip-infer", "setup", "--tools-only", "--frozen");
  const inputs = compilerInputs();
  const { packages } = JSON.parse(
    run("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1")
  );
  const crates = packages.map((p) => p.name);
  const graph = plan("--workspace");
  const eligible = new Set(runnableCrates(crates, windows));
  const owners = new Map(packages.map((p) => [p.id, p.name]));
  graph.roots = graph.roots.filter((i) => {
    const owner = owners.get(graph.units[i].pkg_id);
    assert(owner, `Unknown Cargo workspace root: ${target(graph.units[i])}`);
    return eligible.has(owner);
  });
  for (const { target: test, pkg_id } of graph.units) {
    if (owners.get(pkg_id) === "turbo" && test.kind.includes("test")) {
      assert(
        inputs.has(test.src_path),
        `Missing rustc dep-info for ${test.name}`
      );
    }
  }
  console.log(
    `Comparing CI selections with ${graph.roots.length} eligible Cargo roots...`
  );
  const cli = "crates/turborepo/tests";
  const cases = [
    [`${cli}/cargo_workspace_test.rs`],
    [`${cli}/common/mod.rs`],
    ["crates/turborepo-scm/src/manual.rs"],
    ["crates/turborepo-lockfiles/src/berry/resolution.pest"],
    // Runtime reads are absent from rustc's dep-info. Check known consumers.
    [
      `${cli}/snapshots/affected_test__affected_nonexistent_task.snap`,
      [`${cli}/affected_test.rs`]
    ],
    [
      "turborepo-tests/integration/fixtures/cargo_pure_workspace/Cargo.toml",
      [
        "cargo_workspace_test",
        "command_query_test",
        "repository_bootstrap_test"
      ].map((name) => `${cli}/${name}.rs`)
    ]
  ];
  if (!windows) {
    cases.push(["crates/turborepo-trace/src/bin/trace_test_harness.rs"]);
  }
  const failures = [];
  for (const [path, readers = []] of cases) {
    const required = requiredTargets(graph, inputs, path, readers);
    const file = join(root, path);
    const original = readFileSync(file);
    try {
      writeFileSync(file, "\n", { flag: "a" });
      assert.equal(
        run("git", "status", "--porcelain").trim(),
        `M ${path}`,
        "Replay must change only the requested file"
      );
      const selected = selectedTargets(crates);
      const missing = required.filter((id) => !selected.has(id));
      console.log(
        `${path}: ${required.length} required, ${selected.size} selected, ${missing.length} missed`
      );
      for (const id of missing) failures.push(`${path} must select ${id}`);
    } finally {
      writeFileSync(file, original);
    }
  }
  assert.equal(failures.length, 0, failures.join("\n"));
}

try {
  replay();
} finally {
  rmSync(root, { recursive: true, force: true });
}
