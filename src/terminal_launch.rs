//! One-window terminal launch options. Vim and the embedded workspace host
//! own their own command lines and must never pass child flags through here.
use crate::config::TerminalMode;
use std::ffi::OsString;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Launch {
    pub mode: Option<TerminalMode>,
    pub no_restore: bool,
}

impl Launch {
    pub fn current() -> Self {
        Self::parse(std::env::args_os().skip(1)).unwrap_or_else(|message| {
            eprintln!("{}: {message}", env!("CARGO_PKG_NAME"));
            std::process::exit(2);
        })
    }

    fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, &'static str> {
        let mut args = args.into_iter();
        let mut launch = Self::default();
        const USAGE: &str = "Use --mode shell|block|unified|chat and/or --no-restore";
        while let Some(arg) = args.next() {
            if arg == "--no-restore" {
                launch.no_restore = true;
                continue;
            }
            let value = if arg == "--mode" {
                args.next().ok_or(USAGE)?
            } else if let Some(name) = arg.to_str().and_then(|s| s.strip_prefix("--mode=")) {
                OsString::from(name)
            } else if launch == Self::default() {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    no_restore: true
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
