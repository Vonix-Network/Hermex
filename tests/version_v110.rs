//! v1.1.0 version identity contract across crate, packaging and CLI surfaces.

use clap::CommandFactory;
use hermes_agent_rs::cli::Cli;
use hermes_agent_rs::provider::catalog;
use std::fs;
use std::path::PathBuf;

const VERSION: &str = "1.1.2";

fn read_repo_file(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative);
    fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .replace("\r\n", "\n")
}

#[test]
fn crate_and_packaging_version_is_1_1_0() {
    assert_eq!(env!("CARGO_PKG_VERSION"), VERSION);
    assert_eq!(read_repo_file("packaging/VERSION"), format!("{VERSION}\n"));
    let manifest = read_repo_file("packaging/windows/AppxManifest.xml");
    assert!(
        manifest.contains(&format!("Version=\"{VERSION}.0\"")),
        "AppxManifest.xml must declare Version={VERSION}.0"
    );
}

#[test]
fn runtime_and_cli_version_strings_are_1_1_0() {
    assert_eq!(hermes_agent_rs::operations::RELEASE_VERSION, VERSION);
    assert_eq!(hermes_agent_rs::acp::AGENT_VERSION, VERSION);
    let command = Cli::command();
    assert_eq!(command.get_version(), Some(VERSION));
    assert_eq!(
        catalog::catalog().version,
        format!("hermes-agent {VERSION}")
    );
}

#[test]
fn provider_catalog_asset_carries_1_1_0() {
    let asset = read_repo_file("assets/provider_catalog.json");
    assert!(
        asset.contains(&format!("\"version\": \"hermes-agent {VERSION}\"")),
        "provider_catalog.json must carry hermes-agent {VERSION}"
    );
}
