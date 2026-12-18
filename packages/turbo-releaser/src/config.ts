import releasePackagesJson from "./release-packages.json";
import type { Platform } from "./types";

export interface ReleasePackage {
  readonly name: string;
  readonly directory: string;
  readonly tarball: string;
}

export const supportedPlatforms: Array<Platform> = [
  { os: "darwin", arch: "x64" },
  { os: "darwin", arch: "arm64" },
  { os: "linux", arch: "x64" },
  { os: "linux", arch: "arm64" },
  { os: "windows", arch: "x64" },
  { os: "windows", arch: "arm64" }
];

export const nativePackagePrefix = "@turbo";

export const releasePackages: ReadonlyArray<ReleasePackage> =
  releasePackagesJson;

export const releaseBuildFilters = releasePackages
  .filter(({ name }) => name !== "turbo")
  .map(({ name }) => name);
