//! Narrow only the inferred `cargo test --workspace --locked` task. Cargo's
//! nightly unit graph supplies targets and compilation dependencies. Trace
//! supplies file inputs. Without either, keep the original command.

use std::{
    collections::{BTreeSet, HashMap},
    env,
};

use turborepo_repository::package_graph::PackageName;
use turborepo_run::affected_tests::{
    AffectedTests, AffectedTestsContext, InferredCommand, Narrowed,
};
use turborepo_task_id::TaskId;
use turborepo_trace::{Packages, Repo};

pub(crate) struct CargoAffectedTests;

impl AffectedTests for CargoAffectedTests {
    fn narrow(
        &self,
        cx: &AffectedTestsContext<'_>,
        tasks: &[InferredCommand<'_>],
    ) -> HashMap<TaskId<'static>, Narrowed> {
        let mut narrowed = HashMap::new();
        let cargo: Vec<&InferredCommand<'_>> = tasks
            .iter()
            .filter(|task| is_cargo_workspace_test(&task.argv))
            .collect();
        if cargo.is_empty() || turborepo_trace::supported().is_err() {
            return narrowed;
        }

        let packages = Packages::new(cx.package_graph);
        let repo = Repo {
            root: cx.repo_root,
            cwd: cx.repo_root,
            packages: &packages,
            scm: cx.scm,
            root_turbo_json: cx.root_turbo_json,
            cache_dir: cx.cache_dir,
        };
        let env_ref = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
        for task in cargo {
            let Some(context) = cx
                .package_graph
                .package_task_context(&PackageName::from(task.id.package()))
            else {
                continue;
            };
            let Some(members) = context.task_contract().cargo_workspace_members() else {
                continue;
            };
            let selection = turborepo_rayon_compat::block_in_place(|| {
                turborepo_trace::affected_cargo_packages(
                    &repo,
                    members,
                    env_ref("TURBO_SCM_BASE"),
                    env_ref("TURBO_SCM_HEAD"),
                )
            });
            let selected = match selection {
                Ok(Some(selected)) => selected,
                Ok(None) => continue,
                Err(error) => {
                    note(format!("affected tests: {error}; every test runs"));
                    continue;
                }
            };
            let crates = members.values().cloned().collect();
            let result = narrow_cargo_test(&crates, &selected);
            match &result {
                Narrowed::Args(_) => note(format!(
                    "affected tests: {} runs the tests of {} of {} crates",
                    task.id,
                    selected.len(),
                    crates.len()
                )),
                Narrowed::Skip => note(format!(
                    "affected tests: no test of {} is selected; it does not run",
                    task.id
                )),
            }
            narrowed.insert(task.id.clone(), result);
        }
        narrowed
    }
}

/// Says what was narrowed. On stderr: stdout is the run's (`--dry=json`).
fn note(message: String) {
    turborepo_stdio::stderrln!("{message}");
}

/// Whether `argv` is the inferred command that runs the tests of a whole
/// Cargo workspace.
fn is_cargo_workspace_test(argv: &[String]) -> bool {
    argv == ["cargo", "test", "--workspace", "--locked"]
}

/// What `cargo test --workspace` is narrowed to when only the crates of
/// `selected` have a selected test.
fn narrow_cargo_test(crates: &BTreeSet<String>, selected: &BTreeSet<String>) -> Narrowed {
    if selected.is_empty() {
        return Narrowed::Skip;
    }
    Narrowed::Args(
        crates
            .iter()
            .filter(|name| !selected.contains(*name))
            .flat_map(|name| ["--exclude".to_owned(), name.clone()])
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(command: &str) -> Vec<String> {
        command.split(' ').map(str::to_owned).collect()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn the_inferred_command_that_runs_the_tests_of_a_workspace() {
        assert!(is_cargo_workspace_test(&argv(
            "cargo test --workspace --locked"
        )));
        for no in [
            "cargo test --package=a --locked",
            "cargo clippy --workspace --locked",
            "cargo fmt --all",
            "go test ./...",
            "cargo",
        ] {
            assert!(!is_cargo_workspace_test(&argv(no)), "{no}");
        }
    }

    #[test]
    fn the_crates_without_a_selected_test_are_excluded() {
        let crates = set(&["a", "b", "c", "d"]);
        assert_eq!(
            narrow_cargo_test(&crates, &set(&["b"])),
            Narrowed::Args(argv("--exclude a --exclude c --exclude d"))
        );
        // Every crate is selected: nothing to add.
        assert_eq!(
            narrow_cargo_test(&crates, &crates),
            Narrowed::Args(Vec::new())
        );
    }

    #[test]
    fn a_task_without_a_selected_crate_does_not_run() {
        let crates = set(&["a", "b"]);
        assert_eq!(narrow_cargo_test(&crates, &BTreeSet::new()), Narrowed::Skip);
    }
}
