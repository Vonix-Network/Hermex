//! Substrate witnesses for `src/util.rs` (PORT-CHECKLIST L1-01 … L1-12).
//!
//! Every environment lookup is a closure over a local map; no test reads the real
//! process environment for the logic under test. Filesystem tests use a per-process
//! scratch directory under `CARGO_TARGET_TMPDIR`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SCRATCH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
fn set_fixture_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("fixture mode");
}

#[cfg(not(unix))]
fn set_fixture_mode(_path: &Path, _mode: u32) {}

fn scratch(tag: &str) -> PathBuf {
    let base = match option_env!("CARGO_TARGET_TMPDIR") {
        Some(path) => PathBuf::from(path),
        None => std::env::temp_dir(),
    };
    let sequence = SCRATCH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let path = base.join(format!("util-{tag}-{}-{sequence}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("scratch directory");
    set_fixture_mode(&path, 0o700);
    path
}

fn lookup<'a>(entries: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |name| {
        entries
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_string())
    }
}

// ---------------------------------------------------------------------------
// L1-01 paths
// ---------------------------------------------------------------------------

mod paths {
    use super::*;
    use hermes_agent_rs::util::paths::{self, PathError};

    fn abs(posix: &str) -> String {
        if cfg!(windows) {
            format!("C:\\{}", posix.trim_start_matches('/').replace('/', "\\"))
        } else {
            posix.to_owned()
        }
    }

    fn abs_path(posix: &str) -> PathBuf {
        PathBuf::from(abs(posix))
    }

    fn user_home() -> PathBuf {
        abs_path("/home/u")
    }

    fn default_home_name() -> &'static str {
        if cfg!(windows) {
            ".hermex"
        } else {
            ".hermes"
        }
    }

    #[test]
    fn default_layout_uses_dot_hermes_under_user_home() {
        let env = lookup(&[]);
        let home = user_home();
        let layout = paths::resolve(&env, &home, None).unwrap();
        let expected_home = home.join(default_home_name());
        assert_eq!(layout.home, expected_home);
        assert_eq!(layout.root, layout.home);
        assert_eq!(layout.profile, None);
        assert_eq!(layout.state_dir, expected_home.join("state"));
        assert_eq!(layout.cache_dir, expected_home.join("cache"));
        assert_eq!(
            layout.scratch_dir,
            expected_home.join("cache").join("scratch")
        );
        assert_eq!(layout.config_path, expected_home.join("config.yaml"));
        assert_eq!(layout.env_path, expected_home.join(".env"));
        assert_eq!(layout.sessions_dir, expected_home.join("sessions"));
    }

    #[test]
    fn data_dir_suffix_only_affects_the_platform_default() {
        let home = user_home();
        let env = lookup(&[("HERMES_DATA_DIR_SUFFIX", "-dev")]);
        let layout = paths::resolve(&env, &home, None).unwrap();
        assert_eq!(
            layout.home,
            home.join(format!("{}-dev", default_home_name()))
        );

        let srv_home = abs("/srv/hermes");
        let entries = [
            ("HERMES_DATA_DIR_SUFFIX", "-dev"),
            ("HERMES_HOME", srv_home.as_str()),
        ];
        let env = lookup(&entries);
        let layout = paths::resolve(&env, &home, None).unwrap();
        assert_eq!(layout.home, abs_path("/srv/hermes"));
    }

    #[test]
    fn hermes_home_env_wins_over_default_and_profile_suffix_is_split() {
        let profile_home = abs("/srv/hermes/profiles/work");
        let entries = [("HERMES_HOME", profile_home.as_str())];
        let env = lookup(&entries);
        let layout = paths::resolve(&env, &user_home(), None).unwrap();
        assert_eq!(layout.home, abs_path("/srv/hermes/profiles/work"));
        assert_eq!(layout.root, abs_path("/srv/hermes"));
        assert_eq!(layout.profile.as_deref(), Some("work"));
        assert_eq!(
            layout.state_dir,
            abs_path("/srv/hermes/profiles/work/state")
        );
    }

    #[test]
    fn home_expansion_uses_the_injected_environment_only() {
        let real_home = abs_path("/home/real");
        let injected = abs("/home/injected");
        let entries = [("HOME", injected.as_str()), ("NAME", "work")];
        let env = lookup(&entries);
        let layout = paths::resolve(&env, &real_home, None).unwrap();
        assert_eq!(layout.home, real_home.join(default_home_name()));

        let env = lookup(&entries);
        let layout = paths::resolve(&env, &real_home, Some("~/profiles/$NAME")).unwrap();
        assert_eq!(layout.home, real_home.join("profiles").join("work"));

        let env = lookup(&entries);
        let layout = paths::resolve(&env, &real_home, Some("${HOME}/h")).unwrap();
        assert_eq!(layout.home, Path::new(&injected).join("h"));

        let entries = [("HOME", injected.as_str())];
        let env = lookup(&entries);
        let layout = paths::resolve(&env, &real_home, Some("%HOME%/win")).unwrap();
        assert_eq!(layout.home, Path::new(&injected).join("win"));
    }

    #[test]
    fn relative_and_undefined_homes_are_refused() {
        let home = user_home();
        let env = lookup(&[]);
        assert_eq!(
            paths::resolve(&env, &home, Some("relative/dir")),
            Err(PathError::Relative("home", PathBuf::from("relative/dir")))
        );
        let env = lookup(&[]);
        assert_eq!(
            paths::resolve(&env, &home, Some("${MISSING}/x")),
            Err(PathError::UndefinedVariable("MISSING".into()))
        );
        let env = lookup(&[]);
        assert!(paths::resolve(&env, Path::new("relative-home"), None).is_err());
    }

    #[test]
    fn whitespace_only_hermes_home_is_unset() {
        let home = user_home();
        let env = lookup(&[("HERMES_HOME", "   ")]);
        let layout = paths::resolve(&env, &home, None).unwrap();
        assert_eq!(layout.home, home.join(default_home_name()));
    }

    #[test]
    fn state_cache_and_scratch_precedence_table() {
        let home = user_home();
        let default_home = home.join(default_home_name());
        let xdg_state = abs("/xdg/state");
        let xdg_cache = abs("/xdg/cache");
        let explicit_state = abs("/explicit/state");
        let explicit_cache = abs("/explicit/cache");
        let explicit_scratch = abs("/explicit/scratch");
        let s = abs("/s");
        let c = abs("/c");
        let sc = abs("/sc");
        let cases: [(&[(&str, &str)], PathBuf, PathBuf, PathBuf); 5] = [
            (
                &[],
                default_home.join("state"),
                default_home.join("cache"),
                default_home.join("cache").join("scratch"),
            ),
            (
                &[
                    ("XDG_STATE_HOME", &xdg_state),
                    ("XDG_CACHE_HOME", &xdg_cache),
                ],
                abs_path("/xdg/state/hermes"),
                abs_path("/xdg/cache/hermes"),
                abs_path("/xdg/cache/hermes/scratch"),
            ),
            (
                &[
                    ("XDG_STATE_HOME", &xdg_state),
                    ("XDG_CACHE_HOME", &xdg_cache),
                    ("HERMES_STATE_DIR", &explicit_state),
                ],
                abs_path("/explicit/state"),
                abs_path("/xdg/cache/hermes"),
                abs_path("/xdg/cache/hermes/scratch"),
            ),
            (
                &[
                    ("XDG_STATE_HOME", "relative/ignored"),
                    ("XDG_CACHE_HOME", &xdg_cache),
                    ("HERMES_CACHE_DIR", &explicit_cache),
                    ("HERMES_SCRATCH", &explicit_scratch),
                ],
                default_home.join("state"),
                abs_path("/explicit/cache"),
                abs_path("/explicit/scratch"),
            ),
            (
                &[
                    ("HERMES_STATE_DIR", s.as_str()),
                    ("HERMES_CACHE_DIR", c.as_str()),
                    ("HERMES_SCRATCH", sc.as_str()),
                ],
                abs_path("/s"),
                abs_path("/c"),
                abs_path("/sc"),
            ),
        ];
        for (env_pairs, state, cache, scratch_dir) in cases {
            let env = lookup(env_pairs);
            let layout = paths::resolve(&env, &home, None).unwrap();
            assert_eq!(layout.state_dir, state, "state for {env_pairs:?}");
            assert_eq!(layout.cache_dir, cache, "cache for {env_pairs:?}");
            assert_eq!(layout.scratch_dir, scratch_dir, "scratch for {env_pairs:?}");
        }
    }

    #[test]
    fn explicit_home_beats_env_and_dot_components_are_applied() {
        let from_env = abs("/from/env");
        let entries = [("HERMES_HOME", from_env.as_str())];
        let env = lookup(&entries);
        let explicit = abs("/from/override/../explicit");
        let layout = paths::resolve(&env, &user_home(), Some(&explicit)).unwrap();
        assert_eq!(layout.home, abs_path("/from/explicit"));
        assert_eq!(layout.root, abs_path("/from/explicit"));
    }

    #[test]
    fn relative_dir_overrides_are_refused() {
        let env = lookup(&[("HERMES_SCRATCH", "relative")]);
        let error = paths::resolve(&env, &user_home(), None).unwrap_err();
        assert_eq!(
            error,
            PathError::Relative("HERMES_SCRATCH", PathBuf::from("relative"))
        );
    }

    #[test]
    fn profile_home_matches_the_layout_rules() {
        let root = abs_path("/srv/h");
        assert_eq!(
            paths::profile_home(&root, "default").unwrap(),
            abs_path("/srv/h")
        );
        assert_eq!(
            paths::profile_home(&root, "work").unwrap(),
            abs_path("/srv/h/profiles/work")
        );
        assert!(paths::profile_home(&root, "../escape").is_err());
        assert!(paths::profile_home(&root, "").is_err());
    }
}

// ---------------------------------------------------------------------------
// L1-02 scope
// ---------------------------------------------------------------------------

mod scope {
    use super::*;
    use hermes_agent_rs::util::scope::{
        check_switch, Fence, ProfileScope, ScopeError, ScopeId, LOCAL_OWNER, LOCAL_TENANT,
    };

    #[test]
    fn parses_and_renders_scope_ids() {
        let scope = ScopeId::parse("acme/bot/alice").unwrap();
        assert_eq!(scope.tenant(), "acme");
        assert_eq!(scope.agent(), "bot");
        assert_eq!(scope.actor(), "alice");
        assert_eq!(scope.as_id(), "acme/bot/alice");
        assert!(!scope.is_local());

        let local = ScopeId::local("work").unwrap();
        assert!(local.is_local());
        assert_eq!(local.tenant(), LOCAL_TENANT);
        assert_eq!(local.actor(), LOCAL_OWNER);
    }

    #[test]
    fn malformed_and_hostile_scope_ids_are_refused() {
        for text in ["", "a", "a/b", "a/b/c/d", "a//c", "/b/c", "a/b/.."] {
            assert!(ScopeId::parse(text).is_err(), "{text:?} must be refused");
        }
        assert!(ScopeId::parse("a/b/c").is_ok());
        assert!(ScopeId::new("acme", "bot name", "a").is_err());
        assert!(ScopeId::new("-lead", "bot", "a").is_err());
        assert!(ScopeId::new("acme", "bot", "a\0b").is_err());
        let long = "x".repeat(129);
        assert!(matches!(
            ScopeId::new("acme", &long, "a"),
            Err(ScopeError::TooLong("agent"))
        ));
    }

    #[test]
    fn profile_session_turn_composition_preserves_identity() {
        let profile = ProfileScope::local(PathBuf::from("/srv/h/profiles/work"), "work").unwrap();
        let session = profile.session("session-1").unwrap();
        let fence = Fence::new(7, 3).unwrap();
        let turn = session.for_turn("turn-1", fence).unwrap();
        assert_eq!(
            turn.session().profile().home(),
            Path::new("/srv/h/profiles/work")
        );
        assert_eq!(turn.session().session(), "session-1");
        assert_eq!(turn.turn(), "turn-1");
        assert_eq!(turn.fence(), fence);
        assert_eq!(turn.session().profile().scope().agent(), "work");
    }

    #[test]
    fn reuse_only_for_the_same_home() {
        let bound = ProfileScope::local(PathBuf::from("/srv/h/profiles/work"), "work").unwrap();
        let same =
            ProfileScope::reuse_or_local(Some(&bound), Path::new("/srv/h/profiles/work"), "work")
                .unwrap();
        assert_eq!(same, bound);
        let other =
            ProfileScope::reuse_or_local(Some(&bound), Path::new("/srv/h/profiles/other"), "other")
                .unwrap();
        assert_ne!(other, bound);
        assert_eq!(other.scope().agent(), "other");
    }

    #[test]
    fn session_and_turn_ids_are_validated() {
        let profile = ProfileScope::local(PathBuf::from("/srv/h"), "default").unwrap();
        assert!(profile.session("").is_err());
        assert!(profile.session("../escape").is_err());
        assert!(profile.session("has space").is_err());
        let session = profile.session("ok").unwrap();
        assert!(session.for_turn("a/b", Fence::new(1, 1).unwrap()).is_err());
        assert!(Fence::new(0, 1).is_err());
        assert!(Fence::new(1, 0).is_err());
    }

    #[test]
    fn local_scope_may_switch_and_hosted_scope_refuses_foreign_identity() {
        let local = ScopeId::local("work").unwrap();
        let other = ScopeId::local("other").unwrap();
        assert!(check_switch(&local, &other, "a local profile bind").is_ok());

        let hosted = ScopeId::new("acme", "bot", "alice").unwrap();
        let same = ScopeId::new("acme", "bot", "alice").unwrap();
        assert!(check_switch(&hosted, &same, "a bind").is_ok());
        let foreign = ScopeId::new("other", "bot", "alice").unwrap();
        let refused = check_switch(&hosted, &foreign, "a bind of another scope").unwrap_err();
        assert!(refused
            .message
            .contains("inside a hosted scope (tenant='acme', agent='bot')"));
        assert!(refused.message.contains("signed inbound frame"));
        assert!(refused.to_string().contains("a bind of another scope"));
    }
}

// ---------------------------------------------------------------------------
// L1-03 clock
// ---------------------------------------------------------------------------

mod clock {

    use chrono::{NaiveDate, TimeZone};
    use chrono_tz::{America, Asia};
    use hermes_agent_rs::util::clock::{
        day_bounds, format_iso8601, local_midnight, resolve_timezone, wall_now, wall_unix_millis,
        DeadlineClock,
    };

    #[test]
    fn timezone_resolution_prefers_env_then_config_then_server_local() {
        assert_eq!(
            resolve_timezone(Some("America/New_York"), Some("Asia/Tokyo")).name,
            "America/New_York"
        );
        assert_eq!(
            resolve_timezone(Some("America/New_York"), Some("Asia/Tokyo"))
                .zone
                .unwrap()
                .name(),
            "America/New_York"
        );
        assert_eq!(
            resolve_timezone(Some("  "), Some("Asia/Tokyo")).name,
            "Asia/Tokyo"
        );
        let invalid = resolve_timezone(Some("Not/AZone"), Some("Asia/Tokyo"));
        assert_eq!(invalid.name, "Not/AZone");
        assert_eq!(invalid.zone, None);
        assert_eq!(resolve_timezone(None, None).zone, None);
    }

    #[test]
    fn iso8601_keeps_the_numeric_offset_and_drops_empty_fractions() {
        let ny = America::New_York;
        let value = ny.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap();
        assert_eq!(format_iso8601(&value), "2026-01-15T12:00:00-05:00");
        let utc = chrono_tz::UTC
            .with_ymd_and_hms(2026, 1, 15, 12, 0, 0)
            .unwrap();
        assert_eq!(format_iso8601(&utc), "2026-01-15T12:00:00+00:00");
        let millis = utc + chrono::Duration::milliseconds(123);
        assert_eq!(format_iso8601(&millis), "2026-01-15T12:00:00.123+00:00");
    }

    #[test]
    fn new_york_dst_days_are_23_and_25_hours() {
        let ny = America::New_York;
        let spring = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap();
        let (start, end) = day_bounds(spring, ny).unwrap();
        assert_eq!((end - start).num_hours(), 23);
        assert_eq!(start.to_string(), "2026-03-08 00:00:00 EST");

        let fall = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap();
        let (start, end) = day_bounds(fall, ny).unwrap();
        assert_eq!((end - start).num_hours(), 25);
        assert_eq!(start.to_string(), "2026-11-01 00:00:00 EDT");
    }

    #[test]
    fn skipped_midnight_advances_to_the_first_valid_instant() {
        // Beirut starts DST at 00:00 on 2026-03-29; 00:00 itself does not exist.
        let date = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        let value = local_midnight(date, Asia::Beirut).unwrap();
        assert_eq!(value.format("%H:%M %z").to_string(), "01:00 +0300");
        let (start, end) = day_bounds(date, Asia::Beirut).unwrap();
        assert_eq!(start, value);
        assert_eq!((end - start).num_hours(), 23);
    }

    #[test]
    fn wall_and_monotonic_clocks_are_separate_domains() {
        let wall = wall_now();
        assert!(wall_unix_millis(&wall) > 1_600_000_000_000);
        let deadline = DeadlineClock::start();
        let first = deadline.elapsed();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = deadline.elapsed();
        assert!(second >= first);
        assert!(second < std::time::Duration::from_secs(10));
        assert!(!deadline.expired(std::time::Duration::from_secs(10)));
        let remaining = deadline.remaining(std::time::Duration::from_secs(10));
        assert!(remaining <= std::time::Duration::from_secs(10));
        assert!(remaining > std::time::Duration::from_secs(9));
    }
}

// ---------------------------------------------------------------------------
// L1-08 text
// ---------------------------------------------------------------------------

mod text {
    use hermes_agent_rs::util::text::{
        display_width, pluralize, pluralize_auto, sanitize_display_text, slugify,
        slugify_with_fallback, stats, strip_ansi, strip_tool_metadata_text, strip_unicode_tags,
        truncate_bytes, truncate_display,
    };

    #[test]
    fn strips_ecma48_sequences_including_osc_and_eight_bit_forms() {
        assert_eq!(strip_ansi("\u{1b}[31mred\u{1b}[0m"), "red");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}after"), "after");
        assert_eq!(
            strip_ansi("\u{1b}]8;;https://example.com\u{1b}\\link"),
            "link"
        );
        assert_eq!(strip_ansi("\u{1b}Pq#0;2;0;0;0\u{1b}\\x"), "x");
        assert_eq!(strip_ansi("\u{9b}31mred"), "red");
        assert_eq!(strip_ansi("\u{9d}0;title\u{9c}x"), "x");
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("a\u{1b}[?25lb"), "ab");
    }

    #[test]
    fn display_text_sanitizer_neutralizes_controls_and_cr_overwrite() {
        assert_eq!(sanitize_display_text("a\r\nb"), "a\nb");
        assert_eq!(sanitize_display_text("a\rb"), "a\nb");
        assert_eq!(sanitize_display_text("a\u{0}\u{7}\tb"), "a\tb");
        assert_eq!(sanitize_display_text("\u{1b}[2Jx"), "x");
        assert_eq!(sanitize_display_text("line\u{7f}"), "line");
    }

    #[test]
    fn unicode_tags_are_stripped_but_emoji_tag_sequences_survive() {
        let smuggled = "a\u{e0069}\u{e0067}\u{e006e}b";
        assert_eq!(strip_unicode_tags(smuggled), "ab");
        let scotland = "\u{1f3f4}\u{e0067}\u{e0062}\u{e0073}\u{e0063}\u{e0074}\u{e007f}";
        assert_eq!(strip_unicode_tags(scotland), scotland);
        assert_eq!(strip_unicode_tags("plain"), "plain");
        let bidi = "a\u{202e}\u{2066}b";
        assert_eq!(strip_tool_metadata_text(bidi), "ab");
    }

    #[test]
    fn display_width_counts_wide_combining_and_emoji_clusters() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("中文"), 4);
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(display_width("👨‍👩‍👧‍👦"), 2);
        assert_eq!(display_width("🇺🇸"), 2);
        assert_eq!(display_width("☀"), 1);
        assert_eq!(display_width("☀️"), 2);
        assert_eq!(display_width("\u{1b}[31m中\u{1b}[0m"), 2);
        assert_eq!(display_width("a\tb"), 2);
    }

    #[test]
    fn truncation_respects_columns_and_never_splits_a_cluster() {
        assert_eq!(truncate_display("abc", 5, "…"), "abc");
        assert_eq!(truncate_display("hello世界", 6, "…"), "hello…");
        assert_eq!(truncate_display("中文测试", 5, "…"), "中文…");
        assert_eq!(truncate_display("e\u{301}xy", 2, "…"), "e\u{301}…");
        assert_eq!(truncate_display("👨‍👩‍👧‍👦xy", 3, "…"), "👨‍👩‍👧‍👦…");
        assert_eq!(truncate_display("abc", 0, "…"), "");
        assert_eq!(truncate_display("abc", 1, "..."), "");
    }

    #[test]
    fn slugs_are_lowercase_ascii_with_collapsed_separators() {
        assert_eq!(slugify("Hello, World!"), "hello-world");
        assert_eq!(slugify("  --A__B--  "), "a-b");
        assert_eq!(slugify("Already-slugged"), "already-slugged");
        assert_eq!(slugify("中文"), "");
        assert_eq!(slugify_with_fallback("!!!", "pet"), "pet");
    }

    #[test]
    fn plurals_follow_count_and_english_rules() {
        assert_eq!(pluralize(1, "file", "files"), "file");
        assert_eq!(pluralize(-1, "file", "files"), "file");
        assert_eq!(pluralize(0, "file", "files"), "files");
        assert_eq!(pluralize(2, "file", "files"), "files");
        assert_eq!(pluralize_auto(1, "box"), "box");
        assert_eq!(pluralize_auto(2, "box"), "boxes");
        assert_eq!(pluralize_auto(2, "city"), "cities");
        assert_eq!(pluralize_auto(2, "day"), "days");
        assert_eq!(pluralize_auto(2, "bus"), "buses");
        assert_eq!(pluralize_auto(2, "file"), "files");
    }

    #[test]
    fn byte_char_and_utf16_accounting_differ() {
        let sample = "aé中👨‍👩‍👧‍👦";
        let measured = stats(sample);
        assert_eq!(measured.bytes, 31);
        assert_eq!(measured.chars, 10);
        assert_eq!(measured.utf16, 14);
        assert_eq!(measured.display_columns, 6);
        assert_eq!(truncate_bytes("aé中", 4), "aé");
        assert_eq!(truncate_bytes("aé中", 99), "aé中");
    }
}

// ---------------------------------------------------------------------------
// L1-05 atomic write
// ---------------------------------------------------------------------------

mod atomic {
    use super::*;
    use hermes_agent_rs::util::atomic::{write_atomic, write_atomic_if_absent, write_atomic_with};
    use std::io::{self, Write};

    fn temp_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".hermes-tmp-"))
            })
            .collect()
    }

    #[test]
    fn writes_content_with_owner_only_mode() {
        let dir = scratch("atomic-write");
        let target = dir.join("config.yaml");
        write_atomic(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        let metadata = fs::metadata(&target).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        }
        #[cfg(not(unix))]
        assert!(!metadata.permissions().readonly());
        assert!(temp_files(&dir).is_empty());
    }

    #[test]
    fn failure_leaves_the_original_intact_and_removes_the_temp() {
        let dir = scratch("atomic-failure");
        let target = dir.join("state.db");
        write_atomic(&target, b"old").unwrap();
        let error = write_atomic_with(&target, |file| {
            file.write_all(b"new")?;
            Err(io::Error::other("simulated crash"))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(fs::read(&target).unwrap(), b"old");
        assert!(temp_files(&dir).is_empty());
    }

    #[test]
    fn replace_is_atomic_and_overwrites_old_content() {
        let dir = scratch("atomic-replace");
        let target = dir.join("file");
        write_atomic(&target, b"one").unwrap();
        write_atomic(&target, b"two").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"two");
        assert!(temp_files(&dir).is_empty());
    }

    #[test]
    fn exclusive_publish_never_replaces() {
        let dir = scratch("atomic-exclusive");
        let target = dir.join("lease");
        assert!(write_atomic_if_absent(&target, b"first").unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert!(!write_atomic_if_absent(&target, b"second").unwrap());
        assert_eq!(fs::read(&target).unwrap(), b"first");
        assert!(temp_files(&dir).is_empty());
    }

    #[test]
    fn missing_parent_is_an_error_and_writes_nothing() {
        let dir = scratch("atomic-missing-parent");
        let target = dir.join("missing").join("file");
        assert!(write_atomic(&target, b"x").is_err());
        assert!(!target.exists());
    }
}

// ---------------------------------------------------------------------------
// L1-06 path safety
// ---------------------------------------------------------------------------

mod path_safety {
    use super::*;
    use hermes_agent_rs::util::path_safety::{
        has_traversal_component, has_unsafe_path_chars, refuse_windows_form, validate_relative,
        validate_windows_path_form, validate_within_dir, PathSafetyError,
    };

    #[test]
    fn traversal_and_windows_forms_are_refused() {
        assert!(has_traversal_component("a/../b"));
        assert!(!has_traversal_component("a/..b"));
        assert_eq!(
            validate_relative("../etc/passwd"),
            Err(PathSafetyError::Traversal)
        );
        assert_eq!(
            validate_relative("a/../../b"),
            Err(PathSafetyError::Traversal)
        );
        assert!(matches!(
            validate_relative(r"C:\Windows\system32"),
            Err(PathSafetyError::WindowsPath(_))
        ));
        assert!(matches!(
            validate_relative("C:relative"),
            Err(PathSafetyError::WindowsPath(_))
        ));
        assert!(matches!(
            validate_relative("\\\\server\\share"),
            Err(PathSafetyError::WindowsPath(_))
        ));
        assert!(matches!(
            validate_relative("//server/share"),
            Err(PathSafetyError::WindowsPath(_))
        ));
        assert!(validate_relative("/etc/passwd").is_err());
    }

    #[test]
    fn nulls_control_characters_and_line_separators_are_refused() {
        for path in [
            "a\0b",
            "a\nb",
            "a\rb",
            "a\u{7f}b",
            "a\u{85}b",
            "a\u{2028}b",
            "a\u{2029}b",
        ] {
            assert!(has_unsafe_path_chars(path), "{path:?}");
            assert!(validate_relative(path).is_err(), "{path:?}");
        }
        assert_eq!(validate_relative("a\0b"), Err(PathSafetyError::NullByte));
        assert_eq!(
            validate_relative("a\u{2028}b"),
            Err(PathSafetyError::UnsafeChars)
        );
        assert!(refuse_windows_form("a\\b").is_err());
    }

    #[test]
    fn relative_acceptance_is_narrow() {
        assert_eq!(
            validate_relative("ok/file.txt").unwrap(),
            PathBuf::from("ok/file.txt")
        );
        assert_eq!(validate_relative("./ok").unwrap(), PathBuf::from("./ok"));
        assert_eq!(validate_relative("").unwrap(), PathBuf::new());
    }

    #[test]
    fn windows_native_paths_accept_normal_forms_and_refuse_namespaces() {
        assert!(validate_windows_path_form(r"C:\Users\hermes\public\index.html").is_ok());
        assert!(validate_windows_path_form("C:/Users/hermes/public/index.html").is_ok());
        assert!(validate_windows_path_form(r"nested\file.txt").is_ok());
        assert_eq!(
            validate_windows_path_form(r"C:\Users\hermes\public\..\secret.txt"),
            Err(PathSafetyError::Traversal)
        );
        assert_eq!(
            validate_windows_path_form(r"nested\..\..\secret.txt"),
            Err(PathSafetyError::Traversal)
        );
        for refused in [
            r"\\?\C:\Users\hermes\public\index.html",
            r"\\.\pipe\hermes",
            r"\\server\share\public\index.html",
            "//server/share/public/index.html",
            r"\Device\HarddiskVolume1\public\index.html",
            r"\??\C:\Users\hermes\public\index.html",
            r"C:relative\index.html",
            "C:",
            r"C:\Users\hermes\public\index.html:secret",
            r"C:\Users\hermes\public\file.txt::$DATA",
            r"relative\file.txt:stream",
        ] {
            let error = validate_windows_path_form(refused).unwrap_err();
            assert!(
                matches!(error, PathSafetyError::WindowsPath(_)),
                "{refused:?}: {error}"
            );
        }
    }

    #[test]
    fn validate_within_dir_accepts_a_normal_absolute_path_inside_root() {
        let dir = scratch("path-safety-absolute");
        let root = dir.join("public");
        fs::create_dir_all(root.join("nested")).unwrap();
        fs::write(root.join("index.html"), b"x").unwrap();

        let inside = root.join("index.html");
        let resolved =
            validate_within_dir(&inside, &root).expect("native absolute path inside root");
        assert_eq!(resolved, fs::canonicalize(&inside).unwrap());

        let traversal = root.join("nested").join("..").join("index.html");
        assert_eq!(
            validate_within_dir(&traversal, &root),
            Err(PathSafetyError::Traversal)
        );

        let outside = dir.join("secret.txt");
        fs::write(&outside, b"s").unwrap();
        let escaped = validate_within_dir(&outside, &root).unwrap_err();
        assert!(matches!(escaped, PathSafetyError::Escape(_)));

        for refused in [
            r"\\?\C:\Windows\System32\drivers\etc\hosts",
            r"\\.\pipe\hermes",
            r"\\server\share\public\index.html",
            "//server/share/public/index.html",
            r"C:\Users\hermes\public\index.html:secret",
        ] {
            let error = validate_within_dir(Path::new(refused), &root).unwrap_err();
            assert!(
                matches!(error, PathSafetyError::WindowsPath(_)),
                "{refused:?}: {error}"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_still_refuses_windows_forms_in_validate_within_dir() {
        let dir = scratch("path-safety-unix-forms");
        let root = dir.join("root");
        fs::create_dir_all(&root).unwrap();
        for refused in [
            r"C:\Users\hermes\public\index.html",
            r"C:relative\index.html",
            r"\\?\C:\Users\hermes\public\index.html",
            r"\\server\share\index.html",
            "//server/share/index.html",
            r"nested\file.txt",
        ] {
            let error = validate_within_dir(Path::new(refused), &root).unwrap_err();
            assert!(
                matches!(error, PathSafetyError::WindowsPath(_)),
                "{refused:?}: {error}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_refused_even_for_a_new_leaf() {
        use std::os::unix::fs::symlink;

        let dir = scratch("path-safety");
        let root = dir.join("root");
        let outside = dir.join("outside");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret"), b"s").unwrap();
        symlink(&outside, root.join("link")).unwrap();
        symlink(outside.join("secret"), root.join("file-link")).unwrap();

        assert!(validate_within_dir(&root.join("sub").join("new.txt"), &root).is_ok());
        assert!(validate_within_dir(&root, &root).is_ok());

        let escaped = validate_within_dir(&root.join("link").join("secret"), &root).unwrap_err();
        assert!(matches!(escaped, PathSafetyError::Escape(_)));
        let escaped = validate_within_dir(&root.join("link").join("new.txt"), &root).unwrap_err();
        assert!(matches!(escaped, PathSafetyError::Escape(_)));
        let escaped = validate_within_dir(&root.join("file-link"), &root).unwrap_err();
        assert!(matches!(escaped, PathSafetyError::Escape(_)));

        symlink(outside.join("missing"), root.join("dangling")).unwrap();
        let escaped = validate_within_dir(&root.join("dangling"), &root).unwrap_err();
        assert!(matches!(escaped, PathSafetyError::Escape(_)));
        let escaped = validate_within_dir(&root.join("dangling").join("new"), &root).unwrap_err();
        assert!(matches!(escaped, PathSafetyError::Escape(_)));
    }

    #[test]
    fn traversal_is_refused_by_the_containment_check_too() {
        let dir = scratch("path-safety-traversal");
        let root = dir.join("root");
        fs::create_dir_all(root.join("sub")).unwrap();
        let attempt = Path::new("sub/../../outside");
        assert_eq!(
            validate_within_dir(attempt, &root),
            Err(PathSafetyError::Traversal)
        );
    }

    #[test]
    fn missing_root_is_an_io_error() {
        let dir = scratch("path-safety-root");
        let error = validate_within_dir(Path::new("x"), &dir.join("missing")).unwrap_err();
        assert!(matches!(error, PathSafetyError::Io(_)));
    }
}

// ---------------------------------------------------------------------------
// L1-07 URL safety
// ---------------------------------------------------------------------------

mod url_safety {
    use hermes_agent_rs::util::url_safety::{
        check_url, host_matches, is_safe_url, origin, UrlBlock, UrlPolicy,
    };

    fn blocked(url: &str) -> UrlBlock {
        check_url(url, UrlPolicy::default()).unwrap_err()
    }

    #[test]
    fn scheme_allowlist_refuses_non_http() {
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/x",
            "javascript:alert(1)",
            "data:text/plain,hi",
        ] {
            assert!(
                matches!(blocked(url), UrlBlock::UnsupportedScheme(_)),
                "{url}: {:?}",
                blocked(url)
            );
        }
        assert_eq!(
            blocked("example.com"),
            UrlBlock::UnsupportedScheme(String::new())
        );
    }

    #[test]
    fn credentials_and_ambiguous_authorities_are_refused() {
        assert_eq!(
            blocked("https://user:pass@example.com/"),
            UrlBlock::Credentials
        );
        assert_eq!(blocked("https://user@example.com/"), UrlBlock::Credentials);
        assert!(matches!(
            blocked("https://example.com\\@evil.test/"),
            UrlBlock::AmbiguousAuthority("backslash in authority")
        ));
        assert!(matches!(
            blocked("https://exa mple.com/"),
            UrlBlock::AmbiguousAuthority("whitespace in host")
        ));
        assert!(matches!(
            blocked("https://example.com\u{7f}/"),
            UrlBlock::AmbiguousAuthority("control character in URL")
        ));
        assert_eq!(blocked("http:///path"), UrlBlock::MissingHost);
        assert_eq!(blocked("http://"), UrlBlock::MissingHost);
        assert!(matches!(
            blocked("https://exa%6dple.com/"),
            UrlBlock::AmbiguousAuthority("percent-encoding in host")
        ));
    }

    #[test]
    fn ports_are_strictly_parsed() {
        assert_eq!(blocked("https://example.com:0/"), UrlBlock::InvalidPort);
        assert_eq!(blocked("https://example.com:/"), UrlBlock::InvalidPort);
        assert_eq!(blocked("https://example.com:abc/"), UrlBlock::InvalidPort);
        assert_eq!(blocked("https://example.com:65536/"), UrlBlock::InvalidPort);
        let checked = check_url("https://example.com:8443/x", UrlPolicy::default()).unwrap();
        assert_eq!(checked.port, 8443);
        assert_eq!(
            check_url("https://example.com/x", UrlPolicy::default())
                .unwrap()
                .port,
            443
        );
        assert_eq!(
            check_url("http://example.com/x", UrlPolicy::default())
                .unwrap()
                .port,
            80
        );
    }

    #[test]
    fn metadata_hosts_and_addresses_are_blocked_even_when_local_is_allowed() {
        let policy = UrlPolicy { allow_local: true };
        for url in [
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://metadata.goog/",
            "http://metadata.google.internal./",
            "http://169.254.169.254/latest/meta-data/",
            "http://169.254.170.2/",
            "http://100.100.100.200/",
            "http://[fd00:ec2::254]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[::ffff:0:a9fe:a9fe]/",
            "http://[::a9fe:a9fe]/",
            "http://[64:ff9b::a9fe:a9fe]/",
            "http://[2002:a9fe:a9fe::]/",
        ] {
            let error = check_url(url, policy).unwrap_err();
            assert!(
                matches!(
                    error,
                    UrlBlock::MetadataHost(_) | UrlBlock::MetadataAddress(_)
                ),
                "{url}: {error}"
            );
        }
    }

    #[test]
    fn loopback_private_and_link_local_need_the_explicit_switch() {
        let cases: [(&str, u16); 7] = [
            ("http://127.0.0.1:8080/", 8080),
            ("http://localhost/", 80),
            ("http://app.localhost/", 80),
            ("http://10.1.2.3/", 80),
            ("http://192.168.0.1/", 80),
            ("http://169.254.1.1/", 80),
            ("http://[fe80::1]/", 80),
        ];
        for (url, port) in cases {
            let error = check_url(url, UrlPolicy::default()).unwrap_err();
            assert!(
                matches!(
                    error,
                    UrlBlock::Loopback(_) | UrlBlock::Private(_) | UrlBlock::LinkLocal(_)
                ),
                "{url}: {error}"
            );
            let allowed = check_url(url, UrlPolicy { allow_local: true }).unwrap();
            assert_eq!(allowed.port, port, "{url}");
        }
        for url in [
            "http://100.64.0.1/",
            "http://198.18.0.1/",
            "http://0.0.0.0/",
            "http://[fc00::1]/",
        ] {
            assert!(
                matches!(
                    check_url(url, UrlPolicy::default()).unwrap_err(),
                    UrlBlock::Private(_)
                ),
                "{url}"
            );
        }
    }

    #[test]
    fn public_urls_and_punycode_are_allowed() {
        assert!(is_safe_url("https://example.com/path?q=1#frag", false));
        assert!(is_safe_url("https://xn--bcher-kva.example/", false));
        assert!(is_safe_url("HTTPS://EXAMPLE.COM./", false));
        assert!(!is_safe_url("https://exämple.com/", false));
        assert!(matches!(
            blocked("https://exämple.com/"),
            UrlBlock::NonAsciiHost(_)
        ));
        assert!(is_safe_url("http://[2606:4700:4700::1111]/", false));
    }

    #[test]
    fn origin_compares_scheme_host_and_effective_port() {
        assert_eq!(
            origin("https://Example.com/x"),
            Some(("https".to_string(), "example.com".to_string(), 443))
        );
        assert_eq!(
            origin("https://example.com:443/x"),
            origin("https://example.com/x")
        );
        assert_ne!(
            origin("https://example.com/x"),
            origin("http://example.com/x")
        );
        assert_eq!(origin("https://user:pass@example.com/x"), None);
        assert_eq!(origin("not a url"), None);
    }

    #[test]
    fn host_matches_is_label_bounded() {
        assert!(host_matches("https://api.openai.com/v1", "openai.com"));
        assert!(host_matches("https://openai.com", "openai.com"));
        assert!(!host_matches(
            "https://api.openai.com.example/v1",
            "openai.com"
        ));
        assert!(!host_matches(
            "https://proxy.test/api.openai.com/v1",
            "openai.com"
        ));
        assert!(!host_matches("https://moonshot.ai.evil/", "moonshot.ai"));
        assert!(host_matches("api.anthropic.com", "anthropic.com"));
    }
}

// ---------------------------------------------------------------------------
// L1-10 directory permissions
// ---------------------------------------------------------------------------

mod dirs {
    use super::*;
    use hermes_agent_rs::util::dirs::{dir_mode, ensure_private_dir, DirError};

    #[test]
    fn creates_the_whole_tree_owner_only() {
        let dir = scratch("dirs-create");
        let target = dir.join("a").join("b").join("state");
        let outcome = ensure_private_dir(&target).unwrap();
        assert!(outcome.created);
        assert_eq!(outcome.mode, 0o700);
        assert_eq!(dir_mode(&target).unwrap(), 0o700);
        assert_eq!(dir_mode(target.parent().unwrap()).unwrap(), 0o700);
        assert_eq!(
            dir_mode(target.parent().unwrap().parent().unwrap()).unwrap(),
            0o700
        );
        assert!(!ensure_private_dir(&target).unwrap().repaired);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_and_then_repairs_a_group_readable_state_dir() {
        use hermes_agent_rs::util::dirs::ensure_private_dir_repair;

        let dir = scratch("dirs-repair");
        let target = dir.join("state");
        fs::create_dir(&target).unwrap();
        set_fixture_mode(&target, 0o755);
        assert_eq!(
            ensure_private_dir(&target),
            Err(DirError::WorldAccessible {
                path: target.clone(),
                mode: 0o755
            })
        );
        assert_eq!(dir_mode(&target).unwrap(), 0o755);
        let outcome = ensure_private_dir_repair(&target).unwrap();
        assert!(outcome.repaired);
        assert_eq!(dir_mode(&target).unwrap(), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_state_dir() {
        use std::os::unix::fs::symlink;

        let dir = scratch("dirs-symlink");
        let real = dir.join("real");
        let link = dir.join("link");
        fs::create_dir(&real).unwrap();
        symlink(&real, &link).unwrap();
        assert_eq!(
            ensure_private_dir(&link),
            Err(DirError::Symlink(link.clone()))
        );
        assert_eq!(dir_mode(&link), Err(DirError::Symlink(link)));
    }

    #[test]
    fn refuses_a_file_instead_of_a_directory() {
        let dir = scratch("dirs-file");
        let target = dir.join("file");
        fs::write(&target, b"x").unwrap();
        assert_eq!(
            ensure_private_dir(&target),
            Err(DirError::NotADirectory(target.clone()))
        );
    }
}

// ---------------------------------------------------------------------------
// L1-11 process identity
// ---------------------------------------------------------------------------

mod process_identity {
    use hermes_agent_rs::util::process::{
        is_live, parse_stat_start_ticks, read_identity, same_incarnation, ProcessError,
        ProcessIdentity,
    };

    fn stat_line(pid: u32, comm: &str, start_ticks: u64) -> String {
        let mut tail = vec!["S".to_string()];
        for _ in 0..18 {
            tail.push("0".to_string());
        }
        tail.push(start_ticks.to_string());
        format!("{pid} ({comm}) {}", tail.join(" "))
    }

    #[test]
    fn stat_parser_finds_field_22_and_tolerates_parens_in_comm() {
        assert_eq!(
            parse_stat_start_ticks(&stat_line(42, "python", 12345)),
            Some(12345)
        );
        assert_eq!(
            parse_stat_start_ticks(&stat_line(42, "weird ) name (x)", 777)),
            Some(777)
        );
        assert_eq!(parse_stat_start_ticks("42 (short) S 0"), None);
        assert_eq!(parse_stat_start_ticks("no parens"), None);
    }

    #[test]
    fn identity_reads_boot_id_and_stat_through_the_injected_reader() {
        let stat = stat_line(42, "worker", 9001);
        let read = |path: &str| match path {
            "/proc/sys/kernel/random/boot_id" => Some("boot-abc\n".to_string()),
            "/proc/42/stat" => Some(stat.clone()),
            _ => None,
        };
        let identity = read_identity(read, 42).unwrap();
        assert_eq!(
            identity,
            ProcessIdentity {
                boot_id: "boot-abc".into(),
                pid: 42,
                start_ticks: 9001
            }
        );

        let missing_boot = |_path: &str| None;
        assert_eq!(
            read_identity(missing_boot, 42),
            Err(ProcessError::MissingBootId)
        );

        let missing_stat =
            |path: &str| (path == "/proc/sys/kernel/random/boot_id").then(|| "boot".to_string());
        assert_eq!(
            read_identity(missing_stat, 42),
            Err(ProcessError::MissingStat { pid: 42 })
        );
    }

    #[test]
    fn pid_reuse_and_reboot_never_compare_equal() {
        let recorded = ProcessIdentity {
            boot_id: "boot-a".into(),
            pid: 42,
            start_ticks: 100,
        };
        let same = ProcessIdentity {
            boot_id: "boot-a".into(),
            pid: 42,
            start_ticks: 100,
        };
        let reused = ProcessIdentity {
            boot_id: "boot-a".into(),
            pid: 42,
            start_ticks: 101,
        };
        let rebooted = ProcessIdentity {
            boot_id: "boot-b".into(),
            pid: 42,
            start_ticks: 100,
        };
        assert!(same_incarnation(&recorded, &same));
        assert!(!same_incarnation(&recorded, &reused));
        assert!(!same_incarnation(&recorded, &rebooted));
    }

    #[test]
    fn liveness_re_reads_and_is_conservative_on_failure() {
        let recorded = ProcessIdentity {
            boot_id: "boot-a".into(),
            pid: 42,
            start_ticks: 100,
        };
        let live = |path: &str| match path {
            "/proc/sys/kernel/random/boot_id" => Some("boot-a".to_string()),
            "/proc/42/stat" => Some(stat_line(42, "worker", 100)),
            _ => None,
        };
        assert!(is_live(live, &recorded));

        let reused = |path: &str| match path {
            "/proc/sys/kernel/random/boot_id" => Some("boot-a".to_string()),
            "/proc/42/stat" => Some(stat_line(42, "worker", 101)),
            _ => None,
        };
        assert!(!is_live(reused, &recorded));

        let unavailable = |_path: &str| None;
        assert!(!is_live(unavailable, &recorded));
    }
}

// ---------------------------------------------------------------------------
// L1-12 dotenv
// ---------------------------------------------------------------------------

mod dotenv {
    use super::*;
    use hermes_agent_rs::util::dotenv::{DotEnv, DotEnvError};

    #[test]
    fn parses_exports_comments_bare_keys_and_empty_values() {
        let env = DotEnv::parse("# comment\n\nA=1\nexport B=two\nC=\nD\nE = spaced \n").unwrap();
        assert_eq!(
            env.keys().collect::<Vec<_>>(),
            vec!["A", "B", "C", "D", "E"]
        );
        let resolved = env.resolve(&lookup(&[]), true).unwrap();
        assert_eq!(resolved.get("A").map(String::as_str), Some("1"));
        assert_eq!(resolved.get("B").map(String::as_str), Some("two"));
        assert_eq!(resolved.get("C").map(String::as_str), Some(""));
        assert!(!resolved.contains_key("D"));
        assert_eq!(resolved.get("E").map(String::as_str), Some("spaced"));
    }

    #[test]
    fn quoting_escapes_and_comments() {
        let env = DotEnv::parse(
            "SINGLE='a # b'\nDOUBLE=\"line\\nnext\\t\\\"quoted\\\"\"\nHASH=a#b\nCOMMENT=a # tail\nMULTI=\"one\ntwo\"\n",
        )
        .unwrap();
        let resolved = env.resolve(&lookup(&[]), true).unwrap();
        assert_eq!(resolved["SINGLE"], "a # b");
        assert_eq!(resolved["DOUBLE"], "line\nnext\t\"quoted\"");
        assert_eq!(resolved["HASH"], "a#b");
        assert_eq!(resolved["COMMENT"], "a");
        assert_eq!(resolved["MULTI"], "one\ntwo");
    }

    #[test]
    fn escaped_dollar_is_not_expanded_and_single_quotes_are_literal() {
        let env = DotEnv::parse("A=\"\\$FOO\"\nB='${FOO}'\nC=$FOO\n").unwrap();
        let resolved = env.resolve(&lookup(&[("FOO", "secret")]), true).unwrap();
        assert_eq!(resolved["A"], "$FOO");
        assert_eq!(resolved["B"], "${FOO}");
        assert_eq!(resolved["C"], "secret");
    }

    #[test]
    fn braced_defaults_and_unset_references() {
        let env = DotEnv::parse(
            "A=${SET:-fallback}\nB=${UNSET:-fallback}\nC=${EMPTY:-fallback}\nD=${EMPTY-fallback}\nE=${UNSET}\n",
        )
        .unwrap();
        let resolved = env
            .resolve(&lookup(&[("SET", "value"), ("EMPTY", "")]), true)
            .unwrap();
        assert_eq!(resolved["A"], "value");
        assert_eq!(resolved["B"], "fallback");
        assert_eq!(resolved["C"], "fallback");
        assert_eq!(resolved["D"], "");
        assert_eq!(resolved["E"], "");
    }

    #[test]
    fn later_lines_see_earlier_file_values() {
        let env = DotEnv::parse("PATH=/app/bin:$PATH\nBIN=${PATH}/tool\n").unwrap();
        let resolved = env.resolve(&lookup(&[("PATH", "/usr/bin")]), true).unwrap();
        assert_eq!(resolved["PATH"], "/app/bin:/usr/bin");
        assert_eq!(resolved["BIN"], "/app/bin:/usr/bin/tool");
    }

    #[test]
    fn precedence_over_process_env_is_explicit() {
        let env = DotEnv::parse("A=file\nB=${A}-x\n").unwrap();
        let mut process = BTreeMap::new();
        process.insert("A".to_string(), "process".to_string());
        env.apply(&mut process, true).unwrap();
        assert_eq!(process["A"], "file");
        assert_eq!(process["B"], "file-x");

        let mut process = BTreeMap::new();
        process.insert("A".to_string(), "process".to_string());
        env.apply(&mut process, false).unwrap();
        assert_eq!(process["A"], "process");
        assert_eq!(process["B"], "process-x");
    }

    #[test]
    fn debug_never_echoes_values() {
        let env = DotEnv::parse("API_KEY=s3cret-token\nOTHER=plain\n").unwrap();
        let debug = format!("{env:?}");
        assert!(debug.contains("API_KEY"));
        assert!(!debug.contains("s3cret-token"));
        assert!(!debug.contains("plain"));
    }

    #[test]
    fn malformed_documents_are_refused() {
        assert!(matches!(
            DotEnv::parse("A=\"unterminated\n"),
            Err(DotEnvError::UnterminatedQuote(_))
        ));
        assert!(matches!(
            DotEnv::parse("A='unterminated\n"),
            Err(DotEnvError::UnterminatedQuote(_))
        ));
        assert!(matches!(
            DotEnv::parse("A=\"x\" trailing\n"),
            Err(DotEnvError::TrailingCharacters(_))
        ));
        assert!(matches!(
            DotEnv::parse("BAD KEY=1\n"),
            Err(DotEnvError::InvalidKey(_))
        ));
        assert!(matches!(
            DotEnv::parse("A=${\n").unwrap().resolve(&lookup(&[]), true),
            Err(DotEnvError::UnterminatedVariable(_))
        ));
    }
}

// ---------------------------------------------------------------------------
// L1-04 redaction and logging
// ---------------------------------------------------------------------------

mod redact {
    use hermes_agent_rs::util::redact::{self, Redactor, MARKER};

    #[test]
    fn shaped_tokens_assignments_and_url_credentials_are_masked() {
        let text = concat!(
            "OPENAI_API_KEY=sk-planted0000000000000000\n",
            "Authorization: Bearer abcdefghijklmnop\n",
            "url=https://user:p4ssw0rd@example.test/?token=query-secret-123\n",
            "password: hunter2\n",
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "MIIEowIBAAKCAQEA\n",
            "-----END RSA PRIVATE KEY-----"
        );
        let scrubbed = redact::redact(text, &[]);
        for secret in [
            "sk-planted0000000000000000",
            "abcdefghijklmnop",
            "p4ssw0rd",
            "query-secret-123",
            "hunter2",
            "MIIEowIBAAKCAQEA",
        ] {
            assert!(!scrubbed.contains(secret), "leaked {secret:?}: {scrubbed}");
        }
        assert!(scrubbed.contains(MARKER));
        assert!(scrubbed.contains("[REDACTED PRIVATE KEY]"));
        assert!(scrubbed.contains("user:***@"));
        assert!(scrubbed.contains("?token=***"));
    }

    #[test]
    fn registered_values_are_masked_even_when_shape_redaction_is_disabled() {
        let redactor = Redactor::new(vec!["planted-exact-value-9f8e7d".to_string()]).disabled();
        let out = redactor.redact("before planted-exact-value-9f8e7d after");
        assert!(!out.contains("planted-exact-value-9f8e7d"));
        assert_eq!(out, format!("before {MARKER} after"));
    }

    #[test]
    fn longer_registered_values_win_and_redaction_is_idempotent() {
        let secrets = vec!["abc123".to_string(), "abc123456789".to_string()];
        let once = redact::redact("value=abc123456789", &secrets);
        assert!(!once.contains("456789"));
        assert_eq!(once, format!("value={MARKER}"));
        assert_eq!(redact::redact(&once, &secrets), once);
    }

    #[test]
    fn prose_that_only_looks_like_a_prefix_is_not_masked() {
        for prose in [
            "sk-learn is a course",
            "passwordless login",
            "task-management tools",
            "the monkey ate",
        ] {
            assert_eq!(redact::redact(prose, &[]), prose);
        }
    }
}

mod logging {
    use super::*;
    use chrono::{TimeZone, Utc};
    use hermes_agent_rs::util::logging::{stderr, FileSink, Level, Logger, MemorySink, StreamSink};
    use hermes_agent_rs::util::redact::Redactor;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Buffer {
        fn contents(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn planted_secret_never_reaches_file_stream_or_ring_at_any_level() {
        let dir = scratch("logging-sinks");
        let path = dir.join("agent.log");
        let exact = "planted-exact-value-9f8e7d6c";
        let shaped = "sk-planted0000000000000000";
        let buffer = Buffer::default();
        let ring = MemorySink::new(16, Level::Debug);
        let logger = Logger::new(Level::Debug, Redactor::new(vec![exact.to_string()]))
            .with_zone("America/New_York".parse().ok())
            .with_sink(Arc::new(FileSink::new(&path, Level::Debug).unwrap()))
            .with_sink(Arc::new(StreamSink::new(buffer.clone(), Level::Debug)))
            .with_sink(Arc::new(ring.clone()));

        for (level, label) in [
            (Level::Debug, "debug-line"),
            (Level::Info, "info-line"),
            (Level::Warn, "warning-line"),
            (Level::Error, "error-line"),
        ] {
            logger.log(
                level,
                "hermes_agent.redaction_test",
                format!("{label} exact={exact} shaped={shaped}"),
            );
        }

        let file = fs::read_to_string(&path).unwrap();
        let stream = String::from_utf8(buffer.contents()).unwrap();
        let memory = ring.records().join("\n");
        for contents in [&file, &stream, &memory] {
            assert!(!contents.contains(exact), "exact value reached a sink");
            assert!(!contents.contains(shaped), "shaped token reached a sink");
            assert!(contents.contains("[REDACTED]"));
            for label in ["debug-line", "info-line", "warning-line", "error-line"] {
                assert!(contents.contains(label));
            }
        }
        assert!(file.contains("redaction_test"));
    }

    #[test]
    fn logger_and_sink_levels_both_route_records() {
        let logger_ring = MemorySink::new(8, Level::Debug);
        let logger = Logger::new(Level::Warn, Redactor::new(Vec::<String>::new()))
            .with_sink(Arc::new(logger_ring.clone()));
        logger.debug("t", "debug-drop");
        logger.info("t", "info-drop");
        logger.warn("t", "warn-keep");
        logger.error("t", "error-keep");
        let records = logger_ring.records();
        assert_eq!(records.len(), 2);
        assert!(records[0].contains("WARNING"));
        assert!(records[1].contains("ERROR"));
        assert!(!records.concat().contains("info-drop"));

        let sink_ring = MemorySink::new(8, Level::Warn);
        let logger = Logger::new(Level::Debug, Redactor::new(Vec::<String>::new()))
            .with_sink(Arc::new(sink_ring.clone()))
            .with_sink(Arc::new(stderr(Level::Error)));
        logger.debug("t", "debug-drop");
        logger.info("t", "info-drop");
        logger.warn("t", "warn-keep");
        logger.error("t", "error-keep");
        let records = sink_ring.records();
        assert_eq!(records.len(), 2);
        assert!(!records.concat().contains("debug-drop"));
        assert!(!records.concat().contains("info-drop"));
    }

    #[test]
    fn timestamps_use_the_profile_zone_and_messages_cannot_forge_lines() {
        let ring = MemorySink::new(8, Level::Debug);
        let logger = Logger::new(Level::Debug, Redactor::new(Vec::<String>::new()))
            .with_zone(Some("America/New_York".parse().unwrap()))
            .with_clock(|| {
                Utc.with_ymd_and_hms(2026, 1, 15, 4, 5, 6).unwrap()
                    + chrono::Duration::milliseconds(789)
            })
            .with_sink(Arc::new(ring.clone()));
        logger.set_session(Some("sess-1"));
        logger.info("hermes_agent.agent.test", "first\nsecond\0third");
        assert_eq!(
            ring.records(),
            vec!["2026-01-14 23:05:06,789 INFO [sess-1] agent.test: first second third"]
        );
    }
}

// ---------------------------------------------------------------------------
// L1-09 YAML
// ---------------------------------------------------------------------------

mod yaml {
    use super::*;
    use hermes_agent_rs::util::yaml::{
        expand_env, load, load_expanded, load_expanded_with, merge, scalar_bool, scalar_f64,
        scalar_i64, MissingVar, YamlError,
    };
    use serde_yaml::Value;

    #[test]
    fn duplicate_keys_are_a_parse_error() {
        let error = load("a: 1\na: 2\n").unwrap_err();
        assert!(matches!(error, YamlError::Parse(_)));
        assert!(error.to_string().contains("duplicate"));
    }

    #[test]
    fn anchors_and_merge_keys_resolve_with_explicit_values_winning() {
        let value = load(
            "base: &base\n  url: https://example.test\n  retries: 2\nchild:\n  <<: *base\n  retries: 5\n",
        )
        .unwrap();
        let child = value.get("child").unwrap();
        assert_eq!(
            child.get("url").unwrap().as_str(),
            Some("https://example.test")
        );
        assert_eq!(child.get("retries").unwrap().as_i64(), Some(5));
        assert!(child.get("<<").is_none());
    }

    #[test]
    fn env_expansion_runs_after_merge_and_exactly_once() {
        let value = load_expanded(
            "base: &base\n  url: ${HOST}/v1\nchild:\n  <<: *base\n",
            &lookup(&[("HOST", "${OTHER}"), ("OTHER", "value")]),
        )
        .unwrap();
        assert_eq!(
            value.get("child").unwrap().get("url").unwrap().as_str(),
            Some("${OTHER}/v1")
        );
        let value = load_expanded(
            "url: ${env:HOST}/v1\nignored: ${file:/run/secret}\n",
            &lookup(&[("HOST", "https://h")]),
        )
        .unwrap();
        assert_eq!(value.get("url").unwrap().as_str(), Some("https://h/v1"));
        assert_eq!(
            value.get("ignored").unwrap().as_str(),
            Some("${file:/run/secret}")
        );
    }

    #[test]
    fn missing_variable_policies_are_explicit() {
        let lookup_empty = lookup(&[]);
        let keep =
            load_expanded_with("x: ${MISSING}\n", &lookup_empty, MissingVar::KeepLiteral).unwrap();
        assert_eq!(keep.get("x").unwrap().as_str(), Some("${MISSING}"));
        let empty =
            load_expanded_with("x: ${MISSING}\n", &lookup_empty, MissingVar::Empty).unwrap();
        assert_eq!(empty.get("x").unwrap().as_str(), Some(""));
        let error =
            load_expanded_with("x: ${MISSING}\n", &lookup_empty, MissingVar::Error).unwrap_err();
        assert_eq!(error, YamlError::UndefinedVariable("MISSING".into()));
    }

    #[test]
    fn keys_are_never_expanded_and_unterminated_refs_stay_literal() {
        let value = load_expanded("${KEY}: v\nx: ${OPEN", &lookup(&[("KEY", "key")])).unwrap();
        assert!(value.get("${KEY}").is_some());
        assert_eq!(value.get("x").unwrap().as_str(), Some("${OPEN"));
    }

    #[test]
    fn scalar_coercion_follows_yaml_11_at_use_sites() {
        let value = load("a: yes\nb: off\nc: 42\nd: 0x10\ne: 1_000\nf: .5\ng: .inf\n").unwrap();
        assert_eq!(scalar_bool(value.get("a").unwrap()), Some(true));
        assert_eq!(scalar_bool(value.get("b").unwrap()), Some(false));
        assert_eq!(scalar_bool(&Value::String("maybe".into())), None);
        assert_eq!(scalar_i64(value.get("c").unwrap()), Some(42));
        assert_eq!(scalar_i64(value.get("d").unwrap()), Some(16));
        assert_eq!(scalar_i64(value.get("e").unwrap()), Some(1000));
        assert_eq!(scalar_f64(value.get("f").unwrap()), Some(0.5));
        assert_eq!(scalar_f64(value.get("g").unwrap()), Some(f64::INFINITY));
    }

    #[test]
    fn yaml_11_boolean_truth_table_matches_the_oracle() {
        // ruamel's versioned 1.1 resolver spells booleans exactly like this.
        for spelling in [
            "y", "Y", "yes", "Yes", "YES", "true", "True", "TRUE", "on", "On", "ON",
        ] {
            let document = load(&format!("value: {spelling}\n")).unwrap();
            assert_eq!(
                scalar_bool(document.get("value").unwrap()),
                Some(true),
                "{spelling}"
            );
        }
        for spelling in [
            "n", "N", "no", "No", "NO", "false", "False", "FALSE", "off", "Off", "OFF",
        ] {
            let document = load(&format!("value: {spelling}\n")).unwrap();
            assert_eq!(
                scalar_bool(document.get("value").unwrap()),
                Some(false),
                "{spelling}"
            );
        }
        for spelling in ["maybe", "1", "0", "trueish", "off_", "~"] {
            let document = load(&format!("value: {spelling}\n")).unwrap();
            assert_eq!(
                scalar_bool(document.get("value").unwrap()),
                None,
                "{spelling}"
            );
        }
        assert_eq!(scalar_bool(&Value::Bool(true)), Some(true));
        assert_eq!(scalar_bool(&Value::Null), None);

        // `load` keeps the 1.2 tree intact: the accessor, not the parse, supplies 1.1
        // semantics. Quoting is unrecoverable after parsing, so a quoted "yes" is also
        // read as true by the typed accessor.
        for document in ["value: yes\n", "value: \"yes\"\n"] {
            let document = load(document).unwrap();
            assert!(document.get("value").unwrap().is_string());
            assert_eq!(scalar_bool(document.get("value").unwrap()), Some(true));
        }
    }

    #[test]
    fn yaml_11_integer_and_float_fixtures_cover_underscores_and_base_60() {
        for (spelling, expected) in [
            ("0b101", 5),
            ("+0b101", 5),
            ("-0x10", -16),
            ("0o17", 15),
            ("0777", 511),
            ("1_000", 1000),
            ("190:20:30", 685_230),
            ("+42", 42),
        ] {
            let document = load(&format!("value: {spelling}\n")).unwrap();
            assert_eq!(
                scalar_i64(document.get("value").unwrap()),
                Some(expected),
                "{spelling}"
            );
        }
        assert_eq!(scalar_i64(&Value::String("1.5".into())), None);
        assert_eq!(scalar_i64(&Value::String("1:60".into())), None);

        for (spelling, expected) in [
            (".5", 0.5),
            ("1_000.5", 1000.5),
            ("1:30.5", 90.5),
            ("1e3", 1000.0),
            ("-.INF", f64::NEG_INFINITY),
        ] {
            let document = load(&format!("value: {spelling}\n")).unwrap();
            assert_eq!(
                scalar_f64(document.get("value").unwrap()),
                Some(expected),
                "{spelling}"
            );
        }
        let nan = load("value: .NaN\n").unwrap();
        assert!(scalar_f64(nan.get("value").unwrap()).unwrap().is_nan());

        for document in [
            "value: ~\n",
            "value: null\n",
            "value: Null\n",
            "value: NULL\n",
        ] {
            assert!(load(document).unwrap().get("value").unwrap().is_null());
        }
    }

    #[test]
    fn merge_function_is_recursive_and_later_wins() {
        let mut base: Value = serde_yaml::from_str("a: 1\nnested:\n  x: 1\n  y: 2\n").unwrap();
        let overlay: Value = serde_yaml::from_str("a: 2\nnested:\n  y: 3\n  z: 4\n").unwrap();
        merge(&mut base, overlay);
        assert_eq!(base.get("a").unwrap().as_i64(), Some(2));
        let nested = base.get("nested").unwrap();
        assert_eq!(nested.get("x").unwrap().as_i64(), Some(1));
        assert_eq!(nested.get("y").unwrap().as_i64(), Some(3));
        assert_eq!(nested.get("z").unwrap().as_i64(), Some(4));
    }

    #[test]
    fn expand_env_visits_sequences_and_nested_mappings() {
        let mut value: Value =
            serde_yaml::from_str("list:\n  - ${A}\nmap:\n  inner: ${B}\n").unwrap();
        expand_env(
            &mut value,
            &lookup(&[("A", "a"), ("B", "b")]),
            MissingVar::Error,
        )
        .unwrap();
        assert_eq!(value.get("list").unwrap()[0].as_str(), Some("a"));
        assert_eq!(
            value.get("map").unwrap().get("inner").unwrap().as_str(),
            Some("b")
        );
    }
}
