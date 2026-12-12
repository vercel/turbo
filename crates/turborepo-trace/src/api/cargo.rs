//! Cargo supplies the compilation graph for the inferred workspace test task.
//! Trace resolves files inside each unit and the inputs read at runtime.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::Path,
    process::Command,
};

use anyhow::{Context, ensure};
use serde::Deserialize;
use turborepo_trace_graph::{EdgeAttr, GraphView, NodeSet, Patch, Phase, RefFlags, RefKind};

use super::{
    Error, Repo, Run, host_defaults, repo_command, scm_changes, selection, supported,
    unsupported_config,
};
use crate::affected::Entries;

/// `None` leaves the inferred `cargo test --workspace --locked` unchanged.
/// Join Cargo's opaque package IDs to the workspace's existing metadata.
pub fn affected_cargo_packages(
    repo: &Repo<'_>,
    members: &HashMap<String, String>,
    base: Option<String>,
    head: Option<String>,
) -> Result<Option<BTreeSet<String>>, Error> {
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
    let mut selected = BTreeSet::new();
    for pkg in doc.packages {
        for test in pkg.selected {
            let Some(owners) = plan.roots.get(&test.path) else {
                return Ok(None);
            };
            selected.extend(owners.iter().cloned());
        }
        if pkg.tasks.iter().any(|task| task.unmapped.is_some())
            && let Some(name) = super::package_name(repo.packages, &pkg.dir)
            && members.values().any(|member| member == &name)
        {
            selected.insert(name);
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
    src_path: String,
}

#[derive(Deserialize)]
struct Dependency {
    index: usize,
}

pub(crate) struct TestPlan {
    roots: HashMap<String, BTreeSet<String>>,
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
        let mut roots = HashMap::<String, BTreeSet<String>>::new();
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
            roots.entry(path(unit)?).or_default().insert(name.clone());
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
        Ok(Self { roots, deps })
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
