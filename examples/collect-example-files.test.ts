import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import {
  mkdirSync,
  mkdtempSync,
  rmSync,
  symlinkSync,
  writeFileSync
} from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";

import { collectExampleFiles } from "./collect-example-files.ts";

function withTempDir(run: (dir: string) => void): void {
  const dir = mkdtempSync(path.join(tmpdir(), "collect-example-files-"));
  try {
    run(dir);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

function makeExample(dir: string, files: Record<string, string>): string {
  const example = path.join(dir, "example");
  for (const [relativePath, content] of Object.entries(files)) {
    const fullPath = path.join(example, relativePath);
    mkdirSync(path.dirname(fullPath), { recursive: true });
    writeFileSync(fullPath, content);
  }
  return example;
}

test("collects regular files with example-relative paths", () => {
  withTempDir((dir) => {
    const example = makeExample(dir, {
      "package.json": "{}\n",
      "apps/web/index.ts": "export const web = 1;\n",
      "node_modules/dep/index.js": "module.exports = 1;\n"
    });

    const files = collectExampleFiles(example);

    assert.deepEqual(
      files.map((file) => file.path).sort(),
      ["apps/web/index.ts", "package.json"]
    );
    assert.equal(
      files.find((file) => file.path === "package.json")?.content.toString(),
      "{}\n"
    );
  });
});

test("refuses a symlink to a host file outside the example", () => {
  withTempDir((dir) => {
    const secret = path.join(dir, "host-credentials");
    writeFileSync(secret, "host token");
    const example = makeExample(dir, { "package.json": "{}\n" });
    symlinkSync(secret, path.join(example, "credentials.txt"));

    assert.throws(
      () => collectExampleFiles(example),
      /Cannot upload example file "credentials\.txt": it is a symbolic link/
    );
  });
});

test("refuses a symlink to a directory outside the example", () => {
  withTempDir((dir) => {
    const outside = path.join(dir, "outside");
    mkdirSync(outside);
    writeFileSync(path.join(outside, "credentials.txt"), "host token");
    const example = makeExample(dir, { "package.json": "{}\n" });
    symlinkSync(outside, path.join(example, "linked"));

    assert.throws(
      () => collectExampleFiles(example),
      /Cannot upload example file "linked": it is a symbolic link/
    );
  });
});

test("refuses a symlink whose target is inside the example", () => {
  withTempDir((dir) => {
    const example = makeExample(dir, { "package.json": "{}\n" });
    symlinkSync("package.json", path.join(example, "alias.json"));

    assert.throws(
      () => collectExampleFiles(example),
      /Cannot upload example file "alias\.json": it is a symbolic link/
    );
  });
});

test(
  "refuses a non-regular file instead of blocking on it",
  { skip: process.platform === "win32" },
  () => {
    withTempDir((dir) => {
      const example = makeExample(dir, { "package.json": "{}\n" });
      execFileSync("mkfifo", [path.join(example, "pipe")]);

      assert.throws(
        () => collectExampleFiles(example),
        /Cannot upload example file "pipe": it is not a regular file/
      );
    });
  }
);
