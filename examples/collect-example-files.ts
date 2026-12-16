import * as fs from "fs";
import * as path from "path";

export interface ExampleFile {
  path: string;
  content: Buffer;
}

const SKIPPED_NAMES = new Set([
  "node_modules",
  ".git",
  ".turbo",
  ".next",
  "dist",
  "build",
  "pnpm-lock.yaml",
  "package-lock.json",
  "yarn.lock"
]);

export function collectExampleFiles(exampleRoot: string): ExampleFile[] {
  const files: ExampleFile[] = [];
  collect(exampleRoot, exampleRoot, files);
  return files;
}

function collect(dir: string, root: string, files: ExampleFile[]): void {
  for (const name of fs.readdirSync(dir)) {
    if (SKIPPED_NAMES.has(name)) {
      continue;
    }

    const fullPath = path.join(dir, name);
    const relativePath = path.relative(root, fullPath);
    const stats = fs.lstatSync(fullPath);

    if (stats.isSymbolicLink()) {
      throw refuse(relativePath, "is a symbolic link");
    }

    if (stats.isDirectory()) {
      collect(fullPath, root, files);
      continue;
    }

    if (!stats.isFile()) {
      throw refuse(relativePath, "is not a regular file");
    }

    files.push({
      path: relativePath,
      content: readRegularFile(fullPath, relativePath)
    });
  }
}

function readRegularFile(fullPath: string, relativePath: string): Buffer {
  // The `lstat` in `collect` and this open are separate syscalls, so the entry
  // can be replaced between them. `O_NOFOLLOW` refuses a link that appears in
  // the gap, `O_NONBLOCK` keeps a FIFO from blocking the open, and the `fstat`
  // check confirms the descriptor is the regular file that gets read.
  const fd = fs.openSync(
    fullPath,
    fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK
  );
  try {
    if (!fs.fstatSync(fd).isFile()) {
      throw refuse(relativePath, "is not a regular file");
    }
    return fs.readFileSync(fd);
  } finally {
    fs.closeSync(fd);
  }
}

function refuse(relativePath: string, reason: string): Error {
  return new Error(
    `Cannot upload example file "${relativePath}": it ${reason}. Only regular files inside the example are uploaded.`
  );
}
