//! Substrate launcher and the task-list benchmark adapter.
//!
//! A substrate owns how an agent process is started. A benchmark adapter owns
//! which tasks exist and what a harness tree must contain. Rollouts go through
//! [`Substrate::launch`]; a missing CLI is [`SubstrateError::NotInstalled`].

#![deny(clippy::unwrap_used)]

pub mod adapter;
pub mod opencode;
pub mod substrate;
pub mod tasks;

pub use adapter::{AdapterError, BenchmarkAdapter};
pub use hermes_harness::SurfaceSpec;
pub use opencode::{
    extract_cost, opencode_argv, opencode_permission, OpencodeLaunchOpts, OpencodeSubstrate,
    ReportedCost, OUTPUT_TOKEN_MAX,
};
pub use substrate::{LaunchOutcome, LaunchRequest, Substrate, SubstrateError};
pub use tasks::{discover, select, DatasetRoots, TaskEntry, TasksAdapter, TasksSubstrate};
