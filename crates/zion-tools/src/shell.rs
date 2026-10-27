//! Shell used by [`crate::ExecTool`].
//!
//! The program and its prefix arguments are fixed at construction. `execute`
//! only appends the model-supplied command. On Windows the default is `cmd.exe /C`
//! unless a POSIX `sh.exe` is found and `sh -c "sleep 0"` succeeds under the same
//! minimal environment `exec` uses.

use crate::winutil;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct ExecShell {
    program: PathBuf,
    args: Vec<OsString>,
}

impl ExecShell {
    /// `program` plus the arguments that precede the model command (`/C` or `-c`).
    pub fn new(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// `cmd.exe /C`, resolved through `GetSystemDirectoryW` rather than `PATH`.
    pub fn cmd() -> Self {
        Self::new(winutil::system_directory().join("cmd.exe"), ["/C"])
    }

    /// POSIX shell invoked as `program -c <command>`.
    pub fn posix(program: impl Into<PathBuf>) -> Self {
        Self::new(program, ["-c"])
    }

    /// Use a verified POSIX `sh` when one runs, otherwise [`ExecShell::cmd`] on Windows.
    pub fn detect() -> Self {
        static CACHED: OnceLock<ExecShell> = OnceLock::new();
        CACHED.get_or_init(detect_uncached).clone()
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    pub fn args(&self) -> &[OsString] {
        &self.args
    }

    pub fn is_cmd(&self) -> bool {
        file_stem_eq(&self.program, "cmd")
    }

    pub fn is_posix_sh(&self) -> bool {
        file_stem_eq(&self.program, "sh") || file_stem_eq(&self.program, "bash")
    }

    pub fn describe(&self) -> String {
        let args = self
            .args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        format!("{} {args}", self.program.display())
    }
}

fn file_stem_eq(path: &Path, expected: &str) -> bool {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case(expected))
}

fn detect_uncached() -> ExecShell {
    if let Some(program) = winutil::search_path("sh.exe").or_else(|| winutil::search_path("sh")) {
        if posix_sh_works(&program) {
            return ExecShell::posix(program);
        }
    }
    if cfg!(windows) {
        ExecShell::cmd()
    } else {
        ExecShell::posix("/bin/sh")
    }
}

fn posix_sh_works(program: &Path) -> bool {
    let mut command = Command::new(program);
    command.arg("-c").arg("sleep 0");
    command.stdin(Stdio::null());
    command.stdout(Stdio::null());
    command.stderr(Stdio::null());
    let probe_dir = winutil::temp_dir();
    configure_command(&mut command, program, &probe_dir);
    command.current_dir(&probe_dir);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return false,
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if started.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Minimal environment for a child process.
///
/// The parent environment is dropped so secrets are not visible to `set` / `env`.
/// `HOME` and `USERPROFILE` point at the workspace, so `~` does not expand to the
/// real profile (and therefore not to `~/.ssh` or `~/.aws`).
pub(crate) fn configure_command(command: &mut Command, shell_program: &Path, workspace: &Path) {
    let windows = winutil::windows_dir();
    command.env_clear();
    command.env("PATH", winutil::path_with_shell(shell_program));
    command.env("PATHEXT", ".COM;.EXE;.BAT;.CMD");
    command.env("SystemRoot", &windows);
    command.env("SYSTEMROOT", &windows);
    command.env("WINDIR", &windows);
    command.env("COMSPEC", winutil::system_directory().join("cmd.exe"));
    command.env("HOME", workspace);
    command.env("USERPROFILE", workspace);
    command.env("APPDATA", workspace);
    command.env("LOCALAPPDATA", workspace);
    command.env("TEMP", workspace);
    command.env("TMP", workspace);
    command.env("MSYS_NO_PATHCONV", "1");
    command.env("MSYS2_ARG_CONV_EXCL", "*");
    command.env("CHERE_INVOKING", "1");
    command.env("MSYSTEM", "MSYS");
    command.env("HISTFILE", "NUL");
}
