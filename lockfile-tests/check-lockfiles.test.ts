import * as assert from "node:assert/strict";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { describe, test } from "node:test";
import { parseFixtureMeta } from "./check-lockfiles";
import { LocalRunner } from "./runners/local";
import type { TestCase } from "./types";

function writeExecutable(dir: string, name: string, script: string): string {
  const filePath = path.join(dir, name);
  fs.writeFileSync(filePath, script, { mode: 0o755 });
  return filePath;
}

function readJsonLines<T>(logPath: string): T[] {
  if (!fs.existsSync(logPath)) return [];
  return fs
    .readFileSync(logPath, "utf-8")
    .trim()
    .split("\n")
    .filter(Boolean)
    .map((line) => JSON.parse(line) as T);
}

async function withStubPath<T>(
  stubBinDir: string,
  fn: () => Promise<T>
): Promise<T> {
  const prevPath = process.env.PATH;
  // Keep Node's own directory on PATH so `#!/usr/bin/env node` stubs resolve.
  const nodeDir = path.dirname(process.execPath);
  process.env.PATH = `${stubBinDir}:${nodeDir}:${prevPath ?? ""}`;
  try {
    return await fn();
  } finally {
    if (prevPath === undefined) {
      delete process.env.PATH;
    } else {
      process.env.PATH = prevPath;
    }
  }
}

describe("parseFixtureMeta", () => {
  test("accepts valid pinned packageManagerVersion values", () => {
    const meta = parseFixtureMeta(
      JSON.stringify({
        packageManager: "pnpm",
        packageManagerVersion: "pnpm@9.15.0",
        lockfileName: "pnpm-lock.yaml"
      }),
      "valid-pnpm"
    );
    assert.equal(meta.packageManager, "pnpm");
    assert.equal(meta.packageManagerVersion, "pnpm@9.15.0");

    const prerelease = parseFixtureMeta(
      JSON.stringify({
        packageManager: "yarn-berry",
        packageManagerVersion: "yarn@4.5.0-rc.1",
        lockfileName: "yarn.lock"
      }),
      "valid-berry"
    );
    assert.equal(prerelease.packageManagerVersion, "yarn@4.5.0-rc.1");
  });

  test("rejects unknown packageManager and shell-injected versions", () => {
    assert.throws(
      () =>
        parseFixtureMeta(
          JSON.stringify({
            packageManager: "sh",
            packageManagerVersion: "pnpm@9.15.0",
            lockfileName: "pnpm-lock.yaml"
          }),
          "bad-pm"
        ),
      /packageManager must be one of/
    );

    for (const badVersion of [
      "pnpm@9.15.0; touch pwned",
      "bun@1.2.0$(id)",
      "npm@10.0.0 && echo hi",
      "pnpm@latest",
      ""
    ]) {
      assert.throws(
        () =>
          parseFixtureMeta(
            JSON.stringify({
              packageManager: "pnpm",
              packageManagerVersion: badVersion,
              lockfileName: "pnpm-lock.yaml"
            }),
            "bad-version"
          ),
        /packageManagerVersion must be a pinned version/,
        `expected rejection for ${JSON.stringify(badVersion)}`
      );
    }
  });
});

describe("LocalRunner subprocess execution", () => {
  test("passes workspace names literally without shell evaluation and runs npm validation steps in order", async () => {
    const tmpRoot = fs.mkdtempSync(
      path.join(os.tmpdir(), "lockfile-runner-test-")
    );
    try {
      const fixtureDir = path.join(tmpRoot, "fixture");
      const stubBin = path.join(tmpRoot, "bin");
      const turboDir = path.join(tmpRoot, "turbo-bin");
      const logPath = path.join(tmpRoot, "invocations.jsonl");
      const markerPath = path.join(tmpRoot, "shell-ran");

      fs.mkdirSync(fixtureDir, { recursive: true });
      fs.mkdirSync(stubBin, { recursive: true });
      fs.mkdirSync(turboDir, { recursive: true });
      fs.writeFileSync(path.join(fixtureDir, "package-lock.json"), "{}");

      const recorder = (binName: string, extraBody = "") =>
        `#!/usr/bin/env node
const fs = require("node:fs");
const path = require("node:path");
fs.appendFileSync(${JSON.stringify(logPath)}, JSON.stringify({ bin: ${JSON.stringify(binName)}, args: process.argv.slice(2) }) + "\\n");
${extraBody}
`;

      writeExecutable(stubBin, "corepack", recorder("corepack"));
      writeExecutable(stubBin, "git", recorder("git"));
      writeExecutable(
        stubBin,
        "npm",
        recorder(
          "npm",
          `if (process.env.STUB_NPM_CI_FAIL === "1" && process.argv[2] === "ci") {
  process.stderr.write("simulated npm ci failure\\n");
  process.exit(1);
}`
        )
      );
      const turboPath = writeExecutable(
        turboDir,
        "turbo",
        recorder(
          "turbo",
          `if (process.argv[2] === "prune") {
  const outJson = path.join(process.cwd(), "out", "json");
  fs.mkdirSync(outJson, { recursive: true });
  fs.writeFileSync(path.join(outJson, "package-lock.json"), "{}");
}`
        )
      );

      const dangerousWorkspace = `web; touch ${markerPath} && $(echo injected)`;
      const testCase: TestCase = {
        fixture: {
          filename: "npm-injection",
          filepath: fixtureDir,
          packageManager: "npm",
          lockfileName: "package-lock.json",
          packageManagerVersion: "npm@10.0.0",
          validateResolution: true
        },
        targetWorkspace: { name: dangerousWorkspace },
        label: "npm-injection → web",
        docker: true,
        production: true
      };

      await withStubPath(stubBin, async () => {
        const runner = new LocalRunner();
        const results = await runner.runFixtureGroup([testCase], turboPath);
        assert.equal(results.length, 1);
        assert.equal(results[0].success, true, results[0].error);
        assert.equal(fs.existsSync(markerPath), false);

        const calls = readJsonLines<{ bin: string; args: string[] }>(logPath);
        const pruneCall = calls.find((c) => c.bin === "turbo");
        assert.deepEqual(pruneCall?.args, [
          "prune",
          dangerousWorkspace,
          "--docker",
          "--production"
        ]);

        const npmCalls = calls.filter((c) => c.bin === "npm");
        // Fixture validation runs ci + ls once, and pruned validation runs ci + ls again.
        assert.deepEqual(
          npmCalls.map((c) => c.args),
          [
            ["ci", "--dry-run", "--ignore-scripts", "--no-audit", "--no-fund"],
            ["ls", "--package-lock-only", "--all"],
            ["ci", "--dry-run", "--ignore-scripts", "--no-audit", "--no-fund"],
            ["ls", "--package-lock-only", "--all"]
          ]
        );

        // When `npm ci` fails, `npm ls` must not execute.
        fs.writeFileSync(logPath, "");
        process.env.STUB_NPM_CI_FAIL = "1";
        try {
          const failingRunner = new LocalRunner();
          const failedResults = await failingRunner.runFixtureGroup(
            [testCase],
            turboPath
          );
          assert.equal(failedResults[0].success, false);
          const failedNpmCalls = readJsonLines<{ bin: string; args: string[] }>(
            logPath
          ).filter((c) => c.bin === "npm");
          assert.deepEqual(
            failedNpmCalls.map((c) => c.args),
            [["ci", "--dry-run", "--ignore-scripts", "--no-audit", "--no-fund"]]
          );
        } finally {
          delete process.env.STUB_NPM_CI_FAIL;
        }
      });
    } finally {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  });

  test("bun provisioning writes downloaded installer and skips bash when curl fails", async () => {
    const tmpRoot = fs.mkdtempSync(
      path.join(os.tmpdir(), "lockfile-bun-test-")
    );
    try {
      const fixtureDir = path.join(tmpRoot, "fixture");
      const stubBin = path.join(tmpRoot, "bin");
      const turboDir = path.join(tmpRoot, "turbo-bin");
      const logPath = path.join(tmpRoot, "bun-invocations.jsonl");

      fs.mkdirSync(fixtureDir, { recursive: true });
      fs.mkdirSync(stubBin, { recursive: true });
      fs.mkdirSync(turboDir, { recursive: true });
      fs.writeFileSync(path.join(fixtureDir, "bun.lock"), "{}");

      writeExecutable(
        stubBin,
        "corepack",
        `#!/usr/bin/env node
process.exit(0);
`
      );
      writeExecutable(
        stubBin,
        "curl",
        `#!/usr/bin/env node
const fs = require("node:fs");
fs.appendFileSync(${JSON.stringify(logPath)}, JSON.stringify({ bin: "curl", args: process.argv.slice(2) }) + "\\n");
if (process.env.STUB_CURL_FAIL === "1") {
  process.stderr.write("download failed\\n");
  process.exit(22);
}
process.stdout.write("#!/bin/sh\\necho installer\\n");
`
      );
      writeExecutable(
        stubBin,
        "bash",
        `#!/usr/bin/env node
const fs = require("node:fs");
const scriptPath = process.argv[2];
const scriptContent = fs.readFileSync(scriptPath, "utf-8");
fs.appendFileSync(${JSON.stringify(logPath)}, JSON.stringify({
  bin: "bash",
  args: process.argv.slice(2),
  bunInstall: process.env.BUN_INSTALL,
  scriptContent
}) + "\\n");
`
      );
      writeExecutable(
        stubBin,
        "bun",
        `#!/usr/bin/env node
process.exit(0);
`
      );
      writeExecutable(
        stubBin,
        "git",
        `#!/usr/bin/env node
process.exit(0);
`
      );
      const turboPath = writeExecutable(
        turboDir,
        "turbo",
        `#!/usr/bin/env node
const fs = require("node:fs");
const path = require("node:path");
const outDir = path.join(process.cwd(), "out");
fs.mkdirSync(outDir, { recursive: true });
fs.writeFileSync(path.join(outDir, "bun.lock"), "{}");
`
      );

      const bunTestCase: TestCase = {
        fixture: {
          filename: "bun-prov",
          filepath: fixtureDir,
          packageManager: "bun",
          lockfileName: "bun.lock",
          packageManagerVersion: "bun@1.2.0"
        },
        targetWorkspace: { name: "web" },
        label: "bun-prov → web"
      };

      await withStubPath(stubBin, async () => {
        const runner = new LocalRunner();
        const okResults = await runner.runFixtureGroup(
          [bunTestCase],
          turboPath
        );
        assert.equal(okResults[0].success, true, okResults[0].error);

        const okCalls = readJsonLines<{
          bin: string;
          args: string[];
          bunInstall?: string;
          scriptContent?: string;
        }>(logPath);
        const curlCall = okCalls.find((c) => c.bin === "curl");
        const bashCall = okCalls.find((c) => c.bin === "bash");
        assert.deepEqual(curlCall?.args, ["-fsSL", "https://bun.sh/install"]);
        assert.equal(bashCall?.args[1], "bun-v1.2.0");
        assert.ok(bashCall?.bunInstall?.endsWith("bun-install"));
        assert.equal(bashCall?.scriptContent, "#!/bin/sh\necho installer\n");

        // When curl fails, bash must never run.
        fs.writeFileSync(logPath, "");
        process.env.STUB_CURL_FAIL = "1";
        try {
          const failingRunner = new LocalRunner();
          await assert.rejects(
            () => failingRunner.runFixtureGroup([bunTestCase], turboPath),
            /Failed to download the bun installer/
          );
          const failCalls = readJsonLines<{ bin: string }>(logPath);
          assert.deepEqual(
            failCalls.map((c) => c.bin),
            ["curl"]
          );
        } finally {
          delete process.env.STUB_CURL_FAIL;
        }
      });
    } finally {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    }
  });
});
