//! Hermes Agent provider (Nous Research, <https://github.com/NousResearch/hermes-agent>).
//!
//! Hermes keeps every CLI, desktop and gateway conversation in one SQLite
//! store, `state.db` (WAL), inside the Hermes root: `$HERMES_HOME` when set,
//! otherwise `%LOCALAPPDATA%\hermes` on Windows and `~/.hermes` elsewhere.
//! Each named profile is a separate root with its own store at
//! `<root>/profiles/<name>/state.db`; all of them are read.
//!
//! Relevant tables (see `website/docs/developer-guide/session-storage.md`
//! upstream):
//! - `sessions(id, source, model, started_at, ended_at, title, cwd,
//!   git_repo_root, input_tokens, output_tokens, cache_read_tokens,
//!   cache_write_tokens, reasoning_tokens, estimated_cost_usd,
//!   actual_cost_usd, ...)` — timestamps are Unix epoch seconds (REAL).
//! - `messages(id, session_id, role, content, tool_call_id, tool_calls,
//!   timestamp, token_count, finish_reason, reasoning, reasoning_content,
//!   reasoning_details, active, display_kind, ...)` — `OpenAI` chat format:
//!   `tool_calls` is a JSON list on assistant rows and results are
//!   `role = 'tool'` rows keyed by `tool_call_id`.
//!
//! Columns were added over many schema versions, so the reader probes
//! `PRAGMA table_info` and degrades when optional ones are missing. In-place
//! compaction archives the previous generation as `active = 0` and re-inserts
//! the retained context as `active = 1`; only live rows are read, and rows
//! Hermes itself never paints (`display_kind = 'hidden'`) are skipped.
//!
//! Projects are one row per profile — the agent row — plus one nested row per
//! genuine workspace folder (`cwd`, else `git_repo_root`). Transports
//! (`api_server`, `discord`, `cron`, `subagent`, ...) are not projects: they
//! travel on each session as its `entrypoint`, and incidental working
//! directories (the user's home, temp dirs, the Hermes root and its profile
//! caches/kanban workspaces) stay on the agent row.
//! Session token totals and cost come from the `sessions` row and are
//! attached to the last assistant message (per-message `token_count` is used
//! only when a session has no totals), so a session is never counted twice.
//! Hermes records no per-turn split of those totals, so date-filtered
//! statistics place a whole session's tokens and cost on the day of its last
//! assistant message.
//!
//! The store is opened read-only — Hermes may be running — and never written.
//! It is not registered with the file watcher or the `WebUI` session-path
//! allowlist: the Hermes root also holds credentials (`.env`, `auth.json`)
//! and browser profiles, so it must not become a readable or watched tree.

use crate::commands::session::SearchFilters;
use crate::models::{ClaudeMessage, ClaudeProject, ClaudeSession, TokenUsage};
use crate::providers::scan_report::ScanReport;
use crate::providers::ProviderInfo;
use crate::utils::{build_provider_message, ms_to_iso, search_json_value_case_insensitive};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, Row};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PROVIDER: &str = "hermes";
const DISPLAY_NAME: &str = "Hermes Agent";
const SCHEME: &str = "hermes://";
const HERMES_HOME_ENV: &str = "HERMES_HOME";
const DB_FILE: &str = "state.db";
const PROFILES_DIR: &str = "profiles";
/// Store key of the root (non-profile) database.
const DEFAULT_STORE: &str = "default";
/// Store key prefix of a named profile's database: `profile.<name>`.
const PROFILE_STORE_PREFIX: &str = "profile.";
/// Separates the store key from the project group in a project path.
const STORE_SEP: &str = "::";
/// Separates the project path from the session id in a session path.
const SESSION_SEP: char = '#';
const GROUP_DIR_PREFIX: &str = "dir:";
/// Group key of the profile container row: `hermes://<store>::all`.
const GROUP_PROFILE_KEY: &str = "all";
/// Group key prefix of an Agent Project row: `hermes://<store>::proj:<id>`.
const GROUP_PROJ_PREFIX: &str = "proj:";
/// Group key of the Unfiled bucket: `hermes://<store>::unfiled`.
const GROUP_UNFILED_KEY: &str = "unfiled";
/// Legacy bucket prefix. A bucket (`source:<name>`) is now the store's profile
/// row, so older links, saved tabs and bookmarks still resolve.
const LEGACY_GROUP_SOURCE_PREFIX: &str = "source:";
const SUMMARY_MAX_CHARS: usize = 80;

// ============================================================================
// Root and store discovery
// ============================================================================

/// The Hermes root: `$HERMES_HOME` (relative values resolve against the cwd,
/// matching `ZCODE_HOME`/`CODEX_HOME`) or the platform default.
fn hermes_root() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os(HERMES_HOME_ENV).filter(|v| !v.is_empty()) {
        let path = PathBuf::from(value);
        return Some(if path.is_absolute() {
            path
        } else {
            std::env::current_dir().ok()?.join(path)
        });
    }
    default_root()
}

#[cfg(windows)]
fn default_root() -> Option<PathBuf> {
    Some(local_app_data()?.join("hermes"))
}

#[cfg(not(windows))]
fn default_root() -> Option<PathBuf> {
    Some(crate::utils::home_dir()?.join(".hermes"))
}

/// `%LOCALAPPDATA%` (the known folder, not the env var, which can be unset).
#[cfg(all(windows, not(test)))]
fn local_app_data() -> Option<PathBuf> {
    dirs::data_local_dir()
}

/// Under test the known-folder API would reach the developer's real profile,
/// so derive the default from the sandboxed home instead (#551).
#[cfg(all(windows, test))]
fn local_app_data() -> Option<PathBuf> {
    Some(crate::utils::home_dir()?.join("AppData").join("Local"))
}

/// One Hermes database: the root store or a named profile's.
#[derive(Debug, Clone)]
struct Store {
    /// `default` or `profile.<name>`; embedded in project/session paths.
    key: String,
    db: PathBuf,
}

/// A regular (non-symlink) file — symlinks could point outside the root.
/// Metadata that cannot be read is recorded in `report`.
fn is_regular_file(path: &Path, report: &ScanReport) -> bool {
    report
        .symlink_metadata(path)
        .is_some_and(|m| m.file_type().is_file())
}

fn is_regular_dir(path: &Path, report: &ScanReport) -> bool {
    report
        .symlink_metadata(path)
        .is_some_and(|m| m.file_type().is_dir())
}

/// Profile names become one path segment and part of a URI, so accept only
/// plain names (Hermes itself limits them to `[a-z0-9_-]`).
fn is_valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Every store under the root that has a `state.db`: the root store first,
/// then profiles by name. A part of the root that cannot be looked into (the
/// root itself, `profiles/`, a profile directory or its `state.db`) is
/// recorded in `report` and skipped.
fn discover_stores(report: &ScanReport) -> Vec<Store> {
    let Some(root) = hermes_root() else {
        return Vec::new();
    };
    let mut stores = Vec::new();
    stores.extend(resolve_store(&root, DEFAULT_STORE, report));
    let profiles_dir = root.join(PROFILES_DIR);
    if is_regular_dir(&profiles_dir, report) {
        let mut names: Vec<String> = report
            .read_dir(&profiles_dir)
            .into_iter()
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .filter(|name| is_valid_profile_name(name))
            .collect();
        names.sort();
        for name in names {
            let key = format!("{PROFILE_STORE_PREFIX}{name}");
            stores.extend(resolve_store(&root, &key, report));
        }
    }
    stores
}

/// Map a store key back to its database, rejecting anything that is not the
/// root store or a plain profile name (no traversal through the key).
fn resolve_store(root: &Path, key: &str, report: &ScanReport) -> Option<Store> {
    let dir = if key == DEFAULT_STORE {
        root.to_path_buf()
    } else {
        let name = key.strip_prefix(PROFILE_STORE_PREFIX)?;
        if !is_valid_profile_name(name) {
            return None;
        }
        let profiles = root.join(PROFILES_DIR);
        if !is_regular_dir(&profiles, report) {
            return None;
        }
        profiles.join(name)
    };
    let db = dir.join(DB_FILE);
    (is_regular_dir(&dir, report) && is_regular_file(&db, report)).then(|| Store {
        key: key.to_string(),
        db,
    })
}

fn store_by_key(key: &str, report: &ScanReport) -> Option<Store> {
    resolve_store(&hermes_root()?, key, report)
}

/// Read-only, and without `SQLite`'s own mutex (one connection per call).
fn open_flags() -> OpenFlags {
    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
}

/// Open a store read-only; WAL readers coexist with a running Hermes writer.
fn open_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(path, open_flags())
        .map_err(|e| format!("Failed to open Hermes state.db: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("Failed to set Hermes db busy timeout: {e}"))?;
    Ok(conn)
}

/// [`open_db`] for a scan that records what it cannot read: `None` when the
/// store cannot be opened, which is recorded in `report`.
fn open_db_reporting(path: &Path, report: &ScanReport) -> Option<Connection> {
    let conn = report.db(path, Connection::open_with_flags(path, open_flags()))?;
    report.db(path, conn.busy_timeout(Duration::from_secs(5)))?;
    Some(conn)
}

/// Detect a Hermes Agent installation (any store with a `state.db`).
pub fn detect() -> Option<ProviderInfo> {
    let root = hermes_root()?;
    if discover_stores(&ScanReport::default()).is_empty() {
        return None;
    }
    Some(ProviderInfo {
        id: PROVIDER.to_string(),
        display_name: DISPLAY_NAME.to_string(),
        base_path: root.to_string_lossy().to_string(),
        is_available: true,
    })
}

/// The Hermes root directory, when it exists.
pub fn get_base_path() -> Option<String> {
    let root = hermes_root()?;
    is_regular_dir(&root, &ScanReport::default()).then(|| root.to_string_lossy().to_string())
}

// ============================================================================
// Project / session paths
// ============================================================================

/// How sessions are grouped into projects within one store.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    /// The profile (agent) container row: `::all`. Holds no sessions of its
    /// own — they live under its Agent Project rows or Unfiled.
    Profile,
    /// An Agent Project of that profile: `::proj:<id>` (Hermes `projects.db`).
    Proj(String),
    /// Sessions with no Agent Project stamp and no project-folder match: `::unfiled`.
    Unfiled,
    /// Legacy working-folder buckets (`cwd`, else `git_repo_root`): `::dir:<path>`.
    /// Decode-only: kept so old links and saved tabs still resolve; no longer emitted.
    Dir(String),
}

impl Group {
    fn encode(&self) -> String {
        match self {
            Self::Profile => GROUP_PROFILE_KEY.to_string(),
            Self::Proj(id) => format!("{GROUP_PROJ_PREFIX}{id}"),
            Self::Unfiled => GROUP_UNFILED_KEY.to_string(),
            Self::Dir(dir) => format!("{GROUP_DIR_PREFIX}{dir}"),
        }
    }

    fn decode(raw: &str) -> Option<Self> {
        if raw == GROUP_PROFILE_KEY {
            return Some(Self::Profile);
        }
        if raw == GROUP_UNFILED_KEY {
            return Some(Self::Unfiled);
        }
        if let Some(bucket) = raw.strip_prefix(LEGACY_GROUP_SOURCE_PREFIX) {
            // Old source buckets are the profile row now.
            return (!bucket.is_empty()).then_some(Self::Profile);
        }
        if let Some(id) = raw.strip_prefix(GROUP_PROJ_PREFIX) {
            return (!id.is_empty()).then(|| Self::Proj(id.to_string()));
        }
        raw.strip_prefix(GROUP_DIR_PREFIX)
            .filter(|d| !d.is_empty())
            .map(|d| Self::Dir(d.to_string()))
    }
}

/// The Agent Projects (and their folders) of one profile, read from the
/// profile's `projects.db`. A missing or unreadable store yields an empty
/// index: every session then falls into Unfiled rather than failing the scan.
#[derive(Debug, Default, Clone)]
struct ProjectIndex {
    /// (id, name) of active Agent Projects.
    projects: Vec<(String, String)>,
    /// (folder path, project id) pairs for the cwd fallback.
    folders: Vec<(String, String)>,
}

impl ProjectIndex {
    fn load(store: &Store) -> Self {
        let path = store.db.with_file_name("projects.db");
        if !path.is_file() {
            return Self::default();
        }
        let Ok(conn) = Connection::open_with_flags(&path, open_flags()) else {
            return Self::default();
        };
        let _ = conn.busy_timeout(Duration::from_secs(2));
        let mut index = Self::default();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, name FROM projects WHERE COALESCE(archived, 0) = 0 ORDER BY created_at ASC",
        ) {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    col_text(row, 0).unwrap_or_default(),
                    col_text(row, 1).unwrap_or_default(),
                ))
            }) {
                index.projects = rows.flatten().filter(|(id, _)| !id.is_empty()).collect();
            }
        }
        if let Ok(mut stmt) = conn.prepare("SELECT project_id, path FROM project_folders") {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    col_text(row, 0).unwrap_or_default(),
                    col_text(row, 1).unwrap_or_default(),
                ))
            }) {
                index.folders = rows
                    .flatten()
                    .filter(|(pid, path)| !pid.is_empty() && !path.trim().is_empty())
                    .map(|(pid, path)| (path.trim().trim_end_matches(['/', '\\']).to_string(), pid))
                    .collect();
            }
        }
        index
    }

    fn name(&self, id: &str) -> Option<&str> {
        self.projects
            .iter()
            .find(|(pid, _)| pid == id)
            .map(|(_, name)| name.as_str())
    }

    /// The Agent Project owning `dir` (the directory itself or below it); the
    /// longest matching folder wins when projects nest.
    fn folder_match(&self, dir: &str) -> Option<&str> {
        let dir = dir.trim().trim_end_matches(['/', '\\']);
        if dir.is_empty() {
            return None;
        }
        self.folders
            .iter()
            .filter(|(folder, _)| {
                dir == folder
                    || dir
                        .strip_prefix(folder.as_str())
                        .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
            })
            .max_by_key(|(folder, _)| folder.len())
            .map(|(_, pid)| pid.as_str())
    }
}

/// A session's group: its Agent Project stamp wins; a null stamp falls back to
/// the Agent Project owning its cwd (else repo root); anything else is Unfiled.
fn group_for(
    project_id: Option<&str>,
    cwd: Option<&str>,
    repo_root: Option<&str>,
    index: &ProjectIndex,
) -> Group {
    if let Some(id) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Group::Proj(id.to_string());
    }
    for candidate in [cwd, repo_root].into_iter().flatten() {
        if let Some(pid) = index.folder_match(candidate) {
            return Group::Proj(pid.to_string());
        }
    }
    Group::Unfiled
}

/// Whether a directory would qualify as a workspace folder (user's home and
/// its ancestors, temp dirs, the Hermes root and its scaffolding are
/// incidental). Grouping no longer infers projects from cwd — see [`group_for`]
/// and Agent Project folders — but the rule is kept for its regression test.
#[cfg(test)]
fn project_dir_in(raw: &str, home: Option<&Path>, hermes_root: Option<&Path>) -> Option<String> {
    let dir = raw.trim();
    if dir.is_empty() {
        return None;
    }
    let dir = dir.trim_end_matches(['/', '\\']);
    if dir.is_empty() {
        return None;
    }
    let path = Path::new(dir);
    // Unix-style absolute paths count on every platform: Hermes stores the
    // same strings on all hosts and tests use POSIX paths.
    if !(path.is_absolute() || dir.starts_with('/')) || path.parent().is_none() {
        return None;
    }
    if let Some(home) = home {
        // The home directory itself (and its ancestors, e.g. `/home`) is not
        // a project; folders inside home are.
        if path == home || home.starts_with(path) {
            return None;
        }
    }
    let temp_roots: Vec<PathBuf> = std::iter::once(std::env::temp_dir())
        .chain(["/tmp", "/private/tmp", "/var/tmp"].map(PathBuf::from))
        .collect();
    if temp_roots.iter().any(|temp| path.starts_with(temp)) {
        return None;
    }
    if let Some(root) = hermes_root {
        if path.starts_with(root) {
            // `<root>/profiles/<name>/home/<project>` is a profile's own
            // workspace; everything else under the root is scaffolding
            // (profile caches, scratch, kanban workspaces).
            let rel: Vec<_> = match path.strip_prefix(root) {
                Ok(rel) => rel.components().collect(),
                Err(_) => return None,
            };
            let profile_home =
                rel.len() >= 4 && rel[0].as_os_str() == "profiles" && rel[2].as_os_str() == "home";
            if !profile_home {
                return None;
            }
        }
    }
    Some(dir.to_string())
}

/// `hermes://<store>::all` or `hermes://<store>::dir:<path>`.
fn project_path(store: &str, group: &Group) -> String {
    format!("{SCHEME}{store}{STORE_SEP}{}", group.encode())
}

fn session_path(store: &str, group: &Group, session_id: &str) -> String {
    format!("{}{SESSION_SEP}{session_id}", project_path(store, group))
}

fn is_valid_store_key(key: &str) -> bool {
    key == DEFAULT_STORE
        || key
            .strip_prefix(PROFILE_STORE_PREFIX)
            .is_some_and(is_valid_profile_name)
}

/// Split a project path into its store key and group.
fn parse_project_path(path: &str) -> Result<(String, Group), String> {
    let rest = path
        .strip_prefix(SCHEME)
        .ok_or_else(|| format!("Invalid Hermes project path: {path}"))?;
    let (store, group) = rest
        .split_once(STORE_SEP)
        .ok_or_else(|| format!("Invalid Hermes project path: {path}"))?;
    if !is_valid_store_key(store) {
        return Err(format!("Invalid Hermes store in path: {path}"));
    }
    let group =
        Group::decode(group).ok_or_else(|| format!("Invalid Hermes project path: {path}"))?;
    Ok((store.to_string(), group))
}

#[derive(Debug)]
struct SessionRef {
    store: String,
    group: Group,
    session_id: String,
}

/// Split a session path (`<project path>#<session id>`).
fn parse_session_path(path: &str) -> Result<SessionRef, String> {
    let (project, session_id) = path
        .rsplit_once(SESSION_SEP)
        .filter(|(_, id)| !id.is_empty())
        .ok_or_else(|| format!("Invalid Hermes session path: {path}"))?;
    let (store, group) = parse_project_path(project)?;
    Ok(SessionRef {
        store,
        group,
        session_id: session_id.to_string(),
    })
}

/// Display name for a project: the profile name for the agent container row,
/// the Agent Project's name for a project row, "Unfiled" for the bucket, or
/// the folder name for a legacy work-folder row.
fn project_display_name(store: &str, group: &Group, index: Option<&ProjectIndex>) -> String {
    match group {
        Group::Profile => store
            .strip_prefix(PROFILE_STORE_PREFIX)
            .unwrap_or(store)
            .to_string(),
        Group::Proj(id) => index
            .and_then(|i| i.name(id))
            .map_or_else(|| id.clone(), str::to_string),
        Group::Unfiled => "Unfiled".to_string(),
        Group::Dir(dir) => dir
            .trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or(dir)
            .to_string(),
    }
}

/// Whether `project_path` is a well-formed Hermes project path (a store key
/// plus a profile, project, unfiled or legacy group).
pub(crate) fn is_valid_project_path(project_path: &str) -> bool {
    parse_project_path(project_path).is_ok()
}

/// Display name for a Hermes project path (stats view); the provider name
/// for unparseable input.
pub fn project_name(project_path: &str) -> String {
    parse_project_path(project_path).map_or_else(
        |_| PROVIDER.to_string(),
        |(store, group)| {
            let index =
                store_by_key(&store, &ScanReport::default()).map(|s| ProjectIndex::load(&s));
            project_display_name(&store, &group, index.as_ref())
        },
    )
}

/// Display name of the project a Hermes session path belongs to.
pub fn project_name_for_session(session_path: &str) -> String {
    parse_session_path(session_path).map_or_else(
        |_| PROVIDER.to_string(),
        |r| {
            let index =
                store_by_key(&r.store, &ScanReport::default()).map(|s| ProjectIndex::load(&s));
            project_display_name(&r.store, &r.group, index.as_ref())
        },
    )
}

// ============================================================================
// Schema probing
// ============================================================================

/// Column sets of the two tables we read, for version-tolerant SQL.
struct Schema {
    sessions: HashSet<String>,
    messages: HashSet<String>,
}

impl Schema {
    fn probe(conn: &Connection) -> Result<Self, String> {
        let schema = Self {
            sessions: table_columns(conn, "sessions")?,
            messages: table_columns(conn, "messages")?,
        };
        for (table, cols, required) in [
            ("sessions", &schema.sessions, &["id", "started_at"][..]),
            (
                "messages",
                &schema.messages,
                &["session_id", "role", "timestamp"][..],
            ),
        ] {
            if let Some(missing) = required.iter().find(|c| !cols.contains(**c)) {
                return Err(format!(
                    "Hermes state.db has no usable `{table}` table (missing `{missing}`)"
                ));
            }
        }
        Ok(schema)
    }

    /// `s.<col>` when present, `NULL` otherwise.
    fn s(&self, col: &str) -> String {
        if self.sessions.contains(col) {
            format!("s.{col}")
        } else {
            "NULL".to_string()
        }
    }

    /// `m.<col>` when present, `NULL` otherwise.
    fn m(&self, col: &str) -> String {
        if self.messages.contains(col) {
            format!("m.{col}")
        } else {
            "NULL".to_string()
        }
    }

    /// Row filter for messages the viewer shows (alias `m`): live rows only
    /// (`active` NULL predates the backfill and counts as live) and no
    /// model-only scaffolding.
    fn visible(&self) -> String {
        let mut clause = String::new();
        if self.messages.contains("active") {
            clause.push_str(" AND COALESCE(m.active, 1) = 1");
        }
        if self.messages.contains("display_kind") {
            clause.push_str(" AND COALESCE(m.display_kind, '') <> 'hidden'");
        }
        clause
    }
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info(?1)")
        .map_err(|e| e.to_string())?;
    let columns = stmt
        .query_map([table], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(columns)
}

// ============================================================================
// Loose column readers (SQLite is dynamically typed)
// ============================================================================

fn col_text(row: &Row<'_>, idx: usize) -> Option<String> {
    match row.get_ref(idx).ok()? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        ValueRef::Integer(i) => Some(i.to_string()),
        ValueRef::Real(f) => Some(f.to_string()),
        ValueRef::Null => None,
    }
}

fn col_f64(row: &Row<'_>, idx: usize) -> Option<f64> {
    match row.get_ref(idx).ok()? {
        ValueRef::Real(f) => Some(f),
        #[allow(clippy::cast_precision_loss)]
        ValueRef::Integer(i) => Some(i as f64),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?.trim().parse().ok(),
        _ => None,
    }
    .filter(|f| f.is_finite())
}

fn col_i64(row: &Row<'_>, idx: usize) -> Option<i64> {
    match row.get_ref(idx).ok()? {
        ValueRef::Integer(i) => Some(i),
        #[allow(clippy::cast_possible_truncation)]
        ValueRef::Real(f) if f.is_finite() => Some(f as i64),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok()?.trim().parse().ok(),
        _ => None,
    }
}

/// Unix epoch seconds (REAL) to the viewer's ISO-8601 form.
fn secs_to_iso(secs: f64) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let ms = (secs.max(0.0) * 1000.0).round() as u64;
    ms_to_iso(ms)
}

fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|t| !t.trim().is_empty())
}

fn clamp_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

/// Collapse whitespace and clip to the summary length with an ellipsis.
fn summarize(text: &str) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() > SUMMARY_MAX_CHARS {
        format!(
            "{}…",
            cleaned.chars().take(SUMMARY_MAX_CHARS).collect::<String>()
        )
    } else {
        cleaned
    }
}

// ============================================================================
// Projects
// ============================================================================

/// One listed session's aggregates (only sessions with visible messages).
struct SessionSummaryRow {
    id: String,
    group: Group,
    /// `sessions.source` — the transport that started the session; the
    /// viewer shows it as the session's entrypoint badge/filter.
    source: Option<String>,
    title: Option<String>,
    first_user: Option<String>,
    started_at: f64,
    last_at: f64,
    message_count: usize,
    has_tool_use: bool,
}

/// Per-session rows for one store. The grouping column is classified here
/// (not in SQL) because it needs the profile's `projects.db` index and the
/// folder containment rules, not just the column value.
fn session_rows(
    conn: &Connection,
    schema: &Schema,
    index: &ProjectIndex,
) -> Result<Vec<SessionSummaryRow>, String> {
    let vis = schema.visible();
    let tool_calls = schema.m("tool_calls");
    // Sub-agent runs (`source = 'subagent'` with a live parent) are not listed
    // as sessions of their own: the SubAgent panel reads them, through
    // [`load_child_sessions`], from the session that spawned them.
    let top_level =
        if schema.sessions.contains("source") && schema.sessions.contains("parent_session_id") {
            format!(
                "WHERE NOT (COALESCE(TRIM({}), '') = 'subagent' \
             AND COALESCE(TRIM({}), '') <> '' \
             AND EXISTS (SELECT 1 FROM sessions p WHERE p.id = s.parent_session_id))",
                schema.s("source"),
                schema.s("parent_session_id")
            )
        } else {
            String::new()
        };
    let sql = format!(
        "SELECT * FROM ( \
            SELECT s.id, {cwd} AS cwd, {repo} AS repo, {project} AS project_id, \
                   {source} AS source, {title} AS title, \
                   s.started_at, {ended} AS ended_at, \
                   (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id{vis}) AS cnt, \
                   (SELECT MAX(m.timestamp) FROM messages m WHERE m.session_id = s.id{vis}) AS last_ts, \
                   EXISTS(SELECT 1 FROM messages m WHERE m.session_id = s.id{vis} \
                          AND (m.role = 'tool' OR COALESCE({tool_calls}, '') NOT IN ('', '[]'))) AS has_tool, \
                   (SELECT {content} FROM messages m WHERE m.session_id = s.id{vis} \
                          AND m.role = 'user' AND COALESCE(TRIM({content}), '') <> '' \
                          ORDER BY m.timestamp, m.rowid LIMIT 1) AS first_user \
            FROM sessions s {top_level} \
         ) WHERE cnt > 0",
        content = schema.m("content"),
        cwd = schema.s("cwd"),
        repo = schema.s("git_repo_root"),
        project = schema.s("project_id"),
        source = schema.s("source"),
        title = schema.s("title"),
        ended = schema.s("ended_at"),
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let map_row = |row: &Row<'_>| {
        let started_at = col_f64(row, 6).unwrap_or(0.0);
        let last_at = col_f64(row, 9)
            .or_else(|| col_f64(row, 7))
            .unwrap_or(started_at);
        let project_id = col_text(row, 3);
        let cwd = col_text(row, 1);
        let repo = col_text(row, 2);
        Ok(SessionSummaryRow {
            id: col_text(row, 0).unwrap_or_default(),
            group: group_for(
                project_id.as_deref(),
                cwd.as_deref(),
                repo.as_deref(),
                index,
            ),
            source: non_empty(col_text(row, 4)),
            title: non_empty(col_text(row, 5)),
            started_at,
            last_at: last_at.max(started_at),
            message_count: usize::try_from(col_i64(row, 8).unwrap_or(0)).unwrap_or(0),
            has_tool_use: col_i64(row, 10).unwrap_or(0) != 0,
            first_user: non_empty(col_text(row, 11)),
        })
    };
    let rows = stmt
        .query_map([], map_row)
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().filter(|r| !r.id.is_empty()).collect())
}

/// Scan every store's projects. One unreadable store (e.g. a profile on an
/// older, incompatible schema) is logged and skipped rather than hiding the
/// others.
pub fn scan_projects() -> Result<Vec<ClaudeProject>, String> {
    let mut projects = Vec::new();
    for store in discover_stores(&ScanReport::default()) {
        match open_db(&store.db).and_then(|conn| scan_store(&store, &conn)) {
            Ok(found) => projects.extend(found),
            Err(e) => log::warn!("Hermes store '{}' skipped: {e}", store.key),
        }
    }
    projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(projects)
}

/// [`scan_projects`], recording in `report` every part of the root it went
/// past (see [`discover_stores`]) and every store it could not open or read.
/// The plain scan only logs a skipped store; a caller that counts the report
/// must not see it as an empty one.
#[allow(clippy::unnecessary_wraps)] // Result kept to match the provider interface.
pub(crate) fn scan_projects_reporting(report: &ScanReport) -> Result<Vec<ClaudeProject>, String> {
    let mut projects = Vec::new();
    for store in discover_stores(report) {
        let Some(conn) = open_db_reporting(&store.db, report) else {
            continue;
        };
        match scan_store(&store, &conn) {
            Ok(found) => projects.extend(found),
            Err(e) => report.unread(format!("{}: {e}", store.db.display())),
        }
    }
    projects.sort_by(|a, b| b.last_modified.cmp(&a.last_modified));
    Ok(projects)
}

fn scan_store(store: &Store, conn: &Connection) -> Result<Vec<ClaudeProject>, String> {
    let schema = Schema::probe(conn)?;
    let index = ProjectIndex::load(store);

    #[derive(Default)]
    struct Acc {
        sessions: usize,
        messages: usize,
        last: f64,
    }
    let mut groups: BTreeMap<Group, Acc> = BTreeMap::new();
    for row in session_rows(conn, &schema, &index)? {
        let acc = groups.entry(row.group).or_default();
        acc.sessions += 1;
        acc.messages += row.message_count;
        acc.last = acc.last.max(row.last_at);
    }

    // The profile row is a container that always exists (its children are the
    // Agent Projects and the Unfiled bucket); its counts summarise the profile.
    let total_sessions: usize = groups.values().map(|a| a.sessions).sum();
    let total_messages: usize = groups.values().map(|a| a.messages).sum();
    let max_last = groups.values().map(|a| a.last).fold(0.0_f64, f64::max);
    // Active Agent Projects appear even with no listed sessions yet.
    for (id, _) in &index.projects {
        groups.entry(Group::Proj(id.clone())).or_default();
    }
    let profile = groups.entry(Group::Profile).or_default();
    profile.sessions = total_sessions;
    profile.messages = total_messages;
    profile.last = max_last;

    Ok(groups
        .into_iter()
        .map(|(group, acc)| {
            let path = project_path(&store.key, &group);
            let actual_path = match &group {
                Group::Dir(dir) => dir.clone(),
                // No folder: the profile's own URI keeps it distinct when the
                // tree merges projects by folder.
                Group::Profile | Group::Unfiled | Group::Proj(_) => path.clone(),
            };
            ClaudeProject {
                name: project_display_name(&store.key, &group, Some(&index)),
                path,
                actual_path,
                session_count: acc.sessions,
                message_count: acc.messages,
                last_modified: secs_to_iso(acc.last),
                git_info: None,
                provider: Some(PROVIDER.to_string()),
                storage_type: Some("sqlite".to_string()),
                custom_directory_label: None,
            }
        })
        .collect())
}

// ============================================================================
// Sessions
// ============================================================================

/// Load the sessions of one Hermes project, newest first.
pub fn load_sessions(
    project_path: &str,
    _exclude_sidechain: bool,
) -> Result<Vec<ClaudeSession>, String> {
    let (store_key, group) = parse_project_path(project_path)?;
    let Some(store) = store_by_key(&store_key, &ScanReport::default()) else {
        return Ok(Vec::new());
    };
    super::summary_cache::try_read(
        PROVIDER,
        Path::new(project_path),
        || super::message_source::Version::database(store.db.clone()),
        || load_sessions_conn(&store, &group, &open_db(&store.db)?),
    )
}

/// [`load_sessions`], recording in `report` a part of the root on the way to
/// the store, or a store, that cannot be read. Unlike [`load_sessions`], a
/// store that cannot be opened is no sessions, not an error: for a caller
/// that counts the report only.
pub(crate) fn load_sessions_reporting(
    project_path: &str,
    report: &ScanReport,
) -> Result<Vec<ClaudeSession>, String> {
    let (store_key, group) = parse_project_path(project_path)?;
    let Some(store) = store_by_key(&store_key, report) else {
        return Ok(Vec::new());
    };
    let Some(conn) = open_db_reporting(&store.db, report) else {
        return Ok(Vec::new());
    };
    load_sessions_conn(&store, &group, &conn)
}

fn load_sessions_conn(
    store: &Store,
    group: &Group,
    conn: &Connection,
) -> Result<Vec<ClaudeSession>, String> {
    let schema = Schema::probe(conn)?;
    let index = ProjectIndex::load(store);
    let project_name = project_display_name(&store.key, group, Some(&index));

    let mut rows: Vec<_> = session_rows(conn, &schema, &index)?
        .into_iter()
        .filter(|row| row.group == *group)
        .collect();
    rows.sort_by(|a, b| b.last_at.total_cmp(&a.last_at));
    Ok(rows
        .into_iter()
        .map(|row| {
            let path = session_path(&store.key, group, &row.id);
            let last = secs_to_iso(row.last_at);
            ClaudeSession {
                session_id: path.clone(),
                actual_session_id: row.id,
                file_path: path,
                project_name: project_name.clone(),
                message_count: row.message_count,
                first_message_time: secs_to_iso(row.started_at),
                last_message_time: last.clone(),
                last_modified: last,
                has_tool_use: row.has_tool_use,
                has_errors: false,
                summary: row.title.or(row.first_user).map(|t| summarize(&t)),
                is_renamed: false,
                provider: Some(PROVIDER.to_string()),
                storage_type: Some("sqlite".to_string()),
                // The transport that started the session (api_server, discord,
                // cron, subagent, …) doubles as its entrypoint badge/filter.
                entrypoint: row.source,
            }
        })
        .collect())
}

/// A sub-agent run (`source = 'subagent'`, `parent_session_id` = its parent):
/// its id, summarized title, timestamps and visible message count.
pub struct ChildSession {
    pub id: String,
    pub title: String,
    pub started_at: String,
    pub last_at: String,
    pub message_count: usize,
}

/// The sub-agent runs `session_path` spawned, oldest first. They are not
/// listed as sessions of their own (see [`session_rows`]); the sub-agent view
/// in the message panel reads them from the parent. Empty when the schema
/// predates `parent_session_id`.
pub fn load_child_sessions(session_path: &str) -> Result<Vec<ChildSession>, String> {
    let session = parse_session_path(session_path)?;
    let Some(store) = store_by_key(&session.store, &ScanReport::default()) else {
        return Ok(Vec::new());
    };
    let conn = open_db(&store.db)?;
    let schema = Schema::probe(&conn)?;
    if !schema.sessions.contains("parent_session_id") {
        return Ok(Vec::new());
    }
    let vis = schema.visible();
    let sql = format!(
        "SELECT s.id, {title}, s.started_at, \
                COALESCE((SELECT MAX(m.timestamp) FROM messages m WHERE m.session_id = s.id{vis}), \
                         {ended}, s.started_at), \
                (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id{vis}), \
                (SELECT {content} FROM messages m WHERE m.session_id = s.id{vis} \
                       AND m.role = 'user' AND COALESCE(TRIM({content}), '') <> '' \
                       ORDER BY m.timestamp, m.rowid LIMIT 1) \
         FROM sessions s \
         WHERE s.parent_session_id = ?1 AND s.id != ?1 \
           AND TRIM(COALESCE({source}, '')) = 'subagent' \
         ORDER BY s.started_at, s.rowid",
        title = schema.s("title"),
        ended = schema.s("ended_at"),
        content = schema.m("content"),
        source = schema.s("source"),
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([&session.session_id], |row| {
            let started_at = col_f64(row, 2).unwrap_or(0.0);
            let last_at = col_f64(row, 3).unwrap_or(started_at);
            Ok(ChildSession {
                id: col_text(row, 0).unwrap_or_default(),
                title: non_empty(col_text(row, 1))
                    .or_else(|| non_empty(col_text(row, 5)))
                    .map(|t| summarize(&t))
                    .unwrap_or_default(),
                started_at: secs_to_iso(started_at),
                last_at: secs_to_iso(last_at),
                message_count: usize::try_from(col_i64(row, 4).unwrap_or(0)).unwrap_or(0),
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().filter(|r| !r.id.is_empty()).collect())
}

// ============================================================================
// Messages
// ============================================================================

/// Session-level metadata applied to its messages.
#[derive(Default)]
struct SessionMeta {
    model: Option<String>,
    totals: Option<TokenUsage>,
    cost_usd: Option<f64>,
}

fn load_session_meta(
    conn: &Connection,
    schema: &Schema,
    session_id: &str,
) -> Result<Option<SessionMeta>, String> {
    let sql = format!(
        "SELECT {}, {}, {}, {}, {}, {}, {}, {} FROM sessions s WHERE s.id = ?1",
        schema.s("model"),
        schema.s("input_tokens"),
        schema.s("output_tokens"),
        schema.s("cache_read_tokens"),
        schema.s("cache_write_tokens"),
        schema.s("reasoning_tokens"),
        schema.s("actual_cost_usd"),
        schema.s("estimated_cost_usd"),
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query([session_id]).map_err(|e| e.to_string())?;
    let Some(row) = rows.next().map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let count = |idx| col_i64(row, idx).filter(|n| *n > 0).map(clamp_u32);
    let (input, output, cache_read, cache_write, reasoning) =
        (count(1), count(2), count(3), count(4), count(5));
    let has_totals = [input, output, cache_read, cache_write, reasoning]
        .iter()
        .any(Option::is_some);
    Ok(Some(SessionMeta {
        model: non_empty(col_text(row, 0)),
        // Hermes' `input_tokens` already excludes cache reads/writes
        // (prompt = input + cache_read + cache_write), matching the viewer.
        totals: has_totals.then(|| TokenUsage {
            input_tokens: Some(input.unwrap_or(0)),
            output_tokens: Some(output.unwrap_or(0)),
            cache_creation_input_tokens: cache_write,
            cache_read_input_tokens: cache_read,
            reasoning_tokens: reasoning,
            ..Default::default()
        }),
        cost_usd: col_f64(row, 6).or_else(|| col_f64(row, 7)),
    }))
}

/// One `messages` row, as read.
struct MessageRow {
    id: i64,
    role: String,
    content: Option<String>,
    tool_call_id: Option<String>,
    tool_calls: Option<String>,
    timestamp: f64,
    token_count: Option<i64>,
    finish_reason: Option<String>,
    reasoning: Option<String>,
    reasoning_content: Option<String>,
    reasoning_details: Option<String>,
}

fn message_rows(
    conn: &Connection,
    schema: &Schema,
    session_id: &str,
) -> Result<Vec<MessageRow>, String> {
    let sql = format!(
        "SELECT m.rowid, m.role, {content}, {tool_call_id}, {tool_calls}, m.timestamp, \
                {token_count}, {finish_reason}, {reasoning}, {reasoning_content}, \
                {reasoning_details} \
         FROM messages m WHERE m.session_id = ?1{vis} ORDER BY m.timestamp, m.rowid",
        content = schema.m("content"),
        tool_call_id = schema.m("tool_call_id"),
        tool_calls = schema.m("tool_calls"),
        token_count = schema.m("token_count"),
        finish_reason = schema.m("finish_reason"),
        reasoning = schema.m("reasoning"),
        reasoning_content = schema.m("reasoning_content"),
        reasoning_details = schema.m("reasoning_details"),
        vis = schema.visible(),
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([session_id], |row| {
            Ok(MessageRow {
                id: col_i64(row, 0).unwrap_or(0),
                role: col_text(row, 1).unwrap_or_default(),
                content: col_text(row, 2),
                tool_call_id: col_text(row, 3),
                tool_calls: col_text(row, 4),
                timestamp: col_f64(row, 5).unwrap_or(0.0),
                token_count: col_i64(row, 6),
                finish_reason: col_text(row, 7),
                reasoning: col_text(row, 8),
                reasoning_content: col_text(row, 9),
                reasoning_details: col_text(row, 10),
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub(super) fn message_location(session_path: &str) -> Result<(PathBuf, String), String> {
    let session = parse_session_path(session_path)?;
    let store = store_by_key(&session.store, &ScanReport::default())
        .ok_or_else(|| format!("Hermes store not found for {session_path}"))?;
    Ok((store.db, session.session_id))
}

/// Load all visible messages of one Hermes session.
pub fn load_messages(session_path: &str) -> Result<Vec<ClaudeMessage>, String> {
    let (db, id) = message_location(session_path)?;
    let conn = open_db(&db)?;
    let schema = Schema::probe(&conn)?;
    load_messages_conn(&conn, &schema, &id)
}

fn load_messages_conn(
    conn: &Connection,
    schema: &Schema,
    session_id: &str,
) -> Result<Vec<ClaudeMessage>, String> {
    let meta = load_session_meta(conn, schema, session_id)?.unwrap_or_default();
    let per_message_usage = meta.totals.is_none();
    let mut messages: Vec<ClaudeMessage> = message_rows(conn, schema, session_id)?
        .into_iter()
        .filter_map(|row| convert_row(&row, session_id, &meta, per_message_usage))
        .collect();

    // Session totals replace the per-message counts only when there are any;
    // the session's source cost attaches either way, since nothing can
    // rebuild it later (Hermes is source-cost-only).
    if let Some(last) = messages
        .iter_mut()
        .rev()
        .find(|m| m.message_type == "assistant")
    {
        if let Some(totals) = meta.totals {
            last.usage = Some(totals);
        }
        last.cost_usd = meta.cost_usd;
    }
    Ok(messages)
}

/// Map one row to a viewer message; `None` for rows with nothing to show.
fn convert_row(
    row: &MessageRow,
    session_id: &str,
    meta: &SessionMeta,
    per_message_usage: bool,
) -> Option<ClaudeMessage> {
    let uuid = format!("{session_id}-{}", row.id);
    let timestamp = secs_to_iso(row.timestamp);
    let text_block =
        || non_empty(row.content.clone()).map(|text| json!({ "type": "text", "text": text }));

    match row.role.as_str() {
        "user" | "system" => {
            let block = text_block()?;
            Some(build_provider_message(
                PROVIDER,
                uuid,
                session_id,
                timestamp,
                &row.role,
                Some(&row.role),
                Some(Value::Array(vec![block])),
                None,
            ))
        }
        "assistant" => {
            let mut blocks = Vec::new();
            if let Some(thinking) = reasoning_text(row) {
                blocks.push(json!({ "type": "thinking", "thinking": thinking, "signature": "" }));
            }
            blocks.extend(text_block());
            blocks.extend(tool_use_blocks(row.tool_calls.as_deref()));
            if blocks.is_empty() {
                return None;
            }
            let mut message = build_provider_message(
                PROVIDER,
                uuid,
                session_id,
                timestamp,
                "assistant",
                Some("assistant"),
                Some(Value::Array(blocks)),
                meta.model.clone(),
            );
            message.stop_reason = row.finish_reason.as_deref().map(map_finish_reason);
            if per_message_usage {
                message.usage = row.token_count.filter(|n| *n > 0).map(|n| TokenUsage {
                    output_tokens: Some(clamp_u32(n)),
                    ..Default::default()
                });
            }
            Some(message)
        }
        // Tool results go to the user lane (Claude convention) so the
        // tool_result renderer pairs them with the assistant's tool_use.
        "tool" => {
            let block = json!({
                "type": "tool_result",
                "tool_use_id": row.tool_call_id.clone().unwrap_or_default(),
                "content": row.content.clone().unwrap_or_default(),
                "is_error": false,
            });
            Some(build_provider_message(
                PROVIDER,
                uuid,
                session_id,
                timestamp,
                "user",
                Some("user"),
                Some(Value::Array(vec![block])),
                None,
            ))
        }
        _ => None,
    }
}

/// Hermes (`OpenAI`-style) finish reasons to the viewer's Claude-style stop reasons.
fn map_finish_reason(reason: &str) -> String {
    match reason {
        "tool_calls" => "tool_use".to_string(),
        "stop" => "end_turn".to_string(),
        "length" => "max_tokens".to_string(),
        other => other.to_string(),
    }
}

/// The row's reasoning text: `reasoning` / `reasoning_content` (usually
/// identical) or, failing both, the readable parts of `reasoning_details`.
fn reasoning_text(row: &MessageRow) -> Option<String> {
    non_empty(row.reasoning.clone())
        .or_else(|| non_empty(row.reasoning_content.clone()))
        .or_else(|| {
            row.reasoning_details
                .as_deref()
                .and_then(reasoning_details_text)
        })
}

/// Join the `text` / `thinking` / `summary` strings of a `reasoning_details`
/// JSON value; encrypted entries carry no readable text and are skipped.
fn reasoning_details_text(raw: &str) -> Option<String> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let items = match &value {
        Value::Array(items) => items.clone(),
        Value::String(text) => return non_empty(Some(text.clone())),
        other => vec![other.clone()],
    };
    let parts: Vec<String> = items
        .iter()
        .filter_map(|item| {
            ["text", "thinking", "summary"]
                .iter()
                .find_map(|key| item.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_string)
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// `OpenAI`-style `tool_calls` JSON to viewer `tool_use` blocks.
fn tool_use_blocks(raw: Option<&str>) -> Vec<Value> {
    let Some(Value::Array(calls)) = raw.and_then(|r| serde_json::from_str::<Value>(r).ok()) else {
        return Vec::new();
    };
    calls
        .iter()
        .map(|call| {
            let function = call.get("function").unwrap_or(&Value::Null);
            let name = function
                .get("name")
                .or_else(|| call.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let id = call
                .get("id")
                .or_else(|| call.get("call_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let arguments = function
                .get("arguments")
                .or_else(|| call.get("arguments"))
                .cloned()
                .unwrap_or(Value::Null);
            json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": normalize_tool_input(arguments),
            })
        })
        .collect()
}

/// Arguments arrive as a JSON string; parse it, keeping unparseable text.
fn normalize_tool_input(input: Value) -> Value {
    match input {
        Value::String(s) if s.trim().is_empty() => json!({}),
        Value::String(s) => serde_json::from_str(&s).unwrap_or_else(|_| json!({ "input": s })),
        Value::Null => json!({}),
        other => other,
    }
}

// ============================================================================
// Search
// ============================================================================

/// Case-insensitive search across every store, `limit`-capped.
pub fn search(query: &str, limit: usize) -> Result<Vec<ClaudeMessage>, String> {
    Ok(search_with_filters(
        query,
        limit,
        &SearchFilters::unrestricted(),
    ))
}

pub(crate) fn search_with_filters(
    query: &str,
    limit: usize,
    filters: &SearchFilters<'_>,
) -> Vec<ClaudeMessage> {
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut results = Vec::new();
    for store in discover_stores(&ScanReport::default()) {
        if results.len() >= limit {
            break;
        }
        if let Err(e) = search_store(&store, query, limit, &mut results, filters) {
            log::warn!("Hermes search skipped store '{}': {e}", store.key);
        }
    }
    results
}

/// Values the viewer itself adds when it turns rows into blocks: the block
/// type tags (`tool_use` also covers the fallback tool name `tool`). They are
/// in no column, so no `LIKE` over the columns can find them.
const GENERATED_BLOCK_VALUES: [&str; 4] = ["text", "thinking", "tool_use", "tool_result"];

/// SQL `LIKE` prefilter pattern. `LIKE` is case-insensitive for ASCII only
/// and `tool_calls` is raw JSON (quotes/backslashes escaped), so only plain
/// ASCII queries are prefiltered. A query that a generated block value
/// contains could match a converted message whose columns lack it. Anything
/// else scans every session and the Rust matcher decides, which cannot lose
/// results.
fn like_prefilter_pattern(query: &str) -> Option<String> {
    let query_lower = query.to_ascii_lowercase();
    let safe = query.is_ascii()
        && !query.contains(['"', '\\'])
        && !query.chars().any(char::is_control)
        && !GENERATED_BLOCK_VALUES
            .iter()
            .any(|value| value.contains(query_lower.as_str()));
    safe.then(|| {
        let escaped: String = query
            .chars()
            .map(|c| match c {
                '%' => "\\%".to_string(),
                '_' => "\\_".to_string(),
                other => other.to_string(),
            })
            .collect();
        format!("%{escaped}%")
    })
}

fn search_store(
    store: &Store,
    query: &str,
    limit: usize,
    results: &mut Vec<ClaudeMessage>,
    filters: &SearchFilters<'_>,
) -> Result<(), String> {
    let conn = open_db(&store.db)?;
    let schema = Schema::probe(&conn)?;
    let query_lower = query.to_lowercase();
    let pattern = like_prefilter_pattern(query);

    // Every column a converted block takes a string from (`tool_call_id` is
    // a tool result's `tool_use_id`).
    let searchable: Vec<String> = [
        "content",
        "tool_call_id",
        "tool_calls",
        "reasoning",
        "reasoning_content",
        "reasoning_details",
    ]
    .iter()
    .filter(|c| schema.messages.contains(**c))
    .map(|c| format!("m.{c} LIKE ?1 ESCAPE '\\'"))
    .collect();
    let prefilter = if searchable.is_empty() {
        String::new()
    } else {
        format!(
            " AND (?1 IS NULL OR EXISTS (SELECT 1 FROM messages m \
               WHERE m.session_id = s.id{} AND ({})))",
            schema.visible(),
            searchable.join(" OR ")
        )
    };
    let index = ProjectIndex::load(store);
    let sql = format!(
        "SELECT s.id, {cwd}, {repo}, {project} FROM sessions s WHERE 1 = 1{prefilter} \
         ORDER BY s.started_at DESC",
        cwd = schema.s("cwd"),
        repo = schema.s("git_repo_root"),
        project = schema.s("project_id"),
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let bind = |row: &Row<'_>| {
        let project_id = col_text(row, 3);
        let cwd = col_text(row, 1);
        let repo = col_text(row, 2);
        Ok((
            col_text(row, 0).unwrap_or_default(),
            group_for(
                project_id.as_deref(),
                cwd.as_deref(),
                repo.as_deref(),
                &index,
            ),
        ))
    };
    let sessions = if searchable.is_empty() {
        stmt.query_map([], bind)
    } else {
        stmt.query_map(rusqlite::params![pattern], bind)
    }
    .map_err(|e| e.to_string())?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| e.to_string())?;

    for (session_id, group) in sessions {
        if results.len() >= limit {
            break;
        }
        let project_name = project_display_name(&store.key, &group, Some(&index));
        let project_path = project_path(&store.key, &group);
        if !filters.matches_project(Some(&project_path), Some(&project_name))
            || !filters.matches_session(&session_id)
        {
            continue;
        }
        for mut message in load_messages_conn(&conn, &schema, &session_id)? {
            if results.len() >= limit {
                break;
            }
            if !filters.matches_message(&message) {
                continue;
            }
            let matched = message
                .content
                .as_ref()
                .is_some_and(|c| search_json_value_case_insensitive(c, &query_lower));
            if matched {
                message.project_name = Some(project_name.clone());
                message.project_path = Some(project_path.clone());
                results.push(message);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // Tests for the Hermes Agent provider. Every test builds a synthetic
    // `state.db` in a temp dir and points `HERMES_HOME` at it; nothing reads a
    // real Hermes installation.

    use super::*;
    use rusqlite::Connection;
    use std::path::Path;

    /// Current `sessions` / `messages` column subset (schema v30+). FTS and
    /// gateway tables are irrelevant to the reader and left out.
    const MODERN_SCHEMA: &str = "
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY, source TEXT NOT NULL, user_id TEXT, model TEXT,
            model_config TEXT, parent_session_id TEXT,
            started_at REAL NOT NULL, ended_at REAL, end_reason TEXT,
            message_count INTEGER DEFAULT 0, tool_call_count INTEGER DEFAULT 0,
            input_tokens INTEGER DEFAULT 0, output_tokens INTEGER DEFAULT 0,
            cache_read_tokens INTEGER DEFAULT 0, cache_write_tokens INTEGER DEFAULT 0,
            reasoning_tokens INTEGER DEFAULT 0,
            cwd TEXT, git_branch TEXT, git_repo_root TEXT,
            estimated_cost_usd REAL, actual_cost_usd REAL, title TEXT,
            project_id TEXT,
            archived INTEGER NOT NULL DEFAULT 0, hidden INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
            role TEXT NOT NULL, content TEXT, tool_call_id TEXT, tool_calls TEXT,
            tool_name TEXT, timestamp REAL NOT NULL, token_count INTEGER,
            finish_reason TEXT, reasoning TEXT, reasoning_content TEXT,
            reasoning_details TEXT, active INTEGER NOT NULL DEFAULT 1,
            compacted INTEGER NOT NULL DEFAULT 0, display_kind TEXT
        );";

    /// Schema v1 (initial release): no title, reasoning, active/compacted,
    /// display or workspace columns, and no cache/reasoning token totals.
    const LEGACY_SCHEMA: &str = "
        CREATE TABLE sessions (
            id TEXT PRIMARY KEY, source TEXT NOT NULL, user_id TEXT, model TEXT,
            model_config TEXT, system_prompt TEXT, parent_session_id TEXT,
            started_at REAL NOT NULL, ended_at REAL, end_reason TEXT,
            message_count INTEGER DEFAULT 0, tool_call_count INTEGER DEFAULT 0,
            input_tokens INTEGER DEFAULT 0, output_tokens INTEGER DEFAULT 0
        );
        CREATE TABLE messages (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL,
            role TEXT NOT NULL, content TEXT, tool_call_id TEXT, tool_calls TEXT,
            tool_name TEXT, timestamp REAL NOT NULL, token_count INTEGER
        );";

    /// `HERMES_HOME` save/restore. The suite runs with `--test-threads=1`, so
    /// mutating the process environment is safe as long as every test restores
    /// the previous value — the guard does that on drop, even when an assertion
    /// fails.
    struct HermesHome {
        original: Option<std::ffi::OsString>,
        original_test_home: Option<std::ffi::OsString>,
        _temp: tempfile::TempDir,
        root: PathBuf,
    }

    /// Create (or extend) a profile's `projects.db`: an Agent Project row plus
    /// its folders. The provider reads these to group sessions under projects.
    fn seed_agent_project(dir: &Path, id: &str, slug: &str, name: &str, folders: &[&str]) {
        std::fs::create_dir_all(dir).unwrap();
        let conn = Connection::open(dir.join("projects.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS projects (id TEXT PRIMARY KEY, slug TEXT, name TEXT, archived INTEGER DEFAULT 0, created_at INTEGER DEFAULT 0);
             CREATE TABLE IF NOT EXISTS project_folders (project_id TEXT, path TEXT, label TEXT, is_primary INTEGER DEFAULT 0, added_at INTEGER DEFAULT 0);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO projects(id, slug, name, archived) VALUES (?1, ?2, ?3, 0)",
            rusqlite::params![id, slug, name],
        )
        .unwrap();
        for folder in folders {
            conn.execute(
                "INSERT INTO project_folders(project_id, path) VALUES (?1, ?2)",
                rusqlite::params![id, folder],
            )
            .unwrap();
        }
    }

    impl HermesHome {
        fn new() -> Self {
            let temp = tempfile::TempDir::new().unwrap();
            let root = temp.path().to_path_buf();
            let original = std::env::var_os(HERMES_HOME_ENV);
            let original_test_home = std::env::var_os("CCHV_TEST_HOME");
            std::env::set_var(HERMES_HOME_ENV, &root);
            // `project_dir` compares against the user's home; keep it inside
            // the sandbox so tests never resolve a real home directory.
            std::env::set_var("CCHV_TEST_HOME", root.join("user-home"));
            Self {
                original,
                original_test_home,
                _temp: temp,
                root,
            }
        }

        /// Create `<dir>/state.db` with `schema` and return a writable handle
        /// for seeding (the provider itself only ever opens read-only).
        fn create_db(dir: &Path, schema: &str) -> Connection {
            std::fs::create_dir_all(dir).unwrap();
            let conn = Connection::open(dir.join(DB_FILE)).unwrap();
            conn.execute_batch(schema).unwrap();
            // Every test store carries one Agent Project owning `/work/app`, the
            // conventional fixture workspace — folder fallback then resolves to it.
            let pdb = dir.join("projects.db");
            if !pdb.exists() {
                seed_agent_project(dir, "p_app", "app", "app", &["/work/app"]);
            }
            conn
        }

        fn root_db(&self, schema: &str) -> Connection {
            Self::create_db(&self.root, schema)
        }

        fn profile_db(&self, name: &str, schema: &str) -> Connection {
            Self::create_db(&self.root.join(PROFILES_DIR).join(name), schema)
        }
    }

    impl Drop for HermesHome {
        fn drop(&mut self) {
            match self.original.take() {
                Some(value) => std::env::set_var(HERMES_HOME_ENV, value),
                None => std::env::remove_var(HERMES_HOME_ENV),
            }
            match self.original_test_home.take() {
                Some(value) => std::env::set_var("CCHV_TEST_HOME", value),
                None => std::env::remove_var("CCHV_TEST_HOME"),
            }
        }
    }

    fn insert_session(conn: &Connection, id: &str, source: &str, cwd: Option<&str>) {
        conn.execute(
            "INSERT INTO sessions (id, source, model, started_at, cwd) \
             VALUES (?1, ?2, 'anthropic/claude-sonnet-4.6', 1788599956.25, ?3)",
            rusqlite::params![id, source, cwd],
        )
        .unwrap();
    }

    fn insert_legacy_session(conn: &Connection, id: &str, source: &str) {
        conn.execute(
            "INSERT INTO sessions (id, source, model, started_at) \
             VALUES (?1, ?2, 'hermes-3', 1788599956.0)",
            rusqlite::params![id, source],
        )
        .unwrap();
    }

    /// Insert a message row; `extra` is a list of (column, value) pairs for the
    /// optional columns a test cares about.
    fn insert_message(
        conn: &Connection,
        session: &str,
        role: &str,
        content: Option<&str>,
        timestamp: f64,
        extra: &[(&str, rusqlite::types::Value)],
    ) -> i64 {
        let mut columns = vec!["session_id", "role", "content", "timestamp"];
        let mut values: Vec<rusqlite::types::Value> = vec![
            session.to_string().into(),
            role.to_string().into(),
            content.map(str::to_string).into(),
            timestamp.into(),
        ];
        for (column, value) in extra {
            columns.push(column);
            values.push(value.clone());
        }
        let placeholders = (1..=columns.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        conn.execute(
            &format!(
                "INSERT INTO messages ({}) VALUES ({placeholders})",
                columns.join(", ")
            ),
            rusqlite::params_from_iter(values),
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn text(value: &str) -> rusqlite::types::Value {
        value.to_string().into()
    }

    fn blocks(message: &ClaudeMessage) -> &Vec<Value> {
        message
            .content
            .as_ref()
            .and_then(Value::as_array)
            .expect("content blocks")
    }

    /// A two-turn coding session in `/work/app`: user prompt, assistant tool
    /// call (with reasoning), tool result, final assistant answer.
    fn seed_tool_session(conn: &Connection) {
        insert_session(conn, "s-tools", "cli", Some("/work/app"));
        insert_message(
            conn,
            "s-tools",
            "user",
            Some("list the files please"),
            1788599957.0,
            &[],
        );
        insert_message(
            conn,
            "s-tools",
            "assistant",
            Some(""),
            1788599958.0,
            &[
                (
                    "tool_calls",
                    text(
                        r#"[{"id":"call_1","call_id":"call_1","type":"function","function":{"name":"terminal","arguments":"{\"command\":\"ls\"}"}}]"#,
                    ),
                ),
                ("finish_reason", text("tool_calls")),
                ("reasoning_content", text("I should run ls")),
            ],
        );
        insert_message(
            conn,
            "s-tools",
            "tool",
            Some(r#"{"output":"main.rs","exit_code":0}"#),
            1788599959.0,
            &[
                ("tool_call_id", text("call_1")),
                ("tool_name", text("terminal")),
            ],
        );
        insert_message(
            conn,
            "s-tools",
            "assistant",
            Some("There is one file: main.rs"),
            1788599960.0,
            &[("finish_reason", text("stop"))],
        );
    }

    // ---------------------------------------------------------------------------
    // Root resolution and store discovery
    // ---------------------------------------------------------------------------

    #[test]
    fn hermes_home_overrides_the_root_and_drives_detection() {
        let home = HermesHome::new();
        // No state.db yet: nothing to detect, nothing to scan.
        assert!(detect().is_none());
        assert!(scan_projects().unwrap().is_empty());

        home.root_db(MODERN_SCHEMA);
        let info = detect().expect("detect with HERMES_HOME set");
        assert_eq!(info.id, "hermes");
        assert_eq!(info.display_name, "Hermes Agent");
        assert!(info.is_available);
        assert_eq!(PathBuf::from(info.base_path), home.root);
        assert_eq!(get_base_path().map(PathBuf::from), Some(home.root.clone()));
    }

    #[test]
    fn default_root_follows_the_platform_convention() {
        let original_home = std::env::var_os(HERMES_HOME_ENV);
        let original_test_home = std::env::var_os("CCHV_TEST_HOME");
        let temp = tempfile::TempDir::new().unwrap();
        std::env::remove_var(HERMES_HOME_ENV);
        std::env::set_var("CCHV_TEST_HOME", temp.path());

        let root = hermes_root();

        match original_home {
            Some(value) => std::env::set_var(HERMES_HOME_ENV, value),
            None => std::env::remove_var(HERMES_HOME_ENV),
        }
        match original_test_home {
            Some(value) => std::env::set_var("CCHV_TEST_HOME", value),
            None => std::env::remove_var("CCHV_TEST_HOME"),
        }

        let expected = if cfg!(windows) {
            temp.path().join("AppData").join("Local").join("hermes")
        } else {
            temp.path().join(".hermes")
        };
        assert_eq!(root, Some(expected));
    }

    #[test]
    fn named_profiles_are_enumerated_as_separate_stores() {
        let home = HermesHome::new();
        let root = home.root_db(MODERN_SCHEMA);
        insert_session(&root, "s-root", "cli", Some("/work/app"));
        insert_message(&root, "s-root", "user", Some("root hello"), 1.0, &[]);

        let coder = home.profile_db("coder", MODERN_SCHEMA);
        insert_session(&coder, "s-coder", "cli", Some("/work/app"));
        insert_message(&coder, "s-coder", "user", Some("coder hello"), 2.0, &[]);

        // A profile directory without a state.db and a stray file are ignored.
        std::fs::create_dir_all(home.root.join(PROFILES_DIR).join("empty")).unwrap();
        std::fs::write(home.root.join(PROFILES_DIR).join("notes.txt"), "x").unwrap();

        let stores = discover_stores(&ScanReport::default());
        let keys: Vec<_> = stores.iter().map(|s| s.key.as_str()).collect();
        assert_eq!(keys, vec!["default", "profile.coder"]);

        let projects = scan_projects().unwrap();
        assert_eq!(
            projects.len(),
            4,
            "each store contributes its profile row, its Agent Project and unfiled rows as needed"
        );
        let root_project = projects
            .iter()
            .find(|p| p.path == "hermes://default::proj:p_app")
            .expect("root store Agent Project");
        let coder_project = projects
            .iter()
            .find(|p| p.path == "hermes://profile.coder::proj:p_app")
            .expect("profile store Agent Project");
        assert_eq!(root_project.name, "app");
        assert_eq!(coder_project.name, "app");
        assert_eq!(coder_project.actual_path, coder_project.path);
        assert_eq!(coder_project.provider.as_deref(), Some("hermes"));
        assert_eq!(coder_project.storage_type.as_deref(), Some("sqlite"));

        let sessions = load_sessions(&coder_project.path, false).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].actual_session_id, "s-coder");
        let messages = load_messages(&sessions[0].file_path).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(blocks(&messages[0])[0]["text"], "coder hello");
    }

    #[test]
    fn unsafe_store_keys_are_rejected() {
        let _home = HermesHome::new();
        assert!(parse_session_path("hermes://profile.../x::dir:/a#s").is_err());
        assert!(parse_session_path("hermes://profile.a/b::dir:/a#s").is_err());
        assert!(parse_session_path("hermes://elsewhere::dir:/a#s").is_err());
        assert!(parse_session_path("hermes://default::dir:/a").is_err());
        assert!(load_sessions("hermes://profile..::dir:/a", false).is_err());
    }

    #[test]
    fn session_path_round_trips_including_windows_paths() {
        let project = project_path("default", &Group::Dir(r"C:\work\my#app".to_string()));
        let session = format!("{project}{SESSION_SEP}20260101_120000_abcd");
        let parsed = parse_session_path(&session).unwrap();
        assert_eq!(parsed.store, "default");
        assert_eq!(parsed.group, Group::Dir(r"C:\work\my#app".to_string()));
        assert_eq!(parsed.session_id, "20260101_120000_abcd");

        let legacy = "hermes://profile.coder::source:telegram";
        let (store, group) = parse_project_path(legacy).unwrap();
        assert_eq!(store, "profile.coder");
        assert_eq!(
            group,
            Group::Profile,
            "old buckets resolve to the profile row"
        );
        assert_eq!(project_name(legacy), "coder");

        let profile = project_path("profile.coder", &Group::Profile);
        assert_eq!(profile, "hermes://profile.coder::all");
        assert_eq!(project_name(&profile), "coder");
        // A `#` inside the folder name survives both directions.
        assert_eq!(project_name(&project), "my#app");
        assert_eq!(project_name_for_session(&session), "my#app");
    }

    // ---------------------------------------------------------------------------
    // Project grouping
    // ---------------------------------------------------------------------------

    #[test]
    fn projects_are_one_profile_row_plus_genuine_work_folders() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        insert_session(&conn, "s-cwd", "cli", Some("/work/app"));
        // Blank cwd falls back to the repo root, which merges with /work/app.
        insert_session(&conn, "s-repo", "cli", Some("  "));
        conn.execute(
            "UPDATE sessions SET git_repo_root = '/work/app' WHERE id = 's-repo'",
            [],
        )
        .unwrap();
        // Transports with no workspace stay on the profile row.
        insert_session(&conn, "s-tg", "telegram", None);
        insert_session(&conn, "s-cron", "cron", None);
        // Incidental directories (the user's home, temp, the Hermes root)
        // stay on the profile row too.
        let user_home = std::env::var_os("CCHV_TEST_HOME").unwrap();
        insert_session(
            &conn,
            "s-home",
            "api_server",
            Some(&user_home.to_string_lossy()),
        );
        insert_session(&conn, "s-tmp", "api_server", Some("/tmp/wikitask"));
        insert_session(&conn, "s-scratch", "api_server", Some("/tmp/scratch/sweep"));
        // Sessions without any visible messages are not listed.
        insert_session(&conn, "s-empty", "cli", Some("/work/other"));
        for (i, id) in [
            "s-cwd",
            "s-repo",
            "s-tg",
            "s-cron",
            "s-home",
            "s-tmp",
            "s-scratch",
        ]
        .iter()
        .enumerate()
        {
            insert_message(&conn, id, "user", Some("hi"), 10.0 + i as f64, &[]);
        }

        let projects = scan_projects().unwrap();
        let mut names: Vec<_> = projects.iter().map(|p| p.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["Unfiled", "app", "default"]);

        let app = projects.iter().find(|p| p.name == "app").unwrap();
        assert_eq!(app.path, "hermes://default::proj:p_app");
        assert_eq!(app.session_count, 2);
        assert_eq!(app.message_count, 2);
        assert_eq!(app.actual_path, app.path);
        let sessions = load_sessions(&app.path, false).unwrap();
        let mut ids: Vec<_> = sessions
            .iter()
            .map(|s| s.actual_session_id.as_str())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, vec!["s-cwd", "s-repo"]);

        let profile = projects.iter().find(|p| p.name == "default").unwrap();
        assert_eq!(profile.path, "hermes://default::all");
        assert_eq!(
            profile.session_count, 7,
            "the profile row summarises its children"
        );
        // The profile row keeps its own URI as the folder so the tree never
        // merges it with a real directory of the same name.
        assert_eq!(profile.actual_path, profile.path);
        assert!(load_sessions(&profile.path, false).unwrap().is_empty());
        let unfiled = projects.iter().find(|p| p.name == "Unfiled").unwrap();
        assert_eq!(unfiled.path, "hermes://default::unfiled");
        let sessions = load_sessions(&unfiled.path, false).unwrap();
        let mut sources: Vec<_> = sessions
            .iter()
            .map(|s| (s.actual_session_id.as_str(), s.entrypoint.as_deref()))
            .collect();
        sources.sort_unstable();
        assert_eq!(
            sources,
            vec![
                ("s-cron", Some("cron")),
                ("s-home", Some("api_server")),
                ("s-scratch", Some("api_server")),
                ("s-tg", Some("telegram")),
                ("s-tmp", Some("api_server")),
            ]
        );
    }

    #[test]
    fn subagent_runs_fold_under_their_parent_session() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        insert_session(&conn, "parent", "api_server", Some("/work/app"));
        insert_session(&conn, "child-1", "subagent", Some("/work/app"));
        conn.execute(
            "UPDATE sessions SET parent_session_id = 'parent', \
             title = 'Subagent: build the thing' WHERE id = 'child-1'",
            [],
        )
        .unwrap();
        insert_session(&conn, "child-2", "subagent", Some("/work/app"));
        conn.execute(
            "UPDATE sessions SET parent_session_id = 'parent' WHERE id = 'child-2'",
            [],
        )
        .unwrap();
        // A continued api_server session also carries a parent id: it is a
        // session of its own, not a subagent run.
        insert_session(&conn, "continued", "api_server", Some("/work/app"));
        conn.execute(
            "UPDATE sessions SET parent_session_id = 'parent' WHERE id = 'continued'",
            [],
        )
        .unwrap();
        // An orphaned run (parent deleted) stays listed rather than vanishing.
        insert_session(&conn, "orphan", "subagent", None);
        conn.execute(
            "UPDATE sessions SET parent_session_id = 'gone' WHERE id = 'orphan'",
            [],
        )
        .unwrap();
        for (i, (id, text)) in [
            ("parent", "hello"),
            ("child-1", "subagent prompt"),
            ("child-2", "hello"),
            ("continued", "hello"),
            ("orphan", "hello"),
        ]
        .iter()
        .enumerate()
        {
            insert_message(&conn, id, "user", Some(text), 20.0 + i as f64, &[]);
        }

        let projects = scan_projects().unwrap();
        let app = projects.iter().find(|p| p.name == "app").unwrap();
        assert_eq!(
            app.session_count, 2,
            "subagent runs are not sessions of the project; the continued session is"
        );
        assert_eq!(app.message_count, 2);
        let unfiled = projects.iter().find(|p| p.name == "Unfiled").unwrap();
        assert_eq!(
            unfiled.session_count, 1,
            "only the orphaned run is a plain top-level session"
        );
        let unfiled_sessions = load_sessions(&unfiled.path, false).unwrap();
        assert_eq!(unfiled_sessions[0].actual_session_id, "orphan");

        let sessions = load_sessions(&app.path, false).unwrap();
        let ids: Vec<_> = sessions
            .iter()
            .map(|s| s.actual_session_id.as_str())
            .collect();
        assert!(ids.contains(&"parent") && ids.contains(&"continued"));
        assert!(!ids.contains(&"child-1") && !ids.contains(&"child-2"));
        let parent = sessions
            .iter()
            .find(|s| s.actual_session_id == "parent")
            .unwrap();
        let children = load_child_sessions(&parent.file_path).unwrap();
        assert_eq!(children.len(), 2, "only source=subagent runs are children");
        assert_eq!(children[0].id, "child-1");
        assert_eq!(children[0].title, "Subagent: build the thing");
        assert_eq!(children[0].message_count, 1);
        assert_eq!(children[1].id, "child-2");
        assert_eq!(children[1].title, "hello", "no title: first user message");

        // The child's own session path still reads its transcript, and a leaf
        // has no children of its own.
        let child_path = format!("{}#child-1", app.path);
        assert_eq!(load_messages(&child_path).unwrap().len(), 1);
        assert!(load_child_sessions(&child_path).unwrap().is_empty());

        // The orphan kept its place in the list as a plain session.
        let orphan_sessions = load_sessions(&unfiled.path, false).unwrap();
        assert_eq!(orphan_sessions.len(), 1);
        assert_eq!(orphan_sessions[0].actual_session_id, "orphan");
        assert_eq!(orphan_sessions[0].entrypoint.as_deref(), Some("subagent"));
    }

    #[test]
    fn incidental_directories_are_not_projects() {
        let home = Path::new("/home/tester");
        let hermes = Path::new("/home/tester/.hermes");
        let dir = |raw: &str| project_dir_in(raw, Some(home), Some(hermes));

        // Real workspaces, with or without a trailing slash.
        assert_eq!(dir("/work/app").as_deref(), Some("/work/app"));
        assert_eq!(dir("  /work/app/ ").as_deref(), Some("/work/app"));
        assert_eq!(
            dir("/home/tester/work/audit-1").as_deref(),
            Some("/home/tester/work/audit-1")
        );
        assert_eq!(
            dir("/home/tester/.hermes/profiles/jarvis/home/my-project").as_deref(),
            Some("/home/tester/.hermes/profiles/jarvis/home/my-project")
        );

        // Incidental: home, ancestors of home, temp, Hermes scaffolding.
        assert_eq!(dir("/home/tester"), None);
        assert_eq!(dir("/home"), None);
        assert_eq!(dir("/"), None);
        assert_eq!(dir("/tmp"), None);
        assert_eq!(dir("/tmp/wikitask"), None);
        assert_eq!(dir("/home/tester/.hermes"), None);
        assert_eq!(dir("/home/tester/.hermes/profiles"), None);
        assert_eq!(
            dir("/home/tester/.hermes/profiles/jarvis/cache/scratch/sweep"),
            None
        );
        assert_eq!(
            dir("/home/tester/.hermes/kanban/workspaces/t_8fdb005f"),
            None
        );
        assert_eq!(dir("/home/tester/.hermes/profiles/jarvis/home"), None);
        assert_eq!(dir("relative/work"), None);
        assert_eq!(dir(""), None);
        assert_eq!(dir("   "), None);
    }

    // ---------------------------------------------------------------------------
    // Message mapping
    // ---------------------------------------------------------------------------

    #[test]
    fn inactive_compaction_rows_are_skipped() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        insert_session(&conn, "s-compact", "cli", Some("/work/app"));
        // Pre-compaction generation, archived by in-place compaction.
        insert_message(
            &conn,
            "s-compact",
            "user",
            Some("archived zebra question"),
            1.0,
            &[("active", 0.into()), ("compacted", 1.into())],
        );
        insert_message(
            &conn,
            "s-compact",
            "assistant",
            Some("archived answer"),
            2.0,
            &[("active", 0.into()), ("compacted", 1.into())],
        );
        // Retained context re-inserted as the live generation.
        insert_message(
            &conn,
            "s-compact",
            "user",
            Some("[summary of earlier turns]"),
            1.0,
            &[],
        );
        insert_message(
            &conn,
            "s-compact",
            "assistant",
            Some("live answer"),
            3.0,
            &[],
        );

        let messages = load_messages("hermes://default::proj:p_app#s-compact").unwrap();
        let texts: Vec<_> = messages
            .iter()
            .map(|m| blocks(m)[0]["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(texts, vec!["[summary of earlier turns]", "live answer"]);

        let sessions = load_sessions("hermes://default::proj:p_app", false).unwrap();
        assert_eq!(sessions[0].message_count, 2);
        assert_eq!(scan_projects().unwrap()[0].message_count, 2);
        assert!(search("zebra", 10).unwrap().is_empty());
    }

    #[test]
    fn hidden_scaffolding_rows_are_skipped() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        insert_session(&conn, "s-1", "cli", Some("/work/app"));
        insert_message(&conn, "s-1", "user", Some("visible"), 1.0, &[]);
        insert_message(
            &conn,
            "s-1",
            "user",
            Some("model-only scaffolding"),
            2.0,
            &[("display_kind", text("hidden"))],
        );
        insert_message(
            &conn,
            "s-1",
            "user",
            Some("steer note"),
            3.0,
            &[("display_kind", text("steer"))],
        );

        let messages = load_messages("hermes://default::proj:p_app#s-1").unwrap();
        let texts: Vec<_> = messages
            .iter()
            .map(|m| blocks(m)[0]["text"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(texts, vec!["visible", "steer note"]);
    }

    #[test]
    fn tool_calls_pair_with_tool_results() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        seed_tool_session(&conn);

        let sessions = load_sessions("hermes://default::proj:p_app", false).unwrap();
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert!(session.has_tool_use);
        assert_eq!(session.summary.as_deref(), Some("list the files please"));
        assert_eq!(session.provider.as_deref(), Some("hermes"));

        let messages = load_messages(&session.file_path).unwrap();
        assert_eq!(messages.len(), 4);
        assert!(messages
            .iter()
            .all(|m| m.provider.as_deref() == Some("hermes") && m.session_id == "s-tools"));

        let call = &messages[1];
        assert_eq!(call.message_type, "assistant");
        assert_eq!(call.model.as_deref(), Some("anthropic/claude-sonnet-4.6"));
        assert_eq!(call.stop_reason.as_deref(), Some("tool_use"));
        let call_blocks = blocks(call);
        assert_eq!(call_blocks[0]["type"], "thinking");
        assert_eq!(call_blocks[0]["thinking"], "I should run ls");
        let tool_use = call_blocks
            .iter()
            .find(|b| b["type"] == "tool_use")
            .expect("tool_use block");
        assert_eq!(tool_use["id"], "call_1");
        assert_eq!(tool_use["name"], "terminal");
        // Stringified OpenAI arguments are parsed back into an object.
        assert_eq!(tool_use["input"]["command"], "ls");

        let result = &messages[2];
        assert_eq!(result.message_type, "user");
        assert_eq!(result.role.as_deref(), Some("user"));
        let result_block = &blocks(result)[0];
        assert_eq!(result_block["type"], "tool_result");
        assert_eq!(result_block["tool_use_id"], "call_1");
        assert_eq!(
            result_block["content"],
            r#"{"output":"main.rs","exit_code":0}"#
        );

        let answer = &messages[3];
        assert_eq!(answer.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(blocks(answer)[0]["text"], "There is one file: main.rs");
    }

    #[test]
    fn reasoning_columns_map_to_thinking_blocks() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        insert_session(&conn, "s-r", "cli", Some("/work/app"));
        // `reasoning` and `reasoning_content` usually carry the same text; it
        // must be rendered once.
        insert_message(
            &conn,
            "s-r",
            "assistant",
            Some("answer one"),
            1.0,
            &[
                ("reasoning", text("same thought")),
                ("reasoning_content", text("same thought")),
            ],
        );
        // Only structured details (OpenRouter / Anthropic style) are present.
        insert_message(
            &conn,
            "s-r",
            "assistant",
            Some("answer two"),
            2.0,
            &[(
                "reasoning_details",
                text(
                    r#"[{"type":"reasoning.text","text":"step A"},{"type":"thinking","thinking":"step B","signature":"sig"},{"type":"reasoning.encrypted","data":"opaque"}]"#,
                ),
            )],
        );
        // A reasoning-only clean stop keeps its text out of `content`.
        insert_message(
            &conn,
            "s-r",
            "assistant",
            None,
            3.0,
            &[("reasoning", text("only thinking"))],
        );

        let messages = load_messages("hermes://default::proj:p_app#s-r").unwrap();
        assert_eq!(messages.len(), 3);

        let first = blocks(&messages[0]);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0]["type"], "thinking");
        assert_eq!(first[0]["thinking"], "same thought");
        assert_eq!(first[1]["text"], "answer one");

        let second = blocks(&messages[1]);
        assert_eq!(second[0]["type"], "thinking");
        assert_eq!(second[0]["thinking"], "step A\n\nstep B");

        let third = blocks(&messages[2]);
        assert_eq!(third.len(), 1);
        assert_eq!(third[0]["thinking"], "only thinking");
    }

    #[test]
    fn legacy_schema_without_optional_columns_still_loads() {
        let home = HermesHome::new();
        let conn = home.root_db(LEGACY_SCHEMA);
        insert_legacy_session(&conn, "s-old", "cli");
        insert_message(&conn, "s-old", "user", Some("old question"), 1.0, &[]);
        insert_message(
            &conn,
            "s-old",
            "assistant",
            Some("old answer"),
            2.0,
            &[("token_count", 42.into())],
        );

        // No cwd or project_id column: everything lands in Unfiled; the profile
        // container row exists beside it.
        let projects = scan_projects().unwrap();
        assert_eq!(
            projects.len(),
            3,
            "profile row, the seeded Agent Project, and Unfiled"
        );
        assert!(projects.iter().any(|p| p.name == "default"));
        let unfiled = projects.iter().find(|p| p.name == "Unfiled").unwrap();

        let sessions = load_sessions(&unfiled.path, false).unwrap();
        assert_eq!(sessions.len(), 1);
        // No title column: the first user message is the summary.
        assert_eq!(sessions[0].summary.as_deref(), Some("old question"));

        let messages = load_messages(&sessions[0].file_path).unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].model.as_deref(), Some("hermes-3"));
        // Session totals are zero, so the per-message count is the usage.
        let usage = messages[1].usage.as_ref().expect("per-message usage");
        assert_eq!(usage.output_tokens, Some(42));

        let hits = search("old ANSWER", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].project_name.as_deref(), Some("Unfiled"));
    }

    #[test]
    fn session_totals_and_cost_attach_to_the_last_assistant_message() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        seed_tool_session(&conn);
        conn.execute(
            "UPDATE sessions SET input_tokens = 1200, output_tokens = 300, \
             cache_read_tokens = 5000, cache_write_tokens = 700, reasoning_tokens = 40, \
             estimated_cost_usd = 0.25, actual_cost_usd = 0.2, title = 'List files' \
             WHERE id = 's-tools'",
            [],
        )
        .unwrap();
        // Per-message counts are ignored when session totals exist, so the
        // session is never counted twice.
        conn.execute(
            "UPDATE messages SET token_count = 999 WHERE role = 'assistant'",
            [],
        )
        .unwrap();

        let sessions = load_sessions("hermes://default::proj:p_app", false).unwrap();
        assert_eq!(sessions[0].summary.as_deref(), Some("List files"));

        let messages = load_messages("hermes://default::proj:p_app#s-tools").unwrap();
        let with_usage: Vec<_> = messages.iter().filter(|m| m.usage.is_some()).collect();
        assert_eq!(with_usage.len(), 1);
        let last = with_usage[0];
        assert_eq!(last.uuid, messages[3].uuid);
        let usage = last.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(1200));
        assert_eq!(usage.output_tokens, Some(300));
        assert_eq!(usage.cache_read_input_tokens, Some(5000));
        assert_eq!(usage.cache_creation_input_tokens, Some(700));
        assert_eq!(usage.reasoning_tokens, Some(40));
        // The billed cost wins over the estimate.
        assert_eq!(last.cost_usd, Some(0.2));
    }

    #[test]
    fn a_cost_only_session_keeps_its_cost() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        seed_tool_session(&conn);
        // No token totals (all default 0), but Hermes recorded a cost.
        conn.execute(
            "UPDATE sessions SET estimated_cost_usd = 0.05 WHERE id = 's-tools'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET token_count = 42 WHERE role = 'assistant'",
            [],
        )
        .unwrap();

        let messages = load_messages("hermes://default::proj:p_app#s-tools").unwrap();
        let costed: Vec<_> = messages.iter().filter(|m| m.cost_usd.is_some()).collect();
        assert_eq!(costed.len(), 1);
        assert_eq!(costed[0].uuid, messages[3].uuid);
        assert_eq!(costed[0].cost_usd, Some(0.05));
        // Without totals, each assistant row keeps its own count.
        assert_eq!(
            costed[0].usage.as_ref().and_then(|u| u.output_tokens),
            Some(42)
        );
    }

    #[tokio::test]
    async fn session_token_stats_use_the_session_totals() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        seed_tool_session(&conn);
        conn.execute(
            "UPDATE sessions SET input_tokens = 1200, output_tokens = 300 WHERE id = 's-tools'",
            [],
        )
        .unwrap();

        let stats = crate::commands::stats::get_session_token_stats(
            "hermes://default::proj:p_app#s-tools".to_string(),
            None,
            None,
            Some("billing_total".to_string()),
        )
        .await
        .expect("session stats");
        assert_eq!(stats.total_input_tokens, 1200);
        assert_eq!(stats.total_output_tokens, 300);
        assert_eq!(stats.project_name, "app");
    }

    #[test]
    fn timestamps_are_epoch_seconds() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        insert_session(&conn, "s-t", "cli", Some("/work/app"));
        insert_message(&conn, "s-t", "user", Some("hi"), 1788599957.5, &[]);

        let messages = load_messages("hermes://default::proj:p_app#s-t").unwrap();
        assert_eq!(messages[0].timestamp, "2026-09-05T09:19:17.500Z");
        let sessions = load_sessions("hermes://default::proj:p_app", false).unwrap();
        assert_eq!(sessions[0].first_message_time, "2026-09-05T09:19:16.250Z");
        assert_eq!(sessions[0].last_message_time, "2026-09-05T09:19:17.500Z");
    }

    #[test]
    fn search_prefilters_and_scans_non_ascii() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        seed_tool_session(&conn);
        insert_session(&conn, "s-cjk", "telegram", None);
        insert_message(&conn, "s-cjk", "user", Some("查看登录问题"), 5.0, &[]);

        let hits = search("MAIN.RS", 10).unwrap();
        assert!(!hits.is_empty());
        assert!(hits
            .iter()
            .all(|m| m.project_name.as_deref() == Some("app") && m.session_id == "s-tools"));

        let hits = search("登录", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].project_name.as_deref(), Some("Unfiled"));

        // LIKE wildcards are literal, and the limit is honoured.
        assert!(search("%", 10).unwrap().is_empty());
        assert_eq!(search("s", 1).unwrap().len(), 1);
    }

    /// #672: hits carry the scanned project's path, so two workspaces whose
    /// leaf is `app` (and a source bucket) stay apart in search.
    #[test]
    fn search_hits_carry_scanned_project_path() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        // Two Agent Projects with identical leaf names stay apart: hits carry
        // the scanned project path, not a bare display name.
        seed_agent_project(
            &home.root,
            "p_ca",
            "client-a-app",
            "Client A app",
            &["/work/client-a/app"],
        );
        seed_agent_project(
            &home.root,
            "p_cb",
            "client-b-app",
            "Client B app",
            &["/work/client-b/app"],
        );
        insert_session(&conn, "s-a", "cli", Some("/work/client-a/app"));
        insert_session(&conn, "s-b", "cli", Some("/work/client-b/app"));
        insert_session(&conn, "s-tg", "telegram", None);
        for id in ["s-a", "s-b", "s-tg"] {
            insert_message(&conn, id, "user", Some("needle"), 10.0, &[]);
        }

        let projects = scan_projects().unwrap();
        let hits = search("needle", 10).unwrap();
        assert_eq!(hits.len(), 3);
        for project in projects
            .iter()
            .filter(|p| p.session_count > 0 && !p.path.ends_with("::all"))
        {
            let sessions = load_sessions(&project.path, false).unwrap();
            assert!(!sessions.is_empty());
            for session in &sessions {
                let hit = hits
                    .iter()
                    .find(|m| m.session_id == session.actual_session_id)
                    .unwrap();
                assert_eq!(hit.project_path.as_deref(), Some(project.path.as_str()));
            }
        }
        let app_paths: HashSet<_> = projects
            .iter()
            .filter(|p| p.name.starts_with("Client"))
            .map(|p| p.path.as_str())
            .collect();
        assert_eq!(app_paths.len(), 2);
    }

    #[test]
    fn search_finds_values_only_the_conversion_adds() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        seed_tool_session(&conn);

        // No column holds the block type tag; the converted block does.
        let hits = search("TOOL_RESULT", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(blocks(&hits[0])[0]["type"], "tool_result");
        assert!(like_prefilter_pattern("tool_res").is_none());
        assert!(like_prefilter_pattern("main.rs").is_some());

        // A tool result's `tool_use_id` comes from `tool_call_id`.
        let hits = search("call_1", 10).unwrap();
        assert_eq!(hits.len(), 2, "the call and its result");
    }

    #[test]
    fn the_reporting_scan_records_a_store_it_cannot_read() {
        let home = HermesHome::new();
        let coder = home.profile_db("coder", MODERN_SCHEMA);
        seed_tool_session(&coder);
        drop(coder);
        std::fs::write(home.root.join(DB_FILE), "not a database").unwrap();

        // The plain scan skips the broken root store and keeps the profile
        // (its container row plus its Agent Project).
        let projects = scan_projects().unwrap();
        assert_eq!(projects.len(), 2);

        let report = ScanReport::default();
        let projects = scan_projects_reporting(&report).unwrap();
        assert_eq!(projects.len(), 2);
        let unread = report.into_unread();
        assert_eq!(unread.len(), 1);
        assert!(unread[0].contains(DB_FILE), "{unread:?}");

        let report = ScanReport::default();
        let sessions =
            load_sessions_reporting("hermes://profile.coder::proj:p_app", &report).unwrap();
        assert_eq!(sessions.len(), 1);
        assert!(report.is_empty());
    }

    #[test]
    fn missing_store_is_tolerated() {
        let _home = HermesHome::new();
        assert!(scan_projects().unwrap().is_empty());
        assert!(load_sessions("hermes://default::dir:/a", false)
            .unwrap()
            .is_empty());
        assert!(search("anything", 10).unwrap().is_empty());
        assert!(load_messages("hermes://default::dir:/a#s").is_err());
    }

    #[test]
    fn provider_opens_the_store_read_only() {
        let home = HermesHome::new();
        let seeded = home.root_db(MODERN_SCHEMA);
        drop(seeded);
        let conn = open_db(&home.root.join(DB_FILE)).unwrap();
        let write = conn.execute(
            "INSERT INTO sessions (id, source, started_at) VALUES ('x', 'cli', 1)",
            [],
        );
        assert!(write.is_err(), "a Hermes store must never be written");
    }

    #[test]
    fn agent_project_stamp_wins_then_folder_fallback_then_unfiled() {
        let home = HermesHome::new();
        let conn = home.root_db(MODERN_SCHEMA);
        // A second Agent Project owning /work/app.
        seed_agent_project(&home.root, "p_fin", "finance", "Finance", &["/work/app"]);
        // Stamped session: its Agent Project wins over its cwd.
        insert_session(&conn, "s-stamped", "api_server", None);
        conn.execute(
            "UPDATE sessions SET project_id = 'p_fin' WHERE id = 's-stamped'",
            [],
        )
        .unwrap();
        // Unstamped session in a project folder: folder fallback resolves it.
        insert_session(&conn, "s-folder", "cron", Some("/work/app/sub"));
        // Unstamped with no matching folder: Unfiled.
        insert_session(&conn, "s-loose", "discord", None);
        for (i, id) in ["s-stamped", "s-folder", "s-loose"].iter().enumerate() {
            insert_message(&conn, id, "user", Some("hi"), 30.0 + i as f64, &[]);
        }

        let projects = scan_projects().unwrap();
        assert!(
            projects.iter().all(|p| !p.path.contains("::dir:")),
            "legacy folder rows are retired"
        );
        let finance = projects
            .iter()
            .find(|p| p.path == "hermes://default::proj:p_fin")
            .expect("Agent Project row");
        assert_eq!(finance.name, "Finance");
        assert_eq!(finance.session_count, 2, "stamped + folder fallback");
        let ids: Vec<_> = load_sessions(&finance.path, false)
            .unwrap()
            .into_iter()
            .map(|s| s.actual_session_id)
            .collect();
        assert!(ids.contains(&"s-stamped".to_string()) && ids.contains(&"s-folder".to_string()));

        let unfiled = projects.iter().find(|p| p.name == "Unfiled").unwrap();
        assert_eq!(unfiled.session_count, 1);
        assert_eq!(
            load_sessions(&unfiled.path, false).unwrap()[0].actual_session_id,
            "s-loose"
        );

        let profile = projects
            .iter()
            .find(|p| p.path == "hermes://default::all")
            .unwrap();
        assert_eq!(profile.session_count, 3);
        assert!(load_sessions(&profile.path, false).unwrap().is_empty());
    }
}
