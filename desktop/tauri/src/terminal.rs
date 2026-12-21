//! Real local terminal sessions: Linux PTY via libc FFI, Windows ConPTY via the
//! bundled PowerShell/C# streaming helper. Output stays buffered until the
//! renderer calls `attach`, matching Electron's output gate.

use crate::events;
use crate::util::lossy_string;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

const MAX_PENDING_OUTPUT: usize = 256 * 1024;

struct Session {
    cwd: String,
    pid: u32,
    cols: u16,
    rows: u16,
    attached: bool,
    pending_data: String,
    pending_exit: Option<Value>,
    #[cfg(target_os = "linux")]
    writer: Option<std::fs::File>,
    #[cfg(windows)]
    writer: Option<std::process::ChildStdin>,
}

static SESSIONS: LazyLock<Mutex<HashMap<String, Session>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn new_id() -> String {
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("term-{:x}-{:x}", nanos as u64, n)
}

fn default_cwd(requested: Option<&str>) -> String {
    if let Some(cwd) = requested.filter(|v| !v.trim().is_empty()) {
        if Path::new(cwd).is_dir() {
            return cwd.to_string();
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        return cwd.to_string_lossy().into_owned();
    }
    crate::profile_home()
}

fn default_shell() -> String {
    #[cfg(windows)]
    {
        if let Ok(comspec) = std::env::var("COMSPEC") {
            if !comspec.trim().is_empty() {
                return comspec;
            }
        }
        return "powershell.exe".to_string();
    }
    #[cfg(not(windows))]
    {
        if let Ok(shell) = std::env::var("SHELL") {
            if !shell.trim().is_empty() {
                return shell;
            }
        }
        "/bin/bash".to_string()
    }
}

fn shell_display(shell: &str) -> String {
    Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_string()
}

fn emit_data(id: &str, chunk: &str) {
    if chunk.is_empty() {
        return;
    }
    let mut push_live = false;
    {
        let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = map.get_mut(id) {
            if session.attached {
                push_live = true;
            } else {
                session.pending_data.push_str(chunk);
                if session.pending_data.len() > MAX_PENDING_OUTPUT {
                    let mut cut = session.pending_data.len() - MAX_PENDING_OUTPUT;
                    while cut < session.pending_data.len()
                        && !session.pending_data.is_char_boundary(cut)
                    {
                        cut += 1;
                    }
                    session.pending_data.drain(..cut);
                }
            }
        }
    }
    if push_live {
        events::push(
            "terminal:data",
            json!({ "id": id, "data": chunk, "replay": false }),
        );
    }
}

fn emit_exit(id: &str, code: Option<i32>, signal: Option<&str>) {
    let payload = json!({ "code": code, "signal": signal });
    let mut flush_live = false;
    {
        let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = map.get_mut(id) {
            if session.attached {
                flush_live = true;
            } else {
                session.pending_exit = Some(payload);
            }
        }
    }
    if flush_live {
        map_remove(id);
        events::push(
            "terminal:exit",
            json!({ "id": id, "code": code, "signal": signal }),
        );
    }
}

fn map_remove(id: &str) {
    let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    map.remove(id);
}

pub fn start(options: &Value) -> Result<Value, String> {
    let cols = options
        .get("cols")
        .and_then(|v| v.as_u64())
        .unwrap_or(80)
        .clamp(1, 1000) as u16;
    let rows = options
        .get("rows")
        .and_then(|v| v.as_u64())
        .unwrap_or(24)
        .clamp(1, 1000) as u16;
    let cwd = default_cwd(options.get("cwd").and_then(|v| v.as_str()));
    let shell = options
        .get("shell")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(default_shell);
    let id = new_id();
    let display = shell_display(&shell);

    #[cfg(target_os = "linux")]
    let (child, master, pid) = spawn_linux_pty(&shell, &cwd, cols, rows)?;
    #[cfg(windows)]
    let (child, stdin, stdout, pid) = spawn_windows_conpty(&shell, &cwd, cols, rows)?;

    let session = Session {
        cwd: cwd.clone(),
        pid,
        cols,
        rows,
        attached: false,
        pending_data: String::new(),
        pending_exit: None,
        #[cfg(target_os = "linux")]
        writer: Some(master),
        #[cfg(windows)]
        writer: Some(stdin),
    };

    {
        let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(id.clone(), session);
    }

    #[cfg(target_os = "linux")]
    spawn_linux_pumps(id.clone(), child, pid);
    #[cfg(windows)]
    spawn_windows_pumps(id.clone(), child, stdout, pid);

    Ok(json!({
        "id": id,
        "cwd": cwd,
        "shell": display,
        "connectionId": Value::Null,
        "persistent": false
    }))
}

pub fn attach(id: &str) -> bool {
    let mut pending_data = None;
    let mut pending_exit = None;
    let mut found = false;
    let mut remove = false;
    {
        let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = map.get_mut(id) {
            found = true;
            if !session.attached {
                session.attached = true;
                if !session.pending_data.is_empty() {
                    pending_data = Some(std::mem::take(&mut session.pending_data));
                }
                if let Some(exit) = session.pending_exit.take() {
                    pending_exit = Some(exit);
                    remove = true;
                }
            }
        }
    }
    if let Some(data) = pending_data {
        events::push(
            "terminal:data",
            json!({ "id": id, "data": data, "replay": true }),
        );
    }
    if let Some(exit) = pending_exit {
        if remove {
            map_remove(id);
        }
        events::push(
            "terminal:exit",
            json!({ "id": id, "code": exit.get("code"), "signal": exit.get("signal") }),
        );
    }
    found
}

pub fn write(id: &str, data: &str) -> Result<bool, String> {
    let bytes = data.as_bytes();
    #[cfg(target_os = "linux")]
    {
        let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = map.get_mut(id) else {
            return Ok(false);
        };
        if let Some(file) = session.writer.as_mut() {
            file.write_all(bytes).map_err(|e| e.to_string())?;
            file.flush().ok();
        }
        Ok(true)
    }
    #[cfg(windows)]
    {
        let line = format!(
            "{{\"type\":\"write\",\"data\":\"{}\"}}\n",
            crate::util::b64_encode(bytes)
        );
        let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = map.get_mut(id) else {
            return Ok(false);
        };
        if let Some(stdin) = session.writer.as_mut() {
            stdin.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
            stdin.flush().ok();
        }
        Ok(true)
    }
}

pub fn resize(id: &str, cols: u16, rows: u16) {
    let cols = cols.clamp(1, 1000);
    let rows = rows.clamp(1, 1000);
    #[cfg(target_os = "linux")]
    {
        let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = map.get_mut(id) {
            session.cols = cols;
            session.rows = rows;
            if let Some(file) = session.writer.as_ref() {
                let winsize = Winsize {
                    ws_row: rows,
                    ws_col: cols,
                    ws_xpixel: 0,
                    ws_ypixel: 0,
                };
                unsafe {
                    let _ = ioctl(file_raw_fd(file), TIOCSWINSZ, &winsize);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        let line = format!(
            "{{\"type\":\"resize\",\"cols\":{},\"rows\":{}}}\n",
            cols, rows
        );
        let mut map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = map.get_mut(id) {
            session.cols = cols;
            session.rows = rows;
            if let Some(stdin) = session.writer.as_mut() {
                let _ = stdin.write_all(line.as_bytes());
                let _ = stdin.flush();
            }
        }
    }
}

pub fn dispose(id: &str) -> bool {
    let mut removed = SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(id);
    let Some(mut session) = removed.take() else {
        return false;
    };
    session.writer.take();
    if session.pid > 0 {
        #[cfg(target_os = "linux")]
        unsafe {
            kill(-(session.pid as i32), SIGTERM);
            kill(session.pid as i32, SIGTERM);
        }
        #[cfg(windows)]
        {
            let pid = session.pid;
            let _ = crate::util::hidden_command("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    true
}

pub fn cwd(id: &str) -> Option<String> {
    let map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    let session = map.get(id)?;
    #[cfg(target_os = "linux")]
    if let Ok(path) = std::fs::read_link(format!("/proc/{}/cwd", session.pid)) {
        return Some(path.to_string_lossy().into_owned());
    }
    Some(session.cwd.clone())
}

pub fn reconcile(ids: &[String]) -> Value {
    let (kept, closed) = {
        let map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        let kept: Vec<String> = ids
            .iter()
            .filter(|id| map.contains_key(id.as_str()))
            .cloned()
            .collect();
        let closed: Vec<String> = map
            .keys()
            .filter(|id| !ids.iter().any(|wanted| wanted == *id))
            .cloned()
            .collect();
        (kept, closed)
    };
    for id in &closed {
        dispose(id);
    }
    json!({ "kept": kept, "closed": closed })
}

pub fn dispose_all() {
    let ids: Vec<String> = SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .keys()
        .cloned()
        .collect();
    for id in ids {
        dispose(&id);
    }
}

// ---------------------------------------------------------------------------
// Linux PTY

#[cfg(target_os = "linux")]
const TIOCSCTTY: u64 = 0x540E;
#[cfg(target_os = "linux")]
const TIOCSWINSZ: u64 = 0x5414;
#[cfg(target_os = "linux")]
const SIGTERM: i32 = 15;

#[cfg(target_os = "linux")]
#[repr(C)]
struct Winsize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

#[cfg(target_os = "linux")]
extern "C" {
    fn posix_openpt(flags: i32) -> i32;
    fn grantpt(fd: i32) -> i32;
    fn unlockpt(fd: i32) -> i32;
    fn ptsname_r(fd: i32, buf: *mut std::os::raw::c_char, buflen: usize) -> i32;
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn setsid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    #[link_name = "close"]
    fn libc_close(fd: i32) -> i32;
}

#[cfg(target_os = "linux")]
fn file_raw_fd(file: &std::fs::File) -> i32 {
    use std::os::unix::io::AsRawFd;
    file.as_raw_fd()
}

#[cfg(target_os = "linux")]
fn spawn_linux_pty(
    shell: &str,
    cwd: &str,
    cols: u16,
    rows: u16,
) -> Result<(Child, std::fs::File, u32), String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{FromRawFd, RawFd};
    use std::os::unix::process::CommandExt;

    const O_RDWR: i32 = 2;
    const O_NOCTTY: i32 = 0x100;
    let master_fd: RawFd = unsafe { posix_openpt(O_RDWR | O_NOCTTY) };
    if master_fd < 0 {
        return Err("failed to open PTY (posix_openpt)".into());
    }
    if unsafe { grantpt(master_fd) } != 0 || unsafe { unlockpt(master_fd) } != 0 {
        unsafe { libc_close(master_fd) };
        return Err("failed to initialize PTY".into());
    }
    let mut name_buf = [0u8; 256];
    if unsafe { ptsname_r(master_fd, name_buf.as_mut_ptr() as *mut _, name_buf.len()) } != 0 {
        unsafe { libc_close(master_fd) };
        return Err("failed to resolve PTY slave name".into());
    }
    let end = name_buf
        .iter()
        .position(|b| *b == 0)
        .unwrap_or(name_buf.len());
    let slave_path = String::from_utf8_lossy(&name_buf[..end]).into_owned();

    let slave = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(O_NOCTTY)
        .open(&slave_path)
        .map_err(|e| {
            unsafe { libc_close(master_fd) };
            format!("failed to open PTY slave: {e}")
        })?;

    let winsize = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        ioctl(master_fd, TIOCSWINSZ, &winsize);
    }

    let slave_in = slave.try_clone().map_err(|e| e.to_string())?;
    let slave_out = slave.try_clone().map_err(|e| e.to_string())?;
    let slave_err = slave.try_clone().map_err(|e| e.to_string())?;

    let mut cmd = crate::util::hidden_command(shell);
    if shell.ends_with("bash")
        || shell.ends_with("zsh")
        || shell.ends_with("fish")
        || shell.ends_with("sh")
    {
        cmd.arg("-l");
    }
    cmd.current_dir(cwd)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .env("HERMEX_TERMINAL", "1")
        .stdin(std::process::Stdio::from(slave_in))
        .stdout(std::process::Stdio::from(slave_out))
        .stderr(std::process::Stdio::from(slave_err));
    unsafe {
        cmd.pre_exec(move || {
            setsid();
            let _ = ioctl(0, TIOCSCTTY, 0);
            Ok(())
        });
    }

    let child = cmd.spawn().map_err(|e| {
        unsafe { libc_close(master_fd) };
        format!("failed to start shell: {e}")
    })?;
    drop(slave);
    let pid = child.id();
    let master = unsafe { std::fs::File::from_raw_fd(master_fd) };
    Ok((child, master, pid))
}

#[cfg(target_os = "linux")]
fn spawn_linux_pumps(id: String, child: Child, _pid: u32) {
    use std::io::Read;
    let reader_clone = {
        let map = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&id).and_then(|session| {
            session
                .writer
                .as_ref()
                .and_then(|writer| writer.try_clone().ok())
        })
    };
    if let Some(mut reader) = reader_clone {
        let read_id = id.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => emit_data(&read_id, &lossy_string(&buf[..n])),
                    Err(_) => break,
                }
            }
        });
    }
    std::thread::spawn(move || {
        let mut child = child;
        match child.wait() {
            Ok(status) => {
                let code = status.code();
                let signal = {
                    use std::os::unix::process::ExitStatusExt;
                    status.signal().map(signal_name)
                };
                drop(child);
                // Let the reader drain bytes still sitting in the PTY buffer.
                std::thread::sleep(std::time::Duration::from_millis(40));
                emit_exit(&id, code, signal.as_deref());
            }
            Err(_) => emit_exit(&id, None, Some("disconnected")),
        }
    });
}

#[cfg(target_os = "linux")]
fn signal_name(sig: i32) -> String {
    match sig {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        9 => "SIGKILL".into(),
        15 => "SIGTERM".into(),
        other => format!("SIG{other}"),
    }
}

// ---------------------------------------------------------------------------
// Windows ConPTY streaming helper

#[cfg(windows)]
const CONPTY_HELPER: &str = r##"param()
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @"
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;

public static class HermexConPty {
    [StructLayout(LayoutKind.Sequential)]
    public struct COORD { public short X; public short Y; }

    [StructLayout(LayoutKind.Sequential)]
    public struct STARTUPINFOW {
        public int cb;
        public IntPtr lpReserved;
        public IntPtr lpDesktop;
        public IntPtr lpTitle;
        public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public short wShowWindow, cbReserved2;
        public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct STARTUPINFOEXW {
        public STARTUPINFOW StartupInfo;
        public IntPtr lpAttributeList;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_INFORMATION {
        public IntPtr hProcess, hThread;
        public int dwProcessId, dwThreadId;
    }

    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool CreatePipe(out IntPtr hReadPipe, out IntPtr hWritePipe, IntPtr lpPipeAttributes, int nSize);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool CreatePseudoConsole(COORD size, IntPtr hInput, IntPtr hOutput, uint dwFlags, out IntPtr phPC);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool ResizePseudoConsole(IntPtr hPC, COORD size);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern void ClosePseudoConsole(IntPtr hPC);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool InitializeProcThreadAttributeList(IntPtr lpAttributeList, int dwAttributeCount, int dwFlags, ref IntPtr lpSize);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool UpdateProcThreadAttribute(IntPtr lpAttributeList, uint dwFlags, IntPtr Attribute, IntPtr lpValue, IntPtr cbSize, IntPtr lpPreviousValue, IntPtr lpReturnSize);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern void DeleteProcThreadAttributeList(IntPtr lpAttributeList);
    [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
    static extern bool CreateProcessW(string lpApplicationName, StringBuilder lpCommandLine, IntPtr lpProcessAttributes, IntPtr lpThreadAttributes, bool bInheritHandles, uint dwCreationFlags, IntPtr lpEnvironment, string lpCurrentDirectory, ref STARTUPINFOEXW lpStartupInfo, out PROCESS_INFORMATION lpProcessInformation);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool ReadFile(IntPtr hFile, byte[] lpBuffer, int nNumberOfBytesToRead, out int lpNumberOfBytesRead, IntPtr lpOverlapped);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool WriteFile(IntPtr hFile, byte[] lpBuffer, int nNumberOfBytesToWrite, out int lpNumberOfBytesWritten, IntPtr lpOverlapped);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);
    [DllImport("kernel32.dll", SetLastError=true)]
    static extern bool CloseHandle(IntPtr hObject);

    static readonly object OutLock = new object();
    static StreamWriter Out;

    static void Emit(string json) {
        lock (OutLock) {
            Out.Write(json);
            Out.Write("\n");
            Out.Flush();
        }
    }

    static string B64(string s) {
        try { return Convert.ToBase64String(Encoding.UTF8.GetBytes(s)); } catch { return ""; }
    }

    public static int Run() {
        Out = new StreamWriter(Console.OpenStandardOutput(), new UTF8Encoding(false));
        Out.AutoFlush = true;
        string shell = Environment.GetEnvironmentVariable("HERMEX_PTY_SHELL");
        if (string.IsNullOrEmpty(shell)) shell = "powershell.exe";
        string cwd = Environment.GetEnvironmentVariable("HERMEX_PTY_CWD");
        short cols = 80, rows = 24;
        short.TryParse(Environment.GetEnvironmentVariable("HERMEX_PTY_COLS"), out cols);
        short.TryParse(Environment.GetEnvironmentVariable("HERMEX_PTY_ROWS"), out rows);
        if (cols < 1) cols = 80;
        if (rows < 1) rows = 24;

        IntPtr inRead, inWrite, outRead, outWrite;
        if (!CreatePipe(out inRead, out inWrite, IntPtr.Zero, 0)) {
            Emit("{\"type\":\"exit\",\"code\":-1}"); return 1;
        }
        if (!CreatePipe(out outRead, out outWrite, IntPtr.Zero, 0)) {
            Emit("{\"type\":\"exit\",\"code\":-1}"); return 1;
        }
        IntPtr hPC;
        COORD size = new COORD { X = cols, Y = rows };
        if (!CreatePseudoConsole(size, inRead, outWrite, 0, out hPC)) {
            Emit("{\"type\":\"exit\",\"code\":-1}"); return 1;
        }
        CloseHandle(inRead);
        CloseHandle(outWrite);

        IntPtr attrList = IntPtr.Zero;
        IntPtr attrSize = IntPtr.Zero;
        InitializeProcThreadAttributeList(IntPtr.Zero, 1, 0, ref attrSize);
        attrList = Marshal.AllocHGlobal(attrSize);
        if (!InitializeProcThreadAttributeList(attrList, 1, 0, ref attrSize)) {
            Emit("{\"type\":\"exit\",\"code\":-1}"); return 1;
        }
        if (!UpdateProcThreadAttribute(attrList, 0, (IntPtr)0x00020016, hPC, (IntPtr)IntPtr.Size, IntPtr.Zero, IntPtr.Zero)) {
            Emit("{\"type\":\"exit\",\"code\":-1}"); return 1;
        }

        STARTUPINFOEXW si = new STARTUPINFOEXW();
        si.StartupInfo.cb = Marshal.SizeOf(typeof(STARTUPINFOW));
        si.StartupInfo.dwFlags = 0x00000100;
        si.StartupInfo.hStdInput = IntPtr.Zero;
        si.StartupInfo.hStdOutput = IntPtr.Zero;
        si.StartupInfo.hStdError = IntPtr.Zero;
        si.lpAttributeList = attrList;

        StringBuilder cmd = new StringBuilder("\"" + shell + "\"");
        PROCESS_INFORMATION pi;
        bool ok = CreateProcessW(null, cmd, IntPtr.Zero, IntPtr.Zero, false, 0x00080000, IntPtr.Zero, cwd, ref si, out pi);
        DeleteProcThreadAttributeList(attrList);
        Marshal.FreeHGlobal(attrList);
        if (!ok) {
            ClosePseudoConsole(hPC);
            Emit("{\"type\":\"exit\",\"code\":-1}");
            return 1;
        }

        Thread reader = new Thread(delegate() {
            byte[] buffer = new byte[65536];
            while (true) {
                int read;
                if (!ReadFile(outRead, buffer, buffer.Length, out read, IntPtr.Zero)) break;
                if (read <= 0) break;
                string encoded = Convert.ToBase64String(buffer, 0, read);
                Emit("{\"type\":\"data\",\"data\":\"" + encoded + "\"}");
            }
        });
        reader.IsBackground = true;
        reader.Start();

        Thread input = new Thread(delegate() {
            try {
                string line;
                while ((line = Console.In.ReadLine()) != null) {
                    Match typeMatch = Regex.Match(line, "\"type\"\\s*:\\s*\"([a-z]+)\"");
                    if (!typeMatch.Success) continue;
                    string type = typeMatch.Groups[1].Value;
                    if (type == "write") {
                        Match data = Regex.Match(line, "\"data\"\\s*:\\s*\"([^\"]*)\"");
                        if (data.Success) {
                            byte[] bytes = Convert.FromBase64String(data.Groups[1].Value);
                            int offset = 0;
                            while (offset < bytes.Length) {
                                int length = bytes.Length - offset;
                                byte[] payload = bytes;
                                if (offset > 0) {
                                    payload = new byte[length];
                                    Array.Copy(bytes, offset, payload, 0, length);
                                }
                                int written;
                                if (!WriteFile(inWrite, payload, length, out written, IntPtr.Zero) || written <= 0) break;
                                offset += written;
                            }
                        }
                    } else if (type == "resize") {
                        Match c = Regex.Match(line, "\"cols\"\\s*:\\s*(\\d+)");
                        Match r = Regex.Match(line, "\"rows\"\\s*:\\s*(\\d+)");
                        short nc, nr;
                        if (c.Success && r.Success && short.TryParse(c.Groups[1].Value, out nc) && short.TryParse(r.Groups[1].Value, out nr)) {
                            COORD ns = new COORD { X = nc, Y = nr };
                            ResizePseudoConsole(hPC, ns);
                        }
                    }
                }
            } catch (Exception) { }
        });
        input.IsBackground = true;
        input.Start();

        WaitForSingleObject(pi.hProcess, 0xFFFFFFFF);
        uint exitCode = 0;
        GetExitCodeProcess(pi.hProcess, out exitCode);
        ClosePseudoConsole(hPC);
        CloseHandle(inWrite);
        CloseHandle(outRead);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        Emit("{\"type\":\"exit\",\"code\":" + ((int)exitCode).ToString() + "}");
        return 0;
    }
}
"@

[void][HermexConPty]::Run()
"##;

#[cfg(windows)]
fn helper_path() -> Result<std::path::PathBuf, String> {
    let dir = Path::new(&crate::profile_home()).join("helpers");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("conpty-stream.ps1");
    let needs_write = std::fs::read_to_string(&path)
        .map(|existing| existing != CONPTY_HELPER)
        .unwrap_or(true);
    if needs_write {
        std::fs::write(&path, CONPTY_HELPER).map_err(|e| e.to_string())?;
    }
    Ok(path)
}

#[cfg(windows)]
fn spawn_windows_conpty(
    shell: &str,
    cwd: &str,
    cols: u16,
    rows: u16,
) -> Result<
    (
        Child,
        std::process::ChildStdin,
        std::process::ChildStdout,
        u32,
    ),
    String,
> {
    let script = helper_path()?;
    let mut child = crate::util::hidden_command("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .env("HERMEX_PTY_SHELL", shell)
        .env("HERMEX_PTY_CWD", cwd)
        .env("HERMEX_PTY_COLS", cols.to_string())
        .env("HERMEX_PTY_ROWS", rows.to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to start ConPTY helper: {e}"))?;
    let stdin = child.stdin.take().ok_or("ConPTY helper has no stdin")?;
    let stdout = child.stdout.take().ok_or("ConPTY helper has no stdout")?;
    let pid = child.id();
    Ok((child, stdin, stdout, pid))
}

#[cfg(windows)]
fn spawn_windows_pumps(
    id: String,
    mut child: Child,
    stdout: std::process::ChildStdout,
    _pid: u32,
) {
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    let saw_exit = Arc::new(AtomicBool::new(false));
    let saw_exit_reader = saw_exit.clone();
    let read_id = id.clone();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match value.get("type").and_then(|v| v.as_str()) {
                Some("data") => {
                    if let Some(encoded) = value.get("data").and_then(|v| v.as_str()) {
                        if let Ok(bytes) = crate::util::b64_decode(encoded) {
                            emit_data(&read_id, &lossy_string(&bytes));
                        }
                    }
                }
                Some("exit") => {
                    let code = value
                        .get("code")
                        .and_then(|v| v.as_i64())
                        .map(|c| c as i32);
                    saw_exit_reader.store(true, Ordering::SeqCst);
                    emit_exit(&read_id, code, None);
                }
                _ => {}
            }
        }
    });

    let wait_id = id.clone();
    std::thread::spawn(move || {
        let status = child.wait();
        if !saw_exit.load(Ordering::SeqCst) {
            let code = status.ok().and_then(|s| s.code());
            emit_exit(&wait_id, code, Some("disconnected"));
        }
    });
}
