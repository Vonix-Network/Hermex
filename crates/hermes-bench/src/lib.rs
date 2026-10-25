//! Substrate launcher and the task-list benchmark adapter.
//!
//! A substrate owns how an agent process is started. A benchmark adapter owns
//! which tasks exist and what a harness tree must contain. Rollouts go through
//! [`Substrate::launch`]; a missing CLI is [`SubstrateError::NotInstalled`].

#![deny(clippy::unwrap_used)]

pub mod adapter;
pub mod codex;
pub mod jb_runner;
pub mod jobbench;
pub mod lab;
pub mod opencode;
pub mod report;
pub mod substrate;
pub mod sweep;
pub mod tasks;
pub mod wb_render;
pub mod workbuddy;

pub use adapter::{AdapterError, BenchmarkAdapter};
pub use hermes_harness::SurfaceSpec;
pub use opencode::{
    extract_cost, opencode_argv, opencode_permission, OpencodeLaunchOpts, OpencodeSubstrate,
    ReportedCost, OUTPUT_TOKEN_MAX,
};
pub use substrate::{LaunchOutcome, LaunchRequest, Substrate, SubstrateError};
pub use tasks::{discover, select, DatasetRoots, TaskEntry, TasksAdapter, TasksSubstrate};

pub use codex::{codex_argv, codex_bin, CodexLaunchOpts, CodexSubstrate, DEFAULT_TIMEOUT};
pub use jobbench::{discover as discover_jobbench, JobBenchAdapter, JobBenchRoots};
pub use report::{render_csv, render_summary, summarise, SweepRow, SweepSummary};

pub use sweep::{judge_arc, sanitize, NullJudge, Sweep, SweepError, TaskRun};
