#!/usr/bin/env bash
# Vercel CI install command. This repository has no turbo dependency, so CI
# installs the latest turbo canary, then `turbo setup` installs the Rust
# toolchain and the dependencies. `futureFlags.experimentalCargoWorkspaces`
# makes every turbo command run `cargo metadata`, so turbo needs that toolchain.
set -euo pipefail

# Draft only: distinguish an unavailable base from a missing merge base.
printf 'SCM probe: base=%s head=%s\n' "${TURBO_SCM_BASE:-unset}" "${TURBO_SCM_HEAD:-unset}"
printf 'SCM probe: checkout=%s shallow=%s\n' "$(git rev-parse --verify HEAD || echo missing)" "$(git rev-parse --is-shallow-repository || echo unknown)"
printf 'SCM probe: base object=%s\n' "$(git rev-parse --verify "${TURBO_SCM_BASE:-missing}^{commit}" || echo missing)"
printf 'SCM probe: merge base=%s\n' "$(git merge-base "${TURBO_SCM_BASE:-missing}" "${TURBO_SCM_HEAD:-HEAD}" || echo missing)"

runtime="$(dirname "$(pwd)")/.vercel-ci-runtime"
# `bun`, `yarn`, and `corepack` are used by `turborepo-crates#test` integration
# fixtures and are not preinstalled in the Vercel CI image.
npm install --prefix "$runtime" --no-audit --no-fund turbo@canary bun yarn corepack

"$runtime/node_modules/.bin/turbo" setup --frozen
