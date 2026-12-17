//! D18: HERMEX_HOME precedence and Windows isolation from Hermes HERMES_HOME.
use std::ffi::OsString;

use hermes_agent_rs::home::profile_home_env_from;

#[test]
fn hermex_home_wins_everywhere() {
    let picked = profile_home_env_from(
        Some(OsString::from("C:/hermex-home")),
        Some(OsString::from("C:/hermes-home")),
        true,
    );
    assert_eq!(picked, Some(OsString::from("C:/hermex-home")));
    let picked = profile_home_env_from(
        Some(OsString::from("/tmp/hermex-home")),
        Some(OsString::from("/tmp/hermes-home")),
        false,
    );
    assert_eq!(picked, Some(OsString::from("/tmp/hermex-home")));
}

#[test]
fn windows_ignores_hermes_home_but_unix_keeps_fallback() {
    let hermex = Some(OsString::from("C:/hermes-home"));
    assert_eq!(profile_home_env_from(None, hermex.clone(), true), None);
    assert_eq!(profile_home_env_from(None, hermex.clone(), false), hermex);
    assert_eq!(
        profile_home_env_from(Some(OsString::new()), None, false),
        None
    );
}
