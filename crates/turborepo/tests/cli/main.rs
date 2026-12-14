//! The `turbo` integration tests that compile as one program.
//!
//! `tests/*.rs` files are still separate test targets until their family moves
//! here, so each of those programs compiles the shared helpers on its own. This
//! program declares the families that have moved, and `harness` compiles the
//! helpers once for all of them.

// A feature gate only applies at the crate root, so the one the Windows
// cancellation module needs lives here instead of beside the tests.
#![cfg_attr(windows, feature(windows_process_extensions_show_window))]

mod harness;

use harness::common;

mod command_query_test;
mod query;
mod query_experimental_ci_test;
mod query_plan_test;
mod query_scriptless_tasks_test;
mod query_tag_filters_test;
mod query_tag_metadata_test;
mod query_test;
mod setup;
mod setup_cancellation_test;
mod setup_ci;
mod setup_git;
mod setup_lock_affected_test;
mod setup_run_ecosystems;
mod setup_run_journey;
mod setup_windows_cancellation_test;
