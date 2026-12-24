//! Windows update-tail parity: installer bootstrap-cache refresh
//! (`hermes_cli/update_cmd_windows.py::_refresh_bootstrap_cache_scripts`).
//!
//! These tests drive the real `hermes update` entry point and verify the
//! cross-platform file contract only. They make no claim about Windows ACLs,
//! services, handles, or Store update behavior.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

const HERMES: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
const BOM: &[u8] = b"\xef\xbb\xbf";
static NEXT_TEMP: AtomicU32 = AtomicU32::new(0);
static CLI_LOCK: Mutex<()> = Mutex::new(());

fn with_bom(bytes: &[u8]) -> Vec<u8> {
    let mut out = BOM.to_vec();
    out.extend_from_slice(bytes);
    out
}

fn serial() -> MutexGuard<'static, ()> {
    CLI_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct Fixture {
    base: PathBuf,
    home: PathBuf,
    install_root: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let unique = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let base_root = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let base = base_root.join(format!(
            "hermes-update-windows-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        let install_root = base.join("install");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(install_root.join("scripts")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self {
            base,
            home,
            install_root,
        }
    }

    fn write_sources(&self, ps1: &[u8], sh: &[u8]) {
        let scripts = self.install_root.join("scripts");
        fs::create_dir_all(&scripts).unwrap();
        fs::write(scripts.join("install.ps1"), ps1).unwrap();
        fs::write(scripts.join("install.sh"), sh).unwrap();
    }

    fn cache_dir(&self) -> PathBuf {
        self.home.join("bootstrap-cache")
    }

    fn write_cache(&self, name: &str, bytes: &[u8]) {
        let dir = self.cache_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), bytes).unwrap();
    }

    fn read_cache(&self, name: &str) -> Vec<u8> {
        fs::read(self.cache_dir().join(name)).unwrap()
    }

    fn run_update(&self, args: &[&str]) -> Output {
        Command::new(HERMES)
            .env("HERMEX_HOME", &self.home)
            .env("HERMES_INSTALL_ROOT", &self.install_root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .arg("update")
            .args(args)
            .output()
            .expect("hermes binary failed to start")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn success(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let stderr = String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n");
    assert!(
        output.status.success(),
        "command failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

#[test]
fn update_refreshes_cached_branch_scripts_with_ps1_bom_only() {
    let _guard = serial();
    let fixture = Fixture::new("refresh");
    fixture.write_sources(b"WRITE-HOST current\n", b"echo current\n");
    fixture.write_cache("install-main.ps1", &with_bom(b"WRITE-HOST stale\n"));
    fixture.write_cache("install-main.sh", b"echo stale\n");
    fixture.write_cache("install-bb_gui.ps1", b"WRITE-HOST sibling\n");

    let out = success(&fixture.run_update(&["--yes", "--no-gateway-restart"]));

    assert_eq!(
        fixture.read_cache("install-main.ps1"),
        with_bom(b"WRITE-HOST current\n")
    );
    assert_eq!(
        fixture.read_cache("install-main.sh"),
        b"echo current\n".to_vec()
    );
    assert_eq!(
        fixture.read_cache("install-bb_gui.ps1"),
        b"WRITE-HOST sibling\n".to_vec(),
        "another branch's cache entry must not be overwritten"
    );
    assert!(
        out.contains(
            "Refreshed installer bootstrap-cache script(s): install-main.ps1, install-main.sh"
        ),
        "{out}"
    );
}

#[test]
fn update_sanitizes_branch_ref_and_leaves_commit_pins_alone() {
    let _guard = serial();
    let fixture = Fixture::new("sanitize");
    fixture.write_sources(b"WRITE-HOST current\n", b"echo current\n");
    fixture.write_cache("install-bb_gui.ps1", b"stale gui");
    fixture.write_cache("install-4ce1994.ps1", b"pinned bytes");

    let sanitized =
        success(&fixture.run_update(&["--yes", "--no-gateway-restart", "--branch", "bb/gui"]));
    assert_eq!(
        fixture.read_cache("install-bb_gui.ps1"),
        with_bom(b"WRITE-HOST current\n")
    );
    assert!(sanitized.contains("install-bb_gui.ps1"), "{sanitized}");

    let pinned =
        success(&fixture.run_update(&["--yes", "--no-gateway-restart", "--branch", "4ce1994"]));
    assert_eq!(
        fixture.read_cache("install-4ce1994.ps1"),
        b"pinned bytes".to_vec(),
        "a commit pin is immutable"
    );
    assert!(
        !pinned.contains("Refreshed installer bootstrap-cache"),
        "{pinned}"
    );
}

#[test]
fn update_does_not_double_bom_or_report_an_already_current_entry() {
    let _guard = serial();
    let fixture = Fixture::new("current");
    fixture.write_sources(&with_bom(b"WRITE-HOST current\n"), b"echo current\n");
    fixture.write_cache("install-main.ps1", b"old");
    fixture.write_cache("install-main.sh", b"echo current\n");

    let first = success(&fixture.run_update(&["--yes", "--no-gateway-restart"]));
    assert_eq!(
        fixture.read_cache("install-main.ps1"),
        with_bom(b"WRITE-HOST current\n"),
        "the source BOM must not be doubled"
    );
    assert!(
        first.contains("Refreshed installer bootstrap-cache script(s): install-main.ps1"),
        "{first}"
    );
    assert!(
        !first.contains("install-main.sh"),
        "already-current entries are not reported: {first}"
    );

    let second = success(&fixture.run_update(&["--yes", "--no-gateway-restart"]));
    assert!(
        !second.contains("Refreshed installer bootstrap-cache"),
        "{second}"
    );
}

#[test]
fn update_bootstrap_refresh_is_best_effort_and_never_creates_cache_entries() {
    let _guard = serial();
    let fixture = Fixture::new("noop");
    fixture.write_sources(b"WRITE-HOST current\n", b"echo current\n");

    let missing_dir = success(&fixture.run_update(&["--yes", "--no-gateway-restart"]));
    assert!(
        !missing_dir.contains("Refreshed installer bootstrap-cache"),
        "{missing_dir}"
    );

    fs::create_dir_all(fixture.cache_dir()).unwrap();
    let uncached = success(&fixture.run_update(&["--yes", "--no-gateway-restart"]));
    assert!(
        !fixture.cache_dir().join("install-main.ps1").exists(),
        "refresh must not create entries the installer never cached"
    );
    assert!(
        !uncached.contains("Refreshed installer bootstrap-cache"),
        "{uncached}"
    );

    fixture.write_cache("install-main.ps1", b"stale");
    fs::remove_dir_all(fixture.install_root.join("scripts")).unwrap();
    let missing_source = success(&fixture.run_update(&["--yes", "--no-gateway-restart"]));
    assert_eq!(fixture.read_cache("install-main.ps1"), b"stale".to_vec());
    assert!(
        !missing_source.contains("Refreshed installer bootstrap-cache"),
        "{missing_source}"
    );
}
