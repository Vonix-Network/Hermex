//! Windows process helpers used to keep `exec` children inside a kill-on-close job.
//!
//! The shell is started suspended, assigned to the job, then resumed. That closes
//! the race where a shell spawns a grandchild before the job exists. No credential
//! paths are read here.

use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(windows)]
mod ffi {
    use std::ffi::c_void;

    pub(crate) type Handle = *mut c_void;

    pub(crate) const CREATE_SUSPENDED: u32 = 0x0000_0004;
    pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    pub(crate) const PROCESS_TERMINATE: u32 = 0x0001;
    pub(crate) const PROCESS_SET_QUOTA: u32 = 0x0100;
    pub(crate) const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
    #[cfg(test)]
    pub(crate) const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    #[cfg(test)]
    pub(crate) const STILL_ACTIVE: u32 = 259;
    #[cfg(test)]
    pub(crate) const ERROR_INVALID_PARAMETER: u32 = 87;

    #[link(name = "kernel32")]
    extern "system" {
        pub(crate) fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
        pub(crate) fn GetTempPathW(size: u32, buffer: *mut u16) -> u32;
        pub(crate) fn SearchPathW(
            path: *const u16,
            file: *const u16,
            extension: *const u16,
            buffer_len: u32,
            buffer: *mut u16,
            file_part: *mut *mut u16,
        ) -> u32;
        pub(crate) fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        pub(crate) fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        pub(crate) fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        pub(crate) fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        #[cfg(test)]
        pub(crate) fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> i32;
        pub(crate) fn CloseHandle(handle: Handle) -> i32;
        pub(crate) fn GetLastError() -> u32;
    }

    #[link(name = "ntdll")]
    extern "system" {
        pub(crate) fn NtResumeProcess(process: Handle) -> i32;
    }
}

#[cfg(windows)]
pub(crate) fn creation_flags() -> u32 {
    ffi::CREATE_SUSPENDED | ffi::CREATE_NO_WINDOW
}

#[cfg(windows)]
pub(crate) fn system_directory() -> PathBuf {
    let mut buffer = vec![0u16; 1024];
    let written = unsafe { ffi::GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if written == 0 || written as usize >= buffer.len() {
        return PathBuf::from(r"C:\Windows\System32");
    }
    buffer.truncate(written as usize);
    PathBuf::from(String::from_utf16_lossy(&buffer))
}

#[cfg(not(windows))]
pub(crate) fn system_directory() -> PathBuf {
    PathBuf::from("/usr/bin")
}

#[cfg(windows)]
pub(crate) fn temp_dir() -> PathBuf {
    let mut buffer = vec![0u16; 1024];
    let written = unsafe { ffi::GetTempPathW(buffer.len() as u32, buffer.as_mut_ptr()) };
    if written == 0 || written as usize >= buffer.len() {
        return PathBuf::from(r"C:\Windows\Temp");
    }
    buffer.truncate(written as usize);
    PathBuf::from(String::from_utf16_lossy(&buffer))
}

#[cfg(not(windows))]
pub(crate) fn temp_dir() -> PathBuf {
    PathBuf::from("/tmp")
}

#[cfg(windows)]
pub(crate) fn search_path(file_name: &str) -> Option<PathBuf> {
    let file = wide(file_name);
    let mut buffer = vec![0u16; 32_768];
    let written = unsafe {
        ffi::SearchPathW(
            std::ptr::null(),
            file.as_ptr(),
            std::ptr::null(),
            buffer.len() as u32,
            buffer.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    if written == 0 || written as usize >= buffer.len() {
        return None;
    }
    buffer.truncate(written as usize);
    Some(PathBuf::from(String::from_utf16_lossy(&buffer)))
}

#[cfg(not(windows))]
pub(crate) fn search_path(file_name: &str) -> Option<PathBuf> {
    let candidate = PathBuf::from("/bin").join(file_name);
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

#[cfg(windows)]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Kill-on-close job. Drop terminates anything still assigned to it.
#[cfg(windows)]
pub(crate) struct Job {
    handle: ffi::Handle,
}

#[cfg(windows)]
impl Job {
    pub(crate) fn create() -> Option<Self> {
        let handle = unsafe { ffi::CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if handle.is_null() {
            return None;
        }
        // Explicit TerminateJobObject is used instead of KILL_ON_JOB_CLOSE.
        // SetInformationJobObject rejected that limit flag on this host.
        Some(Self { handle })
    }

    pub(crate) fn assign_pid(&self, pid: u32) -> bool {
        let Some(process) = open_process(
            pid,
            ffi::PROCESS_TERMINATE | ffi::PROCESS_SET_QUOTA | ffi::PROCESS_SUSPEND_RESUME,
        ) else {
            return false;
        };
        let ok = unsafe { ffi::AssignProcessToJobObject(self.handle, process.handle) };
        ok != 0
    }

    pub(crate) fn terminate(&self) {
        unsafe {
            ffi::TerminateJobObject(self.handle, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for Job {
    fn drop(&mut self) {
        unsafe {
            ffi::TerminateJobObject(self.handle, 1);
            ffi::CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
struct ProcessHandle {
    handle: ffi::Handle,
}

#[cfg(windows)]
impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe {
            ffi::CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
fn open_process(pid: u32, access: u32) -> Option<ProcessHandle> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { ffi::OpenProcess(access, 0, pid) };
    if handle.is_null() {
        None
    } else {
        Some(ProcessHandle { handle })
    }
}

/// Resume a process created with `CREATE_SUSPENDED`.
#[cfg(windows)]
pub(crate) fn resume_process(pid: u32) -> Result<(), String> {
    let Some(process) = open_process(pid, ffi::PROCESS_SUSPEND_RESUME | ffi::PROCESS_TERMINATE)
    else {
        return Err(format!(
            "OpenProcess failed while resuming pid {pid} (os error {})",
            unsafe { ffi::GetLastError() }
        ));
    };
    let status = unsafe { ffi::NtResumeProcess(process.handle) };
    if status < 0 {
        return Err(format!(
            "NtResumeProcess failed for pid {pid} (status {status})"
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn resume_process(_pid: u32) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
pub(crate) fn taskkill_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    let mut command = std::process::Command::new(system_directory().join("taskkill.exe"));
    command.args(["/F", "/T", "/PID", &pid.to_string()]);
    command.stdin(std::process::Stdio::null());
    command.stdout(std::process::Stdio::null());
    command.stderr(std::process::Stdio::null());
    let system = system_directory();
    let windows = system
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    command.env_clear();
    command.env("SystemRoot", &windows);
    command.env("SYSTEMROOT", &windows);
    command.env("PATH", &system);
    let _ = command.status();
}

#[cfg(not(windows))]
pub(crate) fn taskkill_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe {
        kill(-(pid as i32), 9);
    }
}

#[cfg(all(windows, test))]
pub(crate) fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let handle = ffi::OpenProcess(ffi::PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return ffi::GetLastError() != ffi::ERROR_INVALID_PARAMETER;
        }
        let mut code = 0u32;
        let ok = ffi::GetExitCodeProcess(handle, &mut code);
        ffi::CloseHandle(handle);
        ok != 0 && code == ffi::STILL_ACTIVE
    }
}

#[cfg(all(not(windows), test))]
pub(crate) fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid as i32, 0) == 0 }
}

pub(crate) fn windows_dir() -> PathBuf {
    system_directory()
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

pub(crate) fn path_with_shell(shell_program: &std::path::Path) -> OsString {
    let mut path = OsString::new();
    if let Some(directory) = shell_program.parent() {
        path.push(directory.as_os_str());
    }
    let system = system_directory();
    if !path.is_empty() {
        path.push(if cfg!(windows) { ";" } else { ":" });
    }
    path.push(system.as_os_str());
    if cfg!(unix) {
        path.push(":/bin");
    }
    path
}
