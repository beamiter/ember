//! One-window terminal launch options. Vim and the embedded workspace host
//! own their own command lines and must never pass child flags through here.
use crate::config::TerminalMode;
use std::{ffi::OsString, path::Path, sync::LazyLock};

/// Match the entire invocation. A path or a Vim argument that happens to
/// look like a help flag must still reach its original consumer.
pub(crate) fn standalone_info(args: &[OsString]) -> Option<&'static str> {
    let [flag] = args else {
        return None;
    };
    match flag.to_str()? {
        "--version" | "-V" => Some(concat!(
            env!("CARGO_PKG_NAME"),
            " ",
            env!("CARGO_PKG_VERSION")
        )),
        "--help" | "-h" => Some(concat!(
            env!("CARGO_PKG_DESCRIPTION"),
            r#"

Usage
  ember [--mode MODE] [--no-restore]
  ember --terminal [DIRECTORY]
  ember [-d DIRECTORY] -e PROGRAM [ARG...]
  ember --ide [PATH]
  ember --help | --version

Options
  --mode MODE      Set the initial tab to shell, block, unified or chat
  --no-restore     Start a fresh window and leave the saved session intact
  -d, --working-directory DIR  Select the initial command directory
  -e, --execute PROGRAM ...    Run a program in a fresh terminal
  --terminal       Start a fresh shell in DIRECTORY or the current directory
  --ide            Open a file or project in the Vim9 IDE
  -h, --help       Print this help and exit
  -V, --version    Print the version and exit

For a path beginning with '-', use --terminal -- DIRECTORY or --ide -- PATH."#
        )),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Launch {
    pub mode: Option<TerminalMode>,
    pub no_restore: bool,
    /// One fresh window, independent of saved preferences and session state.
    pub terminal_directory: Option<String>,
    /// Initial PTY only. Never replay this command when adding a tab.
    pub execute: Option<Vec<String>>,
}

impl Launch {
    pub fn current() -> &'static Self {
        static LAUNCH: LazyLock<Launch> = LazyLock::new(|| {
            Launch::parse(std::env::args_os().skip(1)).unwrap_or_else(|message| {
                eprintln!("{}: {message}", env!("CARGO_PKG_NAME"));
                std::process::exit(2);
            })
        });
        &LAUNCH
    }

    pub fn terminal_only(&self) -> bool {
        self.terminal_directory.is_some()
    }

    // The launch override must survive settings reloads and nested shells.
    pub fn auto_vim_gui(&self, configured: bool) -> bool {
        configured && !self.terminal_only()
    }

    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, &'static str> {
        let mut args = args.into_iter().peekable();
        let mut launch = Self::default();
        const USAGE: &str = "Use --terminal [--] [DIRECTORY] alone, [--working-directory DIR] --execute PROGRAM [ARG...], or --mode shell|block|unified|chat and/or --no-restore";
        if args.next_if(|arg| arg == "--terminal").is_some() {
            let directory = match args.next() {
                Some(arg) if arg == "--" => args.next().ok_or(USAGE)?,
                Some(arg) if arg.as_encoded_bytes().starts_with(b"-") => return Err(USAGE),
                Some(arg) => arg,
                None => OsString::from("."),
            };
            if args.next().is_some() {
                return Err(USAGE);
            }
            return Self::fresh(directory, None);
        }
        while let Some(arg) = args.next() {
            if arg == "--no-restore" {
                launch.no_restore = true;
                continue;
            }
            if arg == "-d" || arg == "--working-directory" || arg == "-e" || arg == "--execute" {
                if launch.mode.is_some() {
                    return Err(USAGE);
                }
                let directory = if arg == "-d" || arg == "--working-directory" {
                    let dir = args.next().ok_or(USAGE)?;
                    args.next_if(|flag| flag == "-e" || flag == "--execute")
                        .ok_or(USAGE)?;
                    dir
                } else {
                    OsString::from(".")
                };
                // Everything after -e belongs to the child, including flags.
                let argv = args
                    .map(|value| {
                        value
                            .into_string()
                            .map_err(|_| "Command arguments must be UTF-8")
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if argv.first().is_none_or(String::is_empty) {
                    return Err("--execute requires a program");
                }
                return Self::fresh(directory, Some(argv));
            }
            let value = if arg == "--mode" {
                args.next().ok_or(USAGE)?
            } else if let Some(name) = arg.to_str().and_then(|s| s.strip_prefix("--mode=")) {
                OsString::from(name)
            } else if launch == Self::default()
                && !["--terminal=", "--working-directory=", "--execute="]
                    .iter()
                    .any(|prefix| arg.as_encoded_bytes().starts_with(prefix.as_bytes()))
            {
                // Preserve existing positional and editor launches.
                break;
            } else {
                return Err(USAGE);
            };
            if launch.mode.is_some() {
                return Err("Specify --mode only once");
            }
            let name = value.to_str().ok_or(USAGE)?;
            launch.mode = Some(if name.eq_ignore_ascii_case("vte") {
                TerminalMode::Shell
            } else {
                TerminalMode::PRESENTATIONS
                    .into_iter()
                    .find(|mode| name.eq_ignore_ascii_case(mode.label()))
                    .ok_or(USAGE)?
            });
        }
        Ok(launch)
    }

    fn fresh(directory: OsString, execute: Option<Vec<String>>) -> Result<Self, &'static str> {
        // Use a PTY working directory, never shell text or a process-wide chdir.
        let path = Path::new(&directory)
            .canonicalize()
            .ok()
            .filter(|path| path.is_dir())
            .ok_or("Terminal launch requires an existing directory")?;
        Ok(Self {
            mode: Some(TerminalMode::Shell),
            no_restore: true,
            terminal_directory: Some(
                path.into_os_string()
                    .into_string()
                    .map_err(|_| "Terminal launch requires a UTF-8 directory")?,
            ),
            execute,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn information_flags_do_not_consume_paths_or_child_arguments() {
        for argv in [
            vec![],
            vec!["--terminal", "--", "--version"],
            vec!["--ide", "--", "-h"],
            vec!["--vim-shell", "/usr/bin/vim", "--", "--help"],
            vec!["--mode", "--version"],
            vec!["--help", "file.rs"],
            vec!["--version", "--no-restore"],
            vec!["-v"],
        ] {
            let args = argv.iter().map(OsString::from).collect::<Vec<_>>();
            assert_eq!(standalone_info(&args), None, "{argv:?}");
        }
    }

    #[test]
    fn explicit_child_owns_its_arguments_in_one_fresh_terminal() {
        let parse = |argv: &[&str]| Launch::parse(argv.iter().map(OsString::from));
        let argv = [
            "vim",
            "-R",
            "--",
            "报价 1:2 | $(false)",
            "--ide",
            "--terminal",
            "",
        ];
        for prefix in [
            vec!["-e"],
            vec!["-d", ".", "-e"],
            vec!["--no-restore", "--working-directory", ".", "--execute"],
        ] {
            let launch = parse(&[prefix.as_slice(), &argv].concat()).unwrap();
            assert_eq!(launch.execute.unwrap_or_default(), argv);
            assert_eq!(launch.mode, Some(TerminalMode::Shell));
            assert!(launch.no_restore);
            assert_eq!(
                launch.terminal_directory.as_deref(),
                std::env::current_dir()
                    .unwrap()
                    .canonicalize()
                    .unwrap()
                    .to_str()
            );
        }
        assert_eq!(parse(&["--terminal"]).unwrap().execute, None);
        for invalid in [
            vec!["--terminal", "-e", "vim"],
            vec!["--mode", "chat", "-e", "vim"],
            vec!["-d", "."],
            vec!["-d", "Cargo.toml", "-e", "vim"],
            vec!["-e"],
            vec!["-e", ""],
        ] {
            assert!(parse(&invalid).is_err());
        }
    }

    #[test]
    fn terminal_is_a_fresh_shell_without_automatic_vim_entry() {
        let parse = |argv: &[&str]| Launch::parse(argv.iter().map(OsString::from));
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        for argv in [
            vec!["--terminal"],
            vec!["--terminal", "."],
            vec!["--terminal", "--", "."],
        ] {
            let launch = parse(&argv).unwrap();
            assert_eq!(launch.mode, Some(TerminalMode::Shell));
            assert!(launch.no_restore);
            assert_eq!(launch.terminal_directory.as_deref(), here.to_str());
            assert!(!launch.auto_vim_gui(true));
            assert!(!launch.auto_vim_gui(false));
        }
        let shell = parse(&["--mode", "shell", "--no-restore"]).unwrap();
        assert!(shell.auto_vim_gui(true));
        assert!(!shell.auto_vim_gui(false));
        assert_eq!(
            parse(&["--ide", "--", "--terminal"]).unwrap(),
            Launch::default()
        );
    }

    #[test]
    fn terminal_rejects_conflicts_and_invalid_directories() {
        for argv in [
            vec!["--terminal", "--terminal"],
            vec!["--terminal=."],
            vec!["--execute=vim"],
            vec!["--working-directory=."],
            vec!["--terminal", "--ide"],
            vec!["--terminal", "--mode", "shell"],
            vec!["--mode", "chat", "--terminal"],
            vec!["--no-restore", "--terminal"],
            vec!["--terminal", "--"],
            vec!["--terminal", ".", "."],
            vec!["--terminal", ""],
            vec!["--terminal", "Cargo.toml"],
            vec!["--terminal", "Cargo.toml/no-such-dir"],
        ] {
            assert!(
                Launch::parse(argv.iter().map(OsString::from)).is_err(),
                "{argv:?}"
            );
        }
    }

    #[test]
    fn explicit_launch_modes_do_not_parse_editor_arguments_or_change_defaults() {
        let parse = |argv: &[&str]| Launch::parse(argv.iter().map(OsString::from));
        for mode in TerminalMode::PRESENTATIONS {
            let name = mode.label().to_lowercase();
            assert_eq!(parse(&["--mode", &name]).unwrap().mode, Some(mode));
            assert_eq!(
                parse(&["--no-restore", &format!("--mode={name}")]).unwrap(),
                Launch {
                    mode: Some(mode),
                    no_restore: true,
                    terminal_directory: None,
                    execute: None,
                }
            );
        }
        assert_eq!(
            parse(&["--mode", "vte"]).unwrap().mode,
            Some(TerminalMode::Shell)
        );
        assert_eq!(
            parse(&["--ide", "--", "--mode"]).unwrap(),
            Launch::default()
        );
        assert!(parse(&["--mode"]).is_err());
        assert!(parse(&["--mode=unknown"]).is_err());
        assert!(parse(&["--mode", "chat", "--mode", "block"]).is_err());
        assert!(parse(&["--mode", "chat", "--ide"]).is_err());
    }
}
