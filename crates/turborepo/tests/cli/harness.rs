//! Shared helpers for the `cli` test program.

/// `tests/common` is the helper source every remaining `tests/*.rs` program
/// compiles for itself. `main.rs` aliases it as `crate::common`, so those
/// modules and the `check_json_output!` macro resolve here too.
#[path = "../common/mod.rs"]
pub mod common;
