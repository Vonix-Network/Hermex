//! Hermex Market API: overview, Hermes catalog, pinned downloads, agent rebuild deployments,
//! install, and share layout generation.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::plugins::{PluginLifecycle, PluginLifecycleStatus};
use hermes_agent_rs::web_server::{WebServer, WebServerConfig};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvLock {
    _guard: MutexGuard<'static, ()>,
    saved: Vec<(String, Option<OsString>)>,
}

impl EnvLock {
    fn set(entries: &[(&str, Option<&str>)]) -> Self {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut saved = Vec::new();
        for (key, value) in entries {
            saved.push(((*key).to_owned(), std::env::var_os(key)));
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        Self {
            _guard: guard,
            saved,
        }
    }
}

impl Drop for EnvLock {
    fn drop(&mut self) {
        for (key, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn temp_home(label: &str) -> (ProfileHome, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "hermes-market-{}-{}-{}",
        std::process::id(),
        label,
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private temp home");
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");
    (home, root)
}

fn config(home: &ProfileHome) -> WebServerConfig {
    let mut config = WebServerConfig::new(home.clone());
    config.read_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(20);
    config
}

fn ok(response: Value) -> Value {
    assert_eq!(
        response["hermesIpc"], "ok",
        "expected ok desktop API response: {response}"
    );
    response["value"].clone()
}

fn error_message(response: &Value) -> String {
    assert_eq!(
        response["hermesIpc"], "error",
        "expected error desktop API response: {response}"
    );
    response["message"].as_str().unwrap_or("").to_owned()
}

fn is_not_found(response: &Value) -> bool {
    response["hermesIpc"] == "not-found"
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn create_git_repo(label: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf, String) {
    let root = std::env::temp_dir().join(format!(
        "hermes-market-git-{}-{}-{}",
        std::process::id(),
        label,
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("git fixture root");
    git(&root, &["init", "--quiet"]);
    for (relative, content) in files {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("fixture dir");
        }
        fs::write(&path, content).expect("fixture file");
    }
    git(&root, &["add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Market Test",
            "-c",
            "user.email=market@example.com",
            "commit",
            "--quiet",
            "-m",
            "initial",
        ],
    );
    let sha = git(&root, &["rev-parse", "HEAD"]).to_ascii_lowercase();
    assert_eq!(sha.len(), 40, "fixture sha");
    (root.clone(), root, sha)
}

fn local_plugin_fixture(label: &str) -> (PathBuf, PathBuf, String) {
    create_git_repo(
        label,
        &[
            (
                "pkg/plugin.yaml",
                "name: local-demo\nversion: \"0.1.0\"\nmanifest_version: 2\ndescription: \"Local demo plugin for Hermex Market tests\"\ntransport: in_process\nentrypoint: __init__.py\ncapabilities: [tools.override]\nprovides_tools: [local_demo_tool]\n",
            ),
            ("pkg/__init__.py", "\"\"\"Local demo plugin.\"\"\"\n"),
            ("pkg/README.md", "# Local demo plugin\n\nOriginal fixture.\n"),
            ("pkg/tests/test_plugin.py", "def test_fixture():\n    assert True\n"),
        ],
    )
}

#[cfg(windows)]
fn write_agent_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(format!("{name}.cmd"));
    fs::write(&path, body).expect("agent script");
    path
}

#[cfg(not(windows))]
fn write_agent_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(format!("{name}.sh"));
    fs::write(&path, body).expect("agent script");
    let mut permissions = fs::metadata(&path).expect("script metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("script permissions");
    path
}

#[cfg(windows)]
fn success_agent_script() -> &'static str {
    r#"@echo off
setlocal
set "WS="
:loop
if "%~1"=="" goto :after
if "%~1"=="--in" set "WS=%~2"
shift
goto :loop
:after
if "%WS%"=="" set "WS=%CD%"
echo agent finished successfully> "%WS%\agent-output.txt"
mkdir "%WS%\plugins\rebuilt-demo\tests" 2>nul
echo name: rebuilt-demo> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo version: "1.0.0">> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo manifest_version: 2 >> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo description: "Hermex-native rebuild of the local demo plugin.">> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo transport: in_process>> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo entrypoint: __init__.py>> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo capabilities: [tools.override]>> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo provides_tools: [demo_tool]>> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo provides_hooks: [pre_tool_call]>> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo requires_env: []>> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo platforms: [linux, macos, windows]>> "%WS%\plugins\rebuilt-demo\plugin.yaml"
echo """Rebuilt demo plugin."""> "%WS%\plugins\rebuilt-demo\__init__.py"
echo # Rebuilt Demo> "%WS%\plugins\rebuilt-demo\README.md"
echo ## Original>> "%WS%\plugins\rebuilt-demo\README.md"
echo Original source reference.>> "%WS%\plugins\rebuilt-demo\README.md"
echo ## Provenance>> "%WS%\plugins\rebuilt-demo\README.md"
echo Rebuilt for Hermex.>> "%WS%\plugins\rebuilt-demo\README.md"
echo def test_manifest():> "%WS%\plugins\rebuilt-demo\tests\test_plugin.py"
echo     assert True>> "%WS%\plugins\rebuilt-demo\tests\test_plugin.py"
echo tests passed>> "%WS%\agent-output.txt"
echo deployment agent stdout marker
exit /b 0
"#
}

#[cfg(not(windows))]
fn success_agent_script() -> &'static str {
    r#"#!/bin/sh
WS=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--in" ]; then
    WS="$2"
    shift
  fi
  shift
done
[ -z "$WS" ] && WS="$PWD"
echo "agent finished successfully" > "$WS/agent-output.txt"
mkdir -p "$WS/plugins/rebuilt-demo/tests"
cat > "$WS/plugins/rebuilt-demo/plugin.yaml" <<'YAML'
name: rebuilt-demo
version: "1.0.0"
manifest_version: 2
description: "Hermex-native rebuild of the local demo plugin."
transport: in_process
entrypoint: __init__.py
capabilities: [tools.override]
provides_tools: [demo_tool]
provides_hooks: [pre_tool_call]
requires_env: []
platforms: [linux, macos, windows]
YAML
cat > "$WS/plugins/rebuilt-demo/__init__.py" <<'PY'
"""Rebuilt demo plugin."""
PY
cat > "$WS/plugins/rebuilt-demo/README.md" <<'MD'
# Rebuilt Demo

## Original
Original source reference.

## Provenance
Rebuilt for Hermex.
MD
cat > "$WS/plugins/rebuilt-demo/tests/test_plugin.py" <<'PY'
def test_manifest():
    assert True
PY
echo "tests passed" >> "$WS/agent-output.txt"
echo "deployment agent stdout marker"
exit 0
"#
}

#[cfg(windows)]
fn failing_agent_script() -> &'static str {
    "@echo off\r\necho deliberate agent failure 1>&2\r\nexit /b 3\r\n"
}

#[cfg(not(windows))]
fn failing_agent_script() -> &'static str {
    "#!/bin/sh\necho deliberate agent failure >&2\nexit 3\n"
}

#[tokio::test]
async fn overview_and_builtin_catalog_expose_hermex_and_hermes_sections() {
    let _env = EnvLock::set(&[]);
    let (home, root) = temp_home("overview");
    fs::write(
        home.home.join("profile.yaml"),
        "display_name: Default Agent\n",
    )
    .expect("profile meta");
    fs::write(
        home.home.join("config.yaml"),
        "model:\n  provider: openrouter\n  default: model-a\nproviders:\n  openrouter:\n    models: [model-b, model-a]\n",
    )
    .expect("profile config");
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let overview = ok(api
        .request("GET", "/api/market/overview", None)
        .await
        .unwrap());
    let sections = overview["sections"].as_array().unwrap();
    let hermex = sections
        .iter()
        .find(|section| section["id"] == "hermex")
        .expect("hermex section");
    assert_eq!(hermex["title"], "Hermex");
    assert_eq!(hermex["status"], "coming_soon");
    assert_eq!(hermex["label"], "Coming soon");
    assert!(hermex["features"].as_array().unwrap().len() >= 4);

    let hermes = sections
        .iter()
        .find(|section| section["id"] == "hermes")
        .expect("hermes section");
    assert_eq!(hermes["status"], "available");
    assert_eq!(hermes["label"], "Direct downloads");

    let levels = overview["deploy"]["reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level.as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        levels,
        vec![
            "none",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent"
        ]
    );
    let profiles = overview["deploy"]["profiles"].as_array().unwrap();
    let default_profile = profiles
        .iter()
        .find(|profile| profile["name"] == "default")
        .expect("default profile");
    assert_eq!(default_profile["display_name"], "Default Agent");
    assert_eq!(default_profile["model"], "model-a");
    let models = default_profile["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model.as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(models.contains(&"model-a"));
    assert!(models.contains(&"model-b"));
    assert!(!overview.to_string().contains("API_KEY"));
    assert!(!overview.to_string().contains("api_key"));

    let catalog = ok(api
        .request("GET", "/api/market/hermes/catalog", None)
        .await
        .unwrap());
    assert_eq!(catalog["source"], "builtin");
    let entries = catalog["entries"].as_array().unwrap();
    assert!(entries.len() >= 4);
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    for expected in [
        "security-guidance",
        "disk-cleanup",
        "secure-env-ingress",
        "hermes-secure-fill",
    ] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    let security = entries
        .iter()
        .find(|entry| entry["name"] == "security-guidance")
        .unwrap();
    assert_eq!(
        security["sha"],
        hermes_agent_rs::operations::UPSTREAM_COMMIT
    );
    assert_eq!(security["subdir"], "plugins/security-guidance");
    assert_eq!(
        security["reference"]["repo"],
        "https://github.com/NousResearch/hermes-agent"
    );
    assert!(security["reference"]["original"]
        .as_str()
        .unwrap()
        .contains(hermes_agent_rs::operations::UPSTREAM_COMMIT));
    let secure_fill = entries
        .iter()
        .find(|entry| entry["name"] == "hermes-secure-fill")
        .unwrap();
    assert_eq!(
        secure_fill["sha"],
        "062819701cc46230217a76108224194e1c22b12e"
    );
    assert_eq!(
        secure_fill["reference"]["repo"],
        "https://github.com/sykuang/hermes-secure-fill"
    );

    let filtered = ok(api
        .request("GET", "/api/market/hermes/catalog?q=disk", None)
        .await
        .unwrap());
    let filtered_names: Vec<&str> = filtered["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(filtered_names, vec!["disk-cleanup"]);
    assert_eq!(filtered["count"], 1);

    let security_query = ok(api
        .request("GET", "/api/market/hermes/catalog?q=security", None)
        .await
        .unwrap());
    assert!(security_query["count"].as_u64().unwrap() >= 3);

    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn refresh_catalog_uses_loopback_fixture_and_falls_back_to_cache_honestly() {
    let (home, root) = temp_home("catalog-refresh");
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0u8; 4096];
        let _ = stream.read(&mut buffer);
        let body = json!([
            {
                "name": "fixture-plugin",
                "title": "Fixture Plugin",
                "description": "Loopback fixture for catalog refresh",
                "repo": "https://github.com/example/fixture-plugin",
                "sha": "b".repeat(40),
                "subdir": "packages/fixture",
                "version": "1.0.0",
                "maintainer": "fixture",
                "tier": "community",
                "category": "testing",
                "requiresHermes": ">=1.0",
                "tools": ["fixture_tool"],
                "hooks": ["pre_tool_call"],
                "tags": ["fixture"]
            }
        ]);
        let text = body.to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            text.len(),
            text
        );
        let _ = stream.write_all(response.as_bytes());
    });
    let url = format!("http://127.0.0.1:{port}/plugins.json");
    let url_env = EnvLock::set(&[("HERMEX_MARKET_CATALOG_URL", Some(url.as_str()))]);
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let refreshed = ok(api
        .request("GET", "/api/market/hermes/catalog?refresh=1", None)
        .await
        .unwrap());
    assert_eq!(refreshed["source"], url);
    assert!(refreshed["fetched_at"].as_i64().unwrap() > 0);
    assert!(refreshed.get("error").is_none(), "{refreshed}");
    let entries = refreshed["entries"].as_array().unwrap();
    let fixture = entries
        .iter()
        .find(|entry| entry["name"] == "fixture-plugin")
        .expect("fixture entry");
    assert_eq!(fixture["repo"], "https://github.com/example/fixture-plugin");
    assert_eq!(fixture["sha"], "b".repeat(40));
    assert_eq!(fixture["subdir"], "packages/fixture");
    assert_eq!(fixture["requires_hermes"], ">=1.0");
    assert_eq!(fixture["tools"], json!(["fixture_tool"]));
    assert!(entries
        .iter()
        .any(|entry| entry["name"] == "security-guidance"));
    server.join().unwrap();

    let cache_path = home.home.join("market").join("hermes-catalog.json");
    assert!(cache_path.is_file());
    let cached = serde_json::from_str::<Value>(&fs::read_to_string(&cache_path).unwrap()).unwrap();
    assert!(cached["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["name"] == "fixture-plugin"));

    // The loopback server is gone: refresh now fails honestly and still returns the cached entry.
    let fallback = ok(api
        .request("GET", "/api/market/hermes/catalog?refresh=1", None)
        .await
        .unwrap());
    assert_eq!(fallback["source"], "cache");
    assert!(
        fallback["error"]
            .as_str()
            .unwrap_or("")
            .contains("catalog fetch failed"),
        "{fallback}"
    );
    assert!(fallback["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["name"] == "fixture-plugin"));

    let filtered = ok(api
        .request("GET", "/api/market/hermes/catalog?q=fixture", None)
        .await
        .unwrap());
    assert_eq!(filtered["count"], 1);
    assert_eq!(filtered["entries"][0]["name"], "fixture-plugin");

    drop(url_env);
    drop(runtime);
    let _ = fs::remove_dir_all(root);
}

#[tokio::test]
async fn local_git_download_copies_subdir_reuses_cache_and_rejects_bad_input() {
    let (repo_root, repo_path, sha) = local_plugin_fixture("download");
    let _env = EnvLock::set(&[("HERMEX_MARKET_ALLOW_LOCAL_SOURCES", Some("1"))]);
    let (home, root) = temp_home("download");
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let body = json!({
        "name": "local-demo",
        "repo": repo_path.to_string_lossy(),
        "sha": sha,
        "subdir": "pkg"
    });
    let downloaded = ok(api
        .request("POST", "/api/market/hermes/download", Some(&body))
        .await
        .unwrap());
    assert_eq!(downloaded["ok"], true);
    assert_eq!(downloaded["name"], "local-demo");
    assert_eq!(downloaded["sha"], sha);
    assert_eq!(downloaded["subdir"], "pkg");
    assert_eq!(downloaded["files"], 4);
    assert!(downloaded["manifest_description"]
        .as_str()
        .unwrap()
        .contains("Local demo plugin"));
    assert_eq!(downloaded["reference"]["sha"], sha);
    assert_eq!(downloaded["reference"]["subdir"], "pkg");
    let download_path = PathBuf::from(downloaded["path"].as_str().unwrap());
    assert!(download_path.join("source").join("plugin.yaml").is_file());
    assert!(download_path.join(".hermex-market-download.json").is_file());
    let metadata: Value = serde_json::from_str(
        &fs::read_to_string(download_path.join(".hermex-market-download.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(metadata["files"], 4);
    assert_eq!(metadata["sha"], sha);
    assert_eq!(metadata["requested_sha"], sha);
    assert_eq!(metadata["reference"]["subdir"], "pkg");

    let reused = ok(api
        .request("POST", "/api/market/hermes/download", Some(&body))
        .await
        .unwrap());
    assert_eq!(reused["path"], downloaded["path"]);
    assert_eq!(reused["files"], 4);

    let bad_sha = json!({
        "name": "local-demo",
        "repo": repo_path.to_string_lossy(),
        "sha": "abc",
        "subdir": "pkg"
    });
    let response = api
        .request("POST", "/api/market/hermes/download", Some(&bad_sha))
        .await
        .unwrap();
    assert!(error_message(&response).contains("400"));
    assert!(error_message(&response).contains("sha must be a 40-character hexadecimal commit"));

    let bad_repo = json!({"name": "local-demo", "repo": "https://example.com/not-github"});
    let response = api
        .request("POST", "/api/market/hermes/download", Some(&bad_repo))
        .await
        .unwrap();
    assert!(error_message(&response).contains("https://github.com"));

    let bad_subdir = json!({
        "name": "local-demo",
        "repo": repo_path.to_string_lossy(),
        "sha": sha,
        "subdir": "../escape"
    });
    let response = api
        .request("POST", "/api/market/hermes/download", Some(&bad_subdir))
        .await
        .unwrap();
    assert!(error_message(&response).contains("subdir"));

    let missing = json!({});
    let response = api
        .request("POST", "/api/market/hermes/download", Some(&missing))
        .await
        .unwrap();
    assert!(error_message(&response).contains("400"));

    let unknown = json!({"name": "does-not-exist"});
    let response = api
        .request("POST", "/api/market/hermes/download", Some(&unknown))
        .await
        .unwrap();
    assert!(is_not_found(&response), "{response}");

    drop(runtime);
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(repo_root);
}

#[tokio::test]
async fn deployment_agent_rebuilds_tests_installs_and_shares() {
    let (repo_root, repo_path, sha) = local_plugin_fixture("deploy");
    let (home, root) = temp_home("deploy");
    let bin_root = root.join("agent-bin");
    fs::create_dir_all(&bin_root).unwrap();
    let agent_script = write_agent_script(&bin_root, "fake-agent", success_agent_script());
    let _env = EnvLock::set(&[
        ("HERMEX_MARKET_ALLOW_LOCAL_SOURCES", Some("1")),
        (
            "HERMEX_MARKET_AGENT_BIN",
            Some(agent_script.to_string_lossy().as_ref()),
        ),
    ]);
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let body = json!({
        "plugin": {
            "name": "local-demo",
            "repo": repo_path.to_string_lossy(),
            "sha": sha,
            "subdir": "pkg",
            "title": "Local Demo",
            "description": "Original local demo plugin"
        },
        "profile": "default",
        "model": "test-model",
        "reasoning": "high"
    });
    let created = ok(api
        .request("POST", "/api/market/deployments", Some(&body))
        .await
        .unwrap());
    assert_eq!(created["ok"], true);
    let id = created["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("dep-"));
    let created_status = created["status"].as_str().unwrap();
    assert!(
        matches!(created_status, "running" | "succeeded"),
        "{created}"
    );

    let mut job = Value::Null;
    for _ in 0..200 {
        job = ok(api
            .request("GET", &format!("/api/market/deployments/{id}"), None)
            .await
            .unwrap());
        if job["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(job["status"], "succeeded", "{job}");
    assert_eq!(job["exit_code"], 0);
    assert_eq!(job["tested"], true);
    assert_eq!(job["installable"], true);
    assert_eq!(job["can_install"], true);
    assert_eq!(job["candidate"]["name"], "rebuilt-demo");
    assert_eq!(job["candidate"]["version"], "1.0.0");
    assert!(job["log_tail"]
        .as_str()
        .unwrap()
        .contains("deployment agent stdout marker"));
    let checks = job["checks"].as_array().unwrap();
    let check_ids: Vec<&str> = checks
        .iter()
        .map(|check| check["id"].as_str().unwrap())
        .collect();
    assert!(check_ids.contains(&"run"));
    assert!(check_ids.contains(&"manifest"));
    assert!(check_ids.contains(&"isolation"));
    assert!(
        checks.iter().all(|check| check["passed"] == true),
        "{checks:?}"
    );

    let job_dir = PathBuf::from(job["job_dir"].as_str().unwrap());
    assert!(job_dir.join("reference.json").is_file());
    assert!(job_dir.join("agent-brief.md").is_file());
    assert!(job_dir
        .join("workspace/upstream-source/plugin.yaml")
        .is_file());
    assert!(job_dir.join("candidate/plugin.yaml").is_file());
    let brief = fs::read_to_string(job_dir.join("agent-brief.md")).unwrap();
    assert!(brief.contains(&sha));
    assert!(brief.contains("pkg"));
    assert!(brief.contains("plugin.yaml"));
    assert!(brief.contains("README.md"));
    let reference: Value =
        serde_json::from_str(&fs::read_to_string(job_dir.join("reference.json")).unwrap()).unwrap();
    assert_eq!(reference["sha"], sha);
    assert_eq!(reference["subdir"], "pkg");
    assert_eq!(reference["repo"], repo_path.to_string_lossy().as_ref());

    let listed = ok(api
        .request("GET", "/api/market/deployments", None)
        .await
        .unwrap());
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["deployments"][0]["id"], id.as_str());

    let installed = ok(api
        .request(
            "POST",
            &format!("/api/market/deployments/{id}/install"),
            None,
        )
        .await
        .unwrap());
    assert_eq!(installed["ok"], true);
    assert_eq!(installed["installed"], true);
    assert_eq!(installed["installed_key"], "rebuilt-demo");
    assert_eq!(installed["deployment"]["installed"], true);
    assert!(root.join("plugins/rebuilt-demo/plugin.yaml").is_file());
    let lifecycle = PluginLifecycle::open(&home.home).unwrap();
    let entries = lifecycle.list().unwrap();
    let entry = entries
        .iter()
        .find(|entry| entry.key == "rebuilt-demo")
        .expect("installed plugin listed");
    assert_eq!(entry.status, PluginLifecycleStatus::Enabled);

    let shared = ok(api
        .request("POST", &format!("/api/market/deployments/{id}/share"), None)
        .await
        .unwrap());
    assert_eq!(shared["ok"], true);
    let share_path = PathBuf::from(shared["path"].as_str().unwrap());
    assert!(share_path.join("README.md").is_file());
    assert!(share_path.join("reference.json").is_file());
    assert!(share_path.join("tests.json").is_file());
    assert!(share_path.join("plugin/plugin.yaml").is_file());
    let readme = fs::read_to_string(share_path.join("README.md")).unwrap();
    assert!(readme.contains("## Original"));
    assert!(readme.contains("## Provenance"));
    assert!(readme.contains("## References"));
    assert!(readme.contains(&sha));
    assert!(readme.contains(&repo_path.to_string_lossy().to_string()));
    assert!(readme.contains("test-model"));
    assert!(readme.contains("high"));
    assert!(readme.contains("rebuilt-demo"));
    assert!(readme.contains("Valid Hermex manifest"));
    assert!(shared["readme_preview"]
        .as_str()
        .unwrap()
        .contains("## Provenance"));
    assert_eq!(
        shared["reference_repo"],
        repo_path.to_string_lossy().as_ref()
    );
    let share_tests: Value =
        serde_json::from_str(&fs::read_to_string(share_path.join("tests.json")).unwrap()).unwrap();
    assert_eq!(share_tests["tested"], true);
    assert_eq!(share_tests["installable"], true);
    let share_reference: Value =
        serde_json::from_str(&fs::read_to_string(share_path.join("reference.json")).unwrap())
            .unwrap();
    assert_eq!(share_reference["sha"], sha);

    let after = ok(api
        .request("GET", &format!("/api/market/deployments/{id}"), None)
        .await
        .unwrap());
    assert_eq!(after["installed"], true);
    assert_eq!(after["share"]["path"], shared["path"]);

    drop(_env);
    drop(runtime);
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(repo_root);
}

#[tokio::test]
async fn failed_agent_and_validation_errors_are_reported_without_fake_success() {
    let (repo_root, repo_path, sha) = local_plugin_fixture("failure");
    let (home, root) = temp_home("failure");
    let bin_root = root.join("agent-bin");
    fs::create_dir_all(&bin_root).unwrap();
    let agent_script = write_agent_script(&bin_root, "failing-agent", failing_agent_script());
    let _env = EnvLock::set(&[
        ("HERMEX_MARKET_ALLOW_LOCAL_SOURCES", Some("1")),
        (
            "HERMEX_MARKET_AGENT_BIN",
            Some(agent_script.to_string_lossy().as_ref()),
        ),
    ]);
    let runtime = WebServer::new(config(&home)).bind().await.unwrap();
    let api = runtime.desktop_api();

    let bad_reasoning = json!({
        "plugin": {
            "name": "local-demo",
            "repo": repo_path.to_string_lossy(),
            "sha": sha,
            "subdir": "pkg"
        },
        "reasoning": "bogus-level"
    });
    let response = api
        .request("POST", "/api/market/deployments", Some(&bad_reasoning))
        .await
        .unwrap();
    assert!(error_message(&response).contains("Unsupported reasoning level"));

    let bad_model = json!({
        "plugin": {
            "name": "local-demo",
            "repo": repo_path.to_string_lossy(),
            "sha": sha,
            "subdir": "pkg"
        },
        "model": ""
    });
    let response = api
        .request("POST", "/api/market/deployments", Some(&bad_model))
        .await
        .unwrap();
    assert!(error_message(&response).contains("model must not be empty"));

    let bad_profile = json!({
        "plugin": {
            "name": "local-demo",
            "repo": repo_path.to_string_lossy(),
            "sha": sha,
            "subdir": "pkg"
        },
        "profile": "missing-profile"
    });
    let response = api
        .request("POST", "/api/market/deployments", Some(&bad_profile))
        .await
        .unwrap();
    assert!(is_not_found(&response), "{response}");

    let no_plugin = json!({"profile": "default"});
    let response = api
        .request("POST", "/api/market/deployments", Some(&no_plugin))
        .await
        .unwrap();
    assert!(error_message(&response).contains("plugin is required"));

    let wrong_method = api
        .request("PUT", "/api/market/deployments", None)
        .await
        .unwrap();
    assert!(error_message(&wrong_method).contains("405"));

    let unknown_id = api
        .request("GET", "/api/market/deployments/not-a-real-id-123", None)
        .await
        .unwrap();
    assert!(is_not_found(&unknown_id), "{unknown_id}");

    let bad_id = api
        .request("GET", "/api/market/deployments/bad.id", None)
        .await
        .unwrap();
    assert!(is_not_found(&bad_id), "{bad_id}");

    let body = json!({
        "plugin": {
            "name": "local-demo",
            "repo": repo_path.to_string_lossy(),
            "sha": sha,
            "subdir": "pkg"
        },
        "profile": "default"
    });
    let created = ok(api
        .request("POST", "/api/market/deployments", Some(&body))
        .await
        .unwrap());
    let id = created["id"].as_str().unwrap().to_owned();

    let mut job = Value::Null;
    for _ in 0..200 {
        job = ok(api
            .request("GET", &format!("/api/market/deployments/{id}"), None)
            .await
            .unwrap());
        if job["status"] != "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(job["status"], "failed", "{job}");
    assert_eq!(job["exit_code"], 3);
    assert_eq!(job["tested"], false);
    assert_eq!(job["installable"], false);
    assert_eq!(job["can_install"], false);
    assert!(job["error"].as_str().unwrap_or("").contains("exited with"));
    assert!(job["log_tail"]
        .as_str()
        .unwrap()
        .contains("deliberate agent failure"));

    let install = api
        .request(
            "POST",
            &format!("/api/market/deployments/{id}/install"),
            None,
        )
        .await
        .unwrap();
    assert!(error_message(&install).contains("409"));
    assert!(error_message(&install).contains("has not passed validation"));

    let share = api
        .request("POST", &format!("/api/market/deployments/{id}/share"), None)
        .await
        .unwrap();
    assert!(error_message(&share).contains("409"));
    assert!(error_message(&share).contains("No rebuilt plugin candidate"));

    drop(_env);
    drop(runtime);
    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(repo_root);
}
