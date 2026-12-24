//! `desktop_project` — first-class desktop Projects (named workspaces).
//!
//! Ported from the pinned oracle's `tools/project_tools.py` and
//! `hermes_cli/projects_db.py` at commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`. The store is the bound
//! profile's `<home>/projects.db` with the oracle's additive schema.
//!
//! Scope boundary: this runtime has no GUI gateway, so no per-task
//! terminal-override table and no live workspace-move callback exist.
//! `switch` therefore behaves exactly like the oracle's CLI/messaging path:
//! it moves the profile-global active pointer and reports `moved: false`
//! with `not_moved_reason` (`no calling session`), never claiming a session
//! workspace changed. `create` never moves anything and never changes the
//! active pointer, matching upstream.

use super::profile::bound_home;
use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry, ToolSchema,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Component, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS projects (
    id            TEXT PRIMARY KEY,
    slug          TEXT NOT NULL UNIQUE,
    name          TEXT NOT NULL,
    description   TEXT,
    icon          TEXT,
    color         TEXT,
    board_slug    TEXT,
    primary_path  TEXT,
    created_at    INTEGER NOT NULL,
    archived      INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS project_folders (
    project_id  TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    path        TEXT NOT NULL,
    label       TEXT,
    is_primary  INTEGER NOT NULL DEFAULT 0,
    added_at    INTEGER NOT NULL,
    PRIMARY KEY (project_id, path)
);
CREATE INDEX IF NOT EXISTS idx_project_folders_path
    ON project_folders(path);
CREATE TABLE IF NOT EXISTS project_meta (
    key    TEXT PRIMARY KEY,
    value  TEXT
);
CREATE TABLE IF NOT EXISTS discovered_repos (
    root          TEXT PRIMARY KEY,
    label         TEXT,
    last_seen     INTEGER NOT NULL
);
";

const DESCRIPTION: &str = "Create or switch desktop Projects (named workspaces). create: make one; pass path to anchor it to a repo/folder. This chat stays where it is and the active project is unchanged. switch: move this chat into an existing project by name/slug/id (the chat's workspace moves there, the sidebar follows); the intentional way to move the session, not `cd`. show: inspect one project by name/slug/id. list: all projects + which one this chat is in.";

#[derive(Clone, Debug)]
struct ProjectFolder {
    path: String,
    label: Option<String>,
    is_primary: bool,
    added_at: i64,
}

#[derive(Clone, Debug)]
struct Project {
    id: String,
    slug: String,
    name: String,
    description: Option<String>,
    board_slug: Option<String>,
    primary_path: Option<String>,
    archived: bool,
    folders: Vec<ProjectFolder>,
}

impl Project {
    /// Oracle `_primary_path`: an explicit primary, else the primary folder,
    /// else the first folder.
    fn resolved_primary_path(&self) -> Option<String> {
        if let Some(path) = self.primary_path.as_deref().filter(|path| !path.is_empty()) {
            return Some(path.to_owned());
        }
        self.folders
            .iter()
            .find(|folder| folder.is_primary)
            .or_else(|| self.folders.first())
            .map(|folder| folder.path.clone())
    }
}

fn handler_error(message: impl Into<String>) -> ToolError {
    ToolError::handler(message)
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn projects_path(home: &crate::home::ProfileHome) -> PathBuf {
    home.home.join("projects.db")
}

fn open_projects(home: &crate::home::ProfileHome) -> Result<Connection, ToolError> {
    home.ensure()
        .map_err(|error| handler_error(format!("cannot ensure profile home: {error}")))?;
    let path = projects_path(home);
    let connection = Connection::open(&path)
        .map_err(|error| handler_error(format!("cannot open projects store: {error}")))?;
    connection
        .execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000; PRAGMA journal_mode = WAL;",
        )
        .map_err(|error| handler_error(format!("cannot initialize projects store: {error}")))?;
    connection
        .execute_batch(SCHEMA_SQL)
        .map_err(|error| handler_error(format!("cannot initialize projects schema: {error}")))?;
    ensure_optional_project_columns(&connection)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(connection)
}

/// Older oracle stores may predate `board_slug`, `primary_path`, `icon`, and
/// `color`; add them in place exactly like the oracle's additive migration.
fn ensure_optional_project_columns(connection: &Connection) -> Result<(), ToolError> {
    let mut statement = connection
        .prepare("PRAGMA table_info(projects)")
        .map_err(|error| handler_error(format!("cannot read projects schema: {error}")))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| handler_error(format!("cannot read projects schema: {error}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| handler_error(format!("cannot read projects schema: {error}")))?;
    for column in ["board_slug", "primary_path", "icon", "color"] {
        if !columns.iter().any(|existing| existing.as_str() == column) {
            connection
                .execute(
                    &format!("ALTER TABLE projects ADD COLUMN {column} TEXT"),
                    [],
                )
                .map_err(|error| {
                    handler_error(format!("cannot migrate projects schema: {error}"))
                })?;
        }
    }
    Ok(())
}

fn normalize_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = if trimmed == "~" {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(trimmed))
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_default();
        home.join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    let absolute = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir().ok()?.join(expanded)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let text = normalized.to_string_lossy();
    let trimmed = text.trim_end_matches(['/', '\\']);
    let text = if trimmed.is_empty() { "/" } else { trimmed };
    Some(text.to_owned())
}

fn path_key(path: &str) -> String {
    let normalized = normalize_path(path).unwrap_or_else(|| path.to_owned());
    if cfg!(windows) {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

fn slugify(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut last_dash = false;
    for character in name.trim().to_lowercase().chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            slug.push(character);
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches(['-', '_']).to_owned();
    let slug = slug.chars().take(64).collect::<String>();
    let slug = slug.trim_matches(['-', '_']).to_owned();
    if slug.is_empty() {
        "project".to_owned()
    } else {
        slug
    }
}

fn load_folders(
    connection: &Connection,
    project_id: &str,
) -> Result<Vec<ProjectFolder>, ToolError> {
    let mut statement = connection
        .prepare(
            "SELECT path, label, is_primary, added_at FROM project_folders
             WHERE project_id = ?1
             ORDER BY is_primary DESC, added_at ASC",
        )
        .map_err(|error| handler_error(format!("cannot read project folders: {error}")))?;
    let rows = statement
        .query_map(params![project_id], |row| {
            Ok(ProjectFolder {
                path: row.get(0)?,
                label: row.get(1)?,
                is_primary: row.get::<_, i64>(2)? != 0,
                added_at: row.get(3)?,
            })
        })
        .map_err(|error| handler_error(format!("cannot read project folders: {error}")))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| handler_error(format!("cannot read project folders: {error}")))
}

fn list_projects(
    connection: &Connection,
    include_archived: bool,
) -> Result<Vec<Project>, ToolError> {
    let sql = if include_archived {
        "SELECT id, slug, name, description, board_slug, primary_path, archived
         FROM projects ORDER BY created_at ASC, id ASC"
    } else {
        "SELECT id, slug, name, description, board_slug, primary_path, archived
         FROM projects WHERE archived = 0 ORDER BY created_at ASC, id ASC"
    };
    let mut statement = connection
        .prepare(sql)
        .map_err(|error| handler_error(format!("cannot read projects: {error}")))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(|error| handler_error(format!("cannot read projects: {error}")))?;
    let mut projects = Vec::new();
    for row in rows {
        let (id, slug, name, description, board_slug, primary_path, archived) =
            row.map_err(|error| handler_error(format!("cannot read projects: {error}")))?;
        let folders = load_folders(connection, &id)?;
        projects.push(Project {
            id,
            slug,
            name,
            description,
            board_slug,
            primary_path,
            archived: archived != 0,
            folders,
        });
    }
    Ok(projects)
}

fn find_by_primary_path(connection: &Connection, path: &str) -> Result<Option<Project>, ToolError> {
    let key = path_key(path);
    if key.is_empty() {
        return Ok(None);
    }
    for project in list_projects(connection, false)? {
        if let Some(primary) = project.resolved_primary_path() {
            if path_key(&primary) == key {
                return Ok(Some(project));
            }
        }
    }
    Ok(None)
}

fn unique_slug(connection: &Connection, candidate: &str) -> Result<String, ToolError> {
    let mut slug = candidate.to_owned();
    let mut suffix = 1usize;
    loop {
        let taken: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM projects WHERE slug = ?1",
                params![slug],
                |row| row.get(0),
            )
            .map_err(|error| handler_error(format!("cannot check project slug: {error}")))?;
        if taken == 0 {
            return Ok(slug);
        }
        suffix += 1;
        let ending = format!("-{suffix}");
        let base = candidate
            .chars()
            .take(64usize.saturating_sub(ending.len()))
            .collect::<String>();
        slug = format!("{}{ending}", base.trim_end_matches(['-', '_']));
    }
}

fn active_id(connection: &Connection) -> Result<Option<String>, ToolError> {
    connection
        .query_row(
            "SELECT value FROM project_meta WHERE key = 'active_id'",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map(|row| row.flatten())
        .map_err(|error| handler_error(format!("cannot read active project: {error}")))
}

fn set_active(connection: &Connection, project_id: &str) -> Result<(), ToolError> {
    connection
        .execute(
            "INSERT INTO project_meta (key, value) VALUES ('active_id', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![project_id],
        )
        .map_err(|error| handler_error(format!("cannot set active project: {error}")))?;
    Ok(())
}

fn project_summary(project: &Project, active: Option<&str>) -> Value {
    json!({
        "id": project.id,
        "slug": project.slug,
        "name": project.name,
        "primary_path": project.resolved_primary_path(),
        "active": active == Some(project.id.as_str()),
    })
}

/// Oracle CLI `_print_project` data for `show`: identity plus the sparse detail
/// fields and the folder set (primary first), so a caller never needs a second
/// lookup to render the project.
fn project_detail(project: &Project, active: Option<&str>) -> Value {
    let mut value = project_summary(project, active);
    let Some(map) = value.as_object_mut() else {
        return value;
    };
    map.insert("archived".to_owned(), json!(project.archived));
    if let Some(description) = project.description.as_deref() {
        map.insert("description".to_owned(), json!(description));
    }
    if let Some(board) = project.board_slug.as_deref() {
        map.insert("board_slug".to_owned(), json!(board));
    }
    map.insert(
        "folders".to_owned(),
        json!(project
            .folders
            .iter()
            .map(|folder| json!({
                "path": folder.path,
                "label": folder.label,
                "is_primary": folder.is_primary,
                "added_at": folder.added_at,
            }))
            .collect::<Vec<_>>()),
    );
    value
}

fn project_list(connection: &Connection) -> Result<Value, ToolError> {
    let active = active_id(connection)?;
    let projects = list_projects(connection, false)?;
    Ok(json!({
        "active_id": active,
        "projects": projects
            .iter()
            .map(|project| project_summary(project, active.as_deref()))
            .collect::<Vec<_>>(),
    }))
}

fn project_create(
    connection: &Connection,
    name: &str,
    path: Option<&str>,
) -> Result<Value, ToolError> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(json!({"success": false, "error": "name is required"}));
    }
    let folder = path.and_then(normalize_path);
    if let Some(folder) = folder.as_deref() {
        if let Some(existing) = find_by_primary_path(connection, folder)? {
            return Ok(json!({
                "success": true,
                "id": existing.id,
                "slug": existing.slug,
                "name": existing.name,
                "primary_path": existing.resolved_primary_path(),
            }));
        }
    }
    let id = format!("p_{}", random_hex(8));
    let slug = unique_slug(connection, &slugify(name))?;
    let now = now_seconds();
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| handler_error(format!("cannot start project write: {error}")))?;
    transaction
        .execute(
            "INSERT INTO projects
                 (id, slug, name, description, icon, color, board_slug, primary_path, created_at, archived)
             VALUES (?1, ?2, ?3, NULL, NULL, NULL, NULL, ?4, ?5, 0)",
            params![&id, &slug, name, folder.as_deref(), now],
        )
        .map_err(|error| handler_error(format!("cannot create project: {error}")))?;
    if let Some(folder) = folder.as_deref() {
        transaction
            .execute(
                "INSERT INTO project_folders (project_id, path, label, is_primary, added_at)
                 VALUES (?1, ?2, NULL, 1, ?3)",
                params![&id, folder, now],
            )
            .map_err(|error| handler_error(format!("cannot create project folder: {error}")))?;
    }
    transaction
        .commit()
        .map_err(|error| handler_error(format!("cannot commit project create: {error}")))?;
    Ok(json!({
        "success": true,
        "id": id,
        "slug": slug,
        "name": name,
        "primary_path": folder,
    }))
}

fn resolve_project(connection: &Connection, token: &str) -> Result<Option<Project>, ToolError> {
    let token = token.trim();
    if token.is_empty() {
        return Ok(None);
    }
    let projects = list_projects(connection, true)?;
    for project in &projects {
        if project.id == token || project.slug == token || project.name == token {
            return Ok(Some(project.clone()));
        }
    }
    let lower = token.to_lowercase();
    Ok(projects.into_iter().find(|project| {
        project.slug.to_lowercase() == lower || project.name.to_lowercase() == lower
    }))
}

fn project_switch(connection: &Connection, token: &str) -> Result<Value, ToolError> {
    let Some(project) = resolve_project(connection, token)? else {
        return Ok(json!({"success": false, "error": format!("no project matching '{token}'")}));
    };
    let primary = project.resolved_primary_path();
    let reason = if primary.is_none() {
        Some("project has no folder")
    } else {
        Some("no calling session")
    };
    set_active(connection, &project.id)?;
    let mut result = json!({
        "success": true,
        "id": project.id,
        "slug": project.slug,
        "name": project.name,
        "primary_path": primary,
        "moved": false,
    });
    if let Some(reason) = reason {
        result["not_moved_reason"] = Value::String(reason.to_owned());
    }
    Ok(result)
}

fn random_hex(chars: usize) -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..chars)
        .map(|_| {
            let value: u8 = rng.gen_range(0..16);
            char::from_digit(u32::from(value), 16).unwrap_or('0')
        })
        .collect()
}

fn handle_project(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let home = bound_home(context)?;
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let connection = open_projects(&home)?;
    match action.as_str() {
        "list" => project_list(&connection),
        "show" => {
            let token = arguments.get("name").and_then(Value::as_str).unwrap_or("");
            let Some(project) = resolve_project(&connection, token)? else {
                return Ok(
                    json!({"success": false, "error": format!("no project matching '{token}'")}),
                );
            };
            Ok(project_detail(&project, active_id(&connection)?.as_deref()))
        }
        "create" => {
            let name = arguments.get("name").and_then(Value::as_str).unwrap_or("");
            let path = arguments.get("path").and_then(Value::as_str);
            project_create(&connection, name, path)
        }
        "switch" => {
            let token = arguments.get("name").and_then(Value::as_str).unwrap_or("");
            project_switch(&connection, token)
        }
        _ => Ok(
            json!({"success": false, "error": "action must be one of: create, switch, list, show."}),
        ),
    }
}

fn project_schema() -> ToolSchema {
    ToolSchema::new()
        .property(
            "action",
            PropertySchema::string_enum(&["create", "switch", "list", "show"]),
        )
        .property_documented(
            "name",
            PropertySchema::plain_string(),
            "create: human name. switch/show: name, slug, or id.",
        )
        .property_documented(
            "path",
            PropertySchema::plain_string(),
            "create: repo/folder to anchor to.",
        )
        .require("action")
}

pub(super) fn register_project_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "desktop_project",
        DESCRIPTION,
        project_schema(),
        &[Scope::Local],
        handle_project,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_follow_the_oracle_shape() {
        assert_eq!(slugify("Repo One"), "repo-one");
        assert_eq!(slugify("  --Heat Map--  "), "heat-map");
        assert_eq!(slugify("!!!"), "project");
    }

    #[test]
    fn path_normalization_is_absolute_and_lexical() {
        let cwd = std::env::current_dir().unwrap();
        let normalized = normalize_path("a/./b/../c").unwrap();
        assert_eq!(normalized, cwd.join("a").join("c").to_string_lossy());
    }
}
