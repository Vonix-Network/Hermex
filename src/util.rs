//! Substrate utilities shared by every port module.
//!
//! Pure logic only: every function that depends on the environment, the clock, `/proc`
//! or DNS takes the value through an injected closure or an explicit argument. The
//! modules mirror the pinned v1.0.3 oracle:
//!
//! * [`paths`] — `hermes_constants` home/root/profile layout, env expansion and XDG rules.
//! * [`scope`] — `hermes_scope` identity, session/turn composition and foreign-scope refusal.
//! * [`clock`] — `hermes_time` timezone resolution, ISO-8601 output and DST-safe boundaries.
//! * [`text`] — `utils.text` ANSI/control hygiene plus display width and truncation.
//! * [`atomic`] — `utils.atomic_rename` temp-file-fsync-rename publishing.
//! * [`path_safety`] — `utils.path_safety` traversal, symlink and Windows-form refusal.
//! * [`url_safety`] — `utils.url_safety` scheme/userinfo/metadata/private-address policy.
//! * [`dirs`] — `hermes_dir_acl` owner-only directory creation and repair.
//! * [`process`] — boot-id + `/proc/<pid>/stat` start-time fingerprinting.
//! * [`dotenv`] — `hermes_cli.dotenv_parser` quoting, escapes and `${VAR:-default}`.
//! * [`redact`] — `agent.redact` log-bound secret shapes and registered values.
//! * [`logging`] — `hermes_logging` level routing, profile-zone timestamps and sinks.
//! * [`yaml`] — `hermes_yaml` duplicate refusal, merge keys, expansion and 1.1 accessors.

// ---------------------------------------------------------------------------
// paths — L1-01
// ---------------------------------------------------------------------------

/// Resolved Hermes directory layout for one profile.
pub mod paths {
    use std::path::{Component, Path, PathBuf};

    /// Path-resolution failures. Every message is caller-facing.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum PathError {
        Empty(&'static str),
        Relative(&'static str, PathBuf),
        RelativeUserHome(PathBuf),
        UndefinedVariable(String),
        ProfileName(String),
    }

    impl std::fmt::Display for PathError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                PathError::Empty(what) => write!(f, "{what} path is empty"),
                PathError::Relative(what, path) => {
                    write!(f, "{what} must be absolute, got {}", path.display())
                }
                PathError::RelativeUserHome(path) => {
                    write!(f, "user home must be absolute, got {}", path.display())
                }
                PathError::UndefinedVariable(name) => {
                    write!(f, "environment variable {name:?} is not set")
                }
                PathError::ProfileName(name) => write!(f, "invalid profile name {name:?}"),
            }
        }
    }

    impl std::error::Error for PathError {}

    /// The whole per-profile directory layout.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PathLayout {
        /// Hermes root: the home itself, or the parent of `profiles/<name>`.
        pub root: PathBuf,
        /// Active profile home.
        pub home: PathBuf,
        /// `Some(name)` when the home is `.../profiles/<name>`.
        pub profile: Option<String>,
        pub state_dir: PathBuf,
        pub cache_dir: PathBuf,
        pub scratch_dir: PathBuf,
        pub sessions_dir: PathBuf,
        pub config_path: PathBuf,
        pub env_path: PathBuf,
    }

    /// Resolve the layout from an injected environment lookup.
    ///
    /// Precedence, highest first:
    ///
    /// * home: `override_home` → `HERMEX_HOME` → `HERMES_HOME` → `<user_home>/.hermes<HERMES_DATA_DIR_SUFFIX>`.
    /// * state: `HERMES_STATE_DIR` → `XDG_STATE_HOME/hermes` → `<home>/state`.
    /// * cache: `HERMES_CACHE_DIR` → `XDG_CACHE_HOME/hermes` → `<home>/cache`.
    /// * scratch: `HERMES_SCRATCH` → `<cache>/scratch`.
    ///
    /// `HERMES_*` directory overrides must be absolute. Per the XDG spec a relative
    /// `XDG_*` value is ignored rather than promoted. `~`, `$NAME`, `${NAME}` and
    /// `%NAME%` expand against `lookup` and `user_home` only.
    pub fn resolve(
        lookup: &dyn Fn(&str) -> Option<String>,
        user_home: &Path,
        override_home: Option<&str>,
    ) -> Result<PathLayout, PathError> {
        if !user_home.is_absolute() {
            return Err(PathError::RelativeUserHome(user_home.to_path_buf()));
        }
        let explicit = override_home
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let home = match explicit {
            Some(raw) => expand(raw, lookup, user_home)?,
            None => match env_value(lookup, "HERMEX_HOME")
                .or_else(|| env_value(lookup, "HERMES_HOME"))
            {
                Some(raw) => expand(&raw, lookup, user_home)?,
                None => {
                    let suffix = lookup("HERMEX_DATA_DIR_SUFFIX")
                        .or_else(|| lookup("HERMES_DATA_DIR_SUFFIX"))
                        .unwrap_or_default();
                    if suffix.is_empty()
                        && !user_home.join(".hermex").exists()
                        && user_home.join(".hermes").is_dir()
                    {
                        user_home.join(".hermes")
                    } else {
                        user_home.join(format!(".hermex{suffix}"))
                    }
                }
            },
        };
        let home = normalize_absolute(&home, "home")?;

        let (root, profile) = split_profile_layout(&home);
        let state_dir = match override_dir(lookup, "HERMEX_STATE_DIR", user_home)?.or(override_dir(
            lookup,
            "HERMES_STATE_DIR",
            user_home,
        )?) {
            Some(dir) => dir,
            None => xdg_dir(lookup, "XDG_STATE_HOME")
                .map(|dir| {
                    if dir.join("hermex").exists() || !dir.join("hermes").exists() {
                        dir.join("hermex")
                    } else {
                        dir.join("hermes")
                    }
                })
                .unwrap_or_else(|| home.join("state")),
        };
        let cache_dir = match override_dir(lookup, "HERMEX_CACHE_DIR", user_home)?.or(override_dir(
            lookup,
            "HERMES_CACHE_DIR",
            user_home,
        )?) {
            Some(dir) => dir,
            None => xdg_dir(lookup, "XDG_CACHE_HOME")
                .map(|dir| {
                    if dir.join("hermex").exists() || !dir.join("hermes").exists() {
                        dir.join("hermex")
                    } else {
                        dir.join("hermes")
                    }
                })
                .unwrap_or_else(|| home.join("cache")),
        };
        let scratch_dir = match override_dir(lookup, "HERMEX_SCRATCH", user_home)?.or(override_dir(
            lookup,
            "HERMES_SCRATCH",
            user_home,
        )?) {
            Some(dir) => dir,
            None => cache_dir.join("scratch"),
        };

        Ok(PathLayout {
            config_path: home.join("config.yaml"),
            env_path: home.join(".env"),
            sessions_dir: home.join("sessions"),
            root,
            home,
            profile,
            state_dir,
            cache_dir,
            scratch_dir,
        })
    }

    /// The home of `name` under `root`: the root itself for the default profile,
    /// otherwise `root/profiles/<name>`.
    pub fn profile_home(root: &Path, name: &str) -> Result<PathBuf, PathError> {
        validate_profile_name(name)?;
        Ok(if name == "default" {
            root.to_path_buf()
        } else {
            root.join("profiles").join(name)
        })
    }

    /// Expand `~`, `$NAME`, `${NAME}` and `%NAME%` without touching the real process env.
    pub fn expand(
        raw: &str,
        lookup: &dyn Fn(&str) -> Option<String>,
        user_home: &Path,
    ) -> Result<PathBuf, PathError> {
        if raw.trim().is_empty() {
            return Err(PathError::Empty("home"));
        }
        let mut rest = raw.trim().to_string();
        if rest == "~" {
            rest = user_home.to_string_lossy().into_owned();
        } else if let Some(tail) = rest.strip_prefix("~/") {
            rest = format!("{}/{}", user_home.display(), tail);
        }

        let chars: Vec<char> = rest.chars().collect();
        let mut out = String::with_capacity(rest.len());
        let mut index = 0;
        while index < chars.len() {
            match chars[index] {
                '$' => {
                    if chars.get(index + 1) == Some(&'{') {
                        let close = chars[index + 2..]
                            .iter()
                            .position(|c| *c == '}')
                            .map(|pos| index + 2 + pos)
                            .ok_or_else(|| PathError::UndefinedVariable("${".into()))?;
                        let name: String = chars[index + 2..close].iter().collect();
                        let name = name.trim();
                        if name.is_empty() {
                            return Err(PathError::UndefinedVariable(String::new()));
                        }
                        let value = lookup(name)
                            .ok_or_else(|| PathError::UndefinedVariable(name.to_string()))?;
                        out.push_str(&value);
                        index = close + 1;
                    } else if chars
                        .get(index + 1)
                        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
                    {
                        let start = index + 1;
                        let mut end = start;
                        while end < chars.len()
                            && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                        {
                            end += 1;
                        }
                        let name: String = chars[start..end].iter().collect();
                        let value = lookup(&name)
                            .ok_or_else(|| PathError::UndefinedVariable(name.clone()))?;
                        out.push_str(&value);
                        index = end;
                    } else {
                        out.push('$');
                        index += 1;
                    }
                }
                '%' => {
                    let close = chars[index + 1..]
                        .iter()
                        .position(|c| *c == '%')
                        .map(|pos| index + 1 + pos);
                    match close {
                        Some(close) if close > index + 1 => {
                            let name: String = chars[index + 1..close].iter().collect();
                            let value = lookup(&name)
                                .ok_or_else(|| PathError::UndefinedVariable(name.clone()))?;
                            out.push_str(&value);
                            index = close + 1;
                        }
                        _ => {
                            out.push('%');
                            index += 1;
                        }
                    }
                }
                c => {
                    out.push(c);
                    index += 1;
                }
            }
        }
        Ok(PathBuf::from(out))
    }

    fn env_value(lookup: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
        lookup(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    }

    fn override_dir(
        lookup: &dyn Fn(&str) -> Option<String>,
        name: &'static str,
        user_home: &Path,
    ) -> Result<Option<PathBuf>, PathError> {
        match env_value(lookup, name) {
            Some(raw) => {
                let path = expand(&raw, lookup, user_home)?;
                Ok(Some(normalize_absolute(&path, name)?))
            }
            None => Ok(None),
        }
    }

    fn xdg_dir(lookup: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<PathBuf> {
        env_value(lookup, name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    /// Lexically apply `.` and `..` and require an absolute result. This never touches
    /// the filesystem, so symlinked prefixes keep their spelling.
    pub fn normalize_absolute(path: &Path, what: &'static str) -> Result<PathBuf, PathError> {
        if !path.is_absolute() {
            return Err(PathError::Relative(what, path.to_path_buf()));
        }
        let mut out = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => out.push(prefix.as_os_str()),
                Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
                Component::CurDir => {}
                Component::ParentDir => {
                    if !out.pop() {
                        return Err(PathError::Relative(what, path.to_path_buf()));
                    }
                }
                Component::Normal(part) => out.push(part),
            }
        }
        Ok(out)
    }

    fn split_profile_layout(home: &Path) -> (PathBuf, Option<String>) {
        let parent = home.parent();
        let grand = parent.and_then(Path::parent);
        let parent_name = parent.and_then(Path::file_name);
        if parent_name == Some(std::ffi::OsStr::new("profiles")) {
            if let (Some(root), Some(name)) = (grand, home.file_name().and_then(|v| v.to_str())) {
                return (root.to_path_buf(), Some(name.to_string()));
            }
        }
        (home.to_path_buf(), None)
    }

    /// Profile names become one path component: no separators, no dot components.
    pub fn validate_profile_name(name: &str) -> Result<(), PathError> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name
                .chars()
                .any(|c| c == '/' || c == '\\' || c.is_control())
        {
            return Err(PathError::ProfileName(name.to_string()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// scope — L1-02
// ---------------------------------------------------------------------------

/// Scope identity and profile/session/turn composition.
pub mod scope {
    use std::fmt;
    use std::path::{Path, PathBuf};

    pub const LOCAL_TENANT: &str = "local";
    pub const LOCAL_OWNER: &str = "local-owner";
    pub const MAX_COMPONENT_LEN: usize = 128;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ScopeError {
        Empty(&'static str),
        TooLong(&'static str),
        InvalidChar(&'static str, char),
        InvalidComponent(&'static str),
        Malformed(String),
        Positive(&'static str),
    }

    impl fmt::Display for ScopeError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                ScopeError::Empty(what) => write!(f, "{what} must be a non-empty string"),
                ScopeError::TooLong(what) => {
                    write!(f, "{what} exceeds {MAX_COMPONENT_LEN} characters")
                }
                ScopeError::InvalidChar(what, c) => {
                    write!(f, "{what} contains invalid character {c:?}")
                }
                ScopeError::InvalidComponent(what) => {
                    write!(f, "{what} must be a single path component")
                }
                ScopeError::Malformed(text) => {
                    write!(
                        f,
                        "malformed scope id {text:?}: expected tenant/agent/actor"
                    )
                }
                ScopeError::Positive(what) => write!(f, "{what} must be a positive integer"),
            }
        }
    }

    impl std::error::Error for ScopeError {}

    /// `(tenant, agent, actor)` — the value type `hermes_scope.Scope` carries.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub struct ScopeId {
        tenant: String,
        agent: String,
        actor: String,
    }

    impl ScopeId {
        pub fn new(tenant: &str, agent: &str, actor: &str) -> Result<Self, ScopeError> {
            validate_component("tenant", tenant)?;
            validate_component("agent", agent)?;
            validate_component("actor", actor)?;
            Ok(Self {
                tenant: tenant.to_string(),
                agent: agent.to_string(),
                actor: actor.to_string(),
            })
        }

        /// A local install's scope: tenant `local`, the profile name as agent,
        /// the local owner as actor.
        pub fn local(profile: &str) -> Result<Self, ScopeError> {
            Self::new(LOCAL_TENANT, profile, LOCAL_OWNER)
        }

        pub fn parse(text: &str) -> Result<Self, ScopeError> {
            let parts: Vec<&str> = text.split('/').collect();
            if parts.len() != 3 {
                return Err(ScopeError::Malformed(text.to_string()));
            }
            Self::new(parts[0], parts[1], parts[2])
        }

        pub fn tenant(&self) -> &str {
            &self.tenant
        }

        pub fn agent(&self) -> &str {
            &self.agent
        }

        pub fn actor(&self) -> &str {
            &self.actor
        }

        pub fn is_local(&self) -> bool {
            self.tenant == LOCAL_TENANT
        }

        pub fn as_id(&self) -> String {
            format!("{}/{}/{}", self.tenant, self.agent, self.actor)
        }
    }

    /// One profile's scope plus the home its state lives in.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ProfileScope {
        scope: ScopeId,
        home: PathBuf,
    }

    impl ProfileScope {
        pub fn local(home: PathBuf, profile: &str) -> Result<Self, ScopeError> {
            Ok(Self {
                scope: ScopeId::local(profile)?,
                home,
            })
        }

        pub fn scope(&self) -> &ScopeId {
            &self.scope
        }

        pub fn home(&self) -> &Path {
            &self.home
        }

        /// Re-entering the bound home keeps the bound scope (the oracle's
        /// `scope_for_profile`); any other home gets a fresh local scope.
        pub fn reuse_or_local(
            bound: Option<&ProfileScope>,
            home: &Path,
            profile: &str,
        ) -> Result<Self, ScopeError> {
            match bound {
                Some(scope) if scope.home.as_path() == home => Ok(scope.clone()),
                _ => Self::local(home.to_path_buf(), profile),
            }
        }

        pub fn session(&self, session: &str) -> Result<SessionScope, ScopeError> {
            validate_component("session", session)?;
            Ok(SessionScope {
                profile: self.clone(),
                session: session.to_string(),
            })
        }
    }

    /// A profile scope narrowed to one session.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct SessionScope {
        profile: ProfileScope,
        session: String,
    }

    impl SessionScope {
        pub fn profile(&self) -> &ProfileScope {
            &self.profile
        }

        pub fn session(&self) -> &str {
            &self.session
        }

        pub fn for_turn(&self, turn: &str, fence: Fence) -> Result<TurnScope, ScopeError> {
            validate_component("turn", turn)?;
            Ok(TurnScope {
                session: self.clone(),
                turn: turn.to_string(),
                fence,
            })
        }
    }

    /// The lease a turn runs under.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Fence {
        pub epoch: u64,
        pub generation: u64,
    }

    impl Fence {
        pub fn new(epoch: u64, generation: u64) -> Result<Self, ScopeError> {
            if epoch == 0 {
                return Err(ScopeError::Positive("Fence.epoch"));
            }
            if generation == 0 {
                return Err(ScopeError::Positive("Fence.generation"));
            }
            Ok(Self { epoch, generation })
        }
    }

    /// A session scope narrowed to one turn under a fence.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TurnScope {
        session: SessionScope,
        turn: String,
        fence: Fence,
    }

    impl TurnScope {
        pub fn session(&self) -> &SessionScope {
            &self.session
        }

        pub fn turn(&self) -> &str {
            &self.turn
        }

        pub fn fence(&self) -> Fence {
            self.fence
        }
    }

    /// A refused cross-scope move. The message mirrors
    /// `agent.runtime_scope._refuse_inside_hosted`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ScopeRefused {
        pub message: String,
    }

    impl fmt::Display for ScopeRefused {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.message)
        }
    }

    impl std::error::Error for ScopeRefused {}

    /// Refuse a scope switch that would split the bound scope.
    ///
    /// A local bound scope may switch (a local install has one person); a hosted one
    /// only accepts the identical identity.
    pub fn check_switch(
        current: &ScopeId,
        requested: &ScopeId,
        what: &str,
    ) -> Result<(), ScopeRefused> {
        if current.is_local() {
            return Ok(());
        }
        if current == requested {
            return Ok(());
        }
        Err(ScopeRefused {
            message: format!(
                "{what} inside a hosted scope (tenant='{}', agent='{}'); \
                 a hosted activity's agent is fixed by its signed inbound frame",
                current.tenant, current.agent
            ),
        })
    }

    pub fn validate_component(kind: &'static str, value: &str) -> Result<(), ScopeError> {
        if value.is_empty() {
            return Err(ScopeError::Empty(kind));
        }
        if value.len() > MAX_COMPONENT_LEN {
            return Err(ScopeError::TooLong(kind));
        }
        if value == "." || value == ".." {
            return Err(ScopeError::InvalidComponent(kind));
        }
        let mut chars = value.chars();
        let first = chars.next().expect("non-empty component");
        if !first.is_ascii_alphanumeric() {
            return Err(ScopeError::InvalidChar(kind, first));
        }
        for c in chars {
            if !(c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-') {
                return Err(ScopeError::InvalidChar(kind, c));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// clock — L1-03
// ---------------------------------------------------------------------------

/// Profile timezone resolution, ISO-8601 formatting, deadlines and DST-safe days.
pub mod clock {
    use chrono::{DateTime, Duration, LocalResult, NaiveDate, SecondsFormat, TimeZone, Utc};
    use chrono_tz::Tz;
    use std::fmt;
    use std::time::{Duration as StdDuration, Instant};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ClockError {
        InvalidDate(String),
        SkippedDay(NaiveDate),
    }

    impl fmt::Display for ClockError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                ClockError::InvalidDate(text) => write!(f, "invalid date {text:?}"),
                ClockError::SkippedDay(date) => {
                    write!(f, "no local wall-clock time exists on {date}")
                }
            }
        }
    }

    impl std::error::Error for ClockError {}

    /// The active profile's configured zone.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TimezoneChoice {
        /// The configured name, even when it did not parse.
        pub name: String,
        /// `None` means "server local", the oracle's fallback for invalid or absent names.
        pub zone: Option<Tz>,
    }

    /// `HERMES_TIMEZONE` wins over `config.yaml`'s `timezone`. An invalid configured
    /// name keeps the name for diagnostics but falls back to server-local time; the
    /// config value is *not* consulted after an invalid env value (oracle behavior).
    pub fn resolve_timezone(env: Option<&str>, config: Option<&str>) -> TimezoneChoice {
        let name = env
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| config.map(str::trim).filter(|value| !value.is_empty()))
            .unwrap_or("")
            .to_string();
        let zone = if name.is_empty() {
            None
        } else {
            name.parse::<Tz>().ok()
        };
        TimezoneChoice { name, zone }
    }

    /// ISO-8601 with the numeric offset. Exact seconds have no fraction; subsecond
    /// values use chrono's smallest exact representation (`.123`, `.123456`, …).
    pub fn format_iso8601(value: &DateTime<Tz>) -> String {
        value.to_rfc3339_opts(SecondsFormat::AutoSi, false)
    }

    /// Wall-clock now in UTC.
    pub fn wall_now() -> DateTime<Utc> {
        Utc::now()
    }

    /// Unix epoch milliseconds for a wall-clock value.
    pub fn wall_unix_millis(value: &DateTime<Utc>) -> i64 {
        value.timestamp_millis()
    }

    /// The first instant that exists on `date` in `tz`.
    ///
    /// Midnight can be skipped (some zones start DST at 00:00) or repeated. A skipped
    /// midnight advances to the first valid minute; an ambiguous midnight takes the
    /// earlier of the two instants.
    pub fn local_midnight(date: NaiveDate, tz: Tz) -> Result<DateTime<Tz>, ClockError> {
        let naive = date
            .and_hms_opt(0, 0, 0)
            .ok_or_else(|| ClockError::InvalidDate(date.to_string()))?;
        match tz.from_local_datetime(&naive) {
            LocalResult::Single(value) => Ok(value),
            LocalResult::Ambiguous(first, second) => Ok(first.min(second)),
            LocalResult::None => {
                for minute in 1..=(24 * 60) {
                    let candidate = naive + Duration::minutes(minute);
                    match tz.from_local_datetime(&candidate) {
                        LocalResult::Single(value) => return Ok(value),
                        LocalResult::Ambiguous(first, _) => return Ok(first),
                        LocalResult::None => {}
                    }
                }
                Err(ClockError::SkippedDay(date))
            }
        }
    }

    /// Half-open `[start, next_start)` for one local calendar day. The next boundary is
    /// the next date's midnight, never `start + 24h`, so DST days are 23 or 25 hours.
    pub fn day_bounds(date: NaiveDate, tz: Tz) -> Result<(DateTime<Tz>, DateTime<Tz>), ClockError> {
        let start = local_midnight(date, tz)?;
        let next_date = date
            .succ_opt()
            .ok_or_else(|| ClockError::InvalidDate(date.to_string()))?;
        let end = local_midnight(next_date, tz)?;
        Ok((start, end))
    }

    /// Process-local monotonic deadline clock. The epoch is unspecified; never persist
    /// it. Linux `CLOCK_MONOTONIC` excludes suspend, unlike the oracle's `CLOCK_BOOTTIME`;
    /// callers that need suspend-inclusive budgets must use the wall clock.
    #[derive(Debug, Clone, Copy)]
    pub struct DeadlineClock {
        started: Instant,
    }

    impl DeadlineClock {
        pub fn start() -> Self {
            Self {
                started: Instant::now(),
            }
        }

        pub fn elapsed(&self) -> StdDuration {
            self.started.elapsed()
        }

        pub fn remaining(&self, budget: StdDuration) -> StdDuration {
            budget.saturating_sub(self.elapsed())
        }

        pub fn expired(&self, budget: StdDuration) -> bool {
            self.elapsed() >= budget
        }
    }
}

// ---------------------------------------------------------------------------
// text — L1-08
// ---------------------------------------------------------------------------

/// ANSI/control hygiene, display width, truncation, slugs and plurals.
pub mod text {
    use std::borrow::Cow;

    const ESC: char = '\u{1b}';
    const ESCAPED_DOLLAR: char = '\u{e000}';

    /// Remove every ECMA-48 escape sequence: CSI, OSC (BEL/ST), DCS/SOS/PM/APC,
    /// nF, single Fp/Fe and 8-bit C1 forms.
    pub fn strip_ansi(input: &str) -> String {
        clean(input).into_owned()
    }

    fn clean(input: &str) -> Cow<'_, str> {
        if !input
            .chars()
            .any(|c| c == ESC || ('\u{80}'..='\u{9f}').contains(&c))
        {
            return Cow::Borrowed(input);
        }
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == ESC {
                match chars.peek().copied() {
                    Some('[') => {
                        chars.next();
                        skip_csi(&mut chars);
                    }
                    Some(']') => {
                        chars.next();
                        skip_osc(&mut chars);
                    }
                    Some('P') | Some('X') | Some('^') | Some('_') => {
                        chars.next();
                        skip_string(&mut chars);
                    }
                    Some(next) if ('\u{20}'..='\u{2f}').contains(&next) => {
                        while let Some(value) = chars.peek().copied() {
                            if ('\u{20}'..='\u{2f}').contains(&value) {
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        if let Some(value) = chars.peek().copied() {
                            if ('\u{30}'..='\u{7e}').contains(&value) {
                                chars.next();
                            }
                        }
                    }
                    Some(next) if ('\u{30}'..='\u{7e}').contains(&next) => {
                        chars.next();
                    }
                    _ => {}
                }
            } else if c == '\u{9b}' {
                skip_csi(&mut chars);
            } else if c == '\u{9d}' {
                skip_osc(&mut chars);
            } else if ('\u{80}'..='\u{9f}').contains(&c) {
                // Other 8-bit C1 controls are structural, not printable.
            } else {
                out.push(c);
            }
        }
        Cow::Owned(out)
    }

    fn skip_csi<I>(chars: &mut std::iter::Peekable<I>)
    where
        I: Iterator<Item = char>,
    {
        while let Some(value) = chars.peek().copied() {
            if ('\u{30}'..='\u{3f}').contains(&value) || ('\u{20}'..='\u{2f}').contains(&value) {
                chars.next();
            } else {
                break;
            }
        }
        if let Some(value) = chars.peek().copied() {
            if ('\u{40}'..='\u{7e}').contains(&value) {
                chars.next();
            }
        }
    }

    fn skip_osc<I>(chars: &mut std::iter::Peekable<I>)
    where
        I: Iterator<Item = char>,
    {
        while let Some(value) = chars.next() {
            if value == '\u{7}' || value == '\u{9c}' {
                return;
            }
            if value == ESC {
                if chars.peek().copied() == Some('\\') {
                    chars.next();
                }
                return;
            }
        }
    }

    fn skip_string<I>(chars: &mut std::iter::Peekable<I>)
    where
        I: Iterator<Item = char>,
    {
        while let Some(value) = chars.next() {
            if value == ESC && chars.peek().copied() == Some('\\') {
                chars.next();
                return;
            }
        }
    }

    /// Strip ANSI, turn CR into LF, and drop C0 controls other than tab/newline.
    pub fn sanitize_display_text(input: &str) -> String {
        let stripped = strip_ansi(input);
        let mut out = String::with_capacity(stripped.len());
        let mut chars = stripped.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                if chars.peek().copied() == Some('\n') {
                    chars.next();
                }
                out.push('\n');
            } else if c == '\n' || c == '\t' {
                out.push(c);
            } else if c.is_control() {
                // BEL, backspace, NUL, DEL: never echoed to a terminal.
            } else {
                out.push(c);
            }
        }
        out
    }

    /// Remove Unicode TAG characters (U+E0000..=U+E007F) while preserving the one
    /// legitimate use: emoji tag sequences (`U+1F3F4` tag-spec… `U+E007F`).
    pub fn strip_unicode_tags(input: &str) -> String {
        if !input
            .chars()
            .any(|c| ('\u{e0000}'..='\u{e007f}').contains(&c))
        {
            return input.to_string();
        }
        let chars: Vec<char> = input.chars().collect();
        let mut out = String::with_capacity(input.len());
        let mut index = 0;
        while index < chars.len() {
            if chars[index] == '\u{1f3f4}' {
                let mut cursor = index + 1;
                while cursor < chars.len() && ('\u{e0020}'..='\u{e007e}').contains(&chars[cursor]) {
                    cursor += 1;
                }
                if cursor > index + 1 && chars.get(cursor) == Some(&'\u{e007f}') {
                    out.extend(&chars[index..=cursor]);
                    index = cursor + 1;
                    continue;
                }
            }
            if !('\u{e0000}'..='\u{e007f}').contains(&chars[index]) {
                out.push(chars[index]);
            }
            index += 1;
        }
        out
    }

    /// `strip_unicode_tags` plus bidi embedding/isolate controls, for MCP metadata.
    pub fn strip_tool_metadata_text(input: &str) -> String {
        strip_unicode_tags(input)
            .chars()
            .filter(|c| !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            .collect()
    }

    fn is_combining(c: char) -> bool {
        matches!(
            c as u32,
            0x0300..=0x036f
                | 0x0483..=0x0489
                | 0x0591..=0x05bd
                | 0x05bf
                | 0x05c1..=0x05c2
                | 0x05c4..=0x05c5
                | 0x0610..=0x061a
                | 0x064b..=0x065f
                | 0x0670
                | 0x06d6..=0x06dc
                | 0x06df..=0x06e4
                | 0x06e7..=0x06e8
                | 0x06ea..=0x06ed
                | 0x0711
                | 0x0730..=0x074a
                | 0x07a6..=0x07b0
                | 0x0900..=0x0903
                | 0x093a..=0x094f
                | 0x0951..=0x0957
                | 0x0962..=0x0963
                | 0x0981..=0x0983
                | 0x09bc..=0x09cd
                | 0x0a01..=0x0a03
                | 0x0a3c..=0x0a51
                | 0x0b01..=0x0b03
                | 0x0b3c..=0x0b4d
                | 0x0c00..=0x0c04
                | 0x0c3e..=0x0c56
                | 0x0d00..=0x0d03
                | 0x0d3b..=0x0d4d
                | 0x0e31
                | 0x0e34..=0x0e3a
                | 0x0e47..=0x0e4e
                | 0x0eb1
                | 0x0eb4..=0x0ebc
                | 0x0ec8..=0x0ecd
                | 0x0f18..=0x0f19
                | 0x0f35
                | 0x0f37
                | 0x0f39
                | 0x0f71..=0x0f7e
                | 0x0f80..=0x0f84
                | 0x0f86..=0x0f87
                | 0x0f8d..=0x0fbc
                | 0x102b..=0x103e
                | 0x1056..=0x1059
                | 0x105e..=0x1060
                | 0x1062..=0x1064
                | 0x1067..=0x106d
                | 0x1071..=0x1074
                | 0x1082..=0x108d
                | 0x108f
                | 0x109a..=0x109d
                | 0x135d..=0x135f
                | 0x1712..=0x1714
                | 0x1732..=0x1734
                | 0x1752..=0x1753
                | 0x1772..=0x1773
                | 0x17b4..=0x17d3
                | 0x17dd
                | 0x180b..=0x180d
                | 0x1885..=0x1886
                | 0x18a9
                | 0x1920..=0x192b
                | 0x1930..=0x193b
                | 0x1a17..=0x1a1b
                | 0x1a55..=0x1a7f
                | 0x1ab0..=0x1aff
                | 0x1b00..=0x1b04
                | 0x1b34..=0x1b44
                | 0x1b6b..=0x1b73
                | 0x1baa..=0x1bad
                | 0x1be6..=0x1bf3
                | 0x1c24..=0x1c37
                | 0x1cd0..=0x1cd2
                | 0x1cd4..=0x1ce8
                | 0x1ced
                | 0x1cf2..=0x1cf4
                | 0x1dc0..=0x1dff
                | 0x20d0..=0x20f0
                | 0x2cef..=0x2cf1
                | 0x2d7f
                | 0x2de0..=0x2dff
                | 0x302a..=0x302f
                | 0x3099..=0x309a
                | 0xa66f..=0xa672
                | 0xa674..=0xa67d
                | 0xa69e..=0xa69f
                | 0xa6f0..=0xa6f1
                | 0xa802
                | 0xa806
                | 0xa80b
                | 0xa823..=0xa827
                | 0xa880..=0xa881
                | 0xa8b4..=0xa8c5
                | 0xa8e0..=0xa8f1
                | 0xa926..=0xa92d
                | 0xa947..=0xa953
                | 0xa980..=0xa983
                | 0xa9b3..=0xa9c0
                | 0xaa29..=0xaa36
                | 0xaa43
                | 0xaa4c..=0xaa4d
                | 0xaab0
                | 0xaab2..=0xaab4
                | 0xaab7..=0xaab8
                | 0xaabe..=0xaabf
                | 0xaac1
                | 0xaaeb..=0xaaef
                | 0xaaf5..=0xaaf6
                | 0xabe3..=0xabea
                | 0xabec..=0xabed
                | 0xfb1e
                | 0xfe00..=0xfe0f
                | 0xfe20..=0xfe2f
                | 0x101fd
                | 0x10a01..=0x10a0f
                | 0x10a38..=0x10a3f
                | 0x11000..=0x11002
                | 0x11038..=0x11046
                | 0x11080..=0x11082
                | 0x1d165..=0x1d169
                | 0x1d16d..=0x1d172
                | 0x1d17b..=0x1d182
                | 0x1d185..=0x1d18b
                | 0x1d1aa..=0x1d1ad
                | 0x1d242..=0x1d244
                | 0xe0100..=0xe01ef
        )
    }

    fn is_emoji_modifier(c: char) -> bool {
        ('\u{1f3fb}'..='\u{1f3ff}').contains(&c)
    }

    fn is_wide(c: char) -> bool {
        matches!(
            c as u32,
            0x1100..=0x115f
                | 0x2e80..=0x303e
                | 0x3041..=0x33ff
                | 0x3400..=0x4dbf
                | 0x4e00..=0x9fff
                | 0xa000..=0xa4cf
                | 0xa960..=0xa97f
                | 0xac00..=0xd7a3
                | 0xf900..=0xfaff
                | 0xfe10..=0xfe19
                | 0xfe30..=0xfe6f
                | 0xff00..=0xff60
                | 0xffe0..=0xffe6
                | 0x1f300..=0x1faff
                | 0x16fe0..=0x18aff
                | 0x1b000..=0x1b2ff
                | 0x1f004
                | 0x1f0cf
                | 0x1f18e
                | 0x1f191..=0x1f19a
                | 0x20000..=0x3fffd
        )
    }

    fn is_emoji_base(c: char) -> bool {
        is_wide(c) || matches!(c as u32, 0x231a..=0x2b55 | 0x1f000..=0x1f2ff)
    }

    fn cluster_extend(c: char) -> bool {
        is_combining(c) || is_emoji_modifier(c)
    }

    fn char_width(c: char) -> usize {
        if c.is_control() || c == '\t' {
            0
        } else if cluster_extend(c) {
            0
        } else if is_wide(c) {
            2
        } else {
            1
        }
    }

    /// `(next index, width)` of one user-perceived cluster.
    fn cluster(chars: &[char], start: usize) -> (usize, usize) {
        let first = chars[start];
        let mut index = start + 1;
        let mut width = char_width(first);
        let mut saw_emoji_presentation = false;

        while index < chars.len() && (cluster_extend(chars[index]) || chars[index] == '\u{fe0f}') {
            if chars[index] == '\u{fe0f}' {
                saw_emoji_presentation = true;
            }
            index += 1;
        }
        if saw_emoji_presentation && width == 1 {
            width = 2;
        }
        while index < chars.len() && chars[index] == '\u{200d}' {
            if index + 1 < chars.len() && is_emoji_base(chars[index + 1]) {
                index += 2;
                width = width.max(2);
                while index < chars.len()
                    && (cluster_extend(chars[index]) || chars[index] == '\u{fe0f}')
                {
                    index += 1;
                }
            } else {
                index += 1;
            }
        }

        // Regional indicators pair into one flag: two codepoints, two columns.
        if ('\u{1f1e6}'..='\u{1f1ff}').contains(&first) {
            if index < chars.len() && ('\u{1f1e6}'..='\u{1f1ff}').contains(&chars[index]) {
                index += 1;
            }
            width = 2;
        }
        (index, width)
    }

    /// Terminal columns: CJK/fullwidth and emoji are two, combining marks zero,
    /// ANSI sequences zero, ZWJ sequences and flags one cluster.
    pub fn display_width(input: &str) -> usize {
        let cleaned = clean(input);
        let chars: Vec<char> = cleaned.chars().collect();
        let mut index = 0;
        let mut width = 0;
        while index < chars.len() {
            let (next, columns) = cluster(&chars, index);
            width += columns;
            index = next;
        }
        width
    }

    /// Truncate to `max_columns`, appending `ellipsis` when anything was removed.
    /// Never splits a combining mark, ZWJ sequence or surrogate pair.
    pub fn truncate_display(input: &str, max_columns: usize, ellipsis: &str) -> String {
        let cleaned = clean(input);
        if display_width(&cleaned) <= max_columns {
            return cleaned.into_owned();
        }
        if max_columns == 0 {
            return String::new();
        }
        let ellipsis_width = display_width(ellipsis);
        if ellipsis_width > max_columns {
            return String::new();
        }
        let budget = max_columns - ellipsis_width;
        let chars: Vec<char> = cleaned.chars().collect();
        let mut index = 0;
        let mut used = 0;
        while index < chars.len() {
            let (next, columns) = cluster(&chars, index);
            if used + columns > budget {
                break;
            }
            used += columns;
            index = next;
        }
        let mut out: String = chars[..index].iter().collect();
        out.push_str(ellipsis);
        out
    }

    /// ASCII slug: lowercase alphanumerics, every other run collapsed to `-`.
    pub fn slugify(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut pending_separator = false;
        for c in input.chars() {
            if c.is_ascii_alphanumeric() {
                if pending_separator && !out.is_empty() {
                    out.push('-');
                }
                pending_separator = false;
                out.push(c.to_ascii_lowercase());
            } else {
                pending_separator = true;
            }
        }
        out
    }

    pub fn slugify_with_fallback(input: &str, fallback: &str) -> String {
        let slug = slugify(input);
        if slug.is_empty() {
            fallback.to_string()
        } else {
            slug
        }
    }

    /// `singular` exactly at ±1, `plural` otherwise.
    pub fn pluralize<'a>(count: i64, singular: &'a str, plural: &'a str) -> &'a str {
        if count == 1 || count == -1 {
            singular
        } else {
            plural
        }
    }

    /// English pluralization for an explicit singular form.
    pub fn pluralize_auto(count: i64, singular: &str) -> String {
        if count == 1 || count == -1 {
            return singular.to_string();
        }
        let lower = singular.to_ascii_lowercase();
        if lower.ends_with('s')
            || lower.ends_with('x')
            || lower.ends_with('z')
            || lower.ends_with("ch")
            || lower.ends_with("sh")
        {
            return format!("{singular}es");
        }
        if lower.ends_with('y') {
            let mut chars = lower.chars().rev();
            chars.next();
            let before = chars.next();
            if before.is_some_and(|c| !matches!(c, 'a' | 'e' | 'i' | 'o' | 'u')) {
                return format!("{}ies", &singular[..singular.len() - 1]);
            }
        }
        format!("{singular}s")
    }

    /// Byte/char/UTF-16/display-column accounting. Rust `chars` are Unicode scalar
    /// values; Python `len` is UTF-16 code units on Windows — both are exposed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TextStats {
        pub bytes: usize,
        pub chars: usize,
        pub utf16: usize,
        pub display_columns: usize,
    }

    pub fn stats(input: &str) -> TextStats {
        TextStats {
            bytes: input.len(),
            chars: input.chars().count(),
            utf16: input.encode_utf16().count(),
            display_columns: display_width(input),
        }
    }

    /// The longest prefix that fits in `max_bytes` without splitting a character.
    pub fn truncate_bytes(input: &str, max_bytes: usize) -> &str {
        if input.len() <= max_bytes {
            return input;
        }
        let mut end = max_bytes;
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        &input[..end]
    }

    /// The escape marker the dotenv double-quote parser stores for `\$`.
    pub(crate) fn escaped_dollar() -> char {
        ESCAPED_DOLLAR
    }
}

// ---------------------------------------------------------------------------
// fs_permissions — cfg-split owner-only mode helpers
// ---------------------------------------------------------------------------

/// Platform split for Unix permission bits. On Unix these set and report the
/// 0600/0700 mode bits; on non-Unix they fall back to the readonly flag and a
/// caller-supplied mode, because owner-only enforcement there needs ACLs (see
/// `docs/WINDOWS-PORT-AUDIT.md`).
pub mod fs_permissions {
    use std::fs::{self, DirBuilder, Metadata, OpenOptions};
    use std::io;
    use std::path::Path;

    pub fn set_open_options_mode(options: &mut OpenOptions, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        {
            let _ = (options, mode);
        }
    }

    pub fn dir_builder(mode: u32) -> DirBuilder {
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(mode);
        }
        #[cfg(not(unix))]
        {
            let _ = (&mut builder, mode);
        }
        builder
    }

    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(mode))
        }
        #[cfg(not(unix))]
        {
            let mut permissions = fs::metadata(path)?.permissions();
            permissions.set_readonly(mode & 0o200 == 0);
            fs::set_permissions(path, permissions)
        }
    }

    pub fn metadata_mode(metadata: &Metadata, fallback: u32) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let _ = fallback;
            metadata.mode() & 0o7777
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            fallback
        }
    }
}

// ---------------------------------------------------------------------------
// atomic — L1-05
// ---------------------------------------------------------------------------

/// Temp-file + fsync + rename publishing, with cleanup on every error path.
pub mod atomic {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    struct TempGuard {
        path: PathBuf,
        armed: bool,
    }

    impl Drop for TempGuard {
        fn drop(&mut self) {
            if self.armed {
                let _ = fs::remove_file(&self.path);
            }
        }
    }

    /// Atomically replace `path` with `bytes`. The file is mode 0600.
    pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
        write_atomic_with(path, |file| file.write_all(bytes))
    }

    /// Atomically replace `path` with whatever `write` produces. A failure from `write`
    /// leaves the existing file untouched and removes the staged temp file.
    pub fn write_atomic_with<F>(path: &Path, write: F) -> io::Result<()>
    where
        F: FnOnce(&mut File) -> io::Result<()>,
    {
        publish(path, 0o600, write)
    }

    /// Atomically create `path` only when it does not exist; returns whether it was
    /// created. Uses a same-directory hard link, so an existing file is never replaced.
    pub fn write_atomic_if_absent(path: &Path, bytes: &[u8]) -> io::Result<bool> {
        let temp = staged(path, 0o600, |file| file.write_all(bytes))?;
        let guard = TempGuard {
            path: temp.clone(),
            armed: true,
        };
        let linked = match fs::hard_link(&temp, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        };
        drop(guard);
        linked
    }

    /// Write `bytes` with an explicit mode (the owner bits are still forced to 0600
    /// for the default `write_atomic` path; this variant is for callers that need a
    /// deliberately different final mode, e.g. an executable).
    pub fn write_atomic_with_mode(path: &Path, mode: u32, bytes: &[u8]) -> io::Result<()> {
        publish(path, mode, |file| file.write_all(bytes))
    }

    fn publish<F>(path: &Path, mode: u32, write: F) -> io::Result<()>
    where
        F: FnOnce(&mut File) -> io::Result<()>,
    {
        let temp = staged(path, mode, write)?;
        let mut guard = TempGuard {
            path: temp.clone(),
            armed: true,
        };
        fs::rename(&temp, path)?;
        guard.armed = false;
        if let Some(parent) = parent_dir(path) {
            // Best effort: the rename itself is the durability point the caller needs;
            // directory fsync is unavailable on some filesystems.
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }

    fn staged<F>(path: &Path, mode: u32, write: F) -> io::Result<PathBuf>
    where
        F: FnOnce(&mut File) -> io::Result<()>,
    {
        let parent = parent_dir(path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "atomic write target has no parent directory",
            )
        })?;
        if !parent.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("atomic write parent {} does not exist", parent.display()),
            ));
        }
        let stem = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());

        let mut last_error = None;
        for _ in 0..16 {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(
                ".{stem}.hermes-tmp-{}-{sequence}",
                std::process::id()
            ));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            crate::util::fs_permissions::set_open_options_mode(&mut options, mode);
            match options.open(&candidate) {
                Ok(mut file) => {
                    let mut guard = TempGuard {
                        path: candidate.clone(),
                        armed: true,
                    };
                    write(&mut file)?;
                    file.flush()?;
                    file.sync_all()?;
                    crate::util::fs_permissions::set_mode(&candidate, mode)?;
                    drop(file);
                    guard.armed = false;
                    return Ok(candidate);
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::AlreadyExists, "could not allocate temp file")
        }))
    }

    fn parent_dir(path: &Path) -> Option<&Path> {
        match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => Some(parent),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// path_safety — L1-06
// ---------------------------------------------------------------------------

/// Traversal, symlink-escape and Windows-form refusal.
pub mod path_safety {
    use std::fmt;
    use std::fs;
    use std::path::{Component, Path, PathBuf};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum PathSafetyError {
        NullByte,
        UnsafeChars,
        WindowsPath(String),
        Traversal,
        AbsoluteNotAllowed(PathBuf),
        NonUtf8,
        Escape(String),
        Io(String),
    }

    impl fmt::Display for PathSafetyError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                PathSafetyError::NullByte => write!(f, "path contains a null byte"),
                PathSafetyError::UnsafeChars => {
                    write!(f, "path contains control characters or line separators")
                }
                PathSafetyError::WindowsPath(path) => {
                    write!(f, "Windows path form is not allowed: {path}")
                }
                PathSafetyError::Traversal => write!(f, "path contains a traversal component"),
                PathSafetyError::AbsoluteNotAllowed(path) => {
                    write!(f, "path must be relative: {}", path.display())
                }
                PathSafetyError::NonUtf8 => write!(f, "path is not valid UTF-8"),
                PathSafetyError::Escape(detail) => {
                    write!(f, "Path escapes allowed directory: {detail}")
                }
                PathSafetyError::Io(detail) => write!(f, "path check failed: {detail}"),
            }
        }
    }

    impl std::error::Error for PathSafetyError {}

    /// Cheap literal `..` component check (does not resolve symlinks).
    pub fn has_traversal_component(path: &str) -> bool {
        Path::new(path)
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    }

    /// Control characters and Unicode line separators corrupt line-delimited
    /// protocols and forge log lines.
    pub fn has_unsafe_path_chars(path: &str) -> bool {
        path.chars()
            .any(|c| c.is_control() || c == '\u{85}' || c == '\u{2028}' || c == '\u{2029}')
    }

    /// Refuse Windows drive (`C:\…`, `C:/…`, `C:foo`) and UNC (`\\server\share`,
    /// `//server/share`) forms on a POSIX host. Any backslash is treated as a Windows
    /// separator, as is every path under it.
    pub fn refuse_windows_form(path: &str) -> Result<(), PathSafetyError> {
        if path.contains('\\') {
            return Err(PathSafetyError::WindowsPath(path.to_string()));
        }
        let bytes = path.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Err(PathSafetyError::WindowsPath(path.to_string()));
        }
        if path.starts_with("//") {
            return Err(PathSafetyError::WindowsPath(path.to_string()));
        }
        Ok(())
    }

    /// Pre-resolution validation for a native Windows path on Windows.
    ///
    /// Ordinary relative paths and fully-qualified drive paths (`C:\dir\file` or
    /// `C:/dir/file`) are accepted. `..` traversal, root-relative, UNC, device and NT
    /// namespace forms (`\Device\…`, `\\server\share`, `\\.\pipe\…`, `\\?\C:\…`,
    /// `\??\C:\…`), drive-relative forms (`C:file`) and alternate-data-stream colons
    /// (`file:stream`, `::$DATA`) are refused.
    pub fn validate_windows_path_form(path: &str) -> Result<(), PathSafetyError> {
        if path.starts_with("\\\\") || path.starts_with("//") {
            return Err(PathSafetyError::WindowsPath(path.to_string()));
        }
        if path.starts_with('\\') || path.starts_with('/') {
            return Err(PathSafetyError::WindowsPath(path.to_string()));
        }
        let bytes = path.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let after = &bytes[2..];
            if !matches!(after.first(), Some(&b'\\') | Some(&b'/')) {
                return Err(PathSafetyError::WindowsPath(path.to_string()));
            }
            if after[1..].contains(&b':') {
                return Err(PathSafetyError::WindowsPath(path.to_string()));
            }
        } else if path.contains(':') {
            return Err(PathSafetyError::WindowsPath(path.to_string()));
        }
        if path
            .split(|character| character == '\\' || character == '/')
            .any(|component| component == "..")
        {
            return Err(PathSafetyError::Traversal);
        }
        Ok(())
    }

    /// A relative path a caller may join under a trusted root: no root, no drive,
    /// no `..`, no unsafe characters.
    pub fn validate_relative(path: &str) -> Result<PathBuf, PathSafetyError> {
        check_text(path)?;
        refuse_windows_form(path)?;
        let candidate = Path::new(path);
        if candidate.is_absolute() {
            return Err(PathSafetyError::AbsoluteNotAllowed(candidate.to_path_buf()));
        }
        for component in candidate.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => return Err(PathSafetyError::Traversal),
                Component::Normal(_) => {}
                _ => return Err(PathSafetyError::Traversal),
            }
        }
        Ok(candidate.to_path_buf())
    }

    /// Error when `path` does not resolve inside `root`, following symlinks.
    ///
    /// `path` may be absolute or relative. Existing paths are canonicalized; a
    /// not-yet-created path is resolved through its nearest existing ancestor, so a
    /// symlinked parent cannot escape and a trailing new name is still checked.
    /// Any `..` component is refused outright (the stricter policy for tool paths).
    /// On Windows, native drive-absolute paths are accepted while device, NT and UNC
    /// namespace forms and alternate data streams are refused; other hosts keep
    /// refusing Windows-form paths outright.
    pub fn validate_within_dir(path: &Path, root: &Path) -> Result<PathBuf, PathSafetyError> {
        let text = path.to_str().ok_or(PathSafetyError::NonUtf8)?;
        check_text(text)?;
        #[cfg(windows)]
        validate_windows_path_form(text)?;
        #[cfg(not(windows))]
        {
            refuse_windows_form(text)?;
            if has_traversal_component(text) {
                return Err(PathSafetyError::Traversal);
            }
        }
        let root = fs::canonicalize(root)
            .map_err(|error| PathSafetyError::Io(format!("{}: {error}", root.display())))?;

        let resolved = resolve_path(path)?;
        if resolved.starts_with(&root) {
            Ok(resolved)
        } else {
            Err(PathSafetyError::Escape(format!(
                "{} is outside {}",
                resolved.display(),
                root.display()
            )))
        }
    }

    fn check_text(path: &str) -> Result<(), PathSafetyError> {
        if path.contains('\0') {
            return Err(PathSafetyError::NullByte);
        }
        if has_unsafe_path_chars(path) {
            return Err(PathSafetyError::UnsafeChars);
        }
        Ok(())
    }

    fn resolve_path(path: &Path) -> Result<PathBuf, PathSafetyError> {
        match fs::canonicalize(path) {
            Ok(resolved) => return Ok(resolved),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(PathSafetyError::Io(format!("{}: {error}", path.display()))),
        }
        let mut existing = path.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        loop {
            match fs::canonicalize(&existing) {
                Ok(base) => {
                    let mut resolved = base;
                    for component in tail.iter().rev() {
                        resolved.push(component);
                    }
                    return Ok(resolved);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // `canonicalize` fails for a dangling symlink too; resolving "through"
                    // it would let a later create land outside the root.
                    if fs::symlink_metadata(&existing)
                        .map(|metadata| metadata.file_type().is_symlink())
                        .unwrap_or(false)
                    {
                        return Err(PathSafetyError::Escape(format!(
                            "{} is a dangling symlink",
                            existing.display()
                        )));
                    }
                    let name = existing.file_name().ok_or_else(|| {
                        PathSafetyError::Escape(format!(
                            "{} has no existing ancestor",
                            path.display()
                        ))
                    })?;
                    tail.push(name.to_os_string());
                    if !existing.pop() {
                        return Err(PathSafetyError::Escape(format!(
                            "{} has no existing ancestor",
                            path.display()
                        )));
                    }
                }
                Err(error) => {
                    return Err(PathSafetyError::Io(format!(
                        "{}: {error}",
                        existing.display()
                    )))
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// url_safety — L1-07
// ---------------------------------------------------------------------------

/// Offline HTTP(S) target policy: scheme, userinfo, metadata and local addresses.
pub mod url_safety {
    use std::fmt;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum UrlBlock {
        UnsupportedScheme(String),
        MissingHost,
        Credentials,
        AmbiguousAuthority(&'static str),
        InvalidPort,
        NonAsciiHost(String),
        MetadataHost(String),
        MetadataAddress(IpAddr),
        Loopback(IpAddr),
        Private(IpAddr),
        LinkLocal(IpAddr),
    }

    impl fmt::Display for UrlBlock {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                UrlBlock::UnsupportedScheme(scheme) => {
                    write!(f, "unsupported URL scheme {scheme:?}")
                }
                UrlBlock::MissingHost => write!(f, "URL has no host"),
                UrlBlock::Credentials => write!(f, "URL carries credentials in its authority"),
                UrlBlock::AmbiguousAuthority(reason) => {
                    write!(f, "ambiguous URL authority: {reason}")
                }
                UrlBlock::InvalidPort => write!(f, "URL port is invalid"),
                UrlBlock::NonAsciiHost(host) => {
                    write!(f, "URL host {host:?} is not punycode/ASCII")
                }
                UrlBlock::MetadataHost(host) => {
                    write!(f, "URL targets a cloud metadata host: {host}")
                }
                UrlBlock::MetadataAddress(ip) => {
                    write!(f, "URL targets a cloud metadata address: {ip}")
                }
                UrlBlock::Loopback(ip) => write!(f, "URL targets loopback address: {ip}"),
                UrlBlock::Private(ip) => write!(f, "URL targets private/internal address: {ip}"),
                UrlBlock::LinkLocal(ip) => write!(f, "URL targets a link-local address: {ip}"),
            }
        }
    }

    impl std::error::Error for UrlBlock {}

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct UrlPolicy {
        /// `security.allow_private_urls`: allow loopback/private/link-local, never metadata.
        pub allow_local: bool,
    }

    impl Default for UrlPolicy {
        fn default() -> Self {
            Self { allow_local: false }
        }
    }

    /// A checked URL's effective origin.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct CheckedUrl {
        pub scheme: String,
        pub host: String,
        pub port: u16,
    }

    /// The oracle's cloud-metadata floor: blocked even when `allow_local` is set.
    const METADATA_HOSTS: [&str; 2] = ["metadata.google.internal", "metadata.goog"];
    const METADATA_V4: [Ipv4Addr; 4] = [
        Ipv4Addr::new(169, 254, 169, 254),
        Ipv4Addr::new(169, 254, 170, 2),
        Ipv4Addr::new(169, 254, 169, 253),
        Ipv4Addr::new(100, 100, 100, 200),
    ];

    /// Check an http(s) URL against the offline policy. Hostname DNS resolution is
    /// deliberately out of scope for this pure module: literal IPs and the metadata
    /// hostnames are classified, and a name that is not `localhost` is otherwise
    /// treated as public.
    pub fn check_url(url: &str, policy: UrlPolicy) -> Result<CheckedUrl, UrlBlock> {
        let parts = parse_parts(url)?;
        if METADATA_HOSTS.contains(&parts.host.as_str()) {
            return Err(UrlBlock::MetadataHost(parts.host));
        }
        if let Ok(ip) = parts.host.parse::<IpAddr>() {
            let class = classify(ip);
            match class {
                Class::Metadata => return Err(UrlBlock::MetadataAddress(ip)),
                Class::Loopback if !policy.allow_local => return Err(UrlBlock::Loopback(ip)),
                Class::Private if !policy.allow_local => return Err(UrlBlock::Private(ip)),
                Class::LinkLocal if !policy.allow_local => return Err(UrlBlock::LinkLocal(ip)),
                _ => {}
            }
        } else if (parts.host == "localhost" || parts.host.ends_with(".localhost"))
            && !policy.allow_local
        {
            return Err(UrlBlock::Loopback(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        }
        Ok(CheckedUrl {
            scheme: parts.scheme,
            host: parts.host,
            port: parts.port,
        })
    }

    pub fn is_safe_url(url: &str, allow_local: bool) -> bool {
        check_url(url, UrlPolicy { allow_local }).is_ok()
    }

    /// `(scheme, host, effective_port)`; `None` when unparseable. Credentialed URLs
    /// have no origin because their authority is refused.
    pub fn origin(url: &str) -> Option<(String, String, u16)> {
        let parts = parse_parts(url).ok()?;
        Some((parts.scheme, parts.host, parts.port))
    }

    /// Exact host or subdomain match, never substring matching. Accepts bare hosts,
    /// full URLs and URLs with paths.
    pub fn host_matches(base_url: &str, domain: &str) -> bool {
        let host = host_of(base_url);
        let domain = domain.trim().trim_matches('.').to_ascii_lowercase();
        !host.is_empty()
            && !domain.is_empty()
            && (host == domain || host.ends_with(&format!(".{domain}")))
    }

    fn host_of(value: &str) -> String {
        let candidate = if value.contains("://") {
            value.to_string()
        } else {
            format!("http://{value}")
        };
        parse_parts(&candidate)
            .map(|parts| parts.host)
            .unwrap_or_default()
    }

    struct Parts {
        scheme: String,
        host: String,
        port: u16,
    }

    fn parse_parts(url: &str) -> Result<Parts, UrlBlock> {
        let raw = url.trim_matches(is_url_edge_whitespace);
        if raw.is_empty() {
            return Err(UrlBlock::MissingHost);
        }
        if raw.chars().any(|c| c.is_control()) {
            return Err(UrlBlock::AmbiguousAuthority("control character in URL"));
        }
        let scheme_end = raw
            .find("://")
            .ok_or_else(|| UrlBlock::UnsupportedScheme(String::new()))?;
        let scheme = &raw[..scheme_end];
        if scheme.is_empty()
            || !scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return Err(UrlBlock::UnsupportedScheme(scheme.to_ascii_lowercase()));
        }
        let scheme_lower = scheme.to_ascii_lowercase();
        let default_port = match scheme_lower.as_str() {
            "http" => 80,
            "https" => 443,
            other => return Err(UrlBlock::UnsupportedScheme(other.to_string())),
        };
        let rest = &raw[scheme_end + 3..];
        let authority_end = rest
            .find(|c| matches!(c, '/' | '?' | '#'))
            .unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if authority.is_empty() {
            return Err(UrlBlock::MissingHost);
        }
        if authority.contains('\\') {
            return Err(UrlBlock::AmbiguousAuthority("backslash in authority"));
        }
        if authority.contains('@') {
            return Err(UrlBlock::Credentials);
        }
        if authority.chars().any(char::is_whitespace) {
            return Err(UrlBlock::AmbiguousAuthority("whitespace in host"));
        }

        let (host_raw, port_raw) = if let Some(inner) = authority.strip_prefix('[') {
            let close = inner
                .find(']')
                .ok_or(UrlBlock::AmbiguousAuthority("unterminated IPv6 host"))?;
            let host = &inner[..close];
            let after = &inner[close + 1..];
            let port = if after.is_empty() {
                None
            } else {
                Some(after.strip_prefix(':').ok_or(UrlBlock::AmbiguousAuthority(
                    "unexpected characters after IPv6 host",
                ))?)
            };
            (host, port)
        } else {
            match authority.matches(':').count() {
                0 => (authority, None),
                1 => {
                    let (host, port) = authority.rsplit_once(':').expect("one colon");
                    (host, Some(port))
                }
                _ => return Err(UrlBlock::AmbiguousAuthority("unbracketed IPv6 authority")),
            }
        };

        if host_raw.is_empty() {
            return Err(UrlBlock::MissingHost);
        }
        if host_raw.contains('%') {
            return Err(UrlBlock::AmbiguousAuthority("percent-encoding in host"));
        }
        if !host_raw.is_ascii() {
            return Err(UrlBlock::NonAsciiHost(host_raw.to_string()));
        }
        let host = host_raw
            .to_ascii_lowercase()
            .trim_end_matches('.')
            .to_string();
        if host.is_empty() {
            return Err(UrlBlock::MissingHost);
        }
        if host.contains(':') && host.parse::<Ipv6Addr>().is_err() {
            return Err(UrlBlock::AmbiguousAuthority("invalid IPv6 host"));
        }

        let port = match port_raw {
            None => default_port,
            Some(text) => {
                if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit()) {
                    return Err(UrlBlock::InvalidPort);
                }
                let port: u16 = text.parse().map_err(|_| UrlBlock::InvalidPort)?;
                if port == 0 {
                    return Err(UrlBlock::InvalidPort);
                }
                port
            }
        };

        Ok(Parts {
            scheme: scheme_lower,
            host,
            port,
        })
    }

    fn is_url_edge_whitespace(c: char) -> bool {
        matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{0b}' | '\u{0c}')
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Class {
        Public,
        Loopback,
        LinkLocal,
        Private,
        Metadata,
    }

    fn classify(ip: IpAddr) -> Class {
        match ip {
            IpAddr::V4(v4) => classify_v4(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return classify_v4(v4);
                }
                if let Some(v4) = ipv4_translated(v6) {
                    return classify_v4(v4);
                }
                if let Some(v4) = nat64(v6) {
                    return classify_v4(v4);
                }
                if let Some(v4) = six_to_four(v6) {
                    return classify_v4(v4);
                }
                if v6 == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254) {
                    return Class::Metadata;
                }
                if v6.is_loopback() {
                    return Class::Loopback;
                }
                let segments = v6.segments();
                if v6.is_unspecified() {
                    return Class::Private;
                }
                // Deprecated IPv4-compatible `::a.b.c.d`; `::1` is already loopback.
                if segments[0..6] == [0, 0, 0, 0, 0, 0] {
                    return classify_v4(Ipv4Addr::new(
                        (segments[6] >> 8) as u8,
                        segments[6] as u8,
                        (segments[7] >> 8) as u8,
                        segments[7] as u8,
                    ));
                }
                if (segments[0] & 0xfe00) == 0xfc00 {
                    return Class::Private;
                }
                if (segments[0] & 0xffc0) == 0xfe80 {
                    return Class::LinkLocal;
                }
                Class::Public
            }
        }
    }

    fn ipv4_translated(v6: Ipv6Addr) -> Option<Ipv4Addr> {
        let segments = v6.segments();
        if segments[0..6] == [0, 0, 0, 0, 0xffff, 0] {
            return Some(Ipv4Addr::new(
                (segments[6] >> 8) as u8,
                segments[6] as u8,
                (segments[7] >> 8) as u8,
                segments[7] as u8,
            ));
        }
        None
    }

    fn nat64(v6: Ipv6Addr) -> Option<Ipv4Addr> {
        let segments = v6.segments();
        if segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0, 0, 0, 0] {
            return Some(Ipv4Addr::new(
                (segments[6] >> 8) as u8,
                segments[6] as u8,
                (segments[7] >> 8) as u8,
                segments[7] as u8,
            ));
        }
        None
    }

    /// RFC 3056 6to4: `2002:<v4 high>:<v4 low>::/48`.
    fn six_to_four(v6: Ipv6Addr) -> Option<Ipv4Addr> {
        let segments = v6.segments();
        if segments[0] == 0x2002 {
            return Some(Ipv4Addr::new(
                (segments[1] >> 8) as u8,
                segments[1] as u8,
                (segments[2] >> 8) as u8,
                segments[2] as u8,
            ));
        }
        None
    }

    fn classify_v4(ip: Ipv4Addr) -> Class {
        if METADATA_V4.contains(&ip) {
            return Class::Metadata;
        }
        let [a, b, c, _d] = ip.octets();
        if a == 127 {
            return Class::Loopback;
        }
        if a == 169 && b == 254 {
            return Class::LinkLocal;
        }
        if a == 10
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 168)
            || (a == 100 && (64..=127).contains(&b))
            || a == 0
            || (a == 198 && (b == 18 || b == 19))
            || (a == 192 && b == 0 && c == 2)
            || (a == 198 && b == 51 && c == 100)
            || (a == 203 && b == 0 && c == 113)
            || a >= 224
        {
            return Class::Private;
        }
        Class::Public
    }
}

// ---------------------------------------------------------------------------
// dirs — L1-10
// ---------------------------------------------------------------------------

/// Owner-only directory creation, refusal and repair.
pub mod dirs {
    use std::fmt;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};

    const PRIVATE_MODE: u32 = 0o700;
    const SHARED_BITS: u32 = 0o077;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum DirError {
        Invalid(PathBuf),
        NotADirectory(PathBuf),
        Symlink(PathBuf),
        WorldAccessible { path: PathBuf, mode: u32 },
        Io(String),
    }

    impl fmt::Display for DirError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                DirError::Invalid(path) => write!(f, "invalid directory path {:?}", path),
                DirError::NotADirectory(path) => {
                    write!(f, "{} exists and is not a directory", path.display())
                }
                DirError::Symlink(path) => {
                    write!(
                        f,
                        "{} is a symlink; refusing to chmod through it",
                        path.display()
                    )
                }
                DirError::WorldAccessible { path, mode } => write!(
                    f,
                    "{} is accessible to group/other (mode {:04o}); refusing shared state dir",
                    path.display(),
                    mode
                ),
                DirError::Io(detail) => write!(f, "directory operation failed: {detail}"),
            }
        }
    }

    impl std::error::Error for DirError {}

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DirOutcome {
        pub created: bool,
        pub repaired: bool,
        pub mode: u32,
    }

    /// Create the directory tree owner-only (0700). An existing directory with any
    /// group/other permission bit is refused, not silently shared.
    pub fn ensure_private_dir(path: &Path) -> Result<DirOutcome, DirError> {
        ensure(path, false)
    }

    /// Same, but tighten an existing over-permissive directory to 0700 and report it.
    pub fn ensure_private_dir_repair(path: &Path) -> Result<DirOutcome, DirError> {
        ensure(path, true)
    }

    /// Current permission bits (mode & 0o7777) of `path`, following the same symlink
    /// refusal as the ensure functions.
    pub fn dir_mode(path: &Path) -> Result<u32, DirError> {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| DirError::Io(format!("{}: {error}", path.display())))?;
        if metadata.file_type().is_symlink() {
            return Err(DirError::Symlink(path.to_path_buf()));
        }
        if !metadata.is_dir() {
            return Err(DirError::NotADirectory(path.to_path_buf()));
        }
        Ok(crate::util::fs_permissions::metadata_mode(
            &metadata,
            PRIVATE_MODE,
        ))
    }

    fn ensure(path: &Path, repair: bool) -> Result<DirOutcome, DirError> {
        if path.as_os_str().is_empty() {
            return Err(DirError::Invalid(path.to_path_buf()));
        }
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(DirError::Symlink(path.to_path_buf()));
                }
                if !metadata.is_dir() {
                    return Err(DirError::NotADirectory(path.to_path_buf()));
                }
                let mode = crate::util::fs_permissions::metadata_mode(&metadata, PRIVATE_MODE);
                if mode & SHARED_BITS != 0 {
                    if !repair {
                        return Err(DirError::WorldAccessible {
                            path: path.to_path_buf(),
                            mode,
                        });
                    }
                    set_mode(path, PRIVATE_MODE)?;
                    Ok(DirOutcome {
                        created: false,
                        repaired: true,
                        mode: PRIVATE_MODE,
                    })
                } else {
                    Ok(DirOutcome {
                        created: false,
                        repaired: false,
                        mode,
                    })
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let created = create_missing(path)?;
                Ok(DirOutcome {
                    created,
                    repaired: false,
                    mode: PRIVATE_MODE,
                })
            }
            Err(error) => Err(DirError::Io(format!("{}: {error}", path.display()))),
        }
    }

    /// Create `path` and any missing ancestors owner-only. Existing ancestors are
    /// checked to be directories but their modes are left alone: `/tmp` and the
    /// caller's own parents are not this function's to restrict.
    fn create_missing(path: &Path) -> Result<bool, DirError> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(DirError::Symlink(path.to_path_buf()));
                }
                if !metadata.is_dir() {
                    return Err(DirError::NotADirectory(path.to_path_buf()));
                }
                Ok(false)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        create_missing(parent)?;
                    }
                }
                match crate::util::fs_permissions::dir_builder(PRIVATE_MODE).create(path) {
                    Ok(()) => {
                        set_mode(path, PRIVATE_MODE)?;
                        Ok(true)
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        create_missing(path)
                    }
                    Err(error) => Err(DirError::Io(format!("{}: {error}", path.display()))),
                }
            }
            Err(error) => Err(DirError::Io(format!("{}: {error}", path.display()))),
        }
    }

    fn set_mode(path: &Path, mode: u32) -> Result<(), DirError> {
        crate::util::fs_permissions::set_mode(path, mode)
            .map_err(|error| DirError::Io(format!("{}: {error}", path.display())))
    }
}

// ---------------------------------------------------------------------------
// process — L1-11
// ---------------------------------------------------------------------------

/// Boot-id + process start-time fingerprinting from an injected `/proc` reader.
pub mod process {
    use std::fmt;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum ProcessError {
        MissingBootId,
        MissingStat { pid: u32 },
        MalformedStat { pid: u32 },
    }

    impl fmt::Display for ProcessError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                ProcessError::MissingBootId => write!(f, "/proc boot id is unavailable"),
                ProcessError::MissingStat { pid } => {
                    write!(f, "/proc/{pid}/stat is unavailable")
                }
                ProcessError::MalformedStat { pid } => {
                    write!(f, "/proc/{pid}/stat has no start-time field")
                }
            }
        }
    }

    impl std::error::Error for ProcessError {}

    /// A PID is only meaningful within one boot: `start_ticks` (field 22 of
    /// `/proc/<pid>/stat`, clock ticks since boot) plus the kernel boot id identifies
    /// the incarnation. A recycled PID keeps its number but never its start tick.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ProcessIdentity {
        pub boot_id: String,
        pub pid: u32,
        pub start_ticks: u64,
    }

    /// Field 22 of a `/proc/<pid>/stat` line, tolerating spaces and `)` in `comm`.
    pub fn parse_stat_start_ticks(stat: &str) -> Option<u64> {
        let tail = stat.rsplit_once(')')?.1;
        let fields: Vec<&str> = tail.split_whitespace().collect();
        // `state` is field 3 (tail[0]); starttime is field 22 (tail[19]).
        fields.get(19)?.parse().ok()
    }

    /// Read `/proc/sys/kernel/random/boot_id` and `/proc/<pid>/stat` through `read`.
    pub fn read_identity<F>(read: F, pid: u32) -> Result<ProcessIdentity, ProcessError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let boot_id = read("/proc/sys/kernel/random/boot_id")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or(ProcessError::MissingBootId)?;
        let path = format!("/proc/{pid}/stat");
        let stat = read(&path).ok_or(ProcessError::MissingStat { pid })?;
        let start_ticks =
            parse_stat_start_ticks(&stat).ok_or(ProcessError::MalformedStat { pid })?;
        Ok(ProcessIdentity {
            boot_id,
            pid,
            start_ticks,
        })
    }

    /// True only when both records describe the same process incarnation.
    pub fn same_incarnation(recorded: &ProcessIdentity, current: &ProcessIdentity) -> bool {
        recorded.pid == current.pid
            && recorded.boot_id == current.boot_id
            && recorded.start_ticks == current.start_ticks
    }

    /// Liveness by kernel proof: re-read the recorded PID and compare the fingerprint.
    /// Any read failure, reboot or PID reuse reads as not live (conservative).
    pub fn is_live<F>(read: F, recorded: &ProcessIdentity) -> bool
    where
        F: Fn(&str) -> Option<String>,
    {
        match read_identity(read, recorded.pid) {
            Ok(current) => same_incarnation(recorded, &current),
            Err(_) => false,
        }
    }
}

// ---------------------------------------------------------------------------
// dotenv — L1-12
// ---------------------------------------------------------------------------

/// `.env` parsing, `${VAR:-default}` expansion and redacted diagnostics.
pub mod dotenv {
    use crate::util::text;
    use std::collections::BTreeMap;
    use std::fmt;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum DotEnvError {
        UnterminatedQuote(usize),
        UnterminatedVariable(usize),
        InvalidKey(String),
        TrailingCharacters(String),
        TooDeep,
    }

    impl fmt::Display for DotEnvError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                DotEnvError::UnterminatedQuote(line) => {
                    write!(f, "unterminated quote at line {line}")
                }
                DotEnvError::UnterminatedVariable(offset) => {
                    write!(f, "unterminated variable reference at offset {offset}")
                }
                DotEnvError::InvalidKey(key) => write!(f, "invalid dotenv key {key:?}"),
                DotEnvError::TrailingCharacters(key) => {
                    write!(f, "trailing characters after quoted value for {key:?}")
                }
                DotEnvError::TooDeep => write!(f, "variable expansion nested too deeply"),
            }
        }
    }

    impl std::error::Error for DotEnvError {}

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Template {
        Literal(String),
        Interpolate(String),
    }

    impl Template {
        fn render(&self, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String, DotEnvError> {
            match self {
                Template::Literal(value) => Ok(value.clone()),
                Template::Interpolate(value) => expand(value, lookup, 0),
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Assignment {
        name: String,
        value: Option<Template>,
    }

    /// Parsed assignments in file order. Values are never echoed by `Debug`.
    #[derive(Clone, PartialEq, Eq)]
    pub struct DotEnv {
        assignments: Vec<Assignment>,
    }

    impl fmt::Debug for DotEnv {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("DotEnv")
                .field("keys", &self.keys().collect::<Vec<_>>())
                .finish()
        }
    }

    impl DotEnv {
        pub fn parse(input: &str) -> Result<Self, DotEnvError> {
            let chars: Vec<char> = input.chars().collect();
            let mut assignments = Vec::new();
            let mut index = 0;
            while index < chars.len() {
                while index < chars.len() && matches!(chars[index], ' ' | '\t' | '\r') {
                    index += 1;
                }
                if index >= chars.len() {
                    break;
                }
                if chars[index] == '\n' {
                    index += 1;
                    continue;
                }
                if chars[index] == '#' {
                    while index < chars.len() && chars[index] != '\n' {
                        index += 1;
                    }
                    continue;
                }

                if starts_with_export(&chars, index) {
                    index += "export".len();
                    while index < chars.len() && matches!(chars[index], ' ' | '\t') {
                        index += 1;
                    }
                }

                let line = 1 + chars[..index].iter().filter(|c| **c == '\n').count();
                let key = parse_key(&chars, &mut index, line)?;
                validate_key(&key)?;
                while index < chars.len() && matches!(chars[index], ' ' | '\t' | '\r') {
                    index += 1;
                }
                if index >= chars.len() || chars[index] == '\n' {
                    if index < chars.len() {
                        index += 1;
                    }
                    assignments.push(Assignment {
                        name: key,
                        value: None,
                    });
                    continue;
                }
                if chars[index] != '=' {
                    return Err(DotEnvError::InvalidKey(key));
                }
                index += 1;
                while index < chars.len() && matches!(chars[index], ' ' | '\t') {
                    index += 1;
                }
                let (template, next) = parse_value(&chars, index, line)?;
                assignments.push(Assignment {
                    name: key.clone(),
                    value: Some(template),
                });
                index = next;
                skip_to_newline(&chars, &mut index, &key)?;
            }
            Ok(Self { assignments })
        }

        pub fn len(&self) -> usize {
            self.assignments.len()
        }

        pub fn is_empty(&self) -> bool {
            self.assignments.is_empty()
        }

        pub fn keys(&self) -> impl Iterator<Item = &str> {
            self.assignments.iter().map(|entry| entry.name.as_str())
        }

        /// File values with `${…}` expanded. With `override_env`, earlier file lines
        /// beat `lookup` during expansion; otherwise `lookup` wins but the returned map
        /// still holds the file's own values (python-dotenv's `resolve` contract).
        pub fn resolve(
            &self,
            lookup: &dyn Fn(&str) -> Option<String>,
            override_env: bool,
        ) -> Result<BTreeMap<String, String>, DotEnvError> {
            let mut values: BTreeMap<String, String> = BTreeMap::new();
            for assignment in &self.assignments {
                let Some(template) = &assignment.value else {
                    continue;
                };
                let rendered = {
                    let overlay = |name: &str| -> Option<String> {
                        if override_env {
                            values.get(name).cloned().or_else(|| lookup(name))
                        } else {
                            lookup(name).or_else(|| values.get(name).cloned())
                        }
                    };
                    template.render(&overlay)?
                };
                values.insert(assignment.name.clone(), rendered);
            }
            Ok(values)
        }

        /// Apply the file to `env`, honouring `override_existing`. Expansion sees the
        /// file's own earlier values plus `env`.
        pub fn apply(
            &self,
            env: &mut BTreeMap<String, String>,
            override_existing: bool,
        ) -> Result<(), DotEnvError> {
            let mut file_values: BTreeMap<String, String> = BTreeMap::new();
            for assignment in &self.assignments {
                let Some(template) = &assignment.value else {
                    continue;
                };
                let rendered = {
                    let overlay = |name: &str| -> Option<String> {
                        if override_existing {
                            file_values
                                .get(name)
                                .cloned()
                                .or_else(|| env.get(name).cloned())
                        } else {
                            env.get(name)
                                .cloned()
                                .or_else(|| file_values.get(name).cloned())
                        }
                    };
                    template.render(&overlay)?
                };
                if override_existing || !env.contains_key(&assignment.name) {
                    env.insert(assignment.name.clone(), rendered.clone());
                }
                file_values.insert(assignment.name.clone(), rendered);
            }
            Ok(())
        }
    }

    fn starts_with_export(chars: &[char], index: usize) -> bool {
        const WORD: &str = "export";
        if index + WORD.len() >= chars.len() {
            return false;
        }
        for (offset, expected) in WORD.chars().enumerate() {
            if chars[index + offset] != expected {
                return false;
            }
        }
        matches!(chars[index + WORD.len()], ' ' | '\t')
    }

    fn parse_key(chars: &[char], index: &mut usize, line: usize) -> Result<String, DotEnvError> {
        if *index >= chars.len() {
            return Err(DotEnvError::InvalidKey(String::new()));
        }
        if matches!(chars[*index], '\'' | '"') {
            let quote = chars[*index];
            *index += 1;
            let start = *index;
            while *index < chars.len() && chars[*index] != quote {
                if chars[*index] == '\n' {
                    return Err(DotEnvError::UnterminatedQuote(line));
                }
                *index += 1;
            }
            if *index >= chars.len() {
                return Err(DotEnvError::UnterminatedQuote(line));
            }
            let key: String = chars[start..*index].iter().collect();
            *index += 1;
            return Ok(key);
        }
        let start = *index;
        while *index < chars.len() && !matches!(chars[*index], ' ' | '\t' | '=' | '\n' | '\r' | '#')
        {
            *index += 1;
        }
        Ok(chars[start..*index].iter().collect())
    }

    fn validate_key(key: &str) -> Result<(), DotEnvError> {
        if key.is_empty()
            || key
                .chars()
                .any(|c| c.is_control() || matches!(c, ' ' | '\t' | '=' | '#' | '\'' | '"'))
        {
            return Err(DotEnvError::InvalidKey(key.to_string()));
        }
        Ok(())
    }

    fn parse_value(
        chars: &[char],
        start: usize,
        line: usize,
    ) -> Result<(Template, usize), DotEnvError> {
        if start >= chars.len() || chars[start] == '\n' || chars[start] == '\r' {
            return Ok((Template::Interpolate(String::new()), start));
        }
        match chars[start] {
            '\'' => {
                let mut index = start + 1;
                let mut value = String::new();
                while index < chars.len() && chars[index] != '\'' {
                    value.push(chars[index]);
                    index += 1;
                }
                if index >= chars.len() {
                    return Err(DotEnvError::UnterminatedQuote(line));
                }
                Ok((Template::Literal(value), index + 1))
            }
            '"' => {
                let mut index = start + 1;
                let mut value = String::new();
                while index < chars.len() {
                    match chars[index] {
                        '"' => return Ok((Template::Interpolate(value), index + 1)),
                        '\\' => {
                            let next = chars.get(index + 1).copied();
                            match next {
                                Some('n') => value.push('\n'),
                                Some('r') => value.push('\r'),
                                Some('t') => value.push('\t'),
                                Some('\\') => value.push('\\'),
                                Some('"') => value.push('"'),
                                Some('\'') => value.push('\''),
                                Some('$') => value.push(text::escaped_dollar()),
                                Some(other) => {
                                    value.push('\\');
                                    value.push(other);
                                }
                                None => return Err(DotEnvError::UnterminatedQuote(line)),
                            }
                            index += 2;
                        }
                        c => {
                            value.push(c);
                            index += 1;
                        }
                    }
                }
                Err(DotEnvError::UnterminatedQuote(line))
            }
            _ => {
                let mut index = start;
                let mut value = String::new();
                let mut previous_whitespace = true;
                while index < chars.len() {
                    let c = chars[index];
                    if c == '\n' || c == '\r' {
                        break;
                    }
                    if c == '#' && previous_whitespace {
                        break;
                    }
                    value.push(c);
                    previous_whitespace = matches!(c, ' ' | '\t');
                    index += 1;
                }
                while value.ends_with(' ') || value.ends_with('\t') {
                    value.pop();
                }
                Ok((Template::Interpolate(value), index))
            }
        }
    }

    fn skip_to_newline(chars: &[char], index: &mut usize, key: &str) -> Result<(), DotEnvError> {
        while *index < chars.len() && matches!(chars[*index], ' ' | '\t' | '\r') {
            *index += 1;
        }
        if *index < chars.len() && chars[*index] == '#' {
            while *index < chars.len() && chars[*index] != '\n' {
                *index += 1;
            }
        }
        if *index < chars.len() && chars[*index] == '\n' {
            *index += 1;
            return Ok(());
        }
        if *index >= chars.len() {
            return Ok(());
        }
        Err(DotEnvError::TrailingCharacters(key.to_string()))
    }

    fn expand(
        value: &str,
        lookup: &dyn Fn(&str) -> Option<String>,
        depth: u8,
    ) -> Result<String, DotEnvError> {
        if depth > 8 {
            return Err(DotEnvError::TooDeep);
        }
        let chars: Vec<char> = value.chars().collect();
        let mut out = String::with_capacity(value.len());
        let mut index = 0;
        while index < chars.len() {
            let c = chars[index];
            if c == text::escaped_dollar() {
                out.push('$');
                index += 1;
                continue;
            }
            if c != '$' {
                out.push(c);
                index += 1;
                continue;
            }
            if chars.get(index + 1) == Some(&'{') {
                let close = chars[index + 2..]
                    .iter()
                    .position(|c| *c == '}')
                    .map(|offset| index + 2 + offset)
                    .ok_or(DotEnvError::UnterminatedVariable(index))?;
                let body: String = chars[index + 2..close].iter().collect();
                let (name, default, op) = split_reference(&body);
                let found = lookup(name.trim());
                let use_default = match op {
                    Some(":-") => found.as_deref().map_or(true, str::is_empty),
                    Some("-") => found.is_none(),
                    _ => false,
                };
                if use_default {
                    let default = default.unwrap_or("");
                    out.push_str(&expand(default, lookup, depth + 1)?);
                } else {
                    out.push_str(found.as_deref().unwrap_or(""));
                }
                index = close + 1;
            } else if chars
                .get(index + 1)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
            {
                let mut end = index + 1;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_')
                {
                    end += 1;
                }
                let name: String = chars[index + 1..end].iter().collect();
                out.push_str(lookup(&name).as_deref().unwrap_or(""));
                index = end;
            } else {
                out.push('$');
                index += 1;
            }
        }
        Ok(out)
    }

    fn split_reference(body: &str) -> (&str, Option<&str>, Option<&'static str>) {
        let body = body.strip_prefix("env:").unwrap_or(body);
        if let Some((name, default)) = body.split_once(":-") {
            return (name, Some(default), Some(":-"));
        }
        if let Some((name, default)) = body.split_once('-') {
            return (name, Some(default), Some("-"));
        }
        (body, None, None)
    }
}

// ---------------------------------------------------------------------------
// redact — L1-04
// ---------------------------------------------------------------------------

/// Secret redaction for log-bound text.
///
/// The oracle's `agent.redact` preserves a head/tail preview for shaped tokens. A log
/// sink is a persistence boundary, so this port masks the whole value: no prefix or
/// suffix of a secret reaches a file, stream or ring buffer. Registered exact values
/// are always masked, even when shape redaction is disabled (the oracle's vault-value
/// boundary has the same unconditional behaviour).
pub mod redact {
    /// Replacement for a masked secret.
    pub const MARKER: &str = "[REDACTED]";

    const PRIVATE_KEY_MARKER: &str = "[REDACTED PRIVATE KEY]";

    /// Prefixes (longest first), with the minimum opaque body length that makes the
    /// token a credential rather than prose (``sk-learn`` is not a token).
    const TOKEN_PREFIXES: &[(&str, usize)] = &[
        ("AGE-SECRET-KEY-1", 20),
        ("github_pat_", 10),
        ("GR1348941", 10),
        ("ctx7sk-", 10),
        ("glagent-", 10),
        ("glcbt-", 10),
        ("glffct-", 10),
        ("glimt-", 10),
        ("gloas-", 10),
        ("glpat-", 10),
        ("glptt-", 10),
        ("glrtr-", 10),
        ("glrt-", 10),
        ("glsoat-", 10),
        ("glwt-", 10),
        ("glft-", 10),
        ("gldt-", 10),
        ("retaindb_", 10),
        ("bb_live_", 10),
        ("sk_live_", 10),
        ("sk_test_", 10),
        ("dop_v1_", 10),
        ("doo_v1_", 10),
        ("am_org_", 20),
        ("gAAAA", 20),
        ("GOCSPX-", 8),
        ("AIza", 30),
        ("ya29.", 20),
        ("AQ.", 40),
        ("1//0", 20),
        ("xapp-", 10),
        ("xoxb-", 10),
        ("xoxa-", 10),
        ("xoxp-", 10),
        ("xoxr-", 10),
        ("xoxs-", 10),
        ("pplx-", 10),
        ("pypi-", 10),
        ("tvly-", 10),
        ("hsk-", 10),
        ("xai-", 30),
        ("fw-", 30),
        ("pk-lf-", 8),
        ("glc_", 29),
        ("glsa_", 10),
        ("ghp_", 10),
        ("gho_", 10),
        ("ghu_", 10),
        ("ghs_", 10),
        ("ghr_", 10),
        ("fal_", 10),
        ("fc-", 10),
        ("SG.", 22),
        ("hf_", 10),
        ("r8_", 10),
        ("npm_", 10),
        ("am_", 20),
        ("sk_", 10),
        ("exa_", 10),
        ("gsk_", 10),
        ("syt_", 10),
        ("mem0_", 10),
        ("brv_", 10),
        ("ntn_", 10),
        ("fw_", 30),
        ("fpk_", 30),
        ("sk-", 10),
    ];

    const SENSITIVE_QUERY_PARAMS: &[&str] = &[
        "accesstoken",
        "refreshtoken",
        "idtoken",
        "token",
        "apikey",
        "clientsecret",
        "password",
        "auth",
        "jwt",
        "session",
        "secret",
        "key",
        "code",
        "signature",
        "xamzsignature",
        "xgoogsignature",
        "sig",
        "usertoken",
    ];

    const SECRET_FLAGS: &[&str] = &[
        "--client-secret",
        "--access-token",
        "--auth-token",
        "--passphrase",
        "--password",
        "--apikey",
        "--api-key",
        "--passwd",
        "--secret",
        "--token",
        "--pass",
    ];

    /// A redaction policy with an explicit on/off switch and registered exact values.
    #[derive(Clone, PartialEq, Eq)]
    pub struct Redactor {
        enabled: bool,
        secrets: Vec<String>,
    }

    impl std::fmt::Debug for Redactor {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Redactor")
                .field("enabled", &self.enabled)
                .field("registered_values", &self.secrets.len())
                .finish()
        }
    }

    impl Redactor {
        /// Registered values are sorted longest-first so a shorter value cannot cut a
        /// longer one apart and leave its tail visible. `Debug` never prints the values.
        pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
            let mut ordered: Vec<String> = Vec::new();
            for secret in secrets {
                let secret = secret.trim_matches('\0').to_string();
                if secret.is_empty()
                    || secret == MARKER
                    || secret == PRIVATE_KEY_MARKER
                    || secret.trim().is_empty()
                    || ordered.contains(&secret)
                {
                    continue;
                }
                ordered.push(secret);
            }
            ordered.sort_by_key(|value| std::cmp::Reverse(value.len()));
            Self {
                enabled: true,
                secrets: ordered,
            }
        }

        /// Disable shape redaction. Registered exact values are still masked.
        pub fn disabled(mut self) -> Self {
            self.enabled = false;
            self
        }

        pub fn is_enabled(&self) -> bool {
            self.enabled
        }

        pub fn redact(&self, text: &str) -> String {
            let exact = redact_exact(text, &self.secrets);
            if self.enabled {
                redact_shapes(&exact)
            } else {
                exact
            }
        }
    }

    /// Shape redaction with no registered values.
    pub fn redact_shapes(text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let mut text = redact_private_keys(text);
        text = redact_prefixed_tokens(&text);
        text = redact_scheme_tokens(&text);
        text = redact_jwts(&text);
        text = redact_telegram_tokens(&text);
        text = redact_flags(&text);
        text = redact_authorization_headers(&text);
        text = redact_url_credentials(&text);
        text = redact_assignments(&text);
        text
    }

    /// Registered-value redaction plus shape redaction.
    pub fn redact(text: &str, secrets: &[String]) -> String {
        Redactor::new(secrets.iter().cloned()).redact(text)
    }

    fn redact_exact(text: &str, secrets: &[String]) -> String {
        let mut out = text.to_owned();
        for secret in secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), MARKER);
            }
        }
        out
    }

    fn redact_private_keys(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("-----BEGIN") {
            out.push_str(&rest[..start]);
            let after = &rest[start..];
            let Some(header_close) = after[10..].find("-----").map(|offset| 10 + offset + 5) else {
                out.push_str(after);
                return out;
            };
            if !after[..header_close].contains("PRIVATE KEY") {
                out.push_str(&after[..header_close]);
                rest = &after[header_close..];
                continue;
            }
            let body = &after[header_close..];
            let Some(end_start) = body.find("-----END") else {
                out.push_str(PRIVATE_KEY_MARKER);
                return out;
            };
            let end_tail = &body[end_start..];
            let end_len = end_tail[8..]
                .find("-----")
                .map(|offset| 8 + offset + 5)
                .unwrap_or(end_tail.len());
            out.push_str(PRIVATE_KEY_MARKER);
            rest = &body[end_start + end_len..];
        }
        out.push_str(rest);
        out
    }

    fn redact_prefixed_tokens(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut index = 0;
        while index < bytes.len() {
            let mut matched = None;
            for &(prefix, minimum) in TOKEN_PREFIXES {
                if !text[index..].starts_with(prefix) {
                    continue;
                }
                let body_start = index + prefix.len();
                let body_end = scan_token_body(bytes, body_start, prefix);
                if body_end - body_start < minimum
                    || !text[body_start..body_end]
                        .bytes()
                        .any(|b| b.is_ascii_alphanumeric())
                {
                    continue;
                }
                let boundary = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
                let glued = index > 0
                    && matches!(bytes[index - 1], b'_' | b'-')
                    && looks_opaque(&text[index..body_end]);
                if boundary || glued {
                    matched = Some(body_end);
                    break;
                }
            }
            if let Some(end) = matched {
                out.push_str(&text[copied..index]);
                out.push_str(MARKER);
                copied = end;
                index = end;
            } else {
                index += next_char_len(&text[index..]);
            }
        }
        out.push_str(&text[copied..]);
        out
    }

    fn scan_token_body(bytes: &[u8], mut index: usize, prefix: &str) -> usize {
        let base64_body = prefix.starts_with("gAAAA") || prefix.starts_with("glc_");
        while index < bytes.len() {
            let byte = bytes[index];
            let allowed = byte.is_ascii_alphanumeric()
                || byte == b'_'
                || byte == b'-'
                || byte == b'.'
                || (base64_body && matches!(byte, b'+' | b'/' | b'='));
            if !allowed {
                break;
            }
            index += 1;
        }
        index
    }

    /// A long mixed-case/digit run is a real token body; a hyphenated dictionary word
    /// glued to a prefix is not.
    fn looks_opaque(value: &str) -> bool {
        let mut longest = 0usize;
        let mut current = 0usize;
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() {
                current += 1;
                longest = longest.max(current);
            } else {
                current = 0;
            }
        }
        if longest < 16 {
            return false;
        }
        value
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|run| {
                run.len() >= 16
                    && !run.chars().all(|c| c.is_ascii_digit())
                    && !run.chars().all(|c| c.is_ascii_lowercase())
                    && !run.chars().all(|c| c.is_ascii_uppercase())
            })
    }

    fn redact_scheme_tokens(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut search = 0;
        while let Some(offset) = find_ci(&text[search..], "bearer") {
            let start = search + offset;
            let after = &text[start + 6..];
            if !after.starts_with([' ', '\t']) {
                search = start + 6;
                continue;
            }
            if start > 0 && text.as_bytes()[start - 1].is_ascii_alphanumeric() {
                search = start + 6;
                continue;
            }
            let spaces = after.len() - after.trim_start_matches([' ', '\t']).len();
            let value_start = start + 6 + spaces;
            let value_end = scan_until_delimiter(text, value_start);
            let value = &text[value_start..value_end];
            if value.len() >= 8 && !is_marker(value) {
                out.push_str(&text[copied..value_start]);
                out.push_str(MARKER);
                copied = value_end;
            }
            search = value_end.max(start + 6);
        }
        out.push_str(&text[copied..]);
        out
    }

    fn redact_authorization_headers(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut search = 0;
        while let Some(offset) = find_ci(&text[search..], "authorization") {
            let start = search + offset;
            let after = &text[start + "authorization".len()..];
            let Some(colon) = after.find(':') else {
                search = start + "authorization".len();
                continue;
            };
            if colon > 32 {
                search = start + "authorization".len();
                continue;
            }
            let value_start = start + "authorization".len() + colon + 1;
            let mut credential_start = value_start;
            while credential_start < text.len()
                && matches!(text.as_bytes()[credential_start], b' ' | b'\t')
            {
                credential_start += 1;
            }
            let scheme_end = scan_until_whitespace(text, credential_start);
            let has_scheme = text
                .as_bytes()
                .get(scheme_end)
                .is_some_and(|byte| matches!(byte, b' ' | b'\t'));
            let mut credential = if has_scheme {
                scheme_end
            } else {
                credential_start
            };
            while credential < text.len() && matches!(text.as_bytes()[credential], b' ' | b'\t') {
                credential += 1;
            }
            let credential_end = scan_until_delimiter(text, credential);
            if credential_end > credential
                && !is_marker(&text[credential..credential_end])
                && text[credential..credential_end].len() >= 8
            {
                out.push_str(&text[copied..credential]);
                out.push_str(MARKER);
                copied = credential_end;
            }
            search = credential_end.max(start + "authorization".len());
        }
        out.push_str(&text[copied..]);
        out
    }

    fn redact_jwts(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut search = 0;
        while let Some(offset) = text[search..].find("eyJ") {
            let start = search + offset;
            if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
                search = start + 3;
                continue;
            }
            let mut end = scan_alnum_dash(bytes, start + 3);
            if end - start < 13 {
                search = start + 3;
                continue;
            }
            for _ in 0..2 {
                if end < bytes.len() && bytes[end] == b'.' {
                    let segment = scan_alnum_dash(bytes, end + 1);
                    if segment > end + 4 {
                        end = segment;
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            }
            out.push_str(&text[copied..start]);
            out.push_str(MARKER);
            copied = end;
            search = end;
        }
        out.push_str(&text[copied..]);
        out
    }

    fn scan_alnum_dash(bytes: &[u8], mut index: usize) -> usize {
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'_' | b'-'))
        {
            index += 1;
        }
        index
    }

    fn redact_telegram_tokens(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index].is_ascii_digit() {
                let digits_start = index;
                let mut digits_end = index;
                while digits_end < bytes.len() && bytes[digits_end].is_ascii_digit() {
                    digits_end += 1;
                }
                let digit_count = digits_end - digits_start;
                if (8..=10).contains(&digit_count)
                    && bytes.get(digits_end) == Some(&b':')
                    && (digits_start == 0 || !bytes[digits_start - 1].is_ascii_alphanumeric())
                {
                    let body_start = digits_end + 1;
                    let body_end = scan_alnum_dash(bytes, body_start);
                    if body_end - body_start >= 35 {
                        out.push_str(&text[copied..digits_start]);
                        out.push_str(MARKER);
                        copied = body_end;
                        index = body_end;
                        continue;
                    }
                }
                index = digits_end;
            } else {
                index += next_char_len(&text[index..]);
            }
        }
        out.push_str(&text[copied..]);
        out
    }

    fn redact_flags(text: &str) -> String {
        let mut text = text.to_owned();
        for flag in SECRET_FLAGS {
            text = redact_flag(&text, flag);
        }
        text
    }

    fn redact_flag(text: &str, flag: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut search = 0;
        while let Some(offset) = find_ci(&text[search..], flag) {
            let start = search + offset;
            let after_flag = &text[start + flag.len()..];
            if after_flag.starts_with('=') {
                search = start + flag.len();
                continue;
            }
            if !after_flag.starts_with([' ', '\t']) {
                search = start + flag.len();
                continue;
            }
            let spaces = after_flag.len() - after_flag.trim_start_matches([' ', '\t']).len();
            let value_start = start + flag.len() + spaces;
            let value_end = scan_until_delimiter(text, value_start);
            let value = &text[value_start..value_end];
            if !value.is_empty()
                && !value.starts_with(['-', '$', '<', '{', '%'])
                && !value.chars().all(|c| c.is_ascii_digit())
                && !is_flag_placeholder(value)
                && !is_marker(value)
            {
                out.push_str(&text[copied..value_start]);
                out.push_str(MARKER);
                copied = value_end;
            }
            search = value_end.max(start + flag.len());
        }
        out.push_str(&text[copied..]);
        out
    }

    fn is_flag_placeholder(value: &str) -> bool {
        value
            .chars()
            .all(|c| c.is_ascii_uppercase() || matches!(c, '_' | '-'))
            || (value.len() <= 8 && value.chars().all(|c| c.is_ascii_lowercase()))
            || value.starts_with('[')
            || value.starts_with('(')
            || value.ends_with("...")
            || value.ends_with("xxx")
            || value.ends_with("XXX")
    }

    fn redact_assignments(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut index = 0;
        while index < bytes.len() {
            if matches!(bytes[index], b'=' | b':') {
                if let Some((value_start, value_end, key_start, key_end)) =
                    assignment_span(text, index)
                {
                    let key = &text[key_start..key_end];
                    let value = &text[value_start..value_end];
                    if should_redact_assignment(key, value) {
                        out.push_str(&text[copied..value_start]);
                        out.push_str(MARKER);
                        copied = value_end;
                        index = value_end;
                        continue;
                    }
                }
            }
            index += next_char_len(&text[index..]);
        }
        out.push_str(&text[copied..]);
        out
    }

    /// `(value_start, value_end, key_start, key_end)` for a `key=value`, `key: value`,
    /// `"key": "value"` or `--flag=value` occurrence. The value span excludes quotes so
    /// the quotes survive around the marker.
    fn assignment_span(text: &str, separator: usize) -> Option<(usize, usize, usize, usize)> {
        let bytes = text.as_bytes();
        if separator + 1 < bytes.len() && bytes[separator + 1] == b'=' {
            return None;
        }
        if separator > 0 && matches!(bytes[separator - 1], b'!' | b'<' | b'>' | b'=') {
            return None;
        }
        if separator + 2 < bytes.len()
            && bytes[separator + 1] == b'/'
            && bytes[separator + 2] == b'/'
        {
            return None;
        }
        let mut key_end = separator;
        while key_end > 0 && bytes[key_end - 1] == b' ' {
            key_end -= 1;
        }
        if key_end == 0 || bytes[key_end - 1].is_ascii_whitespace() {
            return None;
        }
        let (key_start, key_stop);
        if matches!(bytes[key_end - 1], b'"' | b'\'') {
            let quote = bytes[key_end - 1];
            let close = key_end - 1;
            let mut start = close;
            while start > 0 {
                start -= 1;
                if bytes[start] == quote {
                    break;
                }
            }
            if bytes.get(start) != Some(&quote) || start == close {
                return None;
            }
            key_start = start + 1;
            key_stop = close;
        } else {
            let mut start = key_end;
            while start > 0 && is_key_byte(bytes[start - 1]) {
                start -= 1;
            }
            if start == key_end {
                return None;
            }
            key_start = start;
            key_stop = key_end;
        }
        if key_stop <= key_start || key_stop - key_start > 128 {
            return None;
        }
        let mut value_start = separator + 1;
        while value_start < bytes.len() && matches!(bytes[value_start], b' ' | b'\t') {
            value_start += 1;
        }
        if value_start >= bytes.len() {
            return None;
        }
        let value_end = if matches!(bytes[value_start], b'"' | b'\'') {
            let quote = bytes[value_start];
            let line_end = bytes[value_start + 1..]
                .iter()
                .position(|byte| matches!(byte, b'\n' | b'\r'))
                .map(|offset| value_start + 1 + offset)
                .unwrap_or(bytes.len());
            let mut cursor = value_start + 1;
            let mut close = None;
            while cursor < line_end {
                if quote == b'"' && bytes[cursor] == b'\\' {
                    cursor += 2;
                    continue;
                }
                if bytes[cursor] == quote {
                    close = Some(cursor);
                    break;
                }
                cursor += 1;
            }
            close.unwrap_or(line_end)
        } else {
            scan_until_delimiter(text, value_start)
        };
        if value_end <= value_start {
            return None;
        }
        Some((value_start, value_end, key_start, key_stop))
    }

    fn is_key_byte(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
    }

    fn should_redact_assignment(key: &str, value: &str) -> bool {
        if !is_secret_key(key) {
            return false;
        }
        let trimmed = value.trim().trim_matches(['"', '\'']);
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.is_empty()
            || is_marker(trimmed)
            || trimmed.chars().all(|c| c.is_ascii_digit())
            || trimmed.starts_with(['$', '<', '{', '%'])
            || lower.starts_with("os.getenv")
            || lower.starts_with("process.env")
            || lower.starts_with("$env{")
            || matches!(
                lower.as_str(),
                "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "none" | "~"
            )
        {
            return false;
        }
        if !is_password_key(key)
            && (trimmed.starts_with('/') || trimmed.starts_with('~'))
            && !trimmed.split('/').any(looks_opaque)
        {
            return false;
        }
        true
    }

    fn is_marker(value: &str) -> bool {
        value == "***"
            || value == MARKER
            || value.starts_with("[REDACTED")
            || value.starts_with("«redacted")
    }

    fn is_secret_key(key: &str) -> bool {
        let key = key.trim_matches(['"', '\'']).trim_start_matches('-');
        let lower = key.to_ascii_lowercase();
        if lower.is_empty() {
            return false;
        }
        if lower.ends_with("password")
            || lower.ends_with("passwd")
            || lower.ends_with("passphrase")
            || lower.ends_with("secret")
            || lower.ends_with("credential")
            || lower.ends_with("credentials")
            || lower.ends_with("privatekey")
            || lower.ends_with("secretkey")
            || lower.ends_with("accesskey")
            || lower.ends_with("signingkey")
            || lower.ends_with("authkey")
            || lower.ends_with("apikey")
            || lower.ends_with("api_key")
        {
            return true;
        }
        if lower.ends_with("token") {
            return !(lower.starts_with("max")
                || lower.ends_with("tokencount")
                || lower.ends_with("tokenlimit"));
        }
        let last = lower
            .rsplit(|c: char| matches!(c, '_' | '-' | '.' | '/'))
            .next()
            .unwrap_or("");
        match last {
            "pw" | "pass" | "auth" => true,
            "key" => {
                let qualifier = lower
                    .strip_suffix("key")
                    .and_then(|rest| {
                        rest.trim_end_matches(['_', '-', '.', '/'])
                            .rsplit(|c: char| matches!(c, '_' | '-' | '.' | '/'))
                            .next()
                    })
                    .unwrap_or("");
                matches!(
                    qualifier,
                    "api"
                        | "secret"
                        | "access"
                        | "private"
                        | "signing"
                        | "client"
                        | "auth"
                        | "aws"
                        | "account"
                        | "encryption"
                        | "master"
                )
            }
            _ => false,
        }
    }

    fn is_password_key(key: &str) -> bool {
        let lower = key.to_ascii_lowercase();
        lower.ends_with("password")
            || lower.ends_with("passwd")
            || lower.ends_with("passphrase")
            || lower.ends_with("pw")
            || lower.ends_with("pass")
    }

    fn redact_url_credentials(text: &str) -> String {
        let text = redact_query_params(text);
        redact_userinfo(&text)
    }

    fn redact_query_params(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut index = 0;
        while index < bytes.len() {
            if matches!(bytes[index], b'?' | b'&' | b';') {
                let name_start = index + 1;
                let mut name_end = name_start;
                while name_end < bytes.len()
                    && (bytes[name_end].is_ascii_alphanumeric()
                        || matches!(bytes[name_end], b'_' | b'-' | b'.' | b'~' | b'%'))
                {
                    name_end += 1;
                }
                if name_end > name_start && bytes.get(name_end) == Some(&b'=') {
                    let compact: String = text[name_start..name_end]
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric())
                        .map(|c| c.to_ascii_lowercase())
                        .collect();
                    if SENSITIVE_QUERY_PARAMS.contains(&compact.as_str()) {
                        let value_start = name_end + 1;
                        let mut value_end = value_start;
                        while value_end < bytes.len()
                            && !matches!(
                                bytes[value_end],
                                b'&' | b'#' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\''
                            )
                        {
                            value_end += 1;
                        }
                        let value = &text[value_start..value_end];
                        if !value.is_empty() && !is_marker(value) {
                            out.push_str(&text[copied..value_start]);
                            out.push_str("***");
                            copied = value_end;
                            index = value_end;
                            continue;
                        }
                    }
                }
            }
            index += next_char_len(&text[index..]);
        }
        out.push_str(&text[copied..]);
        out
    }

    fn redact_userinfo(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut search = 0;
        while let Some(offset) = text[search..].find("://") {
            let scheme_at = search + offset;
            let authority_start = scheme_at + 3;
            let mut authority_end = authority_start;
            while authority_end < bytes.len()
                && !matches!(
                    bytes[authority_end],
                    b'/' | b'?' | b'#' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\''
                )
            {
                authority_end += 1;
            }
            if let Some(at) = text[authority_start..authority_end].rfind('@') {
                let at = authority_start + at;
                if let Some(colon) = text[authority_start..at].rfind(':') {
                    let colon = authority_start + colon;
                    let password = &text[colon + 1..at];
                    if !password.is_empty() && !is_marker(password) {
                        out.push_str(&text[copied..colon + 1]);
                        out.push_str("***");
                        copied = at;
                    }
                }
            }
            search = authority_end.max(scheme_at + 3);
            if search >= text.len() {
                break;
            }
        }
        out.push_str(&text[copied..]);
        out
    }

    fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
        haystack
            .as_bytes()
            .windows(needle.len())
            .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
    }

    fn scan_until_whitespace(text: &str, mut index: usize) -> usize {
        let bytes = text.as_bytes();
        while index < bytes.len() && !matches!(bytes[index], b' ' | b'\t' | b'\n' | b'\r') {
            index += 1;
        }
        index
    }

    fn scan_until_delimiter(text: &str, mut index: usize) -> usize {
        let bytes = text.as_bytes();
        while index < bytes.len()
            && !matches!(
                bytes[index],
                b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b',' | b';' | b'}' | b']' | b')'
            )
        {
            index += 1;
        }
        index
    }

    fn next_char_len(text: &str) -> usize {
        text.chars().next().map_or(1, char::len_utf8)
    }
}

// ---------------------------------------------------------------------------
// logging — L1-04
// ---------------------------------------------------------------------------

/// Level-routed logging whose formatter redacts every record before any sink sees it.
///
/// The oracle installs a `RedactingFormatter` on rotating file handlers and adds a
/// redacting stderr handler for verbose mode. Sinks are explicit here (file, stream,
/// in-memory ring) so a caller can prove the same policy on each destination; the
/// record is redacted once, before routing, so a sink cannot observe the raw value.
pub mod logging {
    use super::redact::Redactor;
    use chrono::{DateTime, Utc};
    use chrono_tz::Tz;
    use std::collections::VecDeque;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Write};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// Python logging levels in severity order.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum Level {
        Debug,
        Info,
        Warn,
        Error,
    }

    impl Level {
        /// Oracle-style fallback: an unknown name logs at `INFO`.
        pub fn parse(name: &str) -> Self {
            match name.trim().to_ascii_uppercase().as_str() {
                "DEBUG" => Level::Debug,
                "INFO" => Level::Info,
                "WARNING" | "WARN" => Level::Warn,
                "ERROR" | "CRITICAL" | "FATAL" => Level::Error,
                _ => Level::Info,
            }
        }

        pub fn label(self) -> &'static str {
            match self {
                Level::Debug => "DEBUG",
                Level::Info => "INFO",
                Level::Warn => "WARNING",
                Level::Error => "ERROR",
            }
        }
    }

    impl std::fmt::Display for Level {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.label())
        }
    }

    /// A destination. `emit` receives the already-redacted, single-line record.
    pub trait Sink: Send + Sync {
        fn min_level(&self) -> Level;
        fn emit(&self, line: &str);
    }

    /// Appending file sink, optionally size-rotated. Parent directories are created and
    /// the file is opened `0600`, matching the profile's private log directory.
    pub struct FileSink {
        min_level: Level,
        path: PathBuf,
        max_bytes: Option<u64>,
        backups: usize,
        writer: Mutex<Option<File>>,
    }

    impl FileSink {
        pub fn new(path: impl AsRef<Path>, min_level: Level) -> io::Result<Self> {
            Self::build(path.as_ref().to_path_buf(), min_level, None, 0)
        }

        pub fn rotating(
            path: impl AsRef<Path>,
            min_level: Level,
            max_bytes: u64,
            backups: usize,
        ) -> io::Result<Self> {
            Self::build(
                path.as_ref().to_path_buf(),
                min_level,
                Some(max_bytes.max(1)),
                backups,
            )
        }

        fn build(
            path: PathBuf,
            min_level: Level,
            max_bytes: Option<u64>,
            backups: usize,
        ) -> io::Result<Self> {
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                fs::create_dir_all(parent)?;
            }
            let file = Self::open(&path)?;
            Ok(Self {
                min_level,
                path,
                max_bytes,
                backups,
                writer: Mutex::new(Some(file)),
            })
        }

        fn open(path: &Path) -> io::Result<File> {
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            crate::util::fs_permissions::set_open_options_mode(&mut options, 0o600);
            options.open(path)
        }

        fn rotate(&self, writer: &mut Option<File>) {
            *writer = None;
            let path = &self.path;
            if self.backups == 0 {
                let _ = fs::remove_file(path);
            } else {
                let backup = |number: usize| {
                    let mut name = path.as_os_str().to_owned();
                    name.push(format!(".{number}"));
                    PathBuf::from(name)
                };
                let _ = fs::remove_file(backup(self.backups));
                for number in (1..self.backups).rev() {
                    let _ = fs::rename(backup(number), backup(number + 1));
                }
                let _ = fs::rename(path, backup(1));
            }
            *writer = Self::open(path).ok();
        }
    }

    impl Sink for FileSink {
        fn min_level(&self) -> Level {
            self.min_level
        }

        fn emit(&self, line: &str) {
            let mut writer = match self.writer.lock() {
                Ok(writer) => writer,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(max_bytes) = self.max_bytes {
                let current = writer
                    .as_ref()
                    .and_then(|file| file.metadata().ok())
                    .map_or(0, |metadata| metadata.len());
                if current > 0 && current + line.len() as u64 + 1 > max_bytes {
                    self.rotate(&mut writer);
                }
            }
            if let Some(file) = writer.as_mut() {
                let _ = file.write_all(line.as_bytes());
                let _ = file.write_all(b"\n");
            }
        }
    }

    /// Any writer as a sink: `std::io::stderr()`, a test buffer, a terminal stream.
    pub struct StreamSink<W: Write + Send + 'static> {
        min_level: Level,
        writer: Mutex<W>,
    }

    impl<W: Write + Send + 'static> StreamSink<W> {
        pub fn new(writer: W, min_level: Level) -> Self {
            Self {
                min_level,
                writer: Mutex::new(writer),
            }
        }
    }

    impl<W: Write + Send + 'static> Sink for StreamSink<W> {
        fn min_level(&self) -> Level {
            self.min_level
        }

        fn emit(&self, line: &str) {
            let mut writer = match self.writer.lock() {
                Ok(writer) => writer,
                Err(poisoned) => poisoned.into_inner(),
            };
            let _ = writer.write_all(line.as_bytes());
            let _ = writer.write_all(b"\n");
            let _ = writer.flush();
        }
    }

    /// A stderr sink with the oracle's Unicode-tolerant stream behaviour.
    pub fn stderr(min_level: Level) -> StreamSink<io::Stderr> {
        StreamSink::new(io::stderr(), min_level)
    }

    /// Bounded in-memory ring. Clones share the same buffer.
    #[derive(Clone)]
    pub struct MemorySink {
        min_level: Level,
        capacity: usize,
        lines: Arc<Mutex<VecDeque<String>>>,
    }

    impl MemorySink {
        pub fn new(capacity: usize, min_level: Level) -> Self {
            Self {
                min_level,
                capacity: capacity.max(1),
                lines: Arc::new(Mutex::new(VecDeque::new())),
            }
        }

        pub fn records(&self) -> Vec<String> {
            let lines = match self.lines.lock() {
                Ok(lines) => lines,
                Err(poisoned) => poisoned.into_inner(),
            };
            lines.iter().cloned().collect()
        }

        pub fn clear(&self) {
            let mut lines = match self.lines.lock() {
                Ok(lines) => lines,
                Err(poisoned) => poisoned.into_inner(),
            };
            lines.clear();
        }
    }

    impl Sink for MemorySink {
        fn min_level(&self) -> Level {
            self.min_level
        }

        fn emit(&self, line: &str) {
            let mut lines = match self.lines.lock() {
                Ok(lines) => lines,
                Err(poisoned) => poisoned.into_inner(),
            };
            if lines.len() == self.capacity {
                lines.pop_front();
            }
            lines.push_back(line.to_owned());
        }
    }

    /// Fan-out logger. The clock and zone are injected so timestamp tests are exact.
    pub struct Logger {
        level: Level,
        redactor: Redactor,
        zone: Option<Tz>,
        clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
        sinks: Vec<Arc<dyn Sink>>,
        session: Mutex<Option<String>>,
    }

    impl Logger {
        pub fn new(level: Level, redactor: Redactor) -> Self {
            Self {
                level,
                redactor,
                zone: None,
                clock: Arc::new(Utc::now),
                sinks: Vec::new(),
                session: Mutex::new(None),
            }
        }

        /// `None` follows the server's local zone, the oracle's absent/invalid-zone rule.
        pub fn with_zone(mut self, zone: Option<Tz>) -> Self {
            self.zone = zone;
            self
        }

        pub fn with_clock<F>(mut self, clock: F) -> Self
        where
            F: Fn() -> DateTime<Utc> + Send + Sync + 'static,
        {
            self.clock = Arc::new(clock);
            self
        }

        pub fn with_sink(mut self, sink: Arc<dyn Sink>) -> Self {
            self.sinks.push(sink);
            self
        }

        pub fn add_sink(&mut self, sink: Arc<dyn Sink>) {
            self.sinks.push(sink);
        }

        pub fn level(&self) -> Level {
            self.level
        }

        pub fn set_level(&mut self, level: Level) {
            self.level = level;
        }

        pub fn enabled(&self, level: Level) -> bool {
            level >= self.level
        }

        /// Per-logger session tag, rendered as `[session]` after the level.
        pub fn set_session(&self, session: Option<&str>) {
            let mut slot = match self.session.lock() {
                Ok(slot) => slot,
                Err(poisoned) => poisoned.into_inner(),
            };
            *slot = session.map(str::to_owned);
        }

        pub fn clear_session(&self) {
            self.set_session(None);
        }

        pub fn log(&self, level: Level, target: &str, message: impl AsRef<str>) {
            if !self.enabled(level) {
                return;
            }
            let timestamp = format_timestamp((self.clock)(), self.zone);
            let session = match self.session.lock() {
                Ok(session) => session.clone(),
                Err(poisoned) => poisoned.into_inner().clone(),
            };
            let message = self.redactor.redact(&sanitize_log_text(message.as_ref()));
            let sanitized_target = sanitize_log_text(target);
            let target = canonical_target(&sanitized_target);
            let mut line = format!("{timestamp} {} ", level.label());
            if let Some(session) = session.filter(|session| !session.is_empty()) {
                line.push('[');
                line.push_str(&sanitize_log_text(&session));
                line.push_str("] ");
            }
            line.push_str(target);
            line.push_str(": ");
            line.push_str(&message);
            let line = self.redactor.redact(&line);
            for sink in &self.sinks {
                if level >= sink.min_level() {
                    sink.emit(&line);
                }
            }
        }

        pub fn debug(&self, target: &str, message: impl AsRef<str>) {
            self.log(Level::Debug, target, message);
        }

        pub fn info(&self, target: &str, message: impl AsRef<str>) {
            self.log(Level::Info, target, message);
        }

        pub fn warn(&self, target: &str, message: impl AsRef<str>) {
            self.log(Level::Warn, target, message);
        }

        pub fn error(&self, target: &str, message: impl AsRef<str>) {
            self.log(Level::Error, target, message);
        }
    }

    /// `2026-01-14 23:05:06,789` — Python's `asctime` shape, in the profile zone.
    fn format_timestamp(value: DateTime<Utc>, zone: Option<Tz>) -> String {
        const FORMAT: &str = "%Y-%m-%d %H:%M:%S,%3f";
        match zone {
            Some(zone) => value.with_timezone(&zone).format(FORMAT).to_string(),
            None => value
                .with_timezone(&chrono::Local)
                .format(FORMAT)
                .to_string(),
        }
    }

    fn canonical_target(name: &str) -> &str {
        name.strip_prefix("hermes_agent.").unwrap_or(name)
    }

    /// Replace control characters and Unicode line separators so interpolated text
    /// cannot forge a log record.
    fn sanitize_log_text(text: &str) -> String {
        text.chars()
            .map(|character| {
                if matches!(
                    character,
                    '\u{0}'..='\u{1f}' | '\u{7f}' | '\u{85}' | '\u{2028}' | '\u{2029}'
                ) {
                    ' '
                } else {
                    character
                }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// yaml — L1-09
// ---------------------------------------------------------------------------

/// YAML loading with duplicate-key refusal, merge keys, env expansion and YAML 1.1
/// scalar coercion.
pub mod yaml {
    use serde_yaml::{Mapping, Value};
    use std::fmt;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum YamlError {
        Parse(String),
        Merge(String),
        UndefinedVariable(String),
    }

    impl fmt::Display for YamlError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                YamlError::Parse(detail) => write!(f, "YAML parse error: {detail}"),
                YamlError::Merge(detail) => write!(f, "YAML merge error: {detail}"),
                YamlError::UndefinedVariable(name) => {
                    write!(f, "environment variable {name:?} is not set")
                }
            }
        }
    }

    impl std::error::Error for YamlError {}

    /// What an unset `${VAR}` does during expansion.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum MissingVar {
        /// Keep the literal `${VAR}` (the oracle's config loader).
        KeepLiteral,
        /// Fail the load.
        Error,
        /// Substitute the empty string.
        Empty,
    }

    /// Parse and apply `<<` merge keys. Duplicate mapping keys are a parse error
    /// (serde_yaml refuses them while building `Value`), matching ruamel's policy.
    pub fn load(text: &str) -> Result<Value, YamlError> {
        let mut value: Value =
            serde_yaml::from_str(text).map_err(|error| YamlError::Parse(error.to_string()))?;
        value
            .apply_merge()
            .map_err(|error| YamlError::Merge(error.to_string()))?;
        Ok(value)
    }

    /// Parse, merge, then expand `${VAR}` / `${env:VAR}` once, in document order.
    /// Substituted text is never rescanned. Non-env secret refs (`${file:…}`) stay
    /// literal; keys are never expanded.
    pub fn load_expanded(
        text: &str,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Value, YamlError> {
        load_expanded_with(text, lookup, MissingVar::KeepLiteral)
    }

    pub fn load_expanded_with(
        text: &str,
        lookup: &dyn Fn(&str) -> Option<String>,
        missing: MissingVar,
    ) -> Result<Value, YamlError> {
        let mut value = load(text)?;
        expand_env(&mut value, lookup, missing)?;
        Ok(value)
    }

    pub fn expand_env(
        value: &mut Value,
        lookup: &dyn Fn(&str) -> Option<String>,
        missing: MissingVar,
    ) -> Result<(), YamlError> {
        match value {
            Value::String(text) => {
                *text = expand_string(text, lookup, missing)?;
            }
            Value::Sequence(items) => {
                for item in items {
                    expand_env(item, lookup, missing)?;
                }
            }
            Value::Mapping(mapping) => {
                for (_key, item) in mapping.iter_mut() {
                    expand_env(item, lookup, missing)?;
                }
            }
            Value::Tagged(tagged) => expand_env(&mut tagged.value, lookup, missing)?,
            _ => {}
        }
        Ok(())
    }

    fn expand_string(
        text: &str,
        lookup: &dyn Fn(&str) -> Option<String>,
        missing: MissingVar,
    ) -> Result<String, YamlError> {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find('}') else {
                out.push_str(&rest[start..]);
                return Ok(out);
            };
            let body = &after[..end];
            match variable_name(body) {
                Some(name) => match lookup(&name) {
                    Some(value) => out.push_str(&value),
                    None => match missing {
                        MissingVar::KeepLiteral => out.push_str(&rest[start..start + 2 + end + 1]),
                        MissingVar::Error => return Err(YamlError::UndefinedVariable(name)),
                        MissingVar::Empty => {}
                    },
                },
                None => out.push_str(&rest[start..start + 2 + end + 1]),
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        Ok(out)
    }

    /// `Some(name)` for plain and `env:` refs; `None` for non-env secret refs and
    /// empty bodies, which stay literal.
    fn variable_name(body: &str) -> Option<String> {
        let body = body.trim();
        if body.is_empty() {
            return None;
        }
        if let Some(name) = body.strip_prefix("env:") {
            let name = name.trim();
            return (!name.is_empty()).then(|| name.to_string());
        }
        if let Some((prefix, _)) = body.split_once(':') {
            let mut chars = prefix.chars();
            if chars.next().is_some_and(|c| c.is_ascii_lowercase())
                && chars
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
            {
                return None;
            }
        }
        Some(body.to_string())
    }

    /// YAML 1.1 boolean accessor (`scalar_bool_1_1`): the oracle parses with ruamel's
    /// versioned 1.1 resolver, so `y`/`Y`, `yes`/`Yes`/`YES`, `on`/`On`/`ON` and the
    /// false spellings are booleans. `serde_yaml` parses YAML 1.2 core and leaves the
    /// 1.1-only spellings as strings; `load` must keep that 1.2 tree intact (it cannot
    /// distinguish `yes` from `"yes"` after parsing), so every boolean setting reads
    /// through this accessor instead of `Value::as_bool`.
    pub fn scalar_bool(value: &Value) -> Option<bool> {
        match value {
            Value::Bool(value) => Some(*value),
            Value::String(text) => match text.to_ascii_lowercase().as_str() {
                "y" | "yes" | "true" | "on" => Some(true),
                "n" | "no" | "false" | "off" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    /// YAML 1.1 integer accessor: native numbers plus decimal, binary (`0b`),
    /// hexadecimal (`0x`), octal (`0…`/`0o…`) and base-60 (`190:20:30`) strings,
    /// with `_` digit separators.
    pub fn scalar_i64(value: &Value) -> Option<i64> {
        match value {
            Value::Number(number) => number
                .as_i64()
                .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok())),
            Value::String(text) => parse_i64(text),
            _ => None,
        }
    }

    fn parse_i64(text: &str) -> Option<i64> {
        let cleaned = text.trim().replace('_', "");
        let (sign, digits) = match cleaned.strip_prefix('-') {
            Some(rest) => (-1i64, rest),
            None => (1i64, cleaned.strip_prefix('+').unwrap_or(&cleaned)),
        };
        if digits.is_empty() {
            return None;
        }
        if digits.contains(':') {
            let mut parts = digits.split(':');
            let mut total = parts.next()?.parse::<i64>().ok()?;
            for part in parts {
                let value = part.parse::<i64>().ok()?;
                if !(0..60).contains(&value) {
                    return None;
                }
                total = total.checked_mul(60)?.checked_add(value)?;
            }
            return Some(sign * total);
        }
        let value = if let Some(hex) = digits.strip_prefix("0x") {
            i64::from_str_radix(hex, 16).ok()?
        } else if let Some(binary) = digits.strip_prefix("0b") {
            i64::from_str_radix(binary, 2).ok()?
        } else if let Some(octal) = digits.strip_prefix("0o") {
            i64::from_str_radix(octal, 8).ok()?
        } else if digits.len() > 1
            && digits.starts_with('0')
            && digits.chars().all(|c| ('0'..='7').contains(&c))
        {
            i64::from_str_radix(digits, 8).ok()?
        } else {
            digits.parse::<i64>().ok()?
        };
        Some(sign * value)
    }

    /// YAML 1.1 float accessor: native numbers, decimal strings, base-60
    /// (`1:30.5`), `.inf`/`.Inf`/`.INF` and `.nan`.
    pub fn scalar_f64(value: &Value) -> Option<f64> {
        match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => parse_f64(text),
            _ => None,
        }
    }

    fn parse_f64(text: &str) -> Option<f64> {
        let cleaned = text.trim().replace('_', "");
        let (sign, unsigned) = match cleaned.strip_prefix('-') {
            Some(rest) => (-1.0f64, rest),
            None => (1.0f64, cleaned.strip_prefix('+').unwrap_or(&cleaned)),
        };
        match unsigned.to_ascii_lowercase().as_str() {
            ".inf" => return Some(sign * f64::INFINITY),
            ".nan" => return Some(f64::NAN),
            _ => {}
        }
        if unsigned.contains(':') {
            let mut parts = unsigned.split(':');
            let mut total = parts.next()?.parse::<f64>().ok()?;
            for part in parts {
                let value = part.parse::<f64>().ok()?;
                if !(0.0..60.0).contains(&value) {
                    return None;
                }
                total = total * 60.0 + value;
            }
            return Some(sign * total);
        }
        unsigned.parse::<f64>().ok().map(|value| sign * value)
    }

    /// Read a mapping key as a string; returns None for non-mapping values.
    pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
        value
            .as_mapping()
            .and_then(|mapping| mapping.get(Value::String(key.to_string())))
    }

    /// Merge "later values win" semantics used by `config.set`/profile overlays:
    /// mappings recurse, every other value replaces.
    pub fn merge(base: &mut Value, overlay: Value) {
        match (base, overlay) {
            (Value::Mapping(base), Value::Mapping(overlay)) => {
                for (key, value) in overlay {
                    match base.get_mut(&key) {
                        Some(existing) => merge(existing, value),
                        None => {
                            base.insert(key, value);
                        }
                    }
                }
            }
            (base, overlay) => *base = overlay,
        }
    }

    /// Convenience constructor for an empty mapping.
    pub fn empty_mapping() -> Value {
        Value::Mapping(Mapping::new())
    }
}

// ---------------------------------------------------------------------------
// booleans — utils.booleans (v1.0.5)
// ---------------------------------------------------------------------------

/// `utils.booleans`: strict token parsing and lenient JSON/config coercion.
pub mod booleans {
    use serde_json::Value;

    pub const TRUTHY_STRINGS: [&str; 4] = ["1", "true", "yes", "on"];
    pub const FALSY_STRINGS: [&str; 4] = ["0", "false", "no", "off"];

    /// Parse one string token. Unknown tokens return `None` so callers keep their default.
    pub fn parse_bool_token(raw: &str) -> Option<bool> {
        let token = raw.trim().to_ascii_lowercase();
        if TRUTHY_STRINGS.contains(&token.as_str()) {
            Some(true)
        } else if FALSY_STRINGS.contains(&token.as_str()) {
            Some(false)
        } else {
            None
        }
    }

    /// Parse a JSON value: booleans identity, numbers nonzero (NaN keeps default),
    /// recognized strings via tokens, everything else the caller's default.
    pub fn parse_bool(value: &Value, default: bool) -> bool {
        match value {
            Value::Bool(flag) => *flag,
            Value::Number(number) => number
                .as_f64()
                .map(|float| {
                    if float.is_nan() {
                        default
                    } else {
                        float != 0.0
                    }
                })
                .unwrap_or(default),
            Value::String(text) => parse_bool_token(text).unwrap_or(default),
            _ => default,
        }
    }

    /// Parse an optional raw string, preserving `None` for absent values.
    pub fn parse_bool_opt(value: Option<&str>) -> Option<bool> {
        value.and_then(parse_bool_token)
    }
}

// ---------------------------------------------------------------------------
// path_containment — utils.path_containment (v1.0.5)
// ---------------------------------------------------------------------------

/// `utils.path_containment`: lexical or canonical containment checks.
pub mod path_containment {
    use std::path::{Component, Path};

    /// True when `path` equals `root` or lies below it.
    ///
    /// Empty inputs are false. `resolve=false` normalizes lexically (`..`, `.` collapsed)
    /// without touching the filesystem; `resolve=true` canonicalizes both sides and fails
    /// closed on errors or missing targets.
    pub fn is_within(path: impl AsRef<Path>, root: impl AsRef<Path>, resolve: bool) -> bool {
        let path = path.as_ref();
        let root = root.as_ref();
        if path.as_os_str().is_empty() || root.as_os_str().is_empty() {
            return false;
        }
        if resolve {
            let (Ok(path), Ok(root)) = (path.canonicalize(), root.canonicalize()) else {
                return false;
            };
            return lexical_within(&path, &root);
        }
        lexical_within(path, root)
    }

    fn lexical_within(path: &Path, root: &Path) -> bool {
        let path = normalize(path);
        let root = normalize(root);
        if path.absolute != root.absolute || path.prefix != root.prefix {
            return false;
        }
        path.parts.len() >= root.parts.len()
            && path.parts[..root.parts.len()]
                .iter()
                .zip(root.parts.iter())
                .all(|(left, right)| left == right)
            && path.parts[root.parts.len()..]
                .iter()
                .all(|part| part != "..")
    }

    struct Normalized {
        prefix: Option<String>,
        absolute: bool,
        parts: Vec<String>,
    }

    fn normalize(path: &Path) -> Normalized {
        let mut prefix = None;
        let mut absolute = false;
        let mut parts: Vec<String> = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(value) => {
                    prefix = Some(value.as_os_str().to_string_lossy().into_owned())
                }
                Component::RootDir => absolute = true,
                Component::CurDir => {}
                Component::ParentDir => match parts.last() {
                    Some(last) if last != ".." => {
                        parts.pop();
                    }
                    Some(_) if absolute => {}
                    Some(_) => parts.push("..".to_owned()),
                    None if !absolute => parts.push("..".to_owned()),
                    None => {}
                },
                Component::Normal(value) => parts.push(value.to_string_lossy().into_owned()),
            }
        }
        Normalized {
            prefix,
            absolute,
            parts,
        }
    }
}

/// Spawn a child process without opening a console window on Windows.
pub fn hidden_command<S: AsRef<std::ffi::OsStr>>(program: S) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
}
