//! 命令面板/搜索历史的轻量持久化。
//!
//! 与 session_persistence 分文件存放(`ui_history.json`),避免每次保存
//! 都重写完整的会话快照。结构内置版本号,后续扩展字段(例如 paste 历史)
//! 时可通过 `#[serde(default)]` 平滑兼容。

use crate::keybindings::Command;
use crate::persistence_file::FileRevision;
use crate::search::SearchHistoryEntry;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistorySnapshot {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub recent_commands: Vec<Command>,
    #[serde(default)]
    pub search_history: Vec<SearchHistoryEntry>,
}

/// Upper bound for `ui_history.json`. Recent commands are palette entries and
/// search history is a handful of user queries, so real files are kilobytes;
/// this only exists so a runaway or hostile file cannot be read into memory in
/// full before anything gets to reject it. Same contract as the session
/// snapshot, two orders of magnitude of headroom.
const MAX_HISTORY_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024;

fn default_version() -> u32 {
    1
}

impl Default for HistorySnapshot {
    fn default() -> Self {
        Self {
            version: 1,
            recent_commands: Vec::new(),
            search_history: Vec::new(),
        }
    }
}

/// Per-window persistence state. A failed load/save pauses later writes until
/// an explicit reload or restart. The status UI keeps showing the recovery notice.
pub(crate) enum UiHistoryPersistence {
    Ready {
        path: std::path::PathBuf,
        revision: FileRevision,
    },
    Paused(String),
}

impl UiHistoryPersistence {
    pub(crate) fn restore(
        path: Result<std::path::PathBuf, Box<dyn std::error::Error>>,
    ) -> (HistorySnapshot, Self) {
        match path {
            Ok(path) => match HistorySnapshot::try_load(&path) {
                Ok((snapshot, revision)) => (snapshot, Self::Ready { path, revision }),
                Err(error) => (
                    HistorySnapshot::default(),
                    Self::Paused(Self::recovery_notice(&path, &error)),
                ),
            },
            Err(error) => (
                HistorySnapshot::default(),
                Self::Paused(crate::review_text::bound_toast_text(format!(
                    "UI history saving is paused. Check the config directory, then run Reload UI History or restart Ember. Cannot locate the history file: {error}"
                ))),
            ),
        }
    }

    fn recovery_notice(path: &std::path::Path, error: &dyn std::fmt::Display) -> String {
        crate::review_text::bound_toast_text(format!(
            "UI history saving is paused; the existing file is preserved. Repair or move {}, then run Reload UI History or restart Ember. {error}",
            path.display()
        ))
    }

    /// Explicit user action only. Never flush the stale state before reading.
    /// A bad file pauses writes but leaves both in-memory lists intact.
    pub(crate) fn reload(
        &mut self,
        path: Result<std::path::PathBuf, Box<dyn std::error::Error>>,
        palette: &mut crate::command_palette::CommandPalette,
        search: &mut crate::search::SearchState,
    ) -> Result<(), String> {
        let (history, next) = Self::restore(path);
        *self = next;
        if let Some(notice) = self.notice() {
            return Err(notice.to_owned());
        }
        palette.restore_recent_commands(history.recent_commands);
        search.restore_history(history.search_history);
        Ok(())
    }

    pub(crate) fn is_paused(&self) -> bool {
        matches!(self, Self::Paused(_))
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        match self {
            Self::Ready { .. } => None,
            Self::Paused(notice) => Some(notice),
        }
    }

    /// Return a notice only for the first failure. Subsequent events do no I/O
    /// and leave both the recovery notice and the original file unchanged.
    pub(crate) fn save(&mut self, snapshot: &HistorySnapshot) -> Option<&str> {
        let Self::Ready { path, revision } = self else {
            return None;
        };
        let Err(error) = snapshot.save(path, revision) else {
            return None;
        };
        // An I/O error can occur after atomic rename but before directory
        // sync. Only promise preservation on a pre-publication conflict.
        let message = if error.kind() == std::io::ErrorKind::AlreadyExists {
            format!(
                "UI history saving is paused in this window. Run Reload UI History in the command palette to use the saved lists. {error}"
            )
        } else {
            format!(
                "UI history saving is paused after a save error. Inspect and repair {}, then run Reload UI History or restart Ember. {error}",
                path.display()
            )
        };
        *self = Self::Paused(crate::review_text::bound_toast_text(message));
        self.notice()
    }
}

impl HistorySnapshot {
    fn decode_current(bytes: &[u8]) -> std::io::Result<Self> {
        // Validate the entire document, including unknown fields that serde
        // can skip without interpreting their contents as UTF-8.
        let content = std::str::from_utf8(bytes)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let snapshot: Self = serde_json::from_str(content)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        if snapshot.version != default_version() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported UI history version {}", snapshot.version),
            ));
        }
        Ok(snapshot)
    }

    fn try_load(path: &std::path::Path) -> std::io::Result<(Self, FileRevision)> {
        let revision = crate::persistence_file::read_revision(path, MAX_HISTORY_SNAPSHOT_BYTES)?;
        let snapshot = match revision.bytes() {
            Some(bytes) => Self::decode_current(bytes)?,
            None => Self::default(),
        };
        Ok((snapshot, revision))
    }

    /// Compatibility view for callers that do not own persistence state.
    /// The live application uses UiHistoryPersistence::restore so a failed
    /// load is visible and cannot cause repeated failed saves.
    #[cfg(test)]
    pub fn load(path: &std::path::Path) -> Self {
        Self::try_load(path)
            .map(|(snapshot, _)| snapshot)
            .unwrap_or_default()
    }

    /// 原子写入(临时文件 + fsync + rename),失败返回 Err 由调用方决定如何提示。
    fn save(&self, path: &std::path::Path, revision: &mut FileRevision) -> std::io::Result<()> {
        if self.version != default_version() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("unsupported UI history version {}", self.version),
            ));
        }
        let json = serde_json::to_vec_pretty(self)?;
        if json.len() as u64 > MAX_HISTORY_SNAPSHOT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                format!(
                    "serialized UI history is {} bytes; limit is {MAX_HISTORY_SNAPSHOT_BYTES}",
                    json.len()
                ),
            ));
        }
        // Closing an empty search or repeating a command often changes
        // nothing. A no-op does not adopt any intervening external edits.
        if revision.bytes() == Some(json.as_slice()) {
            return Ok(());
        }
        // Compare under the directory lock against this window's last
        // successful load/save, never against a freshly observed generation.
        *revision = crate::persistence_file::write_atomic_if_unchanged(
            path,
            &json,
            revision,
            MAX_HISTORY_SNAPSHOT_BYTES,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Content/schema and restart tests must reach the decoder under any
    // caller umask; the production reader correctly rejects writable files.
    fn write_private(path: &std::path::Path, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
        use std::io::Write;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes.as_ref())
    }

    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("ember-history-test-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A history file over the bound must be rejected by the *reader*, not left
    /// to fail as a parse error.
    ///
    /// The payload is therefore perfectly valid JSON: garbage over the limit
    /// would fall back to defaults either way, so it would prove nothing about
    /// the bound. Over the limit the snapshot must not load; the same shape just
    /// under it must.
    #[test]
    fn oversized_history_is_rejected_on_read_and_write() {
        let root = TestDir::new("oversized");
        let entry = |query: String| crate::search::SearchHistoryEntry {
            query,
            is_regex: false,
            case_sensitive: false,
            whole_word: false,
            timestamp: "1970-01-01".to_string(),
        };
        let snapshot = |query_len: usize| HistorySnapshot {
            version: 1,
            recent_commands: Vec::new(),
            search_history: vec![entry("x".repeat(query_len))],
        };

        let write = |path: &std::path::Path, query_len: usize| {
            snapshot(query_len)
                .save(path, &mut FileRevision::Missing)
                .unwrap();
            std::fs::metadata(path).unwrap().len()
        };

        let over = root.0.join("over.json");
        write_private(&over, b"last-good").unwrap();
        assert!(snapshot(MAX_HISTORY_SNAPSHOT_BYTES as usize + 1)
            .save(&over, &mut FileRevision::Missing)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::FileTooLarge));
        assert_eq!(std::fs::read(&over).unwrap(), b"last-good");

        // A hostile externally-created valid document over the limit is also
        // rejected by the reader.
        write_private(
            &over,
            serde_json::to_vec(&snapshot(MAX_HISTORY_SNAPSHOT_BYTES as usize + 1)).unwrap(),
        )
        .unwrap();
        let loaded = HistorySnapshot::load(&over);
        assert!(loaded.recent_commands.is_empty());
        assert!(
            loaded.search_history.is_empty(),
            "valid JSON over the bound must still be refused"
        );

        let under = root.0.join("under.json");
        let written = write(&under, 1024);
        assert!(written <= MAX_HISTORY_SNAPSHOT_BYTES, "{written}");
        assert_eq!(HistorySnapshot::load(&under).search_history.len(), 1);
    }

    #[test]
    fn malformed_or_future_files_created_after_startup_are_preserved() {
        let root = TestDir::new("preserve-rejected");
        for (name, bytes) in [
            ("malformed.json", "{\"version\":1,\"search_history\":["),
            (
                "future.json",
                "{\"version\":2,\"search_history\":[],\"future_state\":true}",
            ),
        ] {
            let path = root.0.join(name);
            let (snapshot, mut window) = UiHistoryPersistence::restore(Ok(path.clone()));
            write_private(&path, bytes).unwrap();
            assert!(
                window.save(&snapshot).is_some(),
                "must refuse to replace {name}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes.as_bytes());
        }
    }

    #[test]
    fn stale_window_cannot_erase_another_windows_history() {
        let root = TestDir::new("window-conflict");
        for existing in [false, true] {
            let path = root.0.join(format!("history-{existing}.json"));
            if existing {
                write_private(&path, b"{}").unwrap();
            }
            let (mut first, mut primary) = UiHistoryPersistence::restore(Ok(path.clone()));
            let (mut second, mut stale) = UiHistoryPersistence::restore(Ok(path.clone()));

            // Each successful save must advance the primary's baseline.
            first.recent_commands.push(Command::EditCopy);
            assert!(primary.save(&first).is_none());
            first.recent_commands.insert(0, Command::EditPaste);
            assert!(primary.save(&first).is_none());
            let latest = std::fs::read(&path).unwrap();
            assert_eq!(latest, serde_json::to_vec_pretty(&first).unwrap());

            second.recent_commands.push(Command::SearchOpen);
            let notice = stale.save(&second).unwrap();
            assert!(notice.contains("changed outside this window"));
            assert!(stale.is_paused());
            assert!(stale.save(&second).is_none());
            assert_eq!(std::fs::read(&path).unwrap(), latest);

            let (loaded, restarted) = UiHistoryPersistence::restore(Ok(path));
            assert!(!restarted.is_paused());
            assert_eq!(loaded.recent_commands, first.recent_commands);
        }
    }

    #[test]
    fn explicit_reload_replaces_both_lists_and_rearms_the_write_guard() {
        let root = TestDir::new("reload");
        let path = root.0.join("ui_history.json");
        let (_, mut window) = UiHistoryPersistence::restore(Ok(path.clone()));
        let mut palette = crate::command_palette::CommandPalette::new();
        palette.execute_command(Command::EditPaste);
        let mut search = crate::search::SearchState::new();
        search.set_query("local");
        search.close();
        search.open();
        search.set_query("draft");
        search.history_prev();
        assert_eq!(search.history_nav_index, Some(0));

        let saved = br#"{"recent_commands":["EditCopy"],"search_history":[{"query":"remote","is_regex":true,"case_sensitive":true,"timestamp":"1"}]}"#;
        write_private(&path, saved).unwrap();
        assert!(window
            .save(&HistorySnapshot::default())
            .unwrap()
            .contains("Reload UI History"));

        window
            .reload(Ok(path.clone()), &mut palette, &mut search)
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), saved);
        assert!(window.notice().is_none());
        assert_eq!(palette.recent_commands_snapshot(), [Command::EditCopy]);
        assert_eq!(search.history.len(), 1);
        assert_eq!(search.history_nav_index, None);
        assert!(search.is_open);
        assert_eq!(search.query, "local");
        search.history_prev();
        assert_eq!(search.query, "remote");
        assert!(search.use_regex && search.case_sensitive);
        assert!(
            !search.whole_word,
            "legacy history keeps substring matching"
        );
        search.history_next();
        assert_eq!(search.query, "local");
        assert!(!search.use_regex && !search.case_sensitive);

        palette.execute_command(Command::SearchOpen);
        let mut current = HistorySnapshot {
            recent_commands: palette.recent_commands_snapshot(),
            search_history: search.history.into_iter().collect(),
            ..Default::default()
        };
        assert!(window.save(&current).is_none());
        assert_eq!(
            HistorySnapshot::load(&path).recent_commands,
            current.recent_commands
        );
        write_private(&path, b"{}").unwrap();
        current.recent_commands.clear();
        assert!(window.save(&current).is_some());
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
    }

    #[test]
    fn failed_reload_preserves_local_history_and_never_writes_the_file() {
        let root = TestDir::new("reload-invalid");
        let path = root.0.join("ui_history.json");
        let (_, mut window) = UiHistoryPersistence::restore(Ok(path.clone()));
        let mut palette = crate::command_palette::CommandPalette::new();
        palette.execute_command(Command::EditCopy);
        let mut search = crate::search::SearchState::new();
        search.set_query("still here");
        search.close();
        write_private(&path, b"broken").unwrap();
        assert!(window
            .reload(Ok(path.clone()), &mut palette, &mut search)
            .is_err());
        assert!(window.is_paused());
        assert_eq!(search.history[0].query, "still here");
        assert_eq!(palette.recent_commands_snapshot(), [Command::EditCopy]);
        assert!(window.save(&HistorySnapshot::default()).is_none());
        assert_eq!(std::fs::read(&path).unwrap(), b"broken");

        // Explicitly reload after removing a broken file. Missing means empty
        // and the reload itself must not create any history.
        std::fs::remove_file(&path).unwrap();
        window
            .reload(Ok(path.clone()), &mut palette, &mut search)
            .unwrap();
        assert!(!window.is_paused());
        assert!(search.history.is_empty());
        assert!(palette.recent_commands_snapshot().is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn a_stale_save_cannot_recreate_deleted_history() {
        let root = TestDir::new("window-deleted");
        let path = root.0.join("ui_history.json");
        write_private(&path, br#"{"recent_commands":["EditCopy"]}"#).unwrap();
        let (mut snapshot, mut window) = UiHistoryPersistence::restore(Ok(path.clone()));
        std::fs::remove_file(&path).unwrap();
        snapshot.recent_commands.insert(0, Command::EditPaste);
        assert!(window.save(&snapshot).is_some());
        assert!(window.is_paused());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn identical_history_skips_atomic_replacement() {
        use std::os::unix::fs::MetadataExt;

        let root = TestDir::new("window-noop");
        let path = root.0.join("ui_history.json");
        let (mut snapshot, mut window) = UiHistoryPersistence::restore(Ok(path.clone()));
        snapshot.recent_commands.push(Command::EditCopy);
        assert!(window.save(&snapshot).is_none());
        let original = std::fs::File::open(&path).unwrap();
        let inode = original.metadata().unwrap().ino();
        assert!(window.save(&snapshot).is_none());
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);

        // A later real edit still uses atomic replacement.
        snapshot.recent_commands.insert(0, Command::EditPaste);
        assert!(window.save(&snapshot).is_none());
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode);
    }

    #[test]
    fn unknown_fields_still_require_valid_utf8() {
        let root = TestDir::new("unknown-utf8");
        let path = root.0.join("ui_history.json");
        let original = b"{\"unknown\":\"\xff\"}";
        write_private(&path, original).unwrap();
        let (snapshot, mut window) = UiHistoryPersistence::restore(Ok(path.clone()));
        assert!(window.is_paused());
        assert!(window.save(&snapshot).is_none());
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    #[test]
    fn future_history_version_is_not_loaded_as_current_state() {
        let root = TestDir::new("future-version");
        let path = root.0.join("ui_history.json");
        write_private(&path, br#"{"version":2,"search_history":[{"query":"future","is_regex":false,"case_sensitive":false,"timestamp":"later"}]}"#).unwrap();
        let loaded = HistorySnapshot::load(&path);
        assert_eq!(loaded.version, 1);
        assert!(loaded.search_history.is_empty());
    }

    #[test]
    fn rejected_history_starts_paused_with_a_persistent_recovery_notice() {
        let root = TestDir::new("startup-paused");
        for (name, original) in [
            ("malformed.json", "{not JSON"),
            ("future.json", "{\"version\":2}"),
        ] {
            let path = root.0.join(name);
            write_private(&path, original).unwrap();
            let (snapshot, mut persistence) = UiHistoryPersistence::restore(Ok(path.clone()));
            assert!(snapshot.search_history.is_empty());
            assert!(persistence.is_paused());
            let notice = persistence.notice().unwrap().to_owned();
            assert!(notice.contains("existing file is preserved"));
            assert!(notice.contains("Repair or move"));
            assert!(notice.contains("restart Ember"));
            assert!(notice.contains(name));
            for _ in 0..3 {
                assert!(persistence.save(&HistorySnapshot::default()).is_none());
            }
            assert_eq!(persistence.notice(), Some(notice.as_str()));
            assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
        }
    }

    #[test]
    fn first_runtime_failure_pauses_writes_and_reports_only_once_until_restart() {
        let root = TestDir::new("runtime-paused");
        let path = root.0.join("ui_history.json");
        let (snapshot, mut persistence) = UiHistoryPersistence::restore(Ok(path.clone()));
        assert!(!persistence.is_paused());
        write_private(&path, "broken input").unwrap();
        assert!(persistence.save(&snapshot).is_some());
        assert!(persistence.is_paused());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "broken input");
        // Simulate the owner repairing the file. Further events in the old
        // window must still perform no writes until explicit recovery.
        write_private(&path, "{}").unwrap();
        for _ in 0..3 {
            assert!(persistence.save(&snapshot).is_none());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        }
        assert!(persistence.notice().is_some());
        let (snapshot, mut restarted) = UiHistoryPersistence::restore(Ok(path.clone()));
        assert!(!restarted.is_paused());
        assert!(restarted.save(&snapshot).is_none());
        assert_ne!(std::fs::read_to_string(&path).unwrap(), "{}");
        assert!(restarted.notice().is_none());
    }

    #[test]
    fn missing_history_and_path_lookup_failures_have_distinct_persistence_states() {
        let root = TestDir::new("lookup-state");
        let path = root.0.join("new.json");
        let (snapshot, mut ready) = UiHistoryPersistence::restore(Ok(path.clone()));
        assert!(!ready.is_paused());
        assert!(ready.save(&snapshot).is_none());
        assert!(path.exists());
        let (_, mut paused) = UiHistoryPersistence::restore(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no config directory",
        )
        .into()));
        assert!(paused.is_paused());
        assert!(paused
            .notice()
            .unwrap()
            .contains("Check the config directory"));
        assert!(paused.save(&snapshot).is_none());
    }

    #[test]
    fn startup_and_mutation_paths_surface_and_pause_ui_history_errors() {
        let startup = include_str!("main.rs");
        let window = include_str!("app/window.rs")
            .split_whitespace()
            .collect::<String>();
        let state = include_str!("app/state.rs");
        assert!(
            startup.contains("UiHistoryPersistence::restore(config::Config::ui_history_path())"),
            "startup must retain a failed history load as a paused recovery state"
        );
        assert!(
            window.contains("ifself.ui_history_persistence.is_paused()"),
            "later palette/search events must stop retrying failed persistence"
        );
        assert!(
            window.contains("self.ui_history_persistence.save(&snapshot)"),
            "saves must update the same per-window recovery state"
        );
        assert!(
            state.contains("self.ui_history_persistence.notice()"),
            "recovery notice must remain available after ordinary toasts expire"
        );
    }

    #[test]
    fn a_saved_history_file_round_trips_through_the_bounded_loader() {
        let root = TestDir::new("round-trip");
        let path = root.0.join("ui_history.json");
        let snapshot = HistorySnapshot {
            version: 1,
            recent_commands: Vec::new(),
            search_history: vec![crate::search::SearchHistoryEntry {
                query: "needle".to_string(),
                is_regex: false,
                case_sensitive: false,
                whole_word: true,
                timestamp: "1970-01-01".to_string(),
            }],
        };
        snapshot.save(&path, &mut FileRevision::Missing).unwrap();

        let loaded = HistorySnapshot::load(&path);
        assert_eq!(loaded.search_history.len(), 1);
        assert_eq!(loaded.search_history[0].query, "needle");
        assert!(loaded.search_history[0].whole_word);
    }

    #[cfg(unix)]
    #[test]
    fn history_loader_does_not_follow_a_valid_snapshot_symlink() {
        use std::os::unix::fs::symlink;

        let root = TestDir::new("symlink");
        let target = root.0.join("target.json");
        let link = root.0.join("ui_history.json");
        let snapshot = HistorySnapshot {
            version: 1,
            recent_commands: Vec::new(),
            search_history: vec![crate::search::SearchHistoryEntry {
                query: "must-not-load".to_string(),
                is_regex: false,
                case_sensitive: false,
                whole_word: false,
                timestamp: "1970-01-01".to_string(),
            }],
        };
        write_private(&target, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        symlink(&target, &link).unwrap();

        let loaded = HistorySnapshot::load(&link);
        assert!(loaded.search_history.is_empty());
        assert_eq!(
            std::fs::read(&target).unwrap(),
            serde_json::to_vec(&snapshot).unwrap()
        );
    }
}
