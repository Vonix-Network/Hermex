use hermes_agent_rs::home::default_profile_root;
use hermes_agent_rs::terminal::local::{default_shell_program, shell_args, shell_command_for};
use std::ffi::OsString;
use std::path::Path;

fn args_strings(args: Vec<OsString>) -> Vec<String> {
    args.into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn unix_shell_selection_uses_sh_dash_c() {
    let (program, args) = shell_command_for(false, "echo hello");
    assert_eq!(program, std::path::PathBuf::from("/bin/sh"));
    assert_eq!(args_strings(args), vec!["-c", "echo hello"]);
    assert_eq!(default_shell_program(false), "/bin/sh");
}

#[test]
fn windows_shell_selection_uses_cmd_slash_c() {
    let (program, args) = shell_command_for(true, "dir /b");
    assert_eq!(program, std::path::PathBuf::from("cmd.exe"));
    assert_eq!(args_strings(args), vec!["/C", "dir /b"]);
    assert_eq!(default_shell_program(true), "cmd.exe");
}

#[test]
fn default_profile_root_isolated_as_hermex_on_windows_only() {
    let user_home = Path::new("/home/tester");
    assert_eq!(
        default_profile_root(user_home, false),
        user_home.join(".hermes")
    );
    assert_eq!(
        default_profile_root(user_home, true),
        user_home.join(".hermex")
    );
}

#[test]
fn shell_args_preserve_command_text_verbatim() {
    let command = "echo \"a b\" && exit 3";
    assert_eq!(
        args_strings(shell_args(false, command)),
        vec!["-c", command]
    );
    assert_eq!(args_strings(shell_args(true, command)), vec!["/C", command]);
}
