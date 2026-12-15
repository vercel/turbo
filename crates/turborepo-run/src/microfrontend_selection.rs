//! Narrows a run to the microfrontends applications picked from an
//! interactive checklist.
//!
//! Applications left unchecked never start, so the local proxy routes their
//! paths to the configured fallback instead.

use std::collections::HashSet;

use itertools::Itertools;
use turborepo_microfrontends_config::MicrofrontendsConfigs;
use turborepo_repository::package_graph::PackageName;
use turborepo_task_filter::retain_execution_closure;
use turborepo_task_id::{TaskId, TaskName};
use turborepo_ui::{BOLD, CYAN, ColorConfig};

use crate::{Error, builder::RunEngine};

/// A microfrontends application whose development task is about to run.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Application {
    name: String,
    task: TaskId<'static>,
}

impl Application {
    fn label(&self) -> String {
        if self.name == self.task.package() {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, self.task.package())
        }
    }
}

/// The tasks a run was asked for, and the packages a task requested by bare
/// name applies to.
pub(crate) struct RequestedTasks<'a> {
    pub requests: &'a [TaskName<'a>],
    pub packages_in_scope: &'a HashSet<PackageName>,
}

impl RequestedTasks<'_> {
    fn names_across_scope(&self, task: &TaskId) -> bool {
        self.packages_in_scope
            .contains(&PackageName::from(task.package()))
            && self
                .requests
                .iter()
                .any(|request| request.package().is_none() && request.task() == task.task())
    }

    fn names_explicitly(&self, task: &TaskId) -> bool {
        self.requests
            .iter()
            .filter_map(TaskName::task_id)
            .any(|requested| requested == *task)
    }
}

/// The applications worth offering a choice between, ordered by name.
///
/// An application qualifies when its development task is in the engine
/// because the task was requested by bare name. A `package#task` request
/// already names the application, so it is never offered.
pub(crate) fn selectable_applications(
    engine: &RunEngine,
    configs: &MicrofrontendsConfigs,
    requested: &RequestedTasks,
) -> Vec<Application> {
    configs
        .development_tasks()
        .filter(|(task, _)| engine.task_definition(task).is_some())
        .filter(|(task, _)| requested.names_across_scope(task) && !requested.names_explicitly(task))
        .map(|(task, name)| Application {
            name: name.to_owned(),
            task: task.clone(),
        })
        .sorted()
        .dedup()
        .collect()
}

/// Drops the given applications from the engine, together with the
/// dependencies and `with` siblings that only they needed.
pub(crate) fn remove_applications(
    engine: RunEngine,
    requested: &RequestedTasks,
    removed: &[&Application],
) -> RunEngine {
    let removed_tasks: HashSet<_> = removed
        .iter()
        .map(|application| &application.task)
        .collect();
    let entrypoints = engine
        .task_ids()
        .filter(|task| requested.names_across_scope(task) || requested.names_explicitly(task))
        .filter(|task| !removed_tasks.contains(task))
        .cloned()
        .collect();
    retain_execution_closure(engine, entrypoints)
}

/// Packages that left the run entirely because their application was removed.
pub(crate) fn packages_without_tasks(
    engine: &RunEngine,
    removed: &[&Application],
) -> HashSet<PackageName> {
    let remaining: HashSet<_> = engine.task_ids().map(TaskId::package).collect();
    removed
        .iter()
        .map(|application| application.task.package())
        .filter(|package| !remaining.contains(package))
        .map(PackageName::from)
        .collect()
}

/// Asks which applications to run. Returns the ones to leave out, which is
/// none of them when the prompt is dismissed.
pub(crate) fn prompt_for_removals(
    applications: &[Application],
    color_config: ColorConfig,
) -> Result<Vec<&Application>, Error> {
    let prompt = format!(
        "{}\n  {}",
        color_config.apply(BOLD.apply_to("Which microfrontends applications do you want to run?")),
        color_config.apply(CYAN.apply_to("[Space to toggle, Enter to confirm]"))
    );
    let labels: Vec<_> = applications.iter().map(Application::label).collect();
    let kept = turborepo_ui::prompt_checklist(&prompt, &labels)?;
    Ok(kept.map_or_else(Vec::new, |kept| {
        applications
            .iter()
            .enumerate()
            .filter(|(index, _)| !kept.contains(index))
            .map(|(_, application)| application)
            .collect()
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use pretty_assertions::assert_eq;
    use turborepo_engine::Building;
    use turborepo_errors::Spanned;
    use turborepo_microfrontends::TurborepoMfeConfig;
    use turborepo_types::TaskDefinition;

    use super::*;

    fn task(package: &'static str, task: &'static str) -> TaskId<'static> {
        TaskId::new(package, task)
    }

    fn with(siblings: &[&'static str]) -> TaskDefinition {
        TaskDefinition {
            with: Some(
                siblings
                    .iter()
                    .map(|sibling| Spanned::new(TaskName::from(*sibling)))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn engine(
        tasks: &[(TaskId<'static>, TaskDefinition)],
        dependencies: &[(TaskId<'static>, TaskId<'static>)],
    ) -> RunEngine {
        let mut engine: turborepo_engine::Engine<Building, TaskDefinition> =
            turborepo_engine::Engine::new();
        for (task, definition) in tasks {
            engine.get_index(task);
            engine.add_definition(task.clone(), definition.clone());
        }
        for (dependent, dependency) in dependencies {
            let dependent = engine.get_index(dependent);
            let dependency = engine.get_index(dependency);
            engine.task_graph_mut().add_edge(dependent, dependency, ());
        }
        engine.seal()
    }

    /// `web` owns a configuration with the applications `web`, `docs`, and
    /// `marketing`, where `marketing` lives in the `site` package.
    fn configs() -> MicrofrontendsConfigs {
        MicrofrontendsConfigs::from_configs(
            HashSet::from(["web", "docs", "site"]),
            [(
                "web",
                TurborepoMfeConfig::from_str(
                    r#"{
                        "applications": {
                            "web": {},
                            "docs": {"routing": [{"paths": ["/docs"]}]},
                            "marketing": {
                                "packageName": "site",
                                "routing": [{"paths": ["/blog"]}]
                            }
                        }
                    }"#,
                    "microfrontends.json",
                )
                .map(Some),
            )]
            .into_iter(),
            HashMap::from([("web", true)]),
        )
        .unwrap()
        .unwrap()
    }

    /// Every application's `dev` task runs alongside the `web#proxy` task,
    /// and `docs#dev` additionally needs `ui#build`.
    fn dev_engine() -> RunEngine {
        engine(
            &[
                (task("web", "dev"), with(&["web#proxy"])),
                (task("docs", "dev"), with(&["web#proxy"])),
                (task("site", "dev"), with(&["web#proxy"])),
                (task("api", "dev"), TaskDefinition::default()),
                (task("web", "proxy"), TaskDefinition::default()),
                (task("ui", "build"), TaskDefinition::default()),
            ],
            &[(task("docs", "dev"), task("ui", "build"))],
        )
    }

    fn scope(packages: &[&str]) -> HashSet<PackageName> {
        packages.iter().copied().map(PackageName::from).collect()
    }

    fn task_ids(engine: &RunEngine) -> Vec<String> {
        engine
            .task_ids()
            .map(ToString::to_string)
            .sorted()
            .collect()
    }

    fn labels(applications: &[Application]) -> Vec<String> {
        applications.iter().map(Application::label).collect()
    }

    #[test]
    fn offers_every_application_started_by_a_bare_task_request() {
        let requests = [TaskName::from("dev")];
        let packages_in_scope = scope(&["web", "docs", "site", "api"]);
        let requested = RequestedTasks {
            requests: &requests,
            packages_in_scope: &packages_in_scope,
        };

        let applications = selectable_applications(&dev_engine(), &configs(), &requested);

        assert_eq!(labels(&applications), ["docs", "marketing (site)", "web"]);
    }

    #[test]
    fn does_not_offer_applications_outside_the_package_scope() {
        let requests = [TaskName::from("dev")];
        let packages_in_scope = scope(&["docs"]);
        let requested = RequestedTasks {
            requests: &requests,
            packages_in_scope: &packages_in_scope,
        };

        let applications = selectable_applications(&dev_engine(), &configs(), &requested);

        assert_eq!(labels(&applications), ["docs"]);
    }

    #[test]
    fn does_not_offer_applications_requested_by_package() {
        let requests = [TaskName::from("dev"), TaskName::from("docs#dev")];
        let packages_in_scope = scope(&["web", "docs", "site", "api"]);
        let requested = RequestedTasks {
            requests: &requests,
            packages_in_scope: &packages_in_scope,
        };

        let applications = selectable_applications(&dev_engine(), &configs(), &requested);

        assert_eq!(labels(&applications), ["marketing (site)", "web"]);
    }

    #[test]
    fn does_not_offer_applications_when_another_task_was_requested() {
        let requests = [TaskName::from("build")];
        let packages_in_scope = scope(&["web", "docs", "site", "api"]);
        let requested = RequestedTasks {
            requests: &requests,
            packages_in_scope: &packages_in_scope,
        };

        let applications = selectable_applications(&dev_engine(), &configs(), &requested);

        assert_eq!(labels(&applications), Vec::<String>::new());
    }

    #[test]
    fn removing_an_application_drops_what_only_it_needed() {
        let requests = [TaskName::from("dev")];
        let packages_in_scope = scope(&["web", "docs", "site", "api"]);
        let requested = RequestedTasks {
            requests: &requests,
            packages_in_scope: &packages_in_scope,
        };
        let applications = selectable_applications(&dev_engine(), &configs(), &requested);
        let docs: Vec<_> = applications
            .iter()
            .filter(|application| application.name == "docs")
            .collect();

        let engine = remove_applications(dev_engine(), &requested, &docs);

        assert_eq!(
            task_ids(&engine),
            ["api#dev", "site#dev", "web#dev", "web#proxy"]
        );
        assert_eq!(packages_without_tasks(&engine, &docs), scope(&["docs"]));
    }

    #[test]
    fn removing_every_application_drops_the_proxy_but_keeps_other_tasks() {
        let requests = [TaskName::from("dev")];
        let packages_in_scope = scope(&["web", "docs", "site", "api"]);
        let requested = RequestedTasks {
            requests: &requests,
            packages_in_scope: &packages_in_scope,
        };
        let applications = selectable_applications(&dev_engine(), &configs(), &requested);
        let all: Vec<_> = applications.iter().collect();

        let engine = remove_applications(dev_engine(), &requested, &all);

        assert_eq!(task_ids(&engine), ["api#dev"]);
        assert_eq!(
            packages_without_tasks(&engine, &all),
            scope(&["web", "docs", "site"])
        );
    }

    #[test]
    fn a_package_with_remaining_tasks_stays_in_the_run() {
        let lint_engine = || {
            engine(
                &[
                    (task("web", "dev"), TaskDefinition::default()),
                    (task("docs", "dev"), TaskDefinition::default()),
                    (task("docs", "lint"), TaskDefinition::default()),
                ],
                &[],
            )
        };
        let requests = [TaskName::from("dev"), TaskName::from("lint")];
        let packages_in_scope = scope(&["web", "docs"]);
        let requested = RequestedTasks {
            requests: &requests,
            packages_in_scope: &packages_in_scope,
        };
        let applications = selectable_applications(&lint_engine(), &configs(), &requested);
        let docs: Vec<_> = applications
            .iter()
            .filter(|application| application.name == "docs")
            .collect();

        let engine = remove_applications(lint_engine(), &requested, &docs);

        assert_eq!(task_ids(&engine), ["docs#lint", "web#dev"]);
        assert_eq!(packages_without_tasks(&engine, &docs), scope(&[]));
    }
}
