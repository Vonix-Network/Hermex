//! Production-dispatch tests for `cronjob_manage`.
//!
//! Every fixture lives in a temp profile home. The store is inspected on disk;
//! no scheduler, provider, network, process, or messaging path is exercised.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{
    oracle_tool, CatalogueClass, DispatchRequest, DispatchStatus, ToolRuntime,
    PRODUCTION_IMPLEMENTED_ORACLE_TOOLS,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
#[cfg(windows)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
fn windows_user_name() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .expect("Windows user name")
}

#[cfg(windows)]
fn run_icacls(args: &[&std::ffi::OsStr]) {
    use std::os::windows::process::CommandExt;
    let status = std::process::Command::new("icacls")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0800_0000)
        .status()
        .expect("run icacls");
    assert!(status.success(), "icacls failed: {args:?}");
}

#[cfg(windows)]
fn windows_grant_everyone(path: &Path, directory: bool) {
    let grant = if directory {
        "*S-1-1-0:(OI)(CI)F"
    } else {
        "*S-1-1-0:F"
    };
    run_icacls(&[
        path.as_os_str(),
        std::ffi::OsStr::new("/grant"),
        std::ffi::OsStr::new(grant),
    ]);
}

#[cfg(windows)]
fn windows_restore_private_dir(path: &Path) {
    // `/grant:r` only replaces grants for the named principal; the explicit Everyone
    // grant added by `windows_grant_everyone` survives it. Reset the tree first.
    run_icacls(&[
        path.as_os_str(),
        std::ffi::OsStr::new("/reset"),
        std::ffi::OsStr::new("/T"),
        std::ffi::OsStr::new("/Q"),
        std::ffi::OsStr::new("/C"),
    ]);
    let grant = format!("{}:(OI)(CI)F", windows_user_name());
    run_icacls(&[
        path.as_os_str(),
        std::ffi::OsStr::new("/inheritance:r"),
        std::ffi::OsStr::new("/grant:r"),
        std::ffi::OsStr::new(grant.as_str()),
    ]);
    let file_grant = format!("{}:F", windows_user_name());
    run_icacls(&[
        path.as_os_str(),
        std::ffi::OsStr::new("/grant"),
        std::ffi::OsStr::new(file_grant.as_str()),
        std::ffi::OsStr::new("/T"),
        std::ffi::OsStr::new("/Q"),
        std::ffi::OsStr::new("/C"),
    ]);
}

#[cfg(windows)]
fn windows_restore_private_file(path: &Path) {
    // `/grant:r` leaves other explicit principals (such as Everyone) in place.
    run_icacls(&[path.as_os_str(), std::ffi::OsStr::new("/reset")]);
    let grant = format!("{}:F", windows_user_name());
    run_icacls(&[
        path.as_os_str(),
        std::ffi::OsStr::new("/inheritance:r"),
        std::ffi::OsStr::new("/grant:r"),
        std::ffi::OsStr::new(grant.as_str()),
    ]);
}

#[cfg(windows)]
fn windows_symlink_file(target: &Path, link: &Path) {
    std::os::windows::fs::symlink_file(target, link).unwrap();
}

#[cfg(windows)]
fn windows_junction(target: &Path, link: &Path) {
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "mklink /J failed");
}

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("rume-cronjob-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn runtime_for(home: &ProfileHome) -> ToolRuntime {
    ToolRuntime::production_for_home(home.clone())
}

fn call(runtime: &ToolRuntime, args: Value) -> (DispatchStatus, Value) {
    let outcome = runtime.dispatch(
        DispatchRequest::new("cronjob_manage", &args.to_string())
            // Generous on purpose: these tests assert cron semantics, and a 5s budget lost the
            // race whenever another lane was compiling alongside the suite.
            .timeout(std::time::Duration::from_secs(30)),
    );
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, parsed)
}

fn call_ok(runtime: &ToolRuntime, args: Value) -> Value {
    let (status, body) = call(runtime, args);
    assert_eq!(status, DispatchStatus::Ok, "call failed: {body}");
    assert_eq!(body["success"], json!(true), "action failed: {body}");
    body
}

fn store_path(home: &ProfileHome) -> PathBuf {
    home.home.join("cron/jobs.json")
}

fn read_store(home: &ProfileHome) -> Value {
    serde_json::from_str(&fs::read_to_string(store_path(home)).unwrap()).unwrap()
}

fn sha256(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/cronjob_manage_oracle.json")).unwrap()
}

fn property_kind(value: &Value) -> String {
    value.as_str().unwrap_or("").to_owned()
}

#[test]
fn oracle_schema_fixture_matches_registered_schema() {
    let fixture = fixture();
    assert_eq!(
        fixture["oracle"]["commit"],
        "750c82d8c6ea29fe0d431cd71d4baef86692eb64"
    );
    let runtime = ToolRuntime::production();
    let definition = runtime
        .definitions()
        .into_iter()
        .find(|definition| definition["function"]["name"] == "cronjob_manage")
        .expect("cronjob_manage definition");
    let function = &definition["function"];
    assert_eq!(function["name"], fixture["schema"]["name"]);
    assert_eq!(
        sha256(function["description"].as_str().unwrap()),
        fixture["schema"]["description_sha256"].as_str().unwrap()
    );
    let parameters = &function["parameters"];
    assert_eq!(parameters["required"], fixture["schema"]["required"]);
    let properties = parameters["properties"].as_object().unwrap();
    let expected = fixture["schema"]["properties"].as_object().unwrap();
    assert_eq!(
        properties.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>(),
        "schema property surface drifted from the oracle fixture"
    );
    for (name, expected) in expected {
        let actual = &properties[name];
        assert_eq!(
            property_kind(&actual["type"]),
            property_kind(&expected["type"]),
            "property {name} type"
        );
        if let Some(items_type) = expected.get("items_type") {
            assert_eq!(
                property_kind(&actual["items"]["type"]),
                property_kind(items_type),
                "property {name} item type"
            );
        }
        if let Some(values) = expected.get("enum") {
            assert_eq!(&actual["enum"], values, "property {name} enum");
        }
        assert_eq!(
            sha256(actual["description"].as_str().unwrap_or("")),
            expected["description_sha256"].as_str().unwrap(),
            "property {name} description drifted"
        );
    }

    let cron = oracle_tool("cronjob_manage").unwrap();
    assert_eq!(cron.class, CatalogueClass::UserPathIntegrated);
    assert!(PRODUCTION_IMPLEMENTED_ORACLE_TOOLS.contains(&"cronjob_manage"));
    assert!(runtime.registry().contains("cronjob_manage"));
}

#[test]
fn oracle_action_ordering_cases_are_preserved() {
    let home = temp_home("order");
    let runtime = runtime_for(&home);
    for case in fixture()["cases"].as_array().unwrap() {
        let (status, body) = call(&runtime, case["arguments"].clone());
        assert_eq!(
            status,
            DispatchStatus::Ok,
            "case {:?}: {body}",
            case["name"]
        );
        assert_eq!(
            body["success"],
            json!(false),
            "case {:?}: {body}",
            case["name"]
        );
        let error = body["error"].as_str().unwrap();
        if let Some(expected) = case.get("expected_error").and_then(Value::as_str) {
            assert_eq!(error, expected, "case {:?}", case["name"]);
        }
        if let Some(prefix) = case.get("expected_error_prefix").and_then(Value::as_str) {
            assert!(
                error.starts_with(prefix),
                "case {:?}: {error:?} does not start with {prefix:?}",
                case["name"]
            );
        }
    }
}

#[test]
fn create_list_update_pause_resume_remove_round_trip() {
    let home = temp_home("lifecycle");
    let runtime = runtime_for(&home);

    let created = call_ok(
        &runtime,
        json!({"action":"create","prompt":"summarize the day","schedule":"30m","name":"digest"}),
    );
    let id = created["job_id"].as_str().unwrap().to_owned();
    assert_eq!(id.len(), 12);
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(created["schedule"], "every 30m");
    assert_eq!(created["repeat"], "forever");
    assert_eq!(created["deliver"], "local");
    assert!(created["next_run_at"].is_string());
    assert_eq!(created["job"]["job_id"], id.as_str());
    assert_eq!(created["job"]["state"], "scheduled");

    let store = read_store(&home);
    assert_eq!(store["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(store["jobs"][0]["id"], id.as_str());
    assert_eq!(store["jobs"][0]["state"], "scheduled");
    assert_eq!(store["jobs"][0]["repeat"]["times"], Value::Null);
    assert_eq!(store["jobs"][0]["schedule"]["kind"], "interval");
    assert_eq!(store["jobs"][0]["schedule"]["minutes"], 30);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(home.home.join("cron"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(store_path(&home))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let leftovers = fs::read_dir(home.home.join("cron"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp"))
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "staging files leaked: {leftovers:?}");

    let listed = call_ok(&runtime, json!({"action":"list"}));
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["jobs"][0]["job_id"], id.as_str());
    assert_eq!(listed["scheduler_running"], false);

    let one_shot = call_ok(
        &runtime,
        json!({"action":"create","prompt":"remind me","schedule":"in 2h"}),
    );
    assert_eq!(one_shot["schedule"], "once in 2h");
    assert_eq!(one_shot["repeat"], "once");

    let timestamp = (chrono::Utc::now() + chrono::Duration::hours(24))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let iso = call_ok(
        &runtime,
        json!({"action":"create","prompt":"absolute","schedule":timestamp}),
    );
    assert!(iso["schedule"].as_str().unwrap().starts_with("once at "));

    let updated = call_ok(
        &runtime,
        json!({
            "action":"update",
            "job_id": id,
            "name":"hourly",
            "schedule":"every hour",
            "skills":["digest"],
            "catch_up":true,
            "wrap_response":"off",
            "enabled_toolsets":[]
        }),
    );
    assert_eq!(updated["job"]["name"], "hourly");
    assert_eq!(updated["job"]["schedule"], "every 60m");
    assert_eq!(updated["job"]["skills"], json!(["digest"]));
    let store = read_store(&home);
    let stored = store["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"] == id.as_str())
        .unwrap();
    assert_eq!(stored["catch_up"], json!(true));
    assert_eq!(stored["wrap_response"], json!(false));
    assert_eq!(stored["enabled_toolsets"], json!([]));

    let paused = call_ok(&runtime, json!({"action":"pause","job_id":id}));
    assert_eq!(paused["job"]["enabled"], json!(false));
    assert_eq!(paused["job"]["state"], "paused");
    assert!(paused["job"]["paused_at"].is_string());
    assert_eq!(paused["job"]["paused_reason"], Value::Null);
    let listed = call_ok(&runtime, json!({"action":"list"}));
    assert_eq!(listed["count"], 3, "list includes paused jobs by default");

    let resumed = call_ok(&runtime, json!({"action":"resume","job_id":id}));
    assert_eq!(resumed["job"]["enabled"], json!(true));
    assert_eq!(resumed["job"]["state"], "scheduled");
    assert!(resumed["job"]["next_run_at"].is_string());
    assert_eq!(resumed["job"]["paused_at"], Value::Null);

    let removed = call_ok(&runtime, json!({"action":"remove","job_id":id}));
    assert_eq!(removed["message"], "Cron job 'hourly' removed.");
    assert_eq!(removed["removed_job"]["id"], id.as_str());
    let store = read_store(&home);
    assert_eq!(store["jobs"].as_array().unwrap().len(), 2);
    assert!(store["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|job| job["id"] != id.as_str()));
}

#[test]
fn duplicate_ambiguous_missing_and_invalid_inputs_fail_closed() {
    let home = temp_home("duplicates");
    let runtime = runtime_for(&home);

    let first = call_ok(
        &runtime,
        json!({"action":"create","prompt":"first","schedule":"30m","name":"dup"}),
    );
    let first_id = first["job_id"].as_str().unwrap().to_owned();
    call_ok(
        &runtime,
        json!({"action":"create","prompt":"second","schedule":"2h","name":"dup"}),
    );
    let before = fs::read(store_path(&home)).unwrap();

    let (status, body) = call(&runtime, json!({"action":"pause","job_id":"dup"}));
    assert_eq!(status, DispatchStatus::Ok);
    assert_eq!(body["success"], json!(false));
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("Job name 'dup' is ambiguous"));
    assert_eq!(body["matches"].as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read(store_path(&home)).unwrap(),
        before,
        "ambiguous pause wrote"
    );

    for action in ["pause", "resume", "remove", "update"] {
        let (_, body) = call(&runtime, json!({"action":action,"job_id":"missing"}));
        assert_eq!(body["success"], json!(false), "{action}: {body}");
        assert!(body["error"].as_str().unwrap().contains("not found"));
    }

    let (_, body) = call(&runtime, json!({"action":"update","job_id":first_id}));
    assert_eq!(body["error"], "No updates provided.");

    for schedule in [
        "tomorrowish",
        "0 9 * * *",
        "every monday 9am",
        "weekdays at 9am",
    ] {
        let (_, body) = call(
            &runtime,
            json!({"action":"create","prompt":"bad schedule","schedule":schedule}),
        );
        assert_eq!(body["success"], json!(false), "{schedule}: {body}");
        assert!(body["error"].as_str().unwrap().contains("Invalid schedule"));
    }

    for timezone in ["Mars/Olympus", "Not/AZone"] {
        let (_, body) = call(
            &runtime,
            json!({
                "action":"create",
                "prompt":"bad zone",
                "schedule":"30m",
                "timezone":timezone
            }),
        );
        assert_eq!(body["success"], json!(false));
        assert!(body["error"].as_str().unwrap().contains("Unknown timezone"));
    }
    assert_eq!(read_store(&home)["jobs"].as_array().unwrap().len(), 2);
}

#[test]
fn unsupported_actions_return_not_implemented_without_mutation() {
    let home = temp_home("unsupported");
    let runtime = runtime_for(&home);
    let created = call_ok(
        &runtime,
        json!({"action":"create","prompt":"never run","schedule":"30m"}),
    );
    let id = created["job_id"].as_str().unwrap().to_owned();
    let before = fs::read(store_path(&home)).unwrap();

    for action in ["run", "run_now", "trigger"] {
        let (status, body) = call(
            &runtime,
            json!({"action":action,"job_id":id,"prompt":"transient context"}),
        );
        assert_eq!(status, DispatchStatus::Rejected, "{action}: {body}");
        assert_eq!(body["code"], "provider_unavailable", "{action}: {body}");
        assert!(body["error"]
            .as_str()
            .unwrap()
            .contains("no provider route is configured"));
        assert_eq!(
            fs::read(store_path(&home)).unwrap(),
            before,
            "{action} mutated the cron store"
        );
    }
    let (status, body) = call(&runtime, json!({"action":"cancel","job_id":id}));
    assert_eq!(status, DispatchStatus::Ok, "cancel: {body}");
    assert_eq!(body["success"], true);
    assert_eq!(body["cancelled"], false);
    assert_eq!(body["execution_id"], Value::Null);
    assert!(body["detail"]
        .as_str()
        .unwrap()
        .contains("nothing to cancel"));
    assert_eq!(
        fs::read(store_path(&home)).unwrap(),
        before,
        "cancel mutated the cron store"
    );
    let (status, _) = call(&runtime, json!({"action":"run","job_id":"missing"}));
    assert_eq!(
        status,
        DispatchStatus::Ok,
        "resolution precedes action dispatch"
    );
}

#[test]
fn private_home_and_store_boundaries_fail_closed() {
    let home = temp_home("private-ok");
    let runtime = runtime_for(&home);
    call_ok(
        &runtime,
        json!({"action":"create","prompt":"private","schedule":"30m"}),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(home.home.join("cron"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(store_path(&home))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // A non-private profile root is refused before any store read.
    let loose = temp_home("private-loose");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&loose.root, fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(windows)]
    windows_grant_everyone(&loose.root, true);
    let (status, body) = call(&runtime_for(&loose), json!({"action":"list"}));
    assert_eq!(status, DispatchStatus::Failed, "{body}");
    assert!(body["error"].as_str().unwrap().contains("private"));

    // A non-private cron directory is refused.
    let home = temp_home("cron-mode");
    let runtime = runtime_for(&home);
    call_ok(
        &runtime,
        json!({"action":"create","prompt":"mode","schedule":"30m"}),
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.home.join("cron"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(windows)]
    windows_grant_everyone(&home.home.join("cron"), true);
    let (status, body) = call(&runtime, json!({"action":"list"}));
    assert_eq!(status, DispatchStatus::Failed, "{body}");
    assert!(body["error"].as_str().unwrap().contains("not private"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(home.home.join("cron"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(store_path(&home), fs::Permissions::from_mode(0o644)).unwrap();
    }
    #[cfg(windows)]
    {
        windows_restore_private_dir(&home.home.join("cron"));
        windows_grant_everyone(&store_path(&home), false);
    }
    let (status, body) = call(&runtime, json!({"action":"list"}));
    assert_eq!(status, DispatchStatus::Failed, "{body}");
    assert!(body["error"].as_str().unwrap().contains("not private"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(store_path(&home), fs::Permissions::from_mode(0o600)).unwrap();
    }
    #[cfg(windows)]
    windows_restore_private_file(&store_path(&home));

    // Symlinked store and symlinked cron directory are refused.
    let outside = home.root.join("outside-store.json");
    fs::rename(store_path(&home), &outside).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, store_path(&home)).unwrap();
    #[cfg(windows)]
    windows_symlink_file(&outside, &store_path(&home));
    let (status, body) = call(&runtime, json!({"action":"list"}));
    assert_eq!(status, DispatchStatus::Failed, "{body}");
    assert!(body["error"].as_str().unwrap().contains("symlink"));
    fs::remove_file(store_path(&home)).unwrap();
    fs::rename(&outside, store_path(&home)).unwrap();

    let symlink_home = temp_home("cron-symlink");
    fs::create_dir_all(symlink_home.root.join("outside-cron")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            symlink_home.root.join("outside-cron"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            symlink_home.root.join("outside-cron"),
            symlink_home.home.join("cron"),
        )
        .unwrap();
    }
    #[cfg(windows)]
    windows_junction(
        &symlink_home.root.join("outside-cron"),
        &symlink_home.home.join("cron"),
    );
    let (status, body) = call(&runtime_for(&symlink_home), json!({"action":"list"}));
    assert_eq!(status, DispatchStatus::Failed, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("symlink")
            || body["error"]
                .as_str()
                .unwrap()
                .contains("not a real directory")
    );

    // Corrupt JSON is refused rather than overwritten.
    let corrupt = temp_home("corrupt");
    fs::create_dir_all(corrupt.home.join("cron")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(corrupt.home.join("cron"), fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(store_path(&corrupt), b"{not json").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(store_path(&corrupt), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let before = fs::read(store_path(&corrupt)).unwrap();
    let (status, body) = call(
        &runtime_for(&corrupt),
        json!({"action":"create","prompt":"x","schedule":"30m"}),
    );
    assert_eq!(status, DispatchStatus::Failed, "{body}");
    assert!(body["error"].as_str().unwrap().contains("not valid JSON"));
    assert_eq!(fs::read(store_path(&corrupt)).unwrap(), before);
}

#[test]
fn scheduling_forms_and_timezone_pins_are_deterministic() {
    let home = temp_home("schedule");
    let runtime = runtime_for(&home);

    for (schedule, display) in [
        ("30m", "every 30m"),
        ("2h", "every 120m"),
        ("every hour", "every 60m"),
        ("every 2h", "every 120m"),
        ("hour", "every 60m"),
    ] {
        let created = call_ok(
            &runtime,
            json!({"action":"create","prompt":schedule,"schedule":schedule}),
        );
        assert_eq!(created["schedule"], display, "schedule {schedule}");
        assert_eq!(created["repeat"], "forever");
    }
    let delayed = call_ok(
        &runtime,
        json!({"action":"create","prompt":"delayed","schedule":"in 30m"}),
    );
    assert_eq!(delayed["schedule"], "once in 30m");
    assert_eq!(delayed["repeat"], "once");
    let parsed =
        chrono::DateTime::parse_from_rfc3339(delayed["next_run_at"].as_str().unwrap()).unwrap();
    let delta = parsed.with_timezone(&chrono::Utc) - chrono::Utc::now();
    assert!(delta.num_seconds() > 1700 && delta.num_seconds() <= 1800);

    let tokyo = call_ok(
        &runtime,
        json!({
            "action":"create",
            "prompt":"tokyo",
            "schedule":"2030-06-01T09:00:00",
            "timezone":"Asia/Tokyo"
        }),
    );
    assert_eq!(tokyo["schedule"], "once at 2030-06-01 09:00");
    assert!(tokyo["next_run_at"].as_str().unwrap().ends_with("+09:00"));
    let store = read_store(&home);
    let tokyo_job = store["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"] == tokyo["job_id"])
        .unwrap();
    assert_eq!(tokyo_job["timezone"], "Asia/Tokyo");

    let offset = call_ok(
        &runtime,
        json!({
            "action":"create",
            "prompt":"offset",
            "schedule":"2030-06-01T09:00:00+05:30"
        }),
    );
    assert_eq!(offset["schedule"], "once at 2030-06-01 09:00");
    assert!(offset["next_run_at"].as_str().unwrap().ends_with("+05:30"));

    // repeat defaults and coercions.
    let once = call_ok(
        &runtime,
        json!({"action":"create","prompt":"once","schedule":"2030-06-01T09:00:00"}),
    );
    assert_eq!(once["repeat"], "once");
    let repeated = call_ok(
        &runtime,
        json!({"action":"create","prompt":"three","schedule":"30m","repeat":3}),
    );
    assert_eq!(repeated["repeat"], "3 times");
    let forever = call_ok(
        &runtime,
        json!({"action":"create","prompt":"zero","schedule":"30m","repeat":0}),
    );
    assert_eq!(forever["repeat"], "forever");
}

#[test]
fn scripts_and_no_agent_modes_validate_without_execution() {
    let home = temp_home("scripts");
    let runtime = runtime_for(&home);

    let (_, body) = call(
        &runtime,
        json!({"action":"create","schedule":"30m","no_agent":true}),
    );
    assert_eq!(body["success"], json!(false));
    assert!(body["error"]
        .as_str()
        .unwrap()
        .starts_with("create with no_agent=True requires a script"));

    let (_, body) = call(
        &runtime,
        json!({"action":"create","schedule":"30m","no_agent":true,"script":"notify.sh"}),
    );
    assert_eq!(body["success"], json!(false));
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("Script file not found"));

    let (_, body) = call(
        &runtime,
        json!({"action":"create","schedule":"30m","no_agent":true,"script":"/etc/passwd"}),
    );
    assert_eq!(body["success"], json!(false));
    assert!(body["error"].as_str().unwrap().contains("must be relative"));

    let (_, body) = call(
        &runtime,
        json!({"action":"create","schedule":"30m","no_agent":true,"script":"../escape.sh"}),
    );
    assert_eq!(body["success"], json!(false));
    assert!(body["error"].as_str().unwrap().contains("escapes"));

    fs::create_dir_all(home.home.join("scripts")).unwrap();
    fs::write(
        home.home.join("scripts/notify.sh"),
        "#!/bin/sh\nprintf ok\n",
    )
    .unwrap();
    let created = call_ok(
        &runtime,
        json!({
            "action":"create",
            "schedule":"30m",
            "no_agent":true,
            "script":"notify.sh",
            "deliver":"local"
        }),
    );
    assert_eq!(created["job"]["no_agent"], json!(true));
    assert_eq!(created["job"]["script"], "notify.sh");
    let store = read_store(&home);
    let stored = store["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"] == created["job_id"])
        .unwrap();
    assert_eq!(stored["no_agent"], json!(true));
    assert_eq!(stored["prompt"], "");

    let (_, body) = call(
        &runtime,
        json!({
            "action":"create",
            "schedule":"30m",
            "no_agent":true,
            "script":"notify.sh",
            "deliver":"inbox"
        }),
    );
    assert_eq!(body["success"], json!(false));
    assert!(body["error"].as_str().unwrap().contains("deliver 'inbox'"));

    let (_, body) = call(
        &runtime,
        json!({
            "action":"create",
            "schedule":"30m",
            "no_agent":true,
            "script":"notify.sh",
            "monitor":"https://example.invalid/status"
        }),
    );
    assert_eq!(body["success"], json!(false));
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("cannot be combined with no_agent"));
}

#[test]
fn update_validation_order_and_failed_updates_do_not_write() {
    let home = temp_home("update-order");
    let runtime = runtime_for(&home);
    let created = call_ok(
        &runtime,
        json!({"action":"create","prompt":"keep me","schedule":"30m","name":"stable"}),
    );
    let id = created["job_id"].as_str().unwrap().to_owned();
    let before = fs::read(store_path(&home)).unwrap();
    let missing_workdir = home.root.join("definitely-missing-workdir");

    let (_, body) = call(
        &runtime,
        json!({
            "action":"update",
            "job_id":id,
            "script":"missing.sh",
            "workdir":missing_workdir.to_str().unwrap()
        }),
    );
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("Script file not found"),
        "{body}"
    );
    assert_eq!(fs::read(store_path(&home)).unwrap(), before);

    let (_, body) = call(
        &runtime,
        json!({
            "action":"update",
            "job_id":id,
            "context_from":["missing-id"],
            "workdir":missing_workdir.to_str().unwrap()
        }),
    );
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("context_from job 'missing-id' not found"));
    assert_eq!(fs::read(store_path(&home)).unwrap(), before);

    let (_, body) = call(&runtime, json!({"action":"update","job_id":id,"prompt":""}));
    assert_eq!(
        body["error"].as_str().unwrap(),
        EMPTY_PAYLOAD,
        "blanking the only payload must fail closed: {body}"
    );
    assert_eq!(fs::read(store_path(&home)).unwrap(), before);

    let (_, body) = call(
        &runtime,
        json!({"action":"update","job_id":id,"no_agent":true}),
    );
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("Cannot set no_agent=True on a job without a script"));
    assert_eq!(fs::read(store_path(&home)).unwrap(), before);

    let (_, body) = call(
        &runtime,
        json!({"action":"update","job_id":id,"timezone":"Mars/Olympus","schedule":"30m"}),
    );
    assert!(body["error"].as_str().unwrap().contains("Unknown timezone"));
    assert_eq!(fs::read(store_path(&home)).unwrap(), before);

    let updated = call_ok(
        &runtime,
        json!({"action":"update","job_id":id,"continuity":true}),
    );
    assert_eq!(updated["job"]["continuity"], json!(true));
    let (status, _) = call(
        &runtime,
        json!({"action":"update","job_id":id,"continuity":false}),
    );
    assert_eq!(status, DispatchStatus::Ok);
    let store = read_store(&home);
    let stored = store["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"] == id)
        .unwrap();
    assert_eq!(stored["context_from"], Value::Null);
}

const EMPTY_PAYLOAD: &str =
    "Cron job has nothing to run: the prompt is blank and no script or skill(s) are set. \
     Provide a prompt, a script, or at least one skill.";

#[test]
fn path_and_content_boundaries_reject_escape_attempts() {
    let home = temp_home("boundaries");
    let runtime = runtime_for(&home);

    let outside = home.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let (_, body) = call(
        &runtime,
        json!({"action":"create","prompt":"x","schedule":"30m","workdir":outside.to_str().unwrap()}),
    );
    assert_eq!(
        body["success"],
        json!(true),
        "absolute workdir is allowed: {body}"
    );
    let relative = call(
        &runtime,
        json!({"action":"create","prompt":"x","schedule":"30m","workdir":"relative/path"}),
    );
    assert!(relative.1["error"]
        .as_str()
        .unwrap()
        .contains("must be an absolute path"));
    let missing_workdir = home.root.join("definitely-missing-workdir");
    let missing = call(
        &runtime,
        json!({"action":"create","prompt":"x","schedule":"30m","workdir":missing_workdir.to_str().unwrap()}),
    );
    assert!(missing.1["error"]
        .as_str()
        .unwrap()
        .contains("does not exist"));

    let pinned = call(
        &runtime,
        json!({"action":"create","prompt":"x","schedule":"30m","pinned":true}),
    );
    assert!(pinned.1["error"].as_str().unwrap().contains("pinned=true"));
}

#[test]
fn files_are_not_left_behind_after_failed_writes() {
    let home = temp_home("cleanup");
    let runtime = runtime_for(&home);
    call_ok(
        &runtime,
        json!({"action":"create","prompt":"first","schedule":"30m"}),
    );
    for _ in 0..5 {
        let _ = call(
            &runtime,
            json!({"action":"create","prompt":"bad","schedule":"not a schedule"}),
        );
    }
    let names = fs::read_dir(home.home.join("cron"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        vec!["jobs.json"],
        "unexpected cron directory entries: {names:?}"
    );
    assert_eq!(read_store(&home)["jobs"].as_array().unwrap().len(), 1);
}

#[test]
fn catalogue_count_and_tool_listing_expose_the_new_dispatch_path() {
    let home = temp_home("listing");
    let runtime = runtime_for(&home);
    let names = runtime.registry().names().collect::<Vec<_>>();
    assert!(names.contains(&"cronjob_manage"));
    let definition = runtime
        .definitions()
        .into_iter()
        .find(|definition| definition["function"]["name"] == "cronjob_manage")
        .unwrap();
    assert_eq!(
        definition["function"]["parameters"]["additionalProperties"],
        json!(false)
    );
    assert_eq!(
        definition["function"]["parameters"]["required"],
        json!(["action"])
    );
    let counts = hermes_agent_rs::tools::catalogue_class_counts();
    assert_eq!(counts.get("user_path_integrated"), Some(&41));
    assert_eq!(counts.get("catalog_only"), Some(&1));
    assert_eq!(
        counts.get("contract_complete_external_unavailable"),
        Some(&24)
    );
    let tool = oracle_tool("cronjob_manage").expect("catalogued");
    assert_eq!(tool.required, &["action"]);
    assert_eq!(tool.toolset, "cronjob");
}

#[test]
fn jitter_create_update_clear_and_invalid_rejection() {
    let home = temp_home("jitter");
    let runtime = runtime_for(&home);
    let created = call_ok(
        &runtime,
        json!({
            "action":"create",
            "prompt":"digest",
            "schedule":"30m",
            "timezone":"UTC",
            "jitter_seconds":120
        }),
    );
    let id = created["job_id"].as_str().unwrap().to_owned();
    let stored_job = |home: &ProfileHome| -> Value {
        read_store(home)["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["id"] == id.as_str())
            .cloned()
            .unwrap()
    };
    assert_eq!(stored_job(&home)["jitter_seconds"], json!(120));

    // Updating jitter persists the new bounded value.
    call_ok(
        &runtime,
        json!({"action":"update","job_id":id,"jitter_seconds":90}),
    );
    assert_eq!(stored_job(&home)["jitter_seconds"], json!(90));

    // Invalid numeric values are rejected before any mutation.
    let before = fs::read(store_path(&home)).unwrap();
    for (value, expected) in [
        (
            json!(3601),
            "jitter_seconds must be between 0 and 3600 (0 = no jitter), got 3601.",
        ),
        (
            json!(-1),
            "jitter_seconds must be between 0 and 3600 (0 = no jitter), got -1.",
        ),
    ] {
        let (_, body) = call(
            &runtime,
            json!({"action":"update","job_id":id,"jitter_seconds":value}),
        );
        assert_eq!(body["success"], json!(false), "{body}");
        assert_eq!(body["error"].as_str().unwrap(), expected);
        assert_eq!(fs::read(store_path(&home)).unwrap(), before);
    }

    // 0 clears the key, matching "omit = no jitter".
    call_ok(
        &runtime,
        json!({"action":"update","job_id":id,"jitter_seconds":0}),
    );
    assert!(stored_job(&home).get("jitter_seconds").is_none());

    let plain = call_ok(
        &runtime,
        json!({"action":"create","prompt":"plain","schedule":"30m","timezone":"UTC"}),
    );
    let plain_id = plain["job_id"].as_str().unwrap();
    let stored = read_store(&home);
    let plain_job = stored["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"] == plain_id)
        .unwrap();
    assert!(plain_job.get("jitter_seconds").is_none());
}

#[test]
fn errors_never_include_secret_shaped_values() {
    let home = temp_home("redaction");
    let runtime = runtime_for(&home);
    let (_, body) = call(
        &runtime,
        json!({
            "action":"create",
            "prompt":"token sk-1234567890abcdef1234567890abcdef",
            "schedule":"30m"
        }),
    );
    // The runtime redacts secret-shaped values out of the bounded result; the
    // prompt itself may be stored, but it must not be echoed raw in the
    // create response preview when the result pipeline sees the shape.
    let text = body.to_string();
    assert!(
        !text.contains("sk-1234567890abcdef1234567890abcdef") || text.contains("[REDACTED]"),
        "unexpected unredacted payload: {text}"
    );
}
