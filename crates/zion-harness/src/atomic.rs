//! Atomic file publish: write a complete temp file in the destination directory,
//! then replace the destination in one rename.
//!
//! A crash during the write leaves the temp file and the previous destination.
//! It cannot leave a half-written `INDEX.md` under the final name.
//!
//! `std::fs::rename` does not replace an existing file on Windows, so the publish
//! step uses `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Write `bytes` to a temp file next to `dest` and return the temp path.
///
/// `dest` is not modified. Dropping the temp path without [`commit_atomic`] is
/// the crash window this module is built around.
pub(crate) fn stage_atomic(dest: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let parent = dest
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "atomic write needs a parent directory",
            )
        })?;
    fs::create_dir_all(parent)?;
    let file_name = dest.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write needs a file name",
        )
    })?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(file_name);
    tmp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp = parent.join(tmp_name);
    let write_result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(tmp)
}

/// Replace `dest` with the staged file. On failure `dest` is left as it was.
pub(crate) fn commit_atomic(staged: &Path, dest: &Path) -> io::Result<()> {
    replace_file(staged, dest)
}

/// Write `bytes` to `dest` atomically. Removes the temp file if the replace fails.
pub(crate) fn atomic_write(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    let staged = stage_atomic(dest, bytes)?;
    match commit_atomic(&staged, dest) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&staged);
            Err(err)
        }
    }
}

pub(crate) fn atomic_write_str(dest: &Path, text: &str) -> io::Result<()> {
    atomic_write(dest, text.as_bytes())
}

fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    if !to.exists() {
        return fs::rename(from, to);
    }
    #[cfg(windows)]
    {
        replace_file_windows(from, to)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

#[cfg(windows)]
fn replace_file_windows(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    let from_w = wide(from);
    let to_w = wide(to);
    // SAFETY: both pointers are NUL-terminated and live for the call. The flags
    // replace `to` with `from` on the same volume; they do not follow the bytes
    // after the call returns.
    let ok = unsafe {
        MoveFileExW(
            from_w.as_ptr(),
            to_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
