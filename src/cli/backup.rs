//! `hermex backup` and `hermex import`: full home zip archives, quick state snapshots, restore.

use crate::error::AppError;
use crate::home::ProfileHome;
use clap::Args;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const ZIP_LOCAL_SIG: u32 = 0x0403_4b50;
const ZIP_CENTRAL_SIG: u32 = 0x0201_4b50;
const ZIP_EOCD_SIG: u32 = 0x0605_4b50;
const RUN_BACKUP_PREFIX: &str = "hermes-backup-";
const QUICK_SNAPSHOT_DIR: &str = "state-snapshots";
const QUICK_DEFAULT_KEEP: usize = 20;

const EXCLUDED_DIRS: &[&str] = &[
    "hermes-agent",
    "__pycache__",
    ".git",
    "node_modules",
    "backups",
    "state-snapshots",
    "checkpoints",
    "browser-profiles",
    "browser-profile",
    ".venv",
    "venv",
    "site-packages",
    ".cache",
    ".tox",
    ".nox",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];

const QUICK_STATE_FILES: &[&str] = &[
    "state.db",
    "config.yaml",
    ".env",
    "auth.json",
    "cron/jobs.json",
    "cron/executions.db",
    "gateway_state.json",
    "channel_directory.json",
    "channel_aliases.json",
    "processes.json",
    "gateway/discord_message_recovery.db",
    "projects.db",
    "response_store.db",
    "memory_store.db",
    "verification_evidence.db",
    "kanban.db",
    "kanban/boards",
    "pairing",
    "platforms/pairing",
    "feishu_comment_pairing.json",
];

#[derive(Debug, Args)]
pub struct BackupArgs {
    /// Output path for the zip file (default: ~/hermes-backup-<timestamp>.zip)
    #[arg(short = 'o', long = "output")]
    pub output: Option<PathBuf>,
    /// Quick snapshot: only critical state files (config, state.db, .env, auth, cron) into state-snapshots/
    #[arg(short = 'q', long = "quick")]
    pub quick: bool,
    /// Label for the snapshot (only used with --quick)
    #[arg(short = 'l', long = "label")]
    pub label: Option<String>,
    /// After a full backup, delete older hermes-backup-*.zip files beyond the newest N (default 3; 0 keeps everything)
    #[arg(short = 'k', long = "keep")]
    pub keep: Option<usize>,
    /// Every scheduled job in the archive is paused
    #[arg(long = "routines-paused")]
    pub routines_paused: bool,
}

#[derive(Debug, Args)]
pub struct ImportArgs {
    /// Path to the backup zip file
    pub zipfile: PathBuf,
    /// Overwrite existing files without confirmation
    #[arg(short = 'f', long = "force")]
    pub force: bool,
    /// Keep what this host set up (Nous sign-in, model/provider, gateway settings, NOUS_*/HERMES_* keys)
    #[arg(long = "keep-host")]
    pub keep_host: bool,
    /// With --keep-host: every messaging bot the backup runs arrives switched off
    #[arg(long = "messaging-off")]
    pub messaging_off: bool,
    /// With --keep-host: every scheduled job the backup brings arrives paused
    #[arg(long = "routines-paused")]
    pub routines_paused: bool,
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn dos_datetime() -> (u16, u16) {
    let now = chrono::Local::now();
    use chrono::{Datelike, Timelike};
    let year = (now.year() - 1980).clamp(0, 127) as u16;
    let date = (year << 9) | ((now.month() as u16) << 5) | now.day() as u16;
    let time =
        ((now.hour() as u16) << 11) | ((now.minute() as u16) << 5) | ((now.second() as u16) / 2);
    (time, date)
}

fn deflate(data: &[u8]) -> Result<Vec<u8>, AppError> {
    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(data)?;
    encoder.finish().map_err(AppError::Io)
}

struct ZipEntry {
    name: String,
    data: Vec<u8>,
    compressed: Vec<u8>,
    crc: u32,
}

fn write_zip(path: &Path, entries: &BTreeMap<String, Vec<u8>>) -> Result<(), AppError> {
    let (time, date) = dos_datetime();
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut offset: u32 = 0;
    for (name, data) in entries {
        let compressed = deflate(data)?;
        let crc = crc32(data);
        let name_bytes = name.as_bytes();
        let local_offset = offset;
        // Local file header.
        out.extend_from_slice(&ZIP_LOCAL_SIG.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flags
        out.extend_from_slice(&8u16.to_le_bytes()); // deflate
        out.extend_from_slice(&time.to_le_bytes());
        out.extend_from_slice(&date.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);
        offset = out.len() as u32;
        // Central directory record.
        central.extend_from_slice(&ZIP_CENTRAL_SIG.to_le_bytes());
        central.extend_from_slice(&0x031Eu16.to_le_bytes()); // made by (unix, 3.0)
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&time.to_le_bytes());
        central.extend_from_slice(&date.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }
    let central_offset = out.len() as u32;
    out.extend_from_slice(&central);
    let central_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&ZIP_EOCD_SIG.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension("zip.tmp");
    fs::write(&temp, &out)?;
    fs::rename(&temp, path)?;
    Ok(())
}

fn u16_at(data: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        data.get(offset..offset + 2)?.try_into().ok()?,
    ))
}
fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        data.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_zip(path: &Path) -> Result<BTreeMap<String, Vec<u8>>, AppError> {
    let data = fs::read(path)?;
    let search_start = data.len().saturating_sub(65_536);
    let eocd = (search_start..data.len().saturating_sub(21))
        .rev()
        .find(|offset| u32_at(&data, *offset) == Some(ZIP_EOCD_SIG))
        .ok_or_else(|| AppError::InvalidInput("not a valid zip archive".into()))?;
    let count = u16_at(&data, eocd + 10).unwrap_or(0) as usize;
    let central_size = u32_at(&data, eocd + 12).unwrap_or(0) as usize;
    let central_offset = u32_at(&data, eocd + 16).unwrap_or(0) as usize;
    let central_end = (central_offset + central_size).min(data.len());
    let mut cursor = central_offset;
    let mut entries = BTreeMap::new();
    for _ in 0..count {
        if cursor + 46 > central_end || u32_at(&data, cursor) != Some(ZIP_CENTRAL_SIG) {
            return Err(AppError::InvalidInput(
                "corrupt zip central directory".into(),
            ));
        }
        let method = u16_at(&data, cursor + 10).unwrap_or(0);
        let crc = u32_at(&data, cursor + 16).unwrap_or(0);
        let comp_size = u32_at(&data, cursor + 20).unwrap_or(0) as usize;
        let uncomp_size = u32_at(&data, cursor + 24).unwrap_or(0) as usize;
        let name_len = u16_at(&data, cursor + 28).unwrap_or(0) as usize;
        let extra_len = u16_at(&data, cursor + 30).unwrap_or(0) as usize;
        let comment_len = u16_at(&data, cursor + 32).unwrap_or(0) as usize;
        let local_offset = u32_at(&data, cursor + 42).unwrap_or(0) as usize;
        let name = String::from_utf8_lossy(
            data.get(cursor + 46..cursor + 46 + name_len)
                .ok_or_else(|| AppError::InvalidInput("corrupt zip entry name".into()))?,
        )
        .replace('\\', "/");
        cursor += 46 + name_len + extra_len + comment_len;
        if name.is_empty() || name.starts_with('/') || name.split('/').any(|part| part == "..") {
            return Err(AppError::InvalidInput(format!(
                "refusing unsafe archive path: {name}"
            )));
        }
        if local_offset + 30 > data.len() || u32_at(&data, local_offset) != Some(ZIP_LOCAL_SIG) {
            return Err(AppError::InvalidInput("corrupt zip local header".into()));
        }
        let local_name_len = u16_at(&data, local_offset + 26).unwrap_or(0) as usize;
        let local_extra_len = u16_at(&data, local_offset + 28).unwrap_or(0) as usize;
        let start = local_offset + 30 + local_name_len + local_extra_len;
        let comp = data
            .get(start..start + comp_size)
            .ok_or_else(|| AppError::InvalidInput("truncated zip entry data".into()))?;
        let bytes = match method {
            0 => comp.to_vec(),
            8 => {
                let mut decoder = DeflateDecoder::new(comp);
                let mut out = Vec::with_capacity(uncomp_size);
                decoder.read_to_end(&mut out)?;
                out
            }
            other => {
                return Err(AppError::InvalidInput(format!(
                    "unsupported zip compression method {other} for {name}"
                )))
            }
        };
        if bytes.len() != uncomp_size {
            return Err(AppError::InvalidInput(format!(
                "zip entry {name} size mismatch"
            )));
        }
        if !bytes.is_empty() && crc32(&bytes) != crc {
            return Err(AppError::InvalidInput(format!(
                "zip entry {name} CRC mismatch"
            )));
        }
        entries.insert(name, bytes);
    }
    Ok(entries)
}

fn snapshot_db_bytes(path: &Path) -> Option<Vec<u8>> {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("db"))
    {
        let connection = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok();
        if let Some(connection) = connection {
            let temp = std::env::temp_dir().join(format!(
                "hermex-backup-{}-{}.db",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
            ));
            let escaped = temp.to_string_lossy().replace('\'', "''");
            if connection
                .execute_batch(&format!("VACUUM INTO '{escaped}'"))
                .is_ok()
            {
                if let Ok(bytes) = fs::read(&temp) {
                    let _ = fs::remove_file(&temp);
                    return Some(bytes);
                }
            }
            let _ = fs::remove_file(&temp);
        }
    }
    None
}

fn collect_files(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<String, Vec<u8>>,
    skip: Option<&Path>,
) -> Result<(), AppError> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if EXCLUDED_DIRS.contains(&name.as_str()) {
                    continue;
                }
                collect_files(root, &path, out, skip)?;
                continue;
            }
            if !meta.is_file() {
                continue;
            }
        }
        if skip.is_some_and(|skip| skip == path.as_path()) {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = snapshot_db_bytes(&path).unwrap_or_else(|| fs::read(&path).unwrap_or_default());
        out.insert(relative, bytes);
    }
    Ok(())
}

fn pause_routines(entries: &mut BTreeMap<String, Vec<u8>>) {
    let Some(bytes) = entries.get("cron/jobs.json") else {
        return;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return;
    };
    let mut mark = |item: &mut serde_json::Value| {
        if let Some(object) = item.as_object_mut() {
            object.insert("paused".into(), serde_json::Value::Bool(true));
        }
    };
    match &mut value {
        serde_json::Value::Array(items) => items.iter_mut().for_each(&mut mark),
        serde_json::Value::Object(object) => {
            if let Some(serde_json::Value::Array(items)) = object.get_mut("jobs") {
                items.iter_mut().for_each(&mut mark);
            }
        }
        _ => {}
    }
    if let Ok(serialized) = serde_json::to_vec_pretty(&value) {
        entries.insert("cron/jobs.json".into(), serialized);
    }
}

fn timestamp() -> String {
    chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string()
}

fn default_backup_dir(home: &ProfileHome) -> PathBuf {
    home.root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.home.clone())
}

fn prune_backups(dir: &Path, keep: usize) -> usize {
    let mut candidates: Vec<PathBuf> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_file()
                        && path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.starts_with(RUN_BACKUP_PREFIX) && name.ends_with(".zip")
                            })
                })
                .collect()
        })
        .unwrap_or_default();
    candidates.sort();
    candidates.reverse();
    let mut removed = 0;
    for path in candidates.into_iter().skip(keep) {
        if fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn quick_backup(home: &ProfileHome, args: &BackupArgs) -> Result<String, AppError> {
    let root = home.home.join(QUICK_SNAPSHOT_DIR);
    let base_id = match args
        .label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
    {
        Some(label) => format!("{}-{}", timestamp(), label),
        None => timestamp(),
    };
    let mut snap_id = base_id.clone();
    let mut suffix = 2;
    while root.join(&snap_id).exists() {
        snap_id = format!("{base_id}-{suffix}");
        suffix += 1;
    }
    let staging = root.join(format!(".{}.{}.partial", snap_id, std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let manifest_path = staging.join("manifest.json");
    let mut files = serde_json::Map::new();
    let mut copied = 0usize;
    for rel in QUICK_STATE_FILES {
        let source = home.home.join(rel);
        if !source.exists() {
            continue;
        }
        copy_quick_path(&source, &staging.join(rel), &home.home, &mut files)?;
        copied += 1;
    }
    if copied == 0 {
        let _ = fs::remove_dir_all(&staging);
        return Ok("No state files found to snapshot.\n".to_owned());
    }
    let manifest = json!({
        "id": snap_id,
        "created_at": chrono::Utc::now().to_rfc3339(),
        "files": files,
    });
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )?;
    fs::rename(&staging, root.join(&snap_id))?;
    // Prune older snapshots beyond the keep limit.
    let mut snaps: Vec<PathBuf> = fs::read_dir(&root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_dir()
                        && !path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with('.'))
                })
                .collect()
        })
        .unwrap_or_default();
    snaps.sort();
    snaps.reverse();
    for path in snaps.into_iter().skip(QUICK_DEFAULT_KEEP) {
        let _ = fs::remove_dir_all(path);
    }
    let snapshots = fs::read_dir(&root)
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0);
    Ok(format!(
        "State snapshot created: {snap_id}\n  {snapshots} snapshot(s) stored in {}/state-snapshots/\n  Restore with: /backup snapshot restore {snap_id}\n",
        home.home.display()
    ))
}

fn copy_quick_path(
    source: &Path,
    dest: &Path,
    home: &Path,
    files: &mut serde_json::Map<String, serde_json::Value>,
) -> Result<(), AppError> {
    let meta = fs::symlink_metadata(source)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir_all(dest)?;
        let mut entries: Vec<_> = fs::read_dir(source)?.filter_map(Result::ok).collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            if name == "workspaces" || name == "attachments" {
                continue;
            }
            copy_quick_path(&entry.path(), &dest.join(&name), home, files)?;
        }
        return Ok(());
    }
    if !meta.is_file() {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = snapshot_db_bytes(source).unwrap_or_else(|| fs::read(source).unwrap_or_default());
    fs::write(dest, &bytes)?;
    let rel = source
        .strip_prefix(home)
        .unwrap_or(source)
        .to_string_lossy()
        .replace('\\', "/");
    files.insert(rel, json!(bytes.len()));
    Ok(())
}

pub fn backup_command(home: &ProfileHome, args: BackupArgs) -> Result<String, AppError> {
    if args.quick {
        return quick_backup(home, &args);
    }
    let out_path = args.output.clone().unwrap_or_else(|| {
        default_backup_dir(home).join(format!("{RUN_BACKUP_PREFIX}{}.zip", timestamp()))
    });
    let out_path = if out_path.is_absolute() {
        out_path
    } else {
        std::env::current_dir()?.join(out_path)
    };
    let mut entries = BTreeMap::new();
    collect_files(&home.home, &home.home, &mut entries, Some(&out_path))?;
    if entries.is_empty() {
        return Ok("No files to back up.\n".to_owned());
    }
    if args.routines_paused {
        pause_routines(&mut entries);
    }
    let file_count = entries.len();
    let total_bytes: usize = entries.values().map(Vec::len).sum();
    write_zip(&out_path, &entries)?;
    let mut output = format!(
        "Scanning {} ...\nBacking up {file_count} files ...\n\nBackup complete: {}\n  {file_count} files, {total_bytes} bytes\n\nRestore with: hermex import {}\n",
        home.home.display(),
        out_path.display(),
        out_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    );
    let keep = args.keep.unwrap_or(3);
    if keep > 0 {
        let pruned = prune_backups(&out_path.parent().unwrap_or(Path::new(".")), keep);
        if pruned > 0 {
            output.push_str(&format!(
                "  Pruned {pruned} older {RUN_BACKUP_PREFIX}*.zip (keeping {keep}).\n"
            ));
        }
    }
    Ok(output)
}

fn merge_keep_host(
    entries: &mut BTreeMap<String, Vec<u8>>,
    home: &ProfileHome,
    messaging_off: bool,
) -> Result<Vec<String>, AppError> {
    let mut notes = Vec::new();
    // Undo point: full backup of the current host state before replacing it.
    let undo_dir = home.home.join("backups");
    let _ = fs::create_dir_all(&undo_dir);
    let undo_path = undo_dir.join(format!("undo-{}.zip", timestamp()));
    let mut current = BTreeMap::new();
    let _ = collect_files(&home.home, &home.home, &mut current, Some(&undo_path));
    if !current.is_empty() {
        let _ = write_zip(&undo_path, &current);
        notes.push(format!("Undo backup written to {}", undo_path.display()));
    }
    // config.yaml: archive non-host sections + host-owned sections from this machine.
    let host_config_path = home.home.join("config.yaml");
    let host_yaml = fs::read_to_string(&host_config_path).unwrap_or_default();
    let host_cfg_json: serde_json::Value = serde_yaml::from_str::<serde_yaml::Value>(&host_yaml)
        .ok()
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or_else(|| json!({}));
    let archive_cfg = entries
        .get("config.yaml")
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(|text| serde_yaml::from_str::<serde_yaml::Value>(text).ok())
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or_else(|| json!({}));
    let mut merged = crate::backup_keep_host::merge_config(&archive_cfg, &host_cfg_json);
    if messaging_off {
        let env_text = entries
            .get(".env")
            .and_then(|bytes| String::from_utf8(bytes.clone()).ok())
            .unwrap_or_default();
        let bots = crate::backup_keep_host::builtin_bots();
        let (next, off) =
            crate::backup_keep_host::messaging_off_json(&merged, &env_text, Some(&bots), None);
        merged = next;
        if !off.is_empty() {
            notes.push(format!("Messaging switched off: {}", off.join(", ")));
        }
    }
    if let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&merged.to_string()) {
        if let Ok(text) = serde_yaml::to_string(&yaml) {
            entries.insert("config.yaml".into(), text.into_bytes());
        }
    } else if let Ok(yaml) = serde_yaml::to_value(&merged) {
        if let Ok(text) = serde_yaml::to_string(&yaml) {
            entries.insert("config.yaml".into(), text.into_bytes());
        }
    }
    // auth.json: keep this host's Nous sign-in; archive credential pool preserved.
    let host_auth: serde_json::Value = fs::read_to_string(home.home.join("auth.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    let archive_auth: serde_json::Value = entries
        .get("auth.json")
        .and_then(|bytes| serde_json::from_slice(bytes).ok())
        .unwrap_or_else(|| json!({}));
    let merged_auth = crate::backup_keep_host::merge_auth(&archive_auth, &host_auth);
    if let Ok(text) = serde_json::to_string_pretty(&merged_auth) {
        entries.insert("auth.json".into(), text.into_bytes());
    }
    // .env: host NOUS_*/HERMES_* keys win.
    let host_env = fs::read_to_string(home.home.join(".env")).unwrap_or_default();
    let archive_env = entries
        .get(".env")
        .and_then(|bytes| String::from_utf8(bytes.clone()).ok())
        .unwrap_or_default();
    let merged_env = crate::backup_keep_host::merge_env(&archive_env, &host_env);
    entries.insert(".env".into(), merged_env.into_bytes());
    Ok(notes)
}

pub fn import_command(home: &ProfileHome, args: ImportArgs) -> Result<String, AppError> {
    let entries = read_zip(&args.zipfile)?;
    if entries.is_empty() {
        return Err(AppError::InvalidInput("backup archive is empty".into()));
    }
    let mut entries = entries;
    let mut notes = Vec::new();
    if args.keep_host {
        notes = merge_keep_host(&mut entries, home, args.messaging_off)?;
    }
    if args.routines_paused {
        pause_routines(&mut entries);
    }
    let conflicts: Vec<&String> = entries
        .keys()
        .filter(|rel| home.home.join(rel).exists())
        .collect();
    if !conflicts.is_empty() && !args.force {
        if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            print!(
                "{} file(s) already exist in {}. Overwrite without confirmation? [y/N]: ",
                conflicts.len(),
                home.home.display()
            );
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            let _ = std::io::stdin().read_line(&mut answer);
            if !answer.trim().to_ascii_lowercase().starts_with('y') {
                return Err(AppError::InvalidInput(
                    "Import cancelled (rerun with --force to overwrite).".into(),
                ));
            }
        } else {
            return Err(AppError::InvalidInput(format!(
                "{} file(s) already exist in {}; rerun with --force to overwrite",
                conflicts.len(),
                home.home.display()
            )));
        }
    }
    let count = entries.len();
    for (rel, bytes) in &entries {
        let target = home.home.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Ok(meta) = fs::symlink_metadata(&target) {
            if meta.file_type().is_symlink() {
                return Err(AppError::InvalidInput(format!(
                    "refusing to overwrite symlink {}",
                    target.display()
                )));
            }
        }
        fs::write(&target, bytes)?;
    }
    let mut output = format!(
        "Import complete: {count} files restored into {}\n",
        home.home.display()
    );
    for note in notes {
        output.push_str(&format!("  {note}\n"));
    }
    Ok(output)
}
