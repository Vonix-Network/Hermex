//! Hermex brand compatibility helpers.
//!
//! Hermex is the product name; Hermes is the upstream project and the historical environment
//! prefix that most of the ported code still reads. To keep every existing `HERMES_*` setting
//! working while making `HERMEX_*` the canonical spelling, the binary bridges each `HERMEX_X`
//! into `HERMES_X` when the legacy variable is not already set. Explicit `HERMES_X` values win,
//! so legacy setups are never silently overridden. On Windows a legacy `HERMES_HOME` is still
//! ignored by `home::profile_home_env_from` (D18 isolation); `HERMEX_HOME` remains canonical.

/// Return the legacy `HERMES_*` name for a canonical `HERMEX_*` key, if it is one.
pub fn legacy_alias_name(canonical: &str) -> Option<String> {
    let suffix = canonical.strip_prefix("HERMEX_")?;
    if suffix.is_empty() {
        return None;
    }
    Some(format!("HERMES_{suffix}"))
}

/// Bridge `HERMEX_*` variables into their `HERMES_*` legacy aliases when the legacy name is
/// unset or empty. Called once at process entry for the CLI binary and the desktop shell.
pub fn bridge_env_aliases() {
    let mut pairs: Vec<(String, std::ffi::OsString)> = Vec::new();
    for (key, value) in std::env::vars_os() {
        let Some(name) = key.to_str() else { continue };
        let Some(legacy) = legacy_alias_name(name) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        match std::env::var_os(&legacy) {
            Some(existing) if !existing.is_empty() => {}
            _ => pairs.push((legacy, value)),
        }
    }
    for (legacy, value) in pairs {
        // Edition 2021: `set_var` is safe; `unsafe_code = "forbid"` stays intact.
        std::env::set_var(legacy, value);
    }
}

#[cfg(test)]
mod tests {
    use super::{bridge_env_aliases, legacy_alias_name};

    #[test]
    fn maps_canonical_prefix_only() {
        assert_eq!(
            legacy_alias_name("HERMEX_HOME").as_deref(),
            Some("HERMES_HOME")
        );
        assert_eq!(
            legacy_alias_name("HERMEX_WORKSPACE").as_deref(),
            Some("HERMES_WORKSPACE")
        );
        assert_eq!(legacy_alias_name("HERMEX_"), None);
        assert_eq!(legacy_alias_name("HERMES_HOME"), None);
        assert_eq!(legacy_alias_name("PATH"), None);
    }

    #[test]
    fn bridges_canonical_into_unset_legacy_alias() {
        let canonical = "HERMEX_BRAND_ALIAS_TEST";
        let legacy = "HERMES_BRAND_ALIAS_TEST";
        std::env::set_var(canonical, "from-canonical");
        std::env::remove_var(legacy);
        bridge_env_aliases();
        assert_eq!(std::env::var(legacy).as_deref(), Ok("from-canonical"));
        // Explicit legacy values are not overwritten.
        std::env::set_var(legacy, "from-legacy");
        std::env::set_var(canonical, "changed");
        bridge_env_aliases();
        assert_eq!(std::env::var(legacy).as_deref(), Ok("from-legacy"));
        std::env::remove_var(legacy);
        std::env::remove_var(canonical);
    }
}
