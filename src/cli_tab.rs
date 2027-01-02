//! One explicit menu, palette or shortcut action starts one fresh, local CLI.
//! The active terminal supplies a checked directory only, never argv or input.
use jterm_core::{host, process, review_input};
use std::ffi::OsStr;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cli {
    Codex,
    Agy,
    ResumeCodex,
    ResumeAgy,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Launch {
    pub label: &'static str,
    pub argv: Vec<String>,
    pub cwd: String,
}

const LOCAL: &str = "Open a visible, non-private local terminal with a verified directory first.";

// Check the foreground process chain as well as the PTY root. A manually
// started SSH process still has the local shell as its parent.
fn local_directory(child: i32) -> Option<String> {
    let foreground = process::foreground_pgid_via_stat(child)?;
    let mut pid = foreground;
    for _ in 0..16 {
        let argv = process::read_proc_cmdline(pid)?;
        if process::command_uses_external_cwd(&argv) || host::is_host_wrapper_argv(&argv) {
            return None;
        }
        if pid == child {
            let cwd = process::process_cwd(child)?;
            return (process::foreground_pgid_via_stat(child) == Some(foreground)).then_some(cwd);
        }
        pid = process::read_ppid(pid).filter(|pid| *pid > 1)?;
    }
    None
}

impl Cli {
    pub(crate) fn prepare(self, child: Option<i32>) -> Result<Launch, String> {
        let child = child.filter(|pid| *pid > 1).ok_or(LOCAL)?;
        let cwd = local_directory(child).ok_or(LOCAL)?;
        self.resolve(cwd, std::env::var_os("PATH").as_deref())
    }

    fn resolve(self, cwd: String, path: Option<&OsStr>) -> Result<Launch, String> {
        let directory = Path::new(&cwd);
        if !directory.is_absolute() || review_input::validate(&cwd).is_err() || !directory.is_dir()
        {
            return Err(LOCAL.into());
        }
        let (name, label) = match self {
            Self::Codex => ("codex", "Codex CLI"),
            Self::Agy => ("agy", "agy CLI"),
            Self::ResumeCodex => ("codex", "Codex CLI · Resume"),
            Self::ResumeAgy => ("agy", "agy CLI · Resume"),
        };
        let mut argv = vec![executable(name, label, path)?];
        match self {
            Self::ResumeCodex => argv.extend(["resume".into(), "--last".into()]),
            Self::ResumeAgy => argv.push("--continue".into()),
            Self::Codex | Self::Agy => {}
        }
        Ok(Launch { label, argv, cwd })
    }
}

fn executable(name: &str, label: &str, path: Option<&OsStr>) -> Result<String, String> {
    let program = host::find_executable_in(name, path)
        .ok_or_else(|| {
            format!("Cannot find {name}. Install {label} in an absolute PATH directory.")
        })?
        .into_os_string()
        .into_string()
        .map_err(|_| format!("{label} executable path is not valid UTF-8."))?;
    review_input::validate(&program)
        .map_err(|_| format!("{label} executable path contains invalid characters."))?;
    Ok(program)
}

#[cfg(target_os = "linux")]
pub(crate) enum SharedSession<'a> {
    Manage(&'a str),
    Mirror,
}

#[cfg(target_os = "linux")]
impl SharedSession<'_> {
    pub(crate) fn prepare(self, path: Option<&OsStr>) -> Result<Launch, String> {
        let program = executable("jwm-remote", "jwm-remote", path)?;
        let mut argv = vec![program, "terminal".into(), "session".into()];
        let label = match self {
            Self::Manage(pane) => {
                if !crate::terminal_remote::wire::valid_pane(pane) {
                    return Err("Invalid shared session pane ID.".into());
                }
                argv.extend(["manage".into(), pane.into()]);
                "Shared Session"
            }
            Self::Mirror => {
                argv.extend(["mirror".into(), "--name".into(), "Ember".into()]);
                "Session Mirror"
            }
        };
        // The helper is independent of the selected terminal's process and cwd.
        let cwd = dirs::home_dir()
            .filter(|dir| dir.is_absolute() && dir.is_dir())
            .and_then(|dir| dir.into_os_string().into_string().ok())
            .unwrap_or_else(|| "/".into());
        Ok(Launch { label, argv, cwd })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn session_helpers_launch_fixed_argv_with_only_a_validated_pane() {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("session CLI {}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let program = directory.join("jwm-remote");
        let path = Some(directory.as_os_str());
        std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
        assert!(SharedSession::Mirror.prepare(path).is_err());
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(SharedSession::Mirror
            .prepare(Some(OsStr::new(":.")))
            .is_err());
        let mirror = SharedSession::Mirror.prepare(path).unwrap();
        assert_eq!(Path::new(&mirror.argv[0]), program);
        assert_eq!(
            &mirror.argv[1..],
            ["terminal", "session", "mirror", "--name", "Ember"]
        );
        let pane = "0123456789abcdef0123456789abcdef";
        let manage = SharedSession::Manage(pane).prepare(path).unwrap();
        assert_eq!(Path::new(&manage.argv[0]), program);
        assert_eq!(&manage.argv[1..], ["terminal", "session", "manage", pane]);
        assert!(SharedSession::Manage("--all").prepare(path).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn private_or_nonlocal_sources_cannot_supply_a_directory() {
        for cli in [Cli::Codex, Cli::Agy, Cli::ResumeCodex, Cli::ResumeAgy] {
            assert!(cli.prepare(None).is_err());
            assert!(cli.prepare(Some(-1)).is_err());
        }
    }

    #[test]
    #[cfg(unix)]
    fn only_fixed_executables_from_absolute_path_entries_use_the_verified_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let directory = std::env::temp_dir().join(format!("local CLI {}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let cwd = directory.to_str().unwrap();
        let path = Some(directory.as_os_str());
        for (cli, name) in [(Cli::Codex, "codex"), (Cli::Agy, "agy")] {
            let program = directory.join(name);
            std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
            assert!(cli.resolve(cwd.into(), path).is_err());
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(cli.resolve(cwd.into(), Some(OsStr::new(":."))).is_err());
            assert!(cli.resolve(".".into(), path).is_err());
            assert!(cli.resolve(program.to_str().unwrap().into(), path).is_err());
            let launch = cli.resolve(cwd.into(), path).unwrap();
            assert_eq!(Path::new(&launch.argv[0]), program);
            assert_eq!(launch.argv.len(), 1);
            let (resume, flags): (_, &[&str]) = if name == "codex" {
                (Cli::ResumeCodex, &["resume", "--last"])
            } else {
                (Cli::ResumeAgy, &["--continue"])
            };
            let continued = resume.resolve(cwd.into(), path).unwrap();
            assert_eq!(continued.argv[0], launch.argv[0]);
            assert_eq!(&continued.argv[1..], flags);
            assert_eq!(continued.cwd, cwd);
            assert_eq!(launch.cwd, cwd);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}
