#![cfg(unix)]

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const HERMES: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
const ROOT: &str = env!("CARGO_MANIFEST_DIR");
static NEXT_SCRATCH: AtomicU32 = AtomicU32::new(0);

struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let unique = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
        let root = base.join(format!(
            "hermes-packaging-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        Self { root }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_exe(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn fake_binary(marker: &str) -> String {
    format!(
        "#!/usr/bin/env bash\n\
         if [ \"${{1:-}}\" = \"--version\" ]; then printf 'Hermex v1.1.0\\n'; exit 0; fi\n\
         printf '{marker}\\n'\n"
    )
}

fn run_script(script: &Path, args: &[&str], home: &Path) -> Output {
    Command::new("bash")
        .arg(script)
        .args(args)
        .env("HOME", home)
        .env("HERMES_HOME", home.join("hermes-home"))
        .env_remove("PREFIX")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        stdout(output),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn install_script() -> PathBuf {
    Path::new(ROOT).join("scripts/install.sh")
}

fn bundle_script() -> PathBuf {
    Path::new(ROOT).join("packaging/bundle.sh")
}

#[test]
fn install_dry_run_prints_every_path_and_writes_nothing() {
    let scratch = Scratch::new("dry-run");
    let prefix = scratch.path("prefix");
    let profile = scratch.path("profile-home");
    let binary = scratch.path("fake-hermes");
    write_exe(&binary, &fake_binary("marker-dry-run"));

    let output = run_script(
        &install_script(),
        &[
            "--dry-run",
            "--prefix",
            prefix.to_str().unwrap(),
            "--home",
            profile.to_str().unwrap(),
            "--binary",
            binary.to_str().unwrap(),
        ],
        &scratch.root,
    );
    assert_success(&output);
    let plan = stdout(&output);

    let unit = scratch.path(".config/systemd/user/hermex.service");
    for expected in [
        format!("CREATE {}/bin/hermex", prefix.display()),
        format!("CREATE {} (directory, mode 0700)", profile.display()),
        format!("CREATE {}/config.yaml.example", profile.display()),
        format!(
            "SKIP {}/config.yaml (installer never creates the user config)",
            profile.display()
        ),
        format!("CREATE {}", unit.display()),
        format!("RUN {}/bin/hermex --version", prefix.display()),
        "DRY_RUN no changes were made".to_owned(),
    ] {
        assert!(
            plan.contains(&expected),
            "plan is missing {expected:?}:\n{plan}"
        );
    }

    assert!(!prefix.exists(), "dry run created the prefix");
    assert!(!profile.exists(), "dry run created the profile");
    assert!(
        !scratch.path(".config").exists(),
        "dry run created the unit"
    );
}

#[test]
fn reinstall_upgrades_in_place_preserves_profile_and_uninstalls() {
    let scratch = Scratch::new("upgrade");
    let prefix = scratch.path("prefix");
    let profile = scratch.path("profile-home");
    let first = scratch.path("fake-hermes-v1");
    let second = scratch.path("fake-hermes-v2");
    write_exe(&first, &fake_binary("marker-v1"));
    write_exe(&second, &fake_binary("marker-v2"));

    fs::create_dir_all(&profile).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(profile.join("config.yaml"), "provider: keep\n").unwrap();
    fs::write(profile.join("config.yaml.example"), "example: keep\n").unwrap();

    let base = [
        "--prefix",
        prefix.to_str().unwrap(),
        "--home",
        profile.to_str().unwrap(),
    ];
    let mut first_args = base.to_vec();
    first_args.extend(["--binary", first.to_str().unwrap()]);
    let output = run_script(&install_script(), &first_args, &scratch.root);
    assert_success(&output);

    let installed = prefix.join("bin/hermex");
    let previous = prefix.join("lib/hermex/previous");
    let version_file = prefix.join("lib/hermex/VERSION");
    let unit = scratch.path(".config/systemd/user/hermex.service");
    assert!(fs::read_to_string(&installed)
        .unwrap()
        .contains("marker-v1"));
    assert!(
        !previous.exists(),
        "first install created a previous binary"
    );
    assert_eq!(fs::read_to_string(&version_file).unwrap(), "1.1.2\n");
    assert_eq!(
        fs::read_to_string(profile.join("config.yaml")).unwrap(),
        "provider: keep\n"
    );
    assert_eq!(
        fs::read_to_string(profile.join("config.yaml.example")).unwrap(),
        "example: keep\n"
    );
    let unit_text = fs::read_to_string(&unit).unwrap();
    assert!(
        unit_text.contains(&format!(
            "ExecStart={}/bin/hermex gateway run",
            prefix.display()
        )),
        "unit did not use the requested prefix:\n{unit_text}"
    );
    assert!(
        !unit_text.contains("%h/.local"),
        "custom prefix left %h/.local"
    );

    let mut second_args = base.to_vec();
    second_args.extend(["--binary", second.to_str().unwrap()]);
    let output = run_script(&install_script(), &second_args, &scratch.root);
    assert_success(&output);
    assert!(fs::read_to_string(&installed)
        .unwrap()
        .contains("marker-v2"));
    assert!(fs::read_to_string(&previous).unwrap().contains("marker-v1"));
    assert_eq!(
        fs::read_to_string(profile.join("config.yaml")).unwrap(),
        "provider: keep\n"
    );

    let mut rollback_args = base.to_vec();
    rollback_args.push("--rollback");
    let output = run_script(&install_script(), &rollback_args, &scratch.root);
    assert_success(&output);
    assert!(fs::read_to_string(&installed)
        .unwrap()
        .contains("marker-v1"));
    assert!(fs::read_to_string(&previous).unwrap().contains("marker-v1"));
    assert_eq!(fs::read_to_string(&version_file).unwrap(), "1.1.0\n");

    let mut uninstall_args = base.to_vec();
    uninstall_args.push("--uninstall");
    let output = run_script(&install_script(), &uninstall_args, &scratch.root);
    assert_success(&output);
    assert!(!installed.exists(), "uninstall left the binary");
    assert!(
        !prefix.join("lib/hermex").exists(),
        "uninstall left lib data"
    );
    assert!(!unit.exists(), "uninstall left the service unit");
    assert!(
        profile.join("config.yaml").exists(),
        "uninstall removed profile data"
    );

    let mut purge_args = base.to_vec();
    purge_args.extend(["--uninstall", "--purge"]);
    let output = run_script(&install_script(), &purge_args, &scratch.root);
    assert_success(&output);
    assert!(!profile.exists(), "--purge left the profile home");
}

#[test]
fn update_channel_accepts_documented_names_and_refuses_unknown() {
    let scratch = Scratch::new("channels");
    let home = scratch.path("hermes");

    for channel in ["stable", "canary", "main", "team-2"] {
        let output = Command::new(HERMES)
            .args(["update", "--check", "--channel", channel])
            .env("HERMES_HOME", &home)
            .output()
            .unwrap();
        assert_success(&output);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["command"], "update");
        assert_eq!(report["request"]["channel"], channel);
    }

    for invalid in ["Nightly", "con", "com1", "a--b"] {
        let output = Command::new(HERMES)
            .args(["update", "--check", "--channel", invalid])
            .env("HERMES_HOME", &home)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "invalid channel {invalid} was accepted"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Invalid channel name"),
            "unexpected refusal for {invalid}:\n{stderr}"
        );
    }
}

#[test]
fn bundle_is_deterministic_and_self_verifying() {
    let scratch = Scratch::new("bundle");
    let binary = scratch.path("fake-hermes");
    write_exe(&binary, &fake_binary("marker-bundle"));
    let first_out = scratch.path("out-1");
    let second_out = scratch.path("out-2");

    let mut args = vec![
        "--binary",
        binary.to_str().unwrap(),
        "--target",
        "x86_64-unknown-linux-gnu",
    ];
    let first_out_string = first_out.to_str().unwrap().to_owned();
    let second_out_string = second_out.to_str().unwrap().to_owned();

    let mut first_args = args.clone();
    first_args.extend(["--out", first_out_string.as_str()]);
    let output = run_script(&bundle_script(), &first_args, &scratch.root);
    assert_success(&output);
    let report = stdout(&output);
    let digest = report
        .lines()
        .find_map(|line| line.strip_prefix("sha256: "))
        .unwrap_or_else(|| panic!("bundle did not print a sha256:\n{report}"))
        .to_owned();
    assert_eq!(digest.len(), 64, "not a sha256: {digest}");

    let name = "hermex-1.1.2-x86_64-unknown-linux-gnu.tar.gz";
    let first_archive = first_out.join(name);
    assert!(first_archive.is_file(), "missing {first_archive:?}");
    assert_eq!(
        fs::read_to_string(first_out.join(format!("{name}.sha256")))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap(),
        digest
    );

    args.retain(|argument| *argument != "--target" && *argument != "x86_64-unknown-linux-gnu");
    args.extend(["--out", second_out_string.as_str()]);
    let output = run_script(&bundle_script(), &args, &scratch.root);
    assert_success(&output);
    let second_archive = second_out.join(name);
    assert_eq!(
        fs::read(&first_archive).unwrap(),
        fs::read(&second_archive).unwrap(),
        "bundle output is not deterministic"
    );

    let extracted = scratch.path("extracted");
    fs::create_dir_all(&extracted).unwrap();
    let output = Command::new("tar")
        .args(["-xzf", first_archive.to_str().unwrap()])
        .arg("-C")
        .arg(&extracted)
        .output()
        .unwrap();
    assert_success(&output);

    let package = extracted.join("hermex-1.1.2-x86_64-unknown-linux-gnu");
    for member in [
        "bin/hermex",
        "bin/hermes-agent-rs",
        "LICENSE",
        "THIRD-PARTY-NOTICES.md",
        "README.md",
        "hermex.service",
        "SHA256SUMS",
    ] {
        assert!(package.join(member).is_file(), "bundle omits {member}");
    }
    assert!(
        !package.join("config.yaml").exists(),
        "bundle embeds a profile"
    );

    let output = Command::new("sha256sum")
        .args(["-c", "SHA256SUMS"])
        .current_dir(&package)
        .output()
        .unwrap();
    assert_success(&output);

    let listing = Command::new("tar")
        .args(["-tzf", first_archive.to_str().unwrap()])
        .output()
        .unwrap();
    assert_success(&listing);
    for member in stdout(&listing).lines() {
        assert!(!member.starts_with('/'), "absolute member {member}");
        assert!(!member.contains(".."), "escaping member {member}");
    }
}

#[test]
fn linux_installer_copies_license_and_notices() {
    let script = fs::read_to_string(Path::new(ROOT).join("packaging/linux/install.sh")).unwrap();
    assert!(
        script.contains("LICENSE THIRD-PARTY-NOTICES.md"),
        "packaging/linux/install.sh must install LICENSE and THIRD-PARTY-NOTICES.md"
    );
}

fn dockerfile_lines() -> Vec<String> {
    fs::read_to_string(Path::new(ROOT).join("Dockerfile"))
        .unwrap()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[test]
fn dockerfile_declares_hardened_runtime_contract() {
    let lines = dockerfile_lines();
    let stages: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.strip_prefix("FROM "))
        .collect();
    assert!(
        stages.len() >= 2,
        "expected a multi-stage build, got: {stages:?}"
    );
    let runtime = stages.last().unwrap();
    assert!(
        runtime.contains("distroless") && runtime.contains("nonroot"),
        "runtime stage is not distroless nonroot: {runtime}"
    );
    assert!(
        lines.iter().any(|line| line == "USER nonroot:nonroot"),
        "runtime does not run as non-root"
    );
    let healthcheck = lines
        .iter()
        .position(|line| line.starts_with("HEALTHCHECK"))
        .expect("Dockerfile has no HEALTHCHECK");
    let healthcheck_end = lines[healthcheck..]
        .iter()
        .take_while(|line| !line.starts_with("ENTRYPOINT") && !line.starts_with("CMD"))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        healthcheck_end.contains("status"),
        "HEALTHCHECK does not probe `hermes status`: {healthcheck_end}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("ENTRYPOINT") && line.contains("/usr/local/bin/hermex")),
        "entrypoint is not the hermes binary"
    );
    for forbidden in ["config.yaml", ".env", "credentials", ".hermes"] {
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("COPY") && line.contains(forbidden)),
            "Dockerfile copies profile/credential material: {forbidden}"
        );
    }
    let ignore = fs::read_to_string(Path::new(ROOT).join(".dockerignore")).unwrap();
    for excluded in ["target/", ".git/", ".hermes/", ".env"] {
        assert!(
            ignore.lines().any(|line| line.trim() == excluded),
            ".dockerignore does not exclude {excluded}"
        );
    }
}

#[test]
fn adr_draft_records_l14_scope_decisions() {
    let path = Path::new(ROOT).join("docs/ADR-L14-DRAFT.md");
    let adr = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("missing {}: {error}", path.display()));
    assert!(
        adr.contains("L14-04") && adr.contains("out of scope"),
        "ADR does not record L14-04 as out of scope"
    );
    assert!(
        adr.contains("install.ps1") && adr.contains("MSIX") && adr.contains("ACL"),
        "ADR does not name the deferred Windows installer / MSIX / ACL surface"
    );
    assert!(
        adr.contains("L14-05") && adr.contains("partial") && adr.contains("container runtime"),
        "ADR does not record L14-05's partial verification and missing container runtime"
    );
    assert!(
        adr.contains("Dockerfile") && adr.contains("HEALTHCHECK"),
        "ADR does not record the Dockerfile contract verified statically"
    );
}
