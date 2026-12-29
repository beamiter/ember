use anyhow::{anyhow, Result};
use std::ffi::CString;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};

static AUTO_VIM_GUI: AtomicBool = AtomicBool::new(true);

/// Child-only shell integration; no global environment or shell files change.
pub fn set_auto_vim_gui(enabled: bool) {
    AUTO_VIM_GUI.store(enabled, Ordering::Relaxed);
}

/// The descriptor-pinning capability now lives in
/// [`jterm_core::agent_task::pinned_dir`], which is where the agent-task
/// runtime that needs it moved. This crate keeps the name it always used.
///
/// The only change is the error type: core returns `String` so the module
/// carries no error-library dependency, and every consumer here already
/// stringified these messages into its own domain error.
pub(crate) use jterm_core::agent_task::pinned_dir::PinnedDirectory;

pub use jterm_core::session_actor::{ReadOutcome, WriteOutcome};

/// Only a local interactive shell owns the OSC 2 / XTWINOPS title stack.
/// Remove stale capabilities inherited from a parent terminal before exec,
/// including for an IDE bridge, a remote wrapper or an explicit command.
#[cfg(unix)]
fn jvide_environment(
    mut block: Vec<CString>,
    local_shell: bool,
    background: Option<jterm_engine::colors::Rgb>,
) -> Vec<CString> {
    use jterm_engine::colors::{ColorState, TerminalDefaultColors};

    block.retain(|entry| {
        !entry.as_bytes().starts_with(b"JTERM_JVIDE_TUI=")
            && !entry.as_bytes().starts_with(b"JTERM_JVIDE_BACKGROUND=")
    });
    if local_shell {
        block.push(c"JTERM_JVIDE_TUI=title-v1".to_owned());
        if let Some(background) = background {
            // Match the terminal's CSI ? 996 n response at shell startup.
            let colors = ColorState::new(TerminalDefaultColors {
                background,
                ..Default::default()
            });
            let hint = if colors.color_scheme_report() == 2 {
                c"JTERM_JVIDE_BACKGROUND=light"
            } else {
                c"JTERM_JVIDE_BACKGROUND=dark"
            };
            block.push(hint.to_owned());
        }
    }
    block
}

#[cfg(unix)]
// A fresh local PTY is outside the launching editor or multiplexer.
// Match the exact names removed by JVide's new-window launcher, keeping
// SSH sessions, per-child overrides and similarly named settings intact.
fn detach_parent<T>(block: &mut Vec<T>, extra: &[(&str, &str)], bytes: impl Fn(&T) -> &[u8]) {
    const SSH: &[&[u8]] = &[b"SSH_CLIENT=", b"SSH_TTY=", b"SSH_CONNECTION="];
    if block.iter().any(|entry| {
        let value = bytes(entry);
        SSH.iter()
            .any(|&prefix| value.starts_with(prefix) && value.len() > prefix.len())
    }) {
        return;
    }
    block.retain(|entry| {
        let key = bytes(entry)
            .split(|b| *b == b'=')
            .next()
            .unwrap_or_default();
        !matches!(
            key,
            b"VIM_TERMINAL"
                | b"VIM_SERVERNAME"
                | b"NVIM"
                | b"TMUX"
                | b"TMUX_PANE"
                | b"STY"
                | b"ZELLIJ"
                | b"ZELLIJ_SESSION_NAME"
        ) || extra.iter().any(|(name, _)| name.as_bytes() == key)
    });
}

#[cfg(unix)]
mod unix_pty {
    use super::*;
    use jterm_core::native_pty_launch::{
        launch_pty, PtyLaunch, PtyLaunchError, StartupError, StartupStage, WorkingDirectory,
    };
    use jterm_core::pty_io::{resize_master_with_pixels, write_native_master, PtyWriteAttempt};
    use std::ffi::OsStr;
    use std::os::fd::{AsFd, AsRawFd, OwnedFd};
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// 子进程生命周期状态机。TerminationStarted 之后,分离的升级回收线程
    /// 独占该 pid,is_alive/waitpid 等路径绝不能再对它发信号或 wait。
    use jterm_core::process::{NativeChildPhase as ChildLifecycle, NativePtyChild};

    /// Retry an interrupted syscall while preserving every other error for
    /// the caller to classify. In particular, waitpid errors other than
    /// ECHILD must not be mistaken for a successfully reaped child.
    #[cfg(test)]
    pub(super) fn retry_on_eintr<T>(
        mut operation: impl FnMut() -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        loop {
            match operation() {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }

    /// Shell candidates are looked up through `jterm_core::host`, which now
    /// imposes what ember's local copy used to: the execute bit, a regular
    /// file, an absolute result, and an injectable `PATH` (launchers like wofi
    /// strip it, so the process environment cannot be the only source).
    fn find_executable_in_path_with(exe_name: &str, path_var: Option<&OsStr>) -> Option<String> {
        jterm_core::host::find_executable_in(exe_name, path_var)
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// A `jsh` on PATH need not be the interactive shell ember prefers: the
    /// name can be taken by an unrelated binary, or be a symlink pointing
    /// somewhere else entirely. Launching such a program makes the child reject
    /// `--session` and exit immediately (ssh, for one, exits 255), which used to
    /// close the only tab and take the whole window down with it. Accept the
    /// candidate only when it really resolves to a `jsh` program.
    ///
    /// The shell was called `rsh` until 0.3; that name was an alternatives
    /// symlink to the BSD remote shell on Debian-family systems, which is how
    /// this guard came about. The rename removed that particular collision, but
    /// resolving the candidate is still the only way to know what we exec.
    pub(super) fn is_interactive_jsh(path: &Path) -> bool {
        let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let Some(name) = resolved.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        // Version-suffixed builds (jsh-0.3.0) stay eligible; anything the name
        // resolves to under another basename does not.
        name == "jsh" || name.starts_with("jsh-") || name.starts_with("jsh.")
    }

    pub(super) fn choose_shell_with_path(
        configured_shell: Option<&str>,
        path_var: Option<&OsStr>,
        sh_fallback: &Path,
    ) -> Result<String> {
        // Priority 1: explicit config / env var (needed when PATH is stripped by launchers like wofi)
        if let Some(path) = configured_shell {
            // A bare name is a PATH lookup, never an implicit `./name`.
            // Otherwise opening a project directory containing a malicious
            // executable named "bash" could hijack `shell = "bash"`. That rule
            // now lives in `host::resolve_configured_program`, which keeps it
            // verbatim (`file_name() == token` selects the PATH branch) and adds
            // the absolutization the exec path needs.
            if let Some(resolved) = jterm_core::host::resolve_configured_program(path, path_var) {
                return Ok(resolved.to_string_lossy().into_owned());
            }
            eprintln!(
                "[PTY] Configured shell '{}' is not executable, falling back",
                path
            );
        }

        // Priority 2: jsh (preferred shell with advanced features)
        if let Some(jsh_path) = find_executable_in_path_with("jsh", path_var) {
            if is_interactive_jsh(Path::new(&jsh_path)) {
                return Ok(jsh_path);
            }
            eprintln!(
                "[PTY] Ignoring '{}': it resolves to another program, not the jsh shell",
                jsh_path
            );
        }

        // Priority 3: bash (fallback)
        if let Some(bash_path) = find_executable_in_path_with("bash", path_var) {
            return Ok(bash_path);
        }

        // Priority 4: sh (last resort). execve does not search PATH, so never
        // return a bare "sh" token here.
        if let Some(sh_path) = find_executable_in_path_with("sh", path_var) {
            return Ok(sh_path);
        }
        // The fallback is a path, not a name: `resolve_configured_program` takes
        // its directory branch and only checks that it is executable.
        if let Some(sh_path) = sh_fallback
            .to_str()
            .and_then(|token| jterm_core::host::resolve_configured_program(token, None))
        {
            return Ok(sh_path.to_string_lossy().into_owned());
        }

        Err(anyhow!(
            "No executable shell found (tried configured shell, jsh, bash, PATH sh, and {})",
            sh_fallback.display()
        ))
    }

    pub(super) fn choose_shell(configured_shell: Option<&str>) -> Result<String> {
        let path_var = std::env::var_os("PATH");
        choose_shell_with_path(configured_shell, path_var.as_deref(), Path::new("/bin/sh"))
    }

    /// Resolve the shell captured by the source Ember pane and return an
    /// explicit argv for a single user-approved validation command.
    ///
    /// Validation runs in a fresh process inside the task worktree.  Passing
    /// the command as one argv element (rather than interpolating it into a
    /// wrapper script) preserves its exact shell syntax and avoids a second
    /// quoting language. Command mode deliberately is not login mode: a login
    /// profile may change directory after the PTY has entered the validated
    /// worktree, causing the command to run against unrelated files. Supported
    /// shells also receive their no-rc flag; unknown shell families fail
    /// closed because their non-interactive startup contract is not known.
    pub(super) fn validation_command_argv(
        source_shell: Option<&str>,
        command: &str,
    ) -> Result<Vec<String>> {
        let source_shell = source_shell
            .filter(|shell| !shell.is_empty())
            .ok_or_else(|| anyhow!("Validation source shell identity is missing"))?;
        let shell = jterm_core::host::resolve_configured_program(source_shell, None)
            .ok_or_else(|| {
                anyhow!("Validation source shell is no longer executable: {source_shell}")
            })?
            .to_string_lossy()
            .into_owned();
        if is_interactive_jsh(Path::new(&shell)) {
            return Ok(vec![
                shell,
                "--norc".to_string(),
                "-c".to_string(),
                command.to_string(),
            ]);
        }
        let resolved = std::fs::canonicalize(&shell).unwrap_or_else(|_| Path::new(&shell).into());
        let family = resolved
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mut argv = vec![shell];
        match family.as_str() {
            "bash" => argv.extend(["--noprofile".to_string(), "--norc".to_string()]),
            "zsh" => argv.push("-f".to_string()),
            "fish" => argv.push("--no-config".to_string()),
            "sh" | "dash" | "ksh" | "ksh93" | "mksh" => {}
            _ => {
                return Err(anyhow!(
                    "Unsupported source shell for isolated validation: {}",
                    resolved.display()
                ));
            }
        }
        argv.extend(["-c".to_string(), command.to_string()]);
        Ok(argv)
    }

    pub(super) fn validation_command_environment() -> [(&'static str, &'static str); 3] {
        [
            ("BASH_ENV", "/dev/null"),
            ("ENV", "/dev/null"),
            ("ZDOTDIR", "/dev/null"),
        ]
    }

    /// ember's child-environment policy.
    ///
    /// `less_default = "FR"` is deliberate and predates the shared module: no
    /// `-X`, so `git`/`man` still get the alternate screen, and `F` quits on a
    /// page that fits. `color_defaults` stays off because ember has never
    /// shipped an `LS_COLORS`, and the locale repair stays on: the GPU renderer
    /// draws UTF-8 either way, but a `C`-locale child emits mojibake into it.
    pub(super) fn child_environment() -> jterm_core::child_env::ChildEnv<'static> {
        jterm_core::child_env::ChildEnv {
            // Spelled out rather than taken from `identity`, which reports the
            // *core* crate's version until `main` initializes it: the version a
            // child reads has to be this binary's whatever the startup order is.
            app_version: env!("CARGO_PKG_VERSION"),
            less_default: Some("FR"),
            color_defaults: false,
            normalize_locale: true,
            ..jterm_core::child_env::ChildEnv::from_identity()
        }
    }

    pub struct Pty {
        master: OwnedFd,
        child: NativePtyChild,
        session: companion_host::pty_session::PtySession,
    }

    impl Pty {
        #[allow(dead_code)]
        pub fn new_with_cwd(
            cols: usize,
            rows: usize,
            cwd: Option<&str>,
            session_id: Option<&str>,
            configured_shell: Option<&str>,
            command_argv: Option<&[String]>,
        ) -> Result<Self> {
            Self::new_with_pinned_cwd(
                cols,
                rows,
                cwd,
                session_id,
                configured_shell,
                command_argv,
                None,
                None,
            )
        }

        #[allow(clippy::too_many_arguments)]
        pub(crate) fn new_with_pinned_cwd(
            cols: usize,
            rows: usize,
            cwd: Option<&str>,
            session_id: Option<&str>,
            configured_shell: Option<&str>,
            command_argv: Option<&[String]>,
            pinned_cwd: Option<PinnedDirectory>,
            background: Option<jterm_engine::colors::Rgb>,
        ) -> Result<Self> {
            // A configured CLI is an application, not a login shell. Preserve
            // its executable argv[0] and apply the same inline renderer defaults
            // used by direct task/resume launches. Real shells keep their
            // existing discovery, login flags and integration path.
            let configured_agent = command_argv
                .is_none()
                .then(|| {
                    configured_shell
                        .filter(|program| {
                            Path::new(program).file_name().is_some_and(|name| {
                                name == "codex" || name == "codex.js" || name == "claude"
                            })
                        })
                        .map(|program| vec![program.to_owned()])
                })
                .flatten();
            let inline_command = command_argv
                .or(configured_agent.as_deref())
                .map(crate::agent_cli::inline_argv);
            let command_argv = inline_command.as_deref();
            // A preferences reload must not switch routes halfway between
            // preparing the jsh bootstrap and building this child's envp.
            let local_shell = command_argv.is_none() && pinned_cwd.is_none();
            let auto_gui = local_shell && AUTO_VIM_GUI.load(Ordering::Relaxed);
            {
                // Before opening file descriptors, complete every fallible
                // allocation, PATH lookup and CString conversion. This both
                // keeps the post-fork child async-signal-safe and avoids
                // leaking a PTY pair if preparation returns an error.
                // 原因:在多线程进程中 fork 后,子进程直到 execve 之间只能调用
                // 异步信号安全的函数。malloc/CString/format!/Vec/setenv/std::env/std::fs
                // 都不安全 —— 若 fork 时另一线程恰好持有 malloc 锁,子进程会永久死锁。
                // 因此这里预先构建 argv、envp、cwd 的 C 字符串,子进程分支只做 syscall。

                // 一次性辅助进程(例如 jsh 安装脚本)按原样 exec 给定 argv:
                // 不做登录 shell 包装,也不注入 --session。
                let command_cstrings: Option<(CString, Vec<CString>)> = match command_argv {
                    Some(argv) => {
                        let program = argv
                            .first()
                            .ok_or_else(|| anyhow!("Command argv must not be empty"))?;
                        // Resolve with `execvp` semantics *before* the fork: the
                        // child can only call `execve`, and a helper that is not
                        // installed has to fail here, where the caller can show
                        // it, instead of as a pane that exits 127 silently.
                        let program_path = jterm_core::host::resolve_executable(
                            program,
                            std::env::var_os("PATH").as_deref(),
                            cwd,
                        )
                        .map_err(|error| {
                            anyhow!("Command program '{program}' is not executable: {error}")
                        })?
                        .to_string_lossy()
                        .into_owned();
                        let mut args = Vec::with_capacity(argv.len());
                        for arg in argv {
                            args.push(
                                CString::new(arg.as_str())
                                    .map_err(|_| anyhow!("Invalid command argument"))?,
                            );
                        }
                        Some((
                            CString::new(program_path)
                                .map_err(|_| anyhow!("Invalid command path"))?,
                            args,
                        ))
                    }
                    None => None,
                };

                let mut interactive = false;
                let (exec_cstr, argv_cstrings): (CString, Vec<CString>) = if let Some(command) =
                    command_cstrings
                {
                    command
                } else {
                    // Shell discovery is irrelevant for explicit command
                    // sessions. Keeping it entirely inside this branch
                    // means a broken interactive `shell =` setting cannot
                    // prevent a valid Agent/helper executable from starting.
                    let shell_path = choose_shell(configured_shell)?;
                    interactive = local_shell
                        && jterm_core::vim9::shell_argv_eligible(std::slice::from_ref(&shell_path));
                    let shell_cstr = CString::new(shell_path.clone())
                        .map_err(|_| anyhow!("Invalid shell path: {}", shell_path))?;
                    let shell_name = Path::new(&shell_path)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("sh")
                        .to_string();
                    let bash_path = if shell_name == "jsh" {
                        // `find_executable_in_path` is exec-bit-checked and
                        // returns an absolute path.
                        jterm_core::host::find_executable_in_path("bash")
                            .map(|path| path.to_string_lossy().into_owned())
                    } else {
                        None
                    };

                    if let Some(bash_path) = bash_path {
                        let args = if auto_gui {
                            let mut args = vec![
                                CString::new("bash").unwrap(),
                                CString::new("-ic").unwrap(),
                                CString::new(jterm_core::vim9::VIM9_SHELL_EXEC).unwrap(),
                                CString::new(shell_path.as_str())
                                    .map_err(|_| anyhow!("Invalid wrapped shell path"))?,
                            ];
                            if let Some(sid) = session_id {
                                args.push(CString::new("--session").unwrap());
                                args.push(
                                    CString::new(sid).map_err(|_| anyhow!("Invalid session ID"))?,
                                );
                            }
                            args
                        } else {
                            let exec_cmd = jterm_core::process::build_jsh_exec_command(
                                &shell_path,
                                session_id,
                            );
                            vec![
                                CString::new("bash").unwrap(),
                                CString::new("-ic").unwrap(),
                                CString::new(exec_cmd)
                                    .map_err(|_| anyhow!("Invalid wrapped shell command"))?,
                            ]
                        };
                        (
                            CString::new(bash_path).map_err(|_| anyhow!("Invalid bash path"))?,
                            args,
                        )
                    } else {
                        // argv[0] prefixed with '-' requests login-shell
                        // behavior for ordinary interactive sessions.
                        let mut argv = vec![CString::new(format!("-{shell_name}"))
                            .map_err(|_| anyhow!("Invalid shell name"))?];
                        if shell_name == "bash" {
                            argv.push(CString::new("-l").unwrap());
                        }
                        if shell_name == "jsh" {
                            if let Some(sid) = session_id.and_then(|value| CString::new(value).ok())
                            {
                                argv.push(CString::new("--session").unwrap());
                                argv.push(sid);
                            }
                        }
                        (shell_cstr, argv)
                    }
                };

                // 工作目录的 C 字符串(若指定)
                let cwd_cstr = cwd.map(CString::new).transpose().map_err(|error| {
                    PtyLaunchError::PrepareWorkingDirectory(std::io::Error::from(error))
                })?;
                let cwd_directory = match (cwd, pinned_cwd) {
                    (Some(_), directory @ Some(_)) => directory,
                    (None, Some(_)) => {
                        return Err(anyhow!(
                            "pinned working directory requires an explicit display path"
                        ));
                    }
                    (Some(_), None) | (None, None) => None,
                };

                // 构建子进程环境:继承父进程环境,覆盖终端相关变量(避免在子进程调用
                // 非异步信号安全的 setenv)。直接把构建好的 envp 传给 execve。
                // 策略与变量集合由 jterm_core::child_env 持有,四个终端共用;这里
                // 只声明 ember 的选择 —— LESS=FR、UTF-8 locale 修正、不接管 ls 颜色。
                let shell_vim = if auto_gui {
                    std::env::current_exe()
                        .and_then(|exe| jterm_core::vim9::Vim9ShellIntegration::prepare(&exe))
                        .inspect_err(|error| {
                            eprintln!("[Vim9] Automatic GUI entry unavailable: {error}");
                        })
                        .ok()
                } else {
                    None
                };
                let mut command_environment: Vec<(String, String)> = if cwd_directory.is_some() {
                    validation_command_environment()
                        .into_iter()
                        .map(|(key, value)| (key.into(), value.into()))
                        .collect()
                } else {
                    Vec::new()
                };
                if let Some(integration) = shell_vim {
                    command_environment.extend(integration.env());
                } else if local_shell && !auto_gui {
                    // A nested terminal may inherit its parent's shim and
                    // Bash function. Its own disabled setting still wins.
                    command_environment.push(("JTERM_VIM9_AUTO_GUI".into(), "0".into()));
                }
                // Codex checks TERM_PROGRAM to select the Kitty graphics
                // protocol. TERM still selects the xterm-256color entry.
                let extra_environment: Vec<_> = [("TERM_PROGRAM", "ember-kitty")]
                    .into_iter()
                    .chain(
                        command_environment
                            .iter()
                            .map(|(key, value)| (key.as_str(), value.as_str())),
                    )
                    .collect();
                let env_cstrings =
                    jterm_core::child_env::envp(&child_environment(), &extra_environment)
                        .map(crate::agent_cli::environment)
                        .map(|mut block| {
                            if interactive {
                                detach_parent(&mut block, &extra_environment, |entry| {
                                    entry.as_bytes()
                                });
                            }
                            jvide_environment(block, local_shell, background)
                        })
                        .map_err(|error| anyhow!("Invalid child environment: {error}"))?;
                let directory = match cwd_directory.as_ref() {
                    Some(directory) => WorkingDirectory::Descriptor(directory.as_fd()),
                    None => cwd_cstr
                        .as_deref()
                        .map_or(WorkingDirectory::Inherit, WorkingDirectory::Path),
                };
                launch_pty(PtyLaunch {
                    executable: &exec_cstr,
                    argv: &argv_cstrings,
                    environment: &env_cstrings,
                    directory,
                    rows: rows as u16,
                    columns: cols as u16,
                    parent_death_signal: true,
                })
                .map_err(|error| {
                    let context = match &error {
                        PtyLaunchError::Start(StartupError::Child {
                            stage: StartupStage::WorkingDirectory,
                            ..
                        }) => Some("Failed to enter saved working directory"),
                        PtyLaunchError::Start(StartupError::Child {
                            stage: StartupStage::Exec,
                            ..
                        }) => Some("Failed to execute shell"),
                        _ => None,
                    };
                    let error = anyhow::Error::new(error);
                    match context {
                        Some(message) => error.context(message),
                        None => error,
                    }
                })?
                .adopt(|master, child_pid| {
                    Ok(Self {
                        master,
                        child: NativePtyChild::new(child_pid)?,
                        session: companion_host::pty_session::PtySession::capture(child_pid),
                    })
                })
                .map_err(PtyLaunchError::ExecConfirmed)
                .map_err(Into::into)
            }
        }

        pub fn get_child_pid(&self) -> i32 {
            self.child.pid()
        }

        pub fn session_activity(&self) -> companion_host::pty_session::Activity {
            self.session.activity()
        }

        pub fn master_fd(&self) -> RawFd {
            self.master.as_raw_fd()
        }

        /// 单次非阻塞写入。返回写入的字节数(可能 partial),或 WouldBlock 表示缓冲区满。
        pub fn write(&mut self, data: &[u8]) -> Result<WriteOutcome> {
            write_native_master(self.master.as_fd(), data, PtyWriteAttempt::run)
                .map_err(|error| anyhow!("Failed to write to PTY: {error}"))
        }

        pub fn read(&mut self, buf: &mut [u8]) -> Result<ReadOutcome> {
            use std::os::fd::AsFd;
            jterm_core::pty_reader::read_master(self.as_fd(), buf)
                .map_err(|error| anyhow!("Failed to read from PTY: {error}"))
        }

        pub fn resize(&mut self, cols: usize, rows: usize) -> Result<()> {
            self.resize_with_pixels(cols, rows, (0, 0))
        }

        pub fn resize_with_pixels(
            &mut self,
            cols: usize,
            rows: usize,
            pixels: (u16, u16),
        ) -> Result<()> {
            resize_master_with_pixels(self.master.as_fd(), cols as u16, rows as u16, pixels)
                .map_err(|error| anyhow!("Failed to resize PTY: {error}"))
        }

        #[cfg(test)]
        fn child_exit_observed(&self, nonblocking: bool) -> std::io::Result<bool> {
            if self.child.cached_code().is_some() {
                return Ok(true);
            }
            NativePtyChild::observe(self.child.pid(), nonblocking)
        }

        #[cfg(test)]
        fn observe_child_exit(child_pid: i32, nonblocking: bool) -> std::io::Result<bool> {
            NativePtyChild::observe(child_pid, nonblocking)
        }

        fn observe_child_exit_once(child_pid: i32, nonblocking: bool) -> std::io::Result<bool> {
            NativePtyChild::observe_once(child_pid, nonblocking)
        }

        fn finish_observed_exit(&mut self) -> std::io::Result<i32> {
            let session = &self.session;
            self.child
                .finish_observed_exit(|| session.drain_after_exit())
        }

        pub fn is_alive(&mut self) -> bool {
            let session = &self.session;
            self.child.is_alive(|| session.drain_after_exit())
        }

        pub fn signal_terminate(&mut self) {
            self.child.signal_terminate();
        }

        pub fn force_kill_and_reap(&mut self) {
            self.child.force_kill_and_reap();
        }

        pub fn try_reap(&mut self) -> Option<i32> {
            let session = &self.session;
            self.child.try_reap(|| session.drain_after_exit())
        }

        /// Poll for the direct child exit until `timeout_ms` expires. Zero makes
        /// one leader observation; a completed leader still requires a bounded
        /// session-drain pass. A timeout retains ownership of the unreaped child.
        /// Draining may signal remaining descendants while retaining the leader,
        /// and its per-pass cleanup cost is separate from the polling budget.
        /// Callers holding a shared Pty mutex should prefer `try_reap` and wait
        /// outside the lock when responsiveness to writes/resizes matters.
        pub fn wait_timeout(&mut self, timeout_ms: u64) -> Result<i32> {
            self.wait_timeout_with_finish(timeout_ms, Self::finish_observed_exit)
        }

        fn wait_timeout_with_finish(
            &mut self,
            timeout_ms: u64,
            mut finish: impl FnMut(&mut Self) -> std::io::Result<i32>,
        ) -> Result<i32> {
            if let Some(code) = self.child.cached_code() {
                return Ok(code);
            }
            if self.child.phase() != ChildLifecycle::Running {
                return Err(anyhow!("PTY child is owned by the termination reaper"));
            }

            let started = Instant::now();
            let timeout = Duration::from_millis(timeout_ms);
            loop {
                match Self::observe_child_exit_once(self.child.pid(), true) {
                    Ok(true) => match finish(self) {
                        Ok(code) => return Ok(code),
                        // Session draining is bounded and may need more than one
                        // poll under load. Keep the unreaped ownership anchor and
                        // retry within this caller's original deadline.
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(error) => return Err(anyhow!("waitpid failed: {error}")),
                    },
                    Ok(false) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                        self.child.retire_unknown();
                        return Ok(-1);
                    }
                    Err(error) => return Err(anyhow!("waitid failed: {error}")),
                }
                // Monotonic elapsed time avoids overflowing Instant for very
                // large u64 budgets. Never sleep for more than what remains.
                let remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "timed out waiting for PTY child exit",
                    )
                    .into());
                }
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
        }

        pub fn terminate(&mut self) -> Result<()> {
            let session = &self.session;
            self.child
                .terminate(Duration::from_millis(50), || session.drain_after_exit());
            Ok(())
        }
    }

    impl Drop for Pty {
        fn drop(&mut self) {
            if self.is_alive() {
                let _ = self.terminate();
            }
        }
    }

    #[cfg(test)]
    mod lifecycle_tests {
        use super::*;

        fn timed_test_child(script: &str) -> Pty {
            let argv = vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
            Pty::new_with_cwd(80, 24, Some("/"), None, None, Some(&argv))
                .expect("spawn real PTY test child")
        }

        #[test]
        fn wait_timeout_preserves_live_child_then_caches_exit() {
            let mut pty = timed_test_child("sleep 2; exit 7");
            for timeout_ms in [50, 0, 50] {
                let started = Instant::now();
                let error = pty
                    .wait_timeout(timeout_ms)
                    .expect_err("child is still alive");
                assert_eq!(
                    error.downcast_ref::<std::io::Error>().unwrap().kind(),
                    std::io::ErrorKind::TimedOut
                );
                let elapsed = started.elapsed();
                eprintln!("wait_timeout({timeout_ms}) elapsed={elapsed:?}");
                assert!(elapsed >= Duration::from_millis(timeout_ms));
                assert!(
                    elapsed < Duration::from_millis(250),
                    "wait exceeded its budget substantially"
                );
                assert_eq!(pty.child.phase(), ChildLifecycle::Running);
                assert_eq!(pty.child.cached_code(), None);
                assert!(pty.is_alive(), "timeout must not kill or reap the child");
            }
            assert_eq!(pty.wait_timeout(4000).unwrap(), 7);
            assert_eq!(pty.child.phase(), ChildLifecycle::Reaped);
            for budget in [0, 50, u64::MAX] {
                assert_eq!(pty.wait_timeout(budget).unwrap(), 7);
            }
            pty.terminate().unwrap();
            assert_eq!(pty.wait_timeout(0).unwrap(), 7);
        }

        #[test]
        fn wait_timeout_retries_incomplete_drain_without_losing_exit_status() {
            let mut pty = timed_test_child("exit 7");
            let mut attempts = 0;
            let code = pty
                .wait_timeout_with_finish(4000, |pty| {
                    attempts += 1;
                    if attempts == 1 {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "injected incomplete session drain",
                        ))
                    } else {
                        pty.finish_observed_exit()
                    }
                })
                .unwrap();
            assert!(attempts >= 2, "the transient drain must be retried");
            assert_eq!(code, 7);
            assert_eq!(pty.child.phase(), ChildLifecycle::Reaped);
            assert_eq!(pty.wait_timeout(0).unwrap(), 7);
        }

        #[test]
        fn wait_timeout_incomplete_drain_obeys_deadline_and_retains_ownership() {
            let mut pty = timed_test_child("exit 7");
            let started = Instant::now();
            while !pty.child_exit_observed(true).unwrap() {
                assert!(started.elapsed() < Duration::from_secs(4));
                std::thread::sleep(Duration::from_millis(2));
            }
            let error = pty
                .wait_timeout_with_finish(0, |_| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "injected incomplete session drain",
                    ))
                })
                .expect_err("an incomplete drain cannot publish completion");
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::TimedOut
            );
            assert_eq!(pty.child.phase(), ChildLifecycle::Running);
            assert_eq!(pty.child.cached_code(), None);
            assert!(pty.child_exit_observed(true).unwrap());
            assert_eq!(pty.wait_timeout(4000).unwrap(), 7);
        }

        #[test]
        fn wait_timeout_drains_background_session_before_caching_leader_status() {
            let mut pty = timed_test_child("sleep 30 & exit 7");
            assert_eq!(pty.wait_timeout(4000).unwrap(), 7);
            assert_eq!(pty.child.phase(), ChildLifecycle::Reaped);
            assert_eq!(pty.child.cached_code(), Some(7));
            assert_eq!(pty.wait_timeout(0).unwrap(), 7);
        }

        #[test]
        fn wait_timeout_handles_large_budget_and_missing_status() {
            let mut pty = timed_test_child("exit 7");
            assert_eq!(pty.wait_timeout(u64::MAX).unwrap(), 7);

            let mut pty = timed_test_child("exit 23");
            // Simulate a foreign consumer having already reaped the child.
            let mut status = 0;
            let result = retry_on_eintr(|| {
                let result = unsafe { libc::waitpid(pty.child.pid(), &mut status, 0) };
                if result < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(result)
                }
            })
            .unwrap();
            assert_eq!(result, pty.child.pid());
            assert_eq!(pty.wait_timeout(0).unwrap(), -1);
            assert_eq!(pty.child.phase(), ChildLifecycle::Reaped);
            assert_eq!(pty.wait_timeout(50).unwrap(), -1);
            pty.terminate().unwrap();
        }

        #[test]
        fn wait_timeout_and_terminate_preserve_detached_reaper_ownership() {
            let pty =
                std::sync::Arc::new(std::sync::Mutex::new(timed_test_child("sleep 2; exit 7")));
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let waiter = {
                let pty = pty.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut pty = pty.lock().unwrap();
                    barrier.wait();
                    let error = pty.wait_timeout(50).expect_err("live child must time out");
                    assert_eq!(
                        error.downcast_ref::<std::io::Error>().unwrap().kind(),
                        std::io::ErrorKind::TimedOut
                    );
                })
            };
            barrier.wait();
            let mut pty = pty.lock().unwrap();
            pty.terminate().unwrap();
            let pid = pty.child.pid();
            assert_eq!(pty.child.phase(), ChildLifecycle::TerminationStarted);
            for _ in 0..20 {
                assert_eq!(pty.wait_timeout(0).unwrap(), -libc::SIGTERM);
                assert_eq!(pty.try_reap(), Some(-libc::SIGTERM));
                assert!(!pty.is_alive());
                pty.terminate().unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            waiter.join().unwrap();
            // Observe without stealing status from the sole detached reaper.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                match Pty::observe_child_exit(pid, true) {
                    Err(error) if error.raw_os_error() == Some(libc::ECHILD) => break,
                    result => {
                        assert!(
                            Instant::now() < deadline,
                            "detached reaper did not finish: {result:?}"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            assert_eq!(pty.wait_timeout(0).unwrap(), -libc::SIGTERM);
            pty.terminate().unwrap();
        }
        #[test]
        fn terminate_cleans_descendants_after_leader_exits_during_grace_period() {
            let root = std::env::temp_dir().join(format!(
                "ember-pty-terminate-descendants-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir(&root).unwrap();
            let ready = root.join("ready");
            let leader_exited = root.join("leader-exited");
            let escaped = root.join("descendant-escaped");
            let argv = vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                // Non-interactive sh leaves the background job in the leader's
                // group. Synchronize after its traps are installed, then make
                // the leader exit immediately on TERM while its child ignores
                // both graceful signals. The child is deliberately bounded so
                // a failing regression cannot leave a long-running orphan.
                concat!(
                    "trap '' HUP; trap 'printf exited > \"$2\"; exit 0' TERM; ",
                    "(trap '' HUP TERM; printf ready > \"$1\"; ",
                    "sleep 0.6; printf escaped > \"$3\") & ",
                    "while :; do :; done"
                )
                .to_string(),
                "ember-terminate-descendant-test".to_string(),
                ready.to_string_lossy().into_owned(),
                leader_exited.to_string_lossy().into_owned(),
                escaped.to_string_lossy().into_owned(),
            ];
            let mut pty = Pty::new_with_cwd(80, 24, Some("/"), None, None, Some(&argv))
                .expect("spawn termination test shell");
            let deadline = Instant::now() + Duration::from_secs(2);
            while !ready.exists() {
                assert!(
                    Instant::now() < deadline,
                    "descendant did not install its traps"
                );
                std::thread::sleep(Duration::from_millis(1));
            }

            pty.terminate().expect("terminate the leader");
            pty.terminate().expect("repeated terminate is harmless");
            assert_eq!(pty.child.phase(), ChildLifecycle::TerminationStarted);
            // Do not reap here: the detached thread is the sole wait owner.
            std::thread::sleep(Duration::from_millis(850));
            let leader_handled_term = leader_exited.exists();
            let descendant_survived = escaped.exists();
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let observed = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pty.child.pid() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            let wait_error = std::io::Error::last_os_error();
            let _ = std::fs::remove_dir_all(root);
            assert_eq!(observed, -1, "detached reaper did not reap the leader");
            assert_eq!(wait_error.raw_os_error(), Some(libc::ECHILD));
            assert!(
                leader_handled_term,
                "leader did not handle TERM before SIGKILL"
            );
            assert!(
                !descendant_survived,
                "same-group descendant survived after the leader exited during termination"
            );
        }

        #[test]
        fn terminate_is_idempotent_and_does_not_block_the_caller() {
            let mut pty = Pty::new_with_cwd(80, 24, Some("/"), None, Some("/bin/sh"), None)
                .expect("start /bin/sh in a PTY");
            assert_eq!(pty.child.phase(), ChildLifecycle::Running);

            let started = Instant::now();
            pty.terminate().expect("first terminate succeeds");
            // 旧的阻塞实现会在调用方线程 sleep 50ms 再回收。
            assert!(
                started.elapsed() < Duration::from_millis(50),
                "terminate must return before the grace-period escalation"
            );
            assert_eq!(pty.child.phase(), ChildLifecycle::TerminationStarted);

            pty.terminate().expect("repeated terminate is a no-op");
            assert_eq!(pty.child.phase(), ChildLifecycle::TerminationStarted);
        }
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for Pty {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        // SAFETY: Pty owns the descriptor for its lifetime.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(self.master_fd()) }
    }
}

#[cfg(unix)]
impl jterm_core::session_actor::SessionTransport for Pty {
    fn output_event_capacity(&self) -> Option<std::num::NonZeroUsize> {
        std::num::NonZeroUsize::new(4)
    }

    fn track_reply_owners() -> bool {
        cfg!(target_os = "linux")
    }
    fn read(&mut self, buffer: &mut [u8]) -> std::result::Result<ReadOutcome, String> {
        Pty::read(self, buffer).map_err(|error| error.to_string())
    }

    fn write(&mut self, bytes: &[u8]) -> std::result::Result<WriteOutcome, String> {
        Pty::write(self, bytes).map_err(|error| error.to_string())
    }

    fn resize(&mut self, cols: usize, rows: usize) -> std::result::Result<(), String> {
        Pty::resize(self, cols, rows).map_err(|error| error.to_string())
    }

    fn resize_with_pixels(
        &mut self,
        cols: usize,
        rows: usize,
        pixels: (u16, u16),
    ) -> std::result::Result<(), String> {
        Pty::resize_with_pixels(self, cols, rows, pixels).map_err(|error| error.to_string())
    }

    fn is_alive(&mut self) -> bool {
        Pty::is_alive(self)
    }

    fn try_reap(&mut self) -> Option<i32> {
        Pty::try_reap(self)
    }

    fn wait_timeout(&mut self, timeout_ms: u64) -> std::result::Result<i32, String> {
        Pty::wait_timeout(self, timeout_ms).map_err(|error| error.to_string())
    }

    fn signal_terminate(&mut self) {
        Pty::signal_terminate(self);
    }

    fn force_kill_and_reap(&mut self) {
        Pty::force_kill_and_reap(self);
    }
}

#[cfg(windows)]
mod windows_pty {
    use super::*;

    pub struct Pty;

    impl Pty {
        pub fn new(_cols: usize, _rows: usize) -> Result<Self> {
            Err(anyhow!("PTY support not yet implemented on Windows"))
        }

        pub fn write(&mut self, _data: &[u8]) -> Result<WriteOutcome> {
            Err(anyhow!("PTY not available"))
        }

        pub fn read(&mut self, _buf: &mut [u8]) -> Result<ReadOutcome> {
            Err(anyhow!("PTY not available"))
        }

        pub fn resize(&mut self, _cols: usize, _rows: usize) -> Result<()> {
            Err(anyhow!("PTY not available"))
        }

        pub fn is_alive(&mut self) -> bool {
            false
        }

        pub fn session_activity(&self) -> companion_host::pty_session::Activity {
            companion_host::pty_session::Activity::Unknown
        }

        pub fn try_reap(&mut self) -> Option<i32> {
            None
        }

        pub fn wait_timeout(&mut self, _timeout_ms: u64) -> Result<i32> {
            Err(anyhow!("PTY not available"))
        }

        pub fn signal_terminate(&mut self) {}

        pub fn force_kill_and_reap(&mut self) {}

        pub fn terminate(&mut self) -> Result<()> {
            Err(anyhow!("PTY not available"))
        }
    }
}

#[cfg(unix)]
pub use unix_pty::Pty;

/// Build the explicit shell argv used by task validation terminals.
#[cfg(unix)]
pub(crate) fn validation_command_argv(
    configured_shell: Option<&str>,
    command: &str,
) -> Result<Vec<String>> {
    unix_pty::validation_command_argv(configured_shell, command)
}

#[cfg(unix)]
pub(crate) fn resolved_shell(configured_shell: Option<&str>) -> Result<String> {
    unix_pty::choose_shell(configured_shell)
}

#[cfg(windows)]
pub use windows_pty::Pty;

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn fresh_shell_detaches_only_inherited_pty_markers() {
        let mut block = vec![
            "TMUX=session",
            "TMUX_PANE=%1",
            "TMUX_PLUGIN=keep",
            "STY=screen",
            "VIM_TERMINAL=901",
            "VIM_SERVERNAME=parent",
            "NVIM=override",
            "NVIM_APPNAME=keep",
            "ZELLIJ=0",
            "ZELLIJ_SESSION_NAME=outer",
            "ZELLIJ_CONFIG_DIR=/config",
            "SSH_TTY=",
        ];
        let extra = [("JTERM_JVIDE_TUI", "title-v1"), ("NVIM", "override")];
        let mut remote = block.clone();
        remote.push("SSH_CONNECTION=remote");
        let before = remote.clone();
        super::detach_parent(&mut remote, &extra, |s| s.as_bytes());
        assert_eq!(remote, before);
        super::detach_parent(&mut block, &extra, |s| s.as_bytes());
        assert_eq!(
            block,
            [
                "TMUX_PLUGIN=keep",
                "NVIM=override",
                "NVIM_APPNAME=keep",
                "ZELLIJ_CONFIG_DIR=/config",
                "SSH_TTY="
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn jvide_hints_belong_to_each_local_shell_and_follow_the_terminal_palette() {
        let base = vec![
            c"TERM_PROGRAM=ember-kitty".to_owned(),
            c"JTERM_VIM9_AUTO_GUI=0".to_owned(),
            c"JTERM_JVIDE_TUI_EXTRA=keep".to_owned(),
            c"JTERM_JVIDE_BACKGROUND_EXTRA=keep".to_owned(),
        ];
        let mut local = base.clone();
        local.push(c"JTERM_JVIDE_TUI=title-v1".to_owned());
        let mut inherited = local.clone();
        inherited.push(c"JTERM_JVIDE_TUI=old".to_owned());
        inherited.push(c"JTERM_JVIDE_BACKGROUND=stale".to_owned());
        assert_eq!(
            super::jvide_environment(inherited.clone(), true, None),
            local
        );
        for (rgb, expected) in [
            ((127, 127, 127), c"JTERM_JVIDE_BACKGROUND=dark"),
            ((128, 128, 128), c"JTERM_JVIDE_BACKGROUND=light"),
            ((0, 255, 0), c"JTERM_JVIDE_BACKGROUND=light"),
            ((255, 0, 255), c"JTERM_JVIDE_BACKGROUND=dark"),
        ] {
            let mut expected_block = local.clone();
            expected_block.push(expected.to_owned());
            assert_eq!(
                super::jvide_environment(inherited.clone(), true, Some(rgb)),
                expected_block
            );
        }
        assert_eq!(
            super::jvide_environment(inherited, false, Some((0, 0, 0))),
            base
        );
    }

    #[cfg(unix)]
    #[test]
    fn jvide_capability_reaches_the_login_shell_but_not_an_explicit_command() {
        use jterm_core::session_actor::SessionTransport;
        use std::os::unix::fs::PermissionsExt;

        // Launch the same executable through both real PTY paths. A shebang
        // avoids sourcing user profiles or relying on a particular login shell.
        let root = ShellTestDir::new("jvide");
        let program = root.0.join("sh");
        std::fs::write(
            &program,
            r#"#!/bin/sh
test "$TERM_PROGRAM" = "ember-kitty" && test "${JTERM_JVIDE_TUI-unset}" = "${1-title-v1}" &&
    test "${JTERM_JVIDE_BACKGROUND-unset}" = "${1-light}"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = program.to_str().unwrap();
        let argv = [path.to_owned(), "unset".to_owned()];
        for command in [None, Some(argv.as_slice())] {
            let mut child = super::Pty::new_with_pinned_cwd(
                80,
                24,
                Some("/"),
                None,
                Some(path),
                command,
                None,
                Some((240, 240, 240)),
            )
            .unwrap();
            assert_eq!(
                SessionTransport::wait_timeout(&mut child, 5000).unwrap(),
                0,
                "{command:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn measured_native_resize_changes_pixels_for_the_existing_grid() {
        use super::Pty;

        let argv = [
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            "read -r line".to_owned(),
        ];
        let mut pty = Pty::new_with_cwd(80, 24, None, None, None, Some(&argv)).unwrap();
        let read_size = |pty: &Pty| {
            let mut size = libc::winsize {
                ws_row: 0,
                ws_col: 0,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // The live PTY owns the descriptor for this read.
            assert_eq!(
                unsafe { libc::ioctl(pty.master_fd(), libc::TIOCGWINSZ, &mut size) },
                0,
            );
            (size.ws_col, size.ws_row, size.ws_xpixel, size.ws_ypixel)
        };

        assert_eq!(read_size(&pty), (80, 24, 0, 0));
        pty.resize_with_pixels(80, 24, (674, 403)).unwrap();
        assert_eq!(read_size(&pty), (80, 24, 674, 403));
        pty.resize_with_pixels(80, 24, (1348, 806)).unwrap();
        assert_eq!(read_size(&pty), (80, 24, 1348, 806));
        pty.resize(80, 24).unwrap();
        assert_eq!(read_size(&pty), (80, 24, 0, 0));
    }

    #[cfg(unix)]
    use std::sync::atomic::{AtomicU64, Ordering};

    #[cfg(unix)]
    static NEXT_SHELL_TEST: AtomicU64 = AtomicU64::new(0);

    #[cfg(unix)]
    struct ShellTestDir(std::path::PathBuf);

    #[cfg(unix)]
    impl ShellTestDir {
        fn new(label: &str) -> Self {
            let id = NEXT_SHELL_TEST.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ember-shell-test-{label}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn executable(&self, name: &str) -> std::path::PathBuf {
            use std::os::unix::fs::PermissionsExt;

            let path = self.0.join(name);
            std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            path
        }

        fn search_path(&self) -> std::ffi::OsString {
            std::env::join_paths([&self.0]).unwrap()
        }
    }

    #[cfg(unix)]
    impl Drop for ShellTestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[test]
    fn retry_on_eintr_retries_only_interrupted_errors() {
        let mut attempts = 0;
        let result = super::unix_pty::retry_on_eintr(|| {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::from_raw_os_error(libc::EINTR))
            } else {
                Ok(42)
            }
        });
        assert_eq!(result.unwrap(), 42);
        assert_eq!(attempts, 3);

        let mut attempts = 0;
        let error = super::unix_pty::retry_on_eintr::<()>(|| {
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(libc::ECHILD))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
        assert_eq!(attempts, 1);
    }

    #[cfg(unix)]
    #[test]
    fn pinned_descendant_rejects_symlinked_ancestors_and_parent_components() {
        use std::os::unix::fs::symlink;

        let root = ShellTestDir::new("pinned-beneath");
        let outside = ShellTestDir::new("pinned-outside");
        std::fs::create_dir_all(root.0.join("safe/nested")).unwrap();
        std::fs::create_dir_all(outside.0.join("nested")).unwrap();
        symlink(&outside.0, root.0.join("safe/redirect")).unwrap();

        let pinned = super::PinnedDirectory::open(&root.0).unwrap();
        let cloned_root = pinned.open_beneath(std::path::Path::new(".")).unwrap();
        assert_eq!(
            std::fs::canonicalize(cloned_root.proc_path()).unwrap(),
            std::fs::canonicalize(&root.0).unwrap()
        );
        let nested = pinned.open_beneath(std::path::Path::new("safe/nested"));
        assert!(nested.is_ok(), "ordinary descendants remain available");
        assert!(pinned
            .open_beneath(std::path::Path::new("safe/redirect/nested"))
            .is_err());
        assert!(pinned
            .open_beneath(std::path::Path::new("../pinned-outside"))
            .is_err());
        assert!(pinned.open_beneath(&outside.0).is_err());

        let moved = root.0.with_extension("moved");
        std::fs::rename(&root.0, &moved).unwrap();
        assert_eq!(
            std::fs::canonicalize(pinned.proc_path()).unwrap(),
            std::fs::canonicalize(&moved).unwrap(),
            "the descriptor remains anchored to the original inode after rename"
        );
        std::fs::rename(&moved, &root.0).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn configured_bare_shell_name_is_resolved_through_path() {
        let root = ShellTestDir::new("configured");
        let executable = root.executable("custom-shell");
        let search_path = root.search_path();

        let selected = super::unix_pty::choose_shell_with_path(
            Some("custom-shell"),
            Some(&search_path),
            &root.0.join("missing-sh"),
        )
        .unwrap();

        assert_eq!(std::path::Path::new(&selected), executable);
        assert!(std::path::Path::new(&selected).is_absolute());
    }

    #[cfg(unix)]
    #[test]
    fn validation_argv_keeps_command_as_one_argument() {
        let root = ShellTestDir::new("validation-argv");
        let shell = root.executable("bash");
        let command = "printf '%s' \"$HOME && literal\"";

        let argv = super::unix_pty::validation_command_argv(shell.to_str(), command).unwrap();

        assert_eq!(
            argv,
            vec![
                shell.to_string_lossy(),
                "--noprofile".into(),
                "--norc".into(),
                "-c".into(),
                command.into()
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn validation_argv_does_not_load_a_login_profile_that_changes_cwd() {
        let root = ShellTestDir::new("validation-login-cwd");
        let home = root.0.join("home");
        let expected_cwd = root.0.join("worktree");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&expected_cwd).unwrap();
        std::fs::write(home.join(".bash_profile"), b"cd /\n").unwrap();
        let argv = super::unix_pty::validation_command_argv(Some("/bin/bash"), "pwd").unwrap();

        let output = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&expected_cwd)
            .env("HOME", &home)
            .env_remove("BASH_ENV")
            .output()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(
            std::path::Path::new(String::from_utf8(output.stdout).unwrap().trim()),
            expected_cwd
        );
    }

    #[cfg(unix)]
    #[test]
    fn explicit_command_scrubs_noninteractive_shell_startup_hooks() {
        let root = ShellTestDir::new("validation-startup-hook-cwd");
        let expected_cwd = root.0.join("worktree");
        let outside = root.0.join("outside");
        let bash_env = root.0.join("bash-env");
        std::fs::create_dir(&expected_cwd).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(&bash_env, format!("cd {}\n", outside.display())).unwrap();
        let escaped = std::process::Command::new("/bin/bash")
            .args(["-c", "pwd"])
            .current_dir(&expected_cwd)
            .env("BASH_ENV", &bash_env)
            .output()
            .unwrap();
        assert_eq!(
            std::path::Path::new(String::from_utf8(escaped.stdout).unwrap().trim()),
            outside
        );

        let validation_environment = super::unix_pty::validation_command_environment();
        assert!(validation_environment.contains(&("BASH_ENV", "/dev/null")));
        let mut safe = std::process::Command::new("/bin/bash");
        safe.args(["-c", "pwd"]).current_dir(&expected_cwd);
        for (name, value) in validation_environment {
            safe.env(name, value);
        }
        let safe = safe.output().unwrap();
        assert!(safe.status.success());
        assert_eq!(
            std::path::Path::new(String::from_utf8(safe.stdout).unwrap().trim()),
            expected_cwd
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_validation_cwd_cannot_be_redirected_by_path_replacement() {
        let root = ShellTestDir::new("validation-pinned-cwd");
        let original_path = root.0.join("worktree");
        let moved_path = root.0.join("worktree-moved");
        std::fs::create_dir(&original_path).unwrap();
        let pinned = super::PinnedDirectory::open(&original_path).unwrap();
        std::fs::rename(&original_path, &moved_path).unwrap();
        std::fs::create_dir(&original_path).unwrap();
        let argv = vec!["/bin/pwd".to_string()];

        let mut pty = super::Pty::new_with_pinned_cwd(
            80,
            24,
            original_path.to_str(),
            None,
            None,
            Some(&argv),
            Some(pinned),
            None,
        )
        .unwrap();
        let mut seen = String::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut buf = [0u8; 1024];
        while std::time::Instant::now() < deadline
            && !seen.contains(moved_path.to_string_lossy().as_ref())
        {
            match pty.read(&mut buf) {
                Ok(super::ReadOutcome::Data(n)) => {
                    seen.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                Ok(super::ReadOutcome::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(_) | Err(_) => break,
            }
        }

        let reported = seen.trim().trim_end_matches('\r');
        assert_eq!(
            std::path::Path::new(reported),
            moved_path,
            "child did not enter the pinned directory: {seen:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn validation_argv_uses_jsh_command_contract() {
        let root = ShellTestDir::new("validation-jsh");
        let shell = root.executable("jsh");

        let argv = super::unix_pty::validation_command_argv(shell.to_str(), "cargo test").unwrap();

        assert_eq!(argv[0], shell.to_string_lossy());
        assert_eq!(&argv[1..], ["--norc", "-c", "cargo test"]);
    }

    #[cfg(unix)]
    #[test]
    fn validation_argv_recognizes_a_configured_symlink_to_jsh() {
        let root = ShellTestDir::new("validation-jsh-symlink");
        let jsh = root.executable("jsh-0.4.0");
        let configured = root.0.join("team-shell");
        std::os::unix::fs::symlink(jsh, &configured).unwrap();

        let argv =
            super::unix_pty::validation_command_argv(configured.to_str(), "cargo test").unwrap();

        assert_eq!(&argv[1..], ["--norc", "-c", "cargo test"]);
    }

    #[cfg(unix)]
    #[test]
    fn validation_argv_disables_supported_shell_rc_files_and_rejects_unknown_families() {
        let root = ShellTestDir::new("validation-shell-families");
        let zsh = root.executable("zsh");
        let fish = root.executable("fish");
        let custom = root.executable("custom-shell");

        assert_eq!(
            &super::unix_pty::validation_command_argv(zsh.to_str(), "pwd").unwrap()[1..],
            ["-f", "-c", "pwd"]
        );
        assert_eq!(
            &super::unix_pty::validation_command_argv(fish.to_str(), "pwd").unwrap()[1..],
            ["--no-config", "-c", "pwd"]
        );
        assert!(super::unix_pty::validation_command_argv(custom.to_str(), "pwd").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn jsh_symlinked_to_another_program_is_skipped() {
        let root = ShellTestDir::new("jsh-alternatives");
        let ssh = root.executable("ssh");
        let bash = root.executable("bash");
        // A `jsh` on PATH that is really a symlink to ssh: right name, wrong
        // binary. Exec'ing it would exit 255 and close the only tab.
        std::os::unix::fs::symlink(&ssh, root.0.join("jsh")).unwrap();
        let search_path = root.search_path();

        let selected = super::unix_pty::choose_shell_with_path(
            None,
            Some(&search_path),
            &root.0.join("missing-sh"),
        )
        .unwrap();

        assert_eq!(std::path::Path::new(&selected), bash);
    }

    #[cfg(unix)]
    #[test]
    fn a_real_jsh_binary_is_still_preferred() {
        let root = ShellTestDir::new("jsh-real");
        let jsh = root.executable("jsh");
        root.executable("bash");
        let search_path = root.search_path();

        let selected = super::unix_pty::choose_shell_with_path(
            None,
            Some(&search_path),
            &root.0.join("missing-sh"),
        )
        .unwrap();

        assert_eq!(std::path::Path::new(&selected), jsh);
        assert!(super::unix_pty::is_interactive_jsh(&jsh));
    }

    #[cfg(unix)]
    #[test]
    fn versioned_jsh_builds_remain_eligible() {
        let root = ShellTestDir::new("jsh-versioned");
        let versioned = root.executable("jsh-0.3.0");
        std::os::unix::fs::symlink(&versioned, root.0.join("jsh")).unwrap();

        assert!(super::unix_pty::is_interactive_jsh(&root.0.join("jsh")));
    }

    #[cfg(unix)]
    #[test]
    fn sh_fallback_is_resolved_to_an_executable_path() {
        let root = ShellTestDir::new("path-sh");
        let executable = root.executable("sh");
        let search_path = root.search_path();

        let selected = super::unix_pty::choose_shell_with_path(
            None,
            Some(&search_path),
            &root.0.join("missing-sh"),
        )
        .unwrap();

        assert_eq!(std::path::Path::new(&selected), executable);
        assert_ne!(selected, "sh");
    }

    #[cfg(unix)]
    #[test]
    fn missing_shells_return_an_explicit_error() {
        let root = ShellTestDir::new("missing");
        let error = super::unix_pty::choose_shell_with_path(None, None, &root.0.join("missing-sh"))
            .unwrap_err();

        assert!(error.to_string().contains("No executable shell found"));
    }

    #[cfg(unix)]
    #[test]
    fn missing_working_directory_is_reported_before_returning_a_pty() {
        let root = ShellTestDir::new("missing-cwd");
        let missing_cwd = root.0.join("deleted");
        let error =
            super::Pty::new_with_cwd(80, 24, missing_cwd.to_str(), None, Some("/bin/sh"), None)
                .err()
                .expect("a missing cwd must fail before returning a PTY");

        assert!(
            error
                .to_string()
                .contains("Failed to enter saved working directory"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn exec_failure_is_reported_before_returning_a_pty() {
        use std::os::unix::fs::PermissionsExt;

        let root = ShellTestDir::new("exec-failure");
        let invalid_shell = root.0.join("invalid-shell");
        std::fs::write(&invalid_shell, b"not an executable format").unwrap();
        std::fs::set_permissions(&invalid_shell, std::fs::Permissions::from_mode(0o700)).unwrap();

        let error =
            super::Pty::new_with_cwd(80, 24, Some("/tmp"), None, invalid_shell.to_str(), None)
                .err()
                .expect("execve failure must be reported synchronously");

        assert!(
            error.to_string().contains("Failed to execute shell"),
            "{error}"
        );
    }
    /// ember's child-environment choices are now flags on a shared policy, so
    /// pin the ones a "colour fix" could quietly change: the pager stays `FR`,
    /// `ls` colours stay the user's business, and the locale repair stays on.
    #[cfg(unix)]
    #[test]
    fn child_environment_keeps_the_pager_and_locale_choices() {
        let options = super::unix_pty::child_environment();
        assert_eq!(options.less_default, Some("FR"));
        assert!(!options.color_defaults);
        assert!(options.normalize_locale);
        assert_eq!(options.app_version, env!("CARGO_PKG_VERSION"));

        let pairs = jterm_core::child_env::pairs(&options, &[]);
        let value = |name: &str| {
            pairs
                .iter()
                .find(|(key, _)| key == std::ffi::OsStr::new(name))
                .map(|(_, value)| value.to_string_lossy().into_owned())
        };
        // The reason for the whole exercise: a child that used to be told only
        // TERM now learns the colour depth and which terminal build it is in.
        assert_eq!(value("COLORTERM").as_deref(), Some("truecolor"));
        assert_eq!(
            value("TERM_PROGRAM_VERSION").as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(value("TERM").as_deref(), Some("xterm-256color"));
        assert_eq!(value("VTE_VERSION").as_deref(), Some("7802"));
        assert_eq!(value("LS_COLORS"), None);
        // `pairs` reads this process's environment, so only one of the two
        // outcomes is available at a time — both are assertions about policy.
        match std::env::var_os("LESS") {
            Some(_) => assert_eq!(value("LESS"), None, "a user's LESS is never overridden"),
            None => assert_eq!(value("LESS").as_deref(), Some("FR")),
        }
    }

    /// Resolution moved ahead of the fork: a helper argv naming a program that
    /// is not installed must fail where the caller can report it, instead of
    /// opening a pane whose child exits 127 for no visible reason.
    #[cfg(unix)]
    #[test]
    fn an_unresolvable_command_program_fails_before_forking() {
        let argv = vec!["ember-definitely-not-installed-program".to_string()];
        let error = super::Pty::new_with_cwd(80, 24, Some("/tmp"), None, None, Some(&argv))
            .err()
            .expect("an unknown helper program must not spawn");

        assert!(error.to_string().contains("is not executable"), "{error}");
    }

    /// The one-shot helper path (jsh installer) must exec the given argv
    /// verbatim: no login-shell wrapping, no --session injection.
    #[cfg(unix)]
    #[test]
    fn an_explicit_argv_is_exec_ed_verbatim() {
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf 'argv0=%s term=%s program=%s arg=%s' \"$0\" \"$TERM\" \"$TERM_PROGRAM\" \"$1\""
                .to_string(),
            "jterm-command-label".to_string(),
            "payload".to_string(),
        ];
        let mut pty = super::Pty::new_with_cwd(80, 24, Some("/tmp"), None, None, Some(&argv))
            .expect("explicit argv must spawn");

        let mut seen = String::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut buf = [0u8; 1024];
        while std::time::Instant::now() < deadline && !seen.contains("arg=payload") {
            match pty.read(&mut buf) {
                Ok(super::ReadOutcome::Data(n)) => {
                    seen.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                Ok(super::ReadOutcome::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(_) | Err(_) => break,
            }
        }

        assert!(
            seen.contains("argv0=jterm-command-label"),
            "argv[0] must reach the child unchanged: {seen:?}"
        );
        assert!(
            seen.contains("arg=payload"),
            "remaining arguments must reach the child: {seen:?}"
        );
        assert!(seen.contains("term=xterm-256color program=ember-kitty"));
    }

    #[cfg(unix)]
    #[test]
    fn configured_agent_program_receives_inline_argv_without_login_shell_wrapping() {
        use std::os::unix::fs::PermissionsExt;
        let root = ShellTestDir::new("configured-agent");
        for name in ["codex", "claude"] {
            let program = root.0.join(name);
            std::fs::write(
                &program,
                "#!/bin/sh\nprintf 'program=%s\\n' \"$0\"\nprintf 'argument=%s\\n' \"$@\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut pty =
                super::Pty::new_with_cwd(80, 24, Some("/tmp"), None, program.to_str(), None)
                    .expect("configured agent must spawn directly");
            let mut seen = String::new();
            let mut buf = [0u8; 1024];
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                match pty.read(&mut buf) {
                    Ok(super::ReadOutcome::Data(n)) => {
                        seen.push_str(&String::from_utf8_lossy(&buf[..n]))
                    }
                    Ok(super::ReadOutcome::WouldBlock) => {
                        std::thread::sleep(std::time::Duration::from_millis(5))
                    }
                    Ok(_) | Err(_) => break,
                }
            }
            assert!(
                seen.contains(&format!("program={}", program.display())),
                "{seen:?}"
            );
            let enabled = std::env::var_os("JTERM_AGENT_SCROLLBACK").as_deref()
                == Some(std::ffi::OsStr::new("1"));
            assert_eq!(
                seen.contains("argument=--no-alt-screen"),
                name == "codex" && enabled,
                "{seen:?}"
            );
            assert!(
                !seen.contains("argument=-l"),
                "application must not receive shell login flags"
            );
        }
    }

    /// A one-shot command is its own executable and must not depend on the
    /// separately configured interactive shell being valid.
    #[cfg(unix)]
    #[test]
    fn explicit_argv_bypasses_invalid_interactive_shell_config() {
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exit 0".to_string(),
        ];
        let pty = super::Pty::new_with_cwd(
            80,
            24,
            Some("/tmp"),
            None,
            Some("/ember/definitely/missing/interactive-shell"),
            Some(&argv),
        );

        assert!(pty.is_ok(), "explicit argv must not resolve the shell");
    }
}
