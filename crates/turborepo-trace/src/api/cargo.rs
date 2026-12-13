//! Cargo supplies the compilation graph for the inferred workspace test task.
//! Trace resolves files inside each unit and the inputs read at runtime.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    process::Command,
};

use anyhow::{Context, ensure};
use serde::Deserialize;
use turbopath::{MAX_CONFIG_FILE_BYTES, read_regular_file_bounded};
use turborepo_trace_graph::{
    Change, ChangeKind, EdgeAttr, GraphView, NodeSet, Patch, Phase, RefFlags, RefKind,
};

use super::{
    Error, Repo, Run, host_defaults, repo_command, scm_changes, selection, supported,
    unsupported_config,
};
use crate::affected::Entries;

/// A `--test` filter suppresses all other target kinds, including doctests.
/// Any selected root that cannot be named this way needs the whole package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CargoTests {
    /// Run every target in the package.
    Package,
    /// Run just these integration test binaries, by Cargo target name.
    Integration(BTreeSet<String>),
}

/// `None` leaves the inferred `cargo test --workspace --locked` unchanged.
/// Join Cargo's opaque package IDs to the workspace's existing metadata.
pub fn affected_cargo_packages(
    repo: &Repo<'_>,
    members: &HashMap<String, String>,
    base: Option<String>,
    head: Option<String>,
) -> Result<Option<BTreeMap<String, CargoTests>>, Error> {
    if !cfg!(windows) {
        supported()?;
    }
    if unsupported_config(repo).is_some() || members.is_empty() {
        return Ok(None);
    }
    host_defaults();
    let mut cmd = repo_command(repo);
    cmd.tests = vec!["cargo-test".into()];
    if scm_changes(repo, &mut cmd, base.as_deref(), head.as_deref()).unwrap_or(0) == 0 {
        return Ok(None);
    }
    let plan = TestPlan::load(repo.root.as_std_path(), members)?;
    let doc = selection(cmd, Some(&plan))?;
    if doc.run == Run::All {
        return Ok(None);
    }
    let mut selected = BTreeMap::new();
    for pkg in doc.packages {
        for test in pkg.selected {
            let Some(owners) = plan.roots.get(&test.path) else {
                return Ok(None);
            };
            for root in owners {
                // Another workspace member may be the only reason Cargo
                // enabled this target. Excluding it can invalidate --test.
                if root.requires_features {
                    return Ok(None);
                }
                let tests = selected
                    .entry(root.package.clone())
                    .or_insert_with(|| CargoTests::Integration(BTreeSet::new()));
                if let Some(binary) = &root.integration {
                    if let CargoTests::Integration(names) = tests {
                        names.insert(binary.clone());
                    }
                } else {
                    *tests = CargoTests::Package;
                }
            }
        }
        if pkg.tasks.iter().any(|task| task.unmapped.is_some())
            && let Some(name) = super::package_name(repo.packages, &pkg.dir)
            && members.values().any(|member| member == &name)
        {
            selected.insert(name, CargoTests::Package);
        }
    }
    Ok(Some(selected))
}

#[derive(Deserialize)]
struct UnitGraph {
    version: u32,
    roots: Vec<usize>,
    units: Vec<Unit>,
}

#[derive(Deserialize)]
struct Unit {
    pkg_id: String,
    target: Target,
    mode: String,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
    src_path: String,
}

#[derive(Deserialize)]
struct Dependency {
    index: usize,
}

struct TestRoot {
    package: String,
    integration: Option<String>,
    requires_features: bool,
}

pub(crate) struct TestPlan {
    // Cargo can compile one source as several targets, even in different packages.
    roots: HashMap<String, Vec<TestRoot>>,
    compile_only_packages: BTreeSet<String>,
    // The same source can be built in several modes. Keep ordinary and
    // test-only dependencies distinct even when the source paths coincide.
    deps: BTreeMap<String, BTreeSet<(String, bool)>>,
}

impl TestPlan {
    fn load(root: &Path, members: &HashMap<String, String>) -> anyhow::Result<Self> {
        let output = Command::new("cargo")
            .current_dir(root)
            .args([
                "test",
                "--workspace",
                "--locked",
                "--offline",
                "-Z",
                "unstable-options",
                "--unit-graph",
            ])
            .output()
            .context("could not ask Cargo for the test plan")?;
        ensure!(
            output.status.success(),
            "Cargo test plan unavailable (requires nightly Cargo with --unit-graph): {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let graph: UnitGraph =
            serde_json::from_slice(&output.stdout).context("invalid Cargo unit graph")?;
        ensure!(
            graph.version == 1 && !graph.roots.is_empty(),
            "unsupported or empty Cargo unit graph"
        );
        let mut roots = HashMap::<String, Vec<_>>::new();
        let mut deps = BTreeMap::<String, BTreeSet<_>>::new();
        let path = |unit: &Unit| -> anyhow::Result<String> {
            let path = Path::new(&unit.target.src_path).strip_prefix(root)?;
            Ok(turborepo_trace_core::fs::graph_path(path).into_owned())
        };
        for i in graph.roots {
            let unit = graph.units.get(i).context("invalid Cargo root")?;
            let name = members
                .get(&unit.pkg_id)
                .context("Cargo root missing from metadata")?;
            let binary = (unit.mode == "test" && unit.target.kind == ["test"])
                .then(|| unit.target.name.clone());
            roots.entry(path(unit)?).or_default().push(TestRoot {
                package: name.clone(),
                integration: binary,
                requires_features: !unit.target.required_features.is_empty(),
            });
        }
        for unit in &graph.units {
            if !members.contains_key(&unit.pkg_id) {
                continue;
            }
            let edges = deps.entry(path(unit)?).or_default();
            let test = matches!(unit.mode.as_str(), "test" | "doctest");
            for dep in &unit.dependencies {
                let target = graph
                    .units
                    .get(dep.index)
                    .context("invalid Cargo dependency")?;
                if members.contains_key(&target.pkg_id) {
                    edges.insert((path(target)?, test));
                }
            }
        }
        let manifest = read_regular_file_bounded(root.join("Cargo.toml"), MAX_CONFIG_FILE_BYTES)?;
        let manifest: toml::Table = toml::from_str(&manifest)?;
        let compile_only_packages = manifest
            .get("workspace")
            .and_then(|w| w.get("metadata"))
            .and_then(|m| m.get("turbo"))
            .and_then(|t| t.get("compile-only-integration-test-sources"))
            .map(|value| value.clone().try_into::<BTreeSet<String>>())
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            roots,
            deps,
            compile_only_packages,
        })
    }

    /// Omit only speculative matches for computed reads. Explicit edges and
    /// changes to directory membership still go through normal selection.
    pub(crate) fn compile_only(&self, change: &Change) -> bool {
        change.kind == ChangeKind::Modified
            && self.roots.get(&change.path).is_some_and(|owners| {
                owners.iter().all(|root| {
                    root.integration.is_some() && self.compile_only_packages.contains(&root.package)
                })
            })
    }

    /// Replace only workspace package links. In particular an `include_str!`
    /// of a target's source remains an input regardless of the Cargo graph.
    pub(crate) fn apply(&self, g: &impl GraphView, patch: &mut Patch) -> anyhow::Result<Entries> {
        let node = |path: &str| {
            g.node_by_path(path)
                .with_context(|| format!("Cargo target missing from trace: {path}"))
        };
        let mut set = NodeSet::new(g.node_count());
        for path in self.roots.keys() {
            set.insert(node(path)?);
        }
        for (path, deps) in &self.deps {
            let from = node(path)?;
            // A cut removes *all* links between two files, so never cut a
            // package link that shares its endpoints with e.g. an embed.
            let keep: HashSet<_> = g
                .out_edges(from)
                .filter(|e| e.kind() != RefKind::Package)
                .filter_map(|e| e.to)
                .collect();
            for edge in g.out_edges(from) {
                if edge.kind() == RefKind::Package
                    && let Some(to) = edge.to
                    && self.deps.contains_key(g.path(to))
                    && !keep.contains(&to)
                {
                    patch.cut(from, to);
                }
            }
            for (target, test) in deps {
                let to = node(target)?;
                if from != to {
                    let attr = EdgeAttr::new(RefKind::Package, Phase::Build, RefFlags::NONE);
                    patch.edge(
                        from,
                        to,
                        if *test { attr.test() } else { attr },
                        "cargo test --unit-graph",
                    );
                }
            }
        }
        Ok(Entries {
            set,
            missing: Vec::new(),
        })
    }
}
