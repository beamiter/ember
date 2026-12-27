//! Standalone information flags must work before desktop or session startup.
use std::{fs, process::Command};
use uuid::Uuid;

#[track_caller]
fn info(flag: &str) -> String {
    let home = std::env::temp_dir().join(format!("ember-cli-{}", Uuid::new_v4()));
    let mut dir = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.create(&home).expect("create isolated CLI home");

    // Inherit only the loader path, never a display, session bus or Ember overrides.
    let result = Command::new(env!("CARGO_BIN_EXE_ember"))
        .arg(flag)
        .current_dir(&home)
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| name == "LD_LIBRARY_PATH"))
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .output();
    let created = fs::read_dir(&home).unwrap().next().transpose().unwrap();
    fs::remove_dir_all(&home).unwrap();

    let output = result.expect("run Ember without a desktop");
    assert!(output.status.success(), "{flag} failed: {output:?}");
    assert!(output.stderr.is_empty(), "{flag} wrote stderr: {output:?}");
    assert!(created.is_none(), "{flag} wrote into HOME: {created:?}");
    String::from_utf8(output.stdout).expect("UTF-8 CLI output")
}

#[test]
fn version_matches_package_metadata() {
    let expected = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"), "\n");
    for flag in ["--version", "-V"] {
        assert_eq!(info(flag), expected);
    }
}

#[test]
fn help_describes_startup_options() {
    let help = info("--help");
    assert_eq!(info("-h"), help);
    for flag in ["--terminal", "--mode", "--no-restore", "--ide", "--version"] {
        assert!(help.contains(flag), "help is missing {flag}");
    }
}
