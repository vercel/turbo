//! The `turbo` integration tests that compile as one program.
//!
//! `tests/*.rs` files are still separate test targets until their family moves
//! here, so each of those programs compiles the shared helpers on its own. This
//! program declares the families that have moved, and `harness` compiles the
//! helpers once for all of them.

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
