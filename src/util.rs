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
//! * [`yaml`] — `hermes_yaml` duplicate refusal, merge keys, expansion and 1.1 coercion.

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
    /// * home: `override_home` → `HERMES_HOME` → `<user_home>/.hermes<HERMES_DATA_DIR_SUFFIX>`.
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
            None => match env_value(lookup, "HERMES_HOME") {
                Some(raw) => expand(&raw, lookup, user_home)?,
                None => {
                    let suffix = lookup("HERMES_DATA_DIR_SUFFIX").unwrap_or_default();
                    user_home.join(format!(".hermes{suffix}"))
                }
            },
        };
        let home = normalize_absolute(&home, "home")?;

        let (root, profile) = split_profile_layout(&home);
        let state_dir = match override_dir(lookup, "HERMES_STATE_DIR", user_home)? {
            Some(dir) => dir,
            None => xdg_dir(lookup, "XDG_STATE_HOME")
                .map(|dir| dir.join("hermes"))
                .unwrap_or_else(|| home.join("state")),
        };
        let cache_dir = match override_dir(lookup, "HERMES_CACHE_DIR", user_home)? {
            Some(dir) => dir,
            None => xdg_dir(lookup, "XDG_CACHE_HOME")
                .map(|dir| dir.join("hermes"))
                .unwrap_or_else(|| home.join("cache")),
        };
        let scratch_dir = match override_dir(lookup, "HERMES_SCRATCH", user_home)? {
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
                Component::RootDir => out.push("/"),
                Component::CurDir => {}
                Component::ParentDir => {
                    if !out.pop() {
                        return Err(PathError::Relative(what, path.to_path_buf()));
                    }
                }
                Component::Normal(part) => out.push(part),
                _ => return Err(PathError::Relative(what, path.to_path_buf())),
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
// atomic — L1-05
// ---------------------------------------------------------------------------

/// Temp-file + fsync + rename publishing, with cleanup on every error path.
pub mod atomic {
    use std::fs::{self, File, OpenOptions, Permissions};
    use std::io::{self, Write};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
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
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(&candidate)
            {
                Ok(mut file) => {
                    let mut guard = TempGuard {
                        path: candidate.clone(),
                        armed: true,
                    };
                    write(&mut file)?;
                    file.flush()?;
                    file.sync_all()?;
                    file.set_permissions(Permissions::from_mode(mode))?;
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
    pub fn validate_within_dir(path: &Path, root: &Path) -> Result<PathBuf, PathSafetyError> {
        let text = path.to_str().ok_or(PathSafetyError::NonUtf8)?;
        check_text(text)?;
        refuse_windows_form(text)?;
        if has_traversal_component(text) {
            return Err(PathSafetyError::Traversal);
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
    use std::fs::{self, DirBuilder, Permissions};
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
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
        Ok(metadata.mode() & 0o7777)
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
                let mode = metadata.mode() & 0o7777;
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
                match DirBuilder::new().mode(PRIVATE_MODE).create(path) {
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
        fs::set_permissions(path, Permissions::from_mode(mode))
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

    /// YAML 1.1 boolean spellings, plus native `Value::Bool`.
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

    /// YAML 1.1 integer: native numbers plus decimal/hex/binary/octal strings.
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

    /// YAML 1.1 float: native numbers, decimal strings, `.inf`/`.nan`.
    pub fn scalar_f64(value: &Value) -> Option<f64> {
        match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => {
                let cleaned = text.trim().replace('_', "");
                match cleaned.to_ascii_lowercase().as_str() {
                    ".inf" | "+.inf" => Some(f64::INFINITY),
                    "-.inf" => Some(f64::NEG_INFINITY),
                    ".nan" => Some(f64::NAN),
                    _ => cleaned.parse::<f64>().ok(),
                }
            }
            _ => None,
        }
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
