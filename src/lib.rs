#[cfg(test)]
mod alternate_scroll;
#[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
mod native_grapheme_paint;
#[cfg(test)]
mod terminal_focus;
// Library export for benchmarks and testing

pub use jterm_core::char_width; // P5：字符宽度缓存（已抽取到 jterm_core）
pub mod agent;
mod agent_cli;
pub mod block_mode;
pub mod bottom_bar;
pub mod clipboard;
use jterm_core::codex_preview;
#[allow(
    dead_code,
    reason = "Gesture routing belongs to the native application"
)]
mod codex_document;
mod codex_hints;
mod codex_scroll;
pub mod color;
pub mod command_palette;
pub mod config;
pub mod debug;
mod delimited_reference;
mod edit_guard;
mod fold_preview;
mod font_file;
#[cfg(test)]
mod font_zoom;
pub mod glass_shell;
pub mod glass_shell_tokens;
pub mod gpu;
mod immersive_command;
pub use immersive_command::immersive_block_command;
pub mod keybindings;
pub mod kitty_graphics;
pub mod layout;
pub mod link;
pub mod local_preview;
pub mod local_preview_panel;
pub mod local_reference;
pub mod organism;
pub mod output_batch;
pub mod pane_header;
pub mod persistence_file;
mod preview_navigation;
use jterm_core::preview_syntax;
pub mod pty;
#[allow(dead_code)] // Capture and presentation live in the native binary.
mod quick_select;
pub mod remote_fs;
pub mod remote_picker;
pub mod review_text;
pub mod runtime_wake;
pub mod search;
pub mod search_replace;
pub mod search_replace_panel;
pub mod session;
pub mod session_manager;
pub mod session_persistence;
pub mod shell;
pub mod sidebar;
pub mod tab_manager;
#[allow(dead_code, reason = "The native binary owns the live tab picker UI")]
mod tab_picker;
pub mod terminal;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../vendor/terminal_remote/mod.rs"]
mod terminal_remote;
pub mod theme;
pub mod transcript_canvas;
pub mod ui;
mod underline;
mod vim9_buffer;
pub mod watch_adapter;
pub mod windows_compat;
pub mod workflows;

#[allow(dead_code)] // Publication is consumed by the native binary workspace.
pub(crate) mod observer;
#[allow(dead_code)] // Publication is consumed by the native binary workspace.
pub(crate) mod terminal_attachment;
