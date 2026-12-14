#!/usr/bin/env bash
# Vercel CI install command. This repository has no turbo dependency, so CI
# installs the latest turbo canary, then `turbo setup` installs the Rust
# toolchain and the dependencies. `futureFlags.experimentalCargoWorkspaces`
# makes every turbo command run `cargo metadata`, so turbo needs that toolchain.
set -euo pipefail

# TODO: Vercel CI fetches the commit by SHA without creating origin/main.
git fetch --no-tags --depth=100 \
  https://github.com/vercel/turborepo.git \
  refs/heads/main:refs/remotes/origin/main ||
  echo 'Could not fetch origin/main; falling back to all Rust tests.' >&2

runtime="$(dirname "$(pwd)")/.vercel-ci-runtime"
# `bun`, `yarn`, and `corepack` are used by `turborepo-crates#test` integration
# fixtures and are not preinstalled in the Vercel CI image.
npm install --prefix "$runtime" --no-audit --no-fund turbo@canary bun yarn corepack

"$runtime/node_modules/.bin/turbo" setup --frozen
