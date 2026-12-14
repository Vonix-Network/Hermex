#![forbid(unsafe_code)]

pub mod acp;
pub mod agent;
pub mod approval;
pub mod browser;
pub mod clarify;
pub mod cli;
pub mod compress;
pub mod config;
pub mod controls;
pub mod cron;
pub mod dashboard;
pub mod delegate;
pub mod error;
pub mod gateway;
pub mod home;
pub mod mcp;
pub mod media;
pub mod operations;
pub mod profile_lifecycle;
pub mod session_rules;
pub mod persistence;
pub mod platforms;
pub mod plugins;
pub mod provider;
pub mod skills_hub;
pub mod speech;
pub mod terminal;
pub mod tls;
pub mod tools;
pub mod turns;
pub mod util;
pub mod web_server;

pub use error::AppError;
