mod agent;
mod agent_cli;
mod agent_panel;
mod ai_chat_panel;
mod ai_chat_store;
mod ai_command_suggestion;
mod alternate_scroll;
mod app;
mod block_export;
mod block_mode;
mod block_search;
mod bottom_bar;
mod cli_tab;
mod clipboard;
use jterm_core::codex_conversation;
mod codex_gui;
#[cfg(unix)]
mod codex_ide_panel;
use jterm_core::codex_preview;
mod codex_document;
mod codex_hints;
mod codex_scroll;
mod color;
mod command_correction;
mod command_palette;
mod completed_history;
mod config;
mod config_panel;
mod debug;
mod debug_panel;
mod delimited_reference;
mod edit_guard;
mod eva_companion;
mod eva_glyphs;
mod eva_native_trace;
mod eva_plan_card;
mod eva_task_attention;
mod eva_workspace_materials;
mod execution_journal;
mod fold_preview;
mod font_file;
mod font_zoom;
pub mod glass_shell;
pub mod glass_shell_tokens;
mod gpu;
mod help;
mod history_persistence;
mod history_picker;
mod image_drop;
mod immersive_command;
mod jsh_ui;
mod jvide_heading;
mod jvide_title;
mod observer;
mod observer_identity;
mod observer_window;
pub(crate) mod terminal_attachment;
mod terminal_entry;
mod terminal_focus;
mod terminal_views;
use jterm_core::jterm_remote_client as jwm_remote_session;
mod keybindings;
mod kitty_graphics;
mod layout;
mod link;
mod local_preview;
mod local_preview_panel;
mod local_reference;
mod native_enter;
#[cfg(all(target_os = "linux", feature = "native-rich-pango"))]
mod native_grapheme_paint;
mod native_keypad;
mod navigation_drawer;
#[cfg(unix)]
mod notebook;
mod organism;
mod organism_ui;
mod output_batch;
mod pane_header;
mod persistence_file;
mod preview_navigation;
use jterm_core::preview_syntax;
mod pty;
mod quick_select;
mod quick_select_screen;
mod reference_conversation_ui;
mod reference_workspace;
mod remote_desktop;
mod remote_fs;
mod remote_picker;
mod review_text;
mod runtime_wake;
mod search;
mod search_replace;
mod search_replace_panel;
mod session;
mod session_manager;
mod session_persistence;
mod session_recovery;
mod shell;
mod sidebar;
mod ssh_files_follow;
#[cfg(target_os = "linux")]
mod ssh_image;
mod tab_manager;
mod tab_picker;
mod terminal;
mod terminal_ime;
mod terminal_launch;
#[cfg(target_os = "linux")]
#[path = "../vendor/terminal_remote/mod.rs"]
mod terminal_remote;
mod theme;
mod transcript_canvas;
mod ui;
mod underline;
mod vim9_buffer;
mod vim9_buffer_labels;
mod vim9_ide;
mod watch_adapter;
mod windows_compat;
mod workflow_picker;
mod workflows;
mod workspace_chat_bridge;
#[cfg(target_os = "linux")]
mod workspace_wake;
use jterm_core::agent_workspace::controllers::context as workspace_context;
mod workspace_inspector;
mod workspace_missions;
use jterm_core::agent_workspace::controllers::remote as workspace_remote;
mod workspace_remote_ui;
use jterm_core::agent_workspace::controllers::cli_sessions as workspace_sessions_bridge;
use jterm_core::agent_workspace::controllers::review as workspace_review;
use jterm_core::agent_workspace::controllers::scope as workspace_scope;
use jterm_core::agent_workspace::controllers::tools as workspace_tools;
mod workspace_visibility;

// Xlib window IDs use c_ulong, which is u32 on some targets and u64 on others.
fn widen_native_window_id(value: impl Into<u64>) -> u64 {
    value.into()
}

use crate::glass_shell::BoundedPanel as _;
use crate::theme::ThemeExt as _;
use app::events::{
    restore_missing_image_paste_key_event, semantic_paste_modifiers, semantic_shortcut_modifiers,
    should_restore_terminal_shortcut_event,
};
use app::mouse::{MouseMotion, MouseReportSpace};
use base64::Engine;
use clipboard::{ClipboardContent, ClipboardManager, TerminalPaste};
use eframe::egui;
pub(crate) use jterm_core::char_width;
use jterm_engine::mouse::MousePosition;
use parking_lot::Mutex as ParkingMutex;
use session::Session;
use session_manager::{
    ProtocolResponseQueueError, ProtocolResponseSender, SessionManager, SessionPumpScope,
};
use shell::{OutputNotice, OutputProgress, ShellSession};
use smallvec::SmallVec;
use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use terminal::{clamp_terminal_dimensions, TerminalState};
use ui::{grid_position_from_content, TerminalRenderer};

// 全局标志，用于信号处理
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Must stay equal to the installed entry's basename
/// (`data/io.github.beamiter.ember.desktop`): the desktop shell pairs a window
/// with its launcher entry through this id.
const WINDOW_APP_ID: &str = "io.github.beamiter.ember";

/// The same artwork the installer puts in the icon theme, embedded so a window
/// carries its icon even when the .desktop entry is not installed.
const WINDOW_ICON_PNG: &[u8] = include_bytes!("../data/io.github.beamiter.ember-128.png");

/// A nonzero shell exit inside this window after spawn means the shell never
/// became interactive: no human could have typed `exit` that fast.
const SHELL_STARTUP_GRACE: Duration = Duration::from_millis(1500);
static VIM9_SHELL_EXIT_STATUS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
#[cfg(test)]
static NEXT_KITTY_PASTE_IMAGE_ID: AtomicU32 = AtomicU32::new(1);
#[cfg(test)]
const KITTY_BASE64_CHUNK_BYTES: usize = 4096;

fn workspace_drag_pointer_cancelled(
    primary_down: bool,
    primary_released: bool,
    has_pointer: bool,
) -> bool {
    (!primary_down || !has_pointer) && !primary_released
}

/// 设置信号处理器，确保收到SIGINT/SIGTERM时能正常退出
/// 这允许Drop逻辑执行，从而清理所有jsh子进程
#[cfg(unix)]
fn setup_signal_handlers() {
    extern "C" fn handle_signal(_: libc::c_int) {
        SHUTDOWN_REQUESTED.store(true, Ordering::Relaxed);
        // 注意：在信号处理器中只能做最少的工作
        // 主程序会检查SHUTDOWN_REQUESTED并正常退出
    }

    // 注册SIGINT (Ctrl+C) 和 SIGTERM (kill) 处理器
    // SAFETY: signal 注册信号处理器。handle_signal 是 extern "C" 函数，
    // 符合 sighandler_t 的签名要求。处理器只做最小工作（设置原子标志），是信号安全的。
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            handle_signal as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(not(unix))]
fn setup_signal_handlers() {
    // Windows平台暂不支持
}

fn register_font_family(
    fonts: &mut egui::FontDefinitions,
    family: egui::FontFamily,
    font_name: &str,
    prepend: bool,
) {
    let entries = fonts.families.entry(family).or_default();
    if entries.iter().any(|entry| entry == font_name) {
        return;
    }

    if prepend {
        entries.insert(0, font_name.to_owned());
    } else {
        entries.push(font_name.to_owned());
    }
}

fn load_font_from_path(
    fonts: &mut egui::FontDefinitions,
    loaded_paths: &mut HashMap<String, String>,
    path: &str,
    font_name: &str,
    families: &[egui::FontFamily],
    prepend: bool,
) -> bool {
    let registered_name = if let Some(existing_name) = loaded_paths.get(path) {
        existing_name.clone()
    } else {
        let font_data = match font_file::read_font_file(std::path::Path::new(path)) {
            Ok(font_data) => font_data,
            Err(error) => {
                eprintln!("[Fonts] Skipping {}: {}", path, error);
                return false;
            }
        };

        fonts.font_data.insert(
            font_name.to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(font_data)),
        );
        loaded_paths.insert(path.to_owned(), font_name.to_owned());
        font_name.to_owned()
    };

    for family in families {
        register_font_family(fonts, family.clone(), &registered_name, prepend);
    }

    eprintln!("[Fonts] Loaded {} from {}", registered_name, path);
    true
}

#[cfg(target_os = "linux")]
fn fontconfig_match_file(family: &str) -> Option<String> {
    // A missing named font can resolve to a proportional sans face. Loading
    // that into the Monospace slot makes native Vim's fixed columns overlap.
    // Reject substitutions so the next actual monospace candidate is tried.
    fontconfig_match_family_file(family)
}

/// fontconfig's SemiBold/DemiBold weight (OS/2 600).
#[cfg(target_os = "linux")]
const FC_WEIGHT_SEMIBOLD: u32 = 180;
/// fontconfig's Medium weight (OS/2 500); anything at or below it reads as regular.
#[cfg(any(target_os = "linux", test))]
const FC_WEIGHT_MEDIUM: f64 = 100.0;

/// Resolve the face used for bold cells.
///
/// A full Bold (700) cut renders heavy at terminal sizes, so ask for SemiBold
/// (600) instead. fontconfig picks the nearest weight, so a family without a
/// SemiBold cut still lands on its Bold file.
#[cfg(target_os = "linux")]
fn fontconfig_match_bold_file(family: &str) -> Option<String> {
    let query = format!("{}:weight={}", family, FC_WEIGHT_SEMIBOLD);
    let output =
        jterm_core::helper::fc_match(&["-f", "%{family}\t%{weight}\t%{file}\n", &query]).ok()?;
    let stdout = String::from_utf8(output.stdout).ok()?;
    let (families, weight_and_path) = stdout.lines().find_map(|line| line.split_once('\t'))?;
    if !families
        .split(',')
        .any(|candidate| candidate.trim().eq_ignore_ascii_case(family.trim()))
    {
        return None;
    }
    parse_bold_match(weight_and_path)
}

/// Accept an `fc-match` answer only when it is really a heavier face.
///
/// A family with no bold cut answers with its regular file, and a variable font
/// reports a weight range instead of one weight; neither can stand in for bold.
#[cfg(any(target_os = "linux", test))]
fn parse_bold_match(stdout: &str) -> Option<String> {
    let (weight, path) = stdout.lines().find_map(|line| line.split_once('\t'))?;
    let weight: f64 = weight.trim().parse().ok()?;
    let path = path.trim();
    (weight > FC_WEIGHT_MEDIUM && !path.is_empty()).then(|| path.to_owned())
}

#[cfg(not(target_os = "linux"))]
fn fontconfig_match_file(_family: &str) -> Option<String> {
    None
}

/// Resolve `family` to a file, but only when fontconfig really has that family.
///
/// `fc-match` always answers with *something*, so an unverified lookup for a
/// font that is not installed quietly returns an unrelated fallback face. In a
/// fallback stack that is worse than no answer: the substitute takes the slot
/// the icon or CJK font was meant to fill, and every glyph it lacks falls
/// through to whatever fontconfig happens to sort next.
#[cfg(target_os = "linux")]
fn fontconfig_match_family_file(family: &str) -> Option<String> {
    let output = jterm_core::helper::fc_match(&["-f", "%{family}\t%{file}\n", family]).ok()?;
    let stdout = String::from_utf8(output.stdout).ok()?;
    let (families, path) = stdout.lines().find_map(|line| line.split_once('\t'))?;
    let wanted = family.trim();
    families
        .split(',')
        .any(|candidate| candidate.trim().eq_ignore_ascii_case(wanted))
        .then(|| path.trim().to_owned())
        .filter(|path| !path.is_empty())
}

#[cfg(not(target_os = "linux"))]
fn fontconfig_match_family_file(_family: &str) -> Option<String> {
    None
}

#[cfg(not(target_os = "linux"))]
fn fontconfig_match_bold_file(_family: &str) -> Option<String> {
    None
}

fn create_font_backend(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    cfg: &config::Config,
    font_bytes: &[u8],
    bold_font_data: Option<&[u8]>,
    fallback_font_data: &[std::sync::Arc<egui::FontData>],
    font_size_px: f32,
) -> Box<dyn gpu::font_backend::FontBackend> {
    match cfg.font_backend {
        config::FontBackendType::Fontdue => Box::new(gpu::fontdue_backend::FontdueAtlas::new(
            device,
            queue,
            font_bytes,
            bold_font_data,
            fallback_font_data,
            font_size_px,
            cfg.font_weight,
            cfg.subpixel_rendering,
        )),
        config::FontBackendType::AbGlyph => Box::new(gpu::ab_glyph_backend::AbGlyphAtlas::new(
            device,
            queue,
            font_bytes,
            bold_font_data,
            fallback_font_data,
            font_size_px,
            cfg.font_weight,
        )),
    }
}

fn load_first_matching_font(
    fonts: &mut egui::FontDefinitions,
    loaded_paths: &mut HashMap<String, String>,
    family_candidates: &[&str],
    path_candidates: &[&str],
    font_name: &str,
    families: &[egui::FontFamily],
    prepend: bool,
) -> bool {
    let mut seen_paths = HashSet::new();
    let candidates = family_candidates
        .iter()
        .filter_map(|family| fontconfig_match_file(family))
        .chain(path_candidates.iter().map(|path| (*path).to_owned()));
    for path in candidates {
        if seen_paths.insert(path.clone())
            && load_font_from_path(fonts, loaded_paths, &path, font_name, families, prepend)
        {
            return true;
        }
    }

    false
}

fn load_matching_fallback_fonts(
    fonts: &mut egui::FontDefinitions,
    loaded_paths: &mut HashMap<String, String>,
    family_candidates: &[&str],
    path_candidates: &[&str],
    font_name_prefix: &str,
    families: &[egui::FontFamily],
) -> Vec<String> {
    let mut seen_paths = HashSet::new();
    let mut resolved_paths = Vec::new();

    for family in family_candidates {
        // Verified: an unavailable fallback must drop out of the stack
        // rather than be replaced by a substitute that has none of the
        // glyphs this slot exists to supply.
        if let Some(path) = fontconfig_match_family_file(family) {
            if seen_paths.insert(path.clone()) {
                resolved_paths.push(path);
            }
        }
    }

    for path in path_candidates {
        let path = (*path).to_owned();
        if seen_paths.insert(path.clone()) {
            resolved_paths.push(path);
        }
    }

    let mut loaded_names = Vec::new();
    for (idx, path) in resolved_paths.iter().enumerate() {
        let font_name = format!("{}_{}", font_name_prefix, idx);
        if load_font_from_path(fonts, loaded_paths, path, &font_name, families, false) {
            if let Some(name) = loaded_paths.get(path) {
                if !loaded_names.iter().any(|loaded| loaded == name) {
                    loaded_names.push(name.clone());
                }
            }
        }
    }

    loaded_names
}

/// 从 PNG 数据中提取宽度和高度
#[cfg(test)]
fn extract_png_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 24
        || !data.starts_with(PNG_SIGNATURE)
        || data.get(12..16) != Some(b"IHDR".as_slice())
    {
        return None;
    }

    // PNG 宽度在偏移 16-19，高度在 20-23
    let width = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let height = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);

    if width == 0 || height == 0 {
        return None;
    }

    crate::debug_log!("[KITTY] PNG dimensions: {}x{}", width, height);
    Some((width, height))
}

#[cfg(test)]
fn next_kitty_paste_image_id() -> u32 {
    loop {
        let id = NEXT_KITTY_PASTE_IMAGE_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Encode a PNG as standard Kitty direct-transfer APC chunks, followed by a
/// separate put command. Each base64 payload is at most 4096 bytes; the final
/// transfer chunk uses m=0 and retains normal RFC 4648 padding.
#[cfg(test)]
fn kitty_graphics_payload(mime_type: &str, data: &[u8]) -> Option<Vec<u8>> {
    crate::debug_log!(
        "[KITTY] generating payload: mime_type={}, data_size={}",
        mime_type,
        data.len()
    );

    if mime_type != "image/png" || extract_png_dimensions(data).is_none() {
        return None;
    }

    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    crate::debug_log!(
        "[KITTY] encoded data size (base64): {} bytes",
        encoded.len()
    );

    let image_id = next_kitty_paste_image_id();
    let chunks: Vec<&[u8]> = encoded
        .as_bytes()
        .chunks(KITTY_BASE64_CHUNK_BYTES)
        .collect();
    let mut output = Vec::with_capacity(encoded.len() + chunks.len() * 32 + 48);
    for (index, chunk) in chunks.iter().enumerate() {
        let more = u8::from(index + 1 < chunks.len());
        if index == 0 {
            output.extend_from_slice(format!("\x1b_Ga=t,f=100,i={image_id},m={more};").as_bytes());
        } else {
            output.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
        }
        output.extend_from_slice(chunk);
        output.extend_from_slice(b"\x1b\\");
    }
    output.extend_from_slice(format!("\x1b_Ga=p,i={image_id}\x1b\\").as_bytes());

    crate::debug_log!("[KITTY] final packet size: {} bytes", output.len());
    Some(output)
}

fn configure_fonts_and_gpu(
    ctx: &egui::Context,
    wgpu_render_state: Option<&egui_wgpu::RenderState>,
    cfg: &config::Config,
) {
    let mut fonts = egui::FontDefinitions::default();
    let mut loaded_font_paths = HashMap::new();
    // One shared chrome face; terminal fonts and their existing zoom stay independent.
    #[cfg(target_os = "linux")]
    if let Some(path) = fontconfig_match_family_file(crate::glass_shell::FONT_SANS) {
        load_font_from_path(
            &mut fonts,
            &mut loaded_font_paths,
            &path,
            "reference_chrome_sans",
            &[egui::FontFamily::Proportional],
            true,
        );
    }

    // egui RichText::strong changes color, not font weight. Bind the shared
    // 700 headline face explicitly while keeping normal body text at 400.
    #[cfg(target_os = "linux")]
    if let Some(path) = fontconfig_match_bold_file(crate::glass_shell::FONT_SANS) {
        load_font_from_path(
            &mut fonts,
            &mut loaded_font_paths,
            &path,
            "reference_chrome_bold",
            &[egui::FontFamily::Name("reference-chrome-bold".into())],
            true,
        );
    }
    let configured_mono_family = cfg.get_font_family();
    let mono_loaded = load_first_matching_font(
        &mut fonts,
        &mut loaded_font_paths,
        &[
            configured_mono_family,
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Noto Sans Mono",
            "Noto Mono",
        ],
        &[
            "/usr/share/fonts/opentype/noto/NotoMono-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/opentype/dejavu/DejaVuSansMono.otf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/liberation-mono-fonts/LiberationMono-Regular.ttf",
        ],
        "monospace_unicode",
        &[egui::FontFamily::Monospace],
        true,
    );

    if !mono_loaded {
        eprintln!(
            "[Fonts] Warning: no monospace font file could be loaded for {}",
            configured_mono_family
        );
    }

    let cjk_fallbacks = load_matching_fallback_fonts(
        &mut fonts,
        &mut loaded_font_paths,
        &[
            // Prefer plain TTF/OTF fallbacks for the terminal GPU atlas. Some
            // rasterizers used below do not accept TTC collections directly.
            "Droid Sans Fallback",
            "Noto Sans CJK SC",
            "Noto Sans CJK",
            "Source Han Sans SC",
            "WenQuanYi Zen Hei",
            "AR PL UMing CN",
        ],
        &[
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
            "/usr/share/fonts/wenquanyi/wqy-zenhei.ttc",
            "/usr/share/fonts/google-noto-sans-cjk-fonts/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/google-noto-sans-cjk-vf-fonts/NotoSansCJK-VF.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/noto-cjk/NotoSansCJKsc-Regular.otf",
        ],
        "cjk",
        &[egui::FontFamily::Monospace, egui::FontFamily::Proportional],
    );

    if cjk_fallbacks.is_empty() {
        eprintln!("[Fonts] Warning: no CJK fallback font file could be loaded");
    }

    let symbol_fallbacks = load_matching_fallback_fonts(
        &mut fonts,
        &mut loaded_font_paths,
        &[
            // Nerd Fonts' icon-only cuts exist to be somebody's fallback, so
            // they come first; the patched text fonts carry the same icon set
            // and stand in when no Symbols cut is installed.
            "Symbols Nerd Font Mono",
            "Symbols Nerd Font",
            "JetBrainsMono Nerd Font Mono",
            "SauceCodePro Nerd Font Mono",
            "JetBrainsMono Nerd Font",
            "SauceCodePro Nerd Font",
            "Noto Sans Symbols 2",
            "Noto Sans Symbols",
            "DejaVu Sans",
            "Noto Emoji",
        ],
        &[
            "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/noto/NotoEmoji-Regular.ttf",
            "/usr/share/fonts/NerdFonts/SymbolsNerdFontMono-Regular.ttf",
            "/usr/share/fonts/NerdFonts/SymbolsNerdFont-Regular.ttf",
            "/usr/share/fonts/TTF/SymbolsNerdFontMono-Regular.ttf",
            "/usr/share/fonts/TTF/SymbolsNerdFont-Regular.ttf",
            "/usr/share/fonts/truetype/nerd-fonts/SymbolsNerdFontMono-Regular.ttf",
            "/usr/share/fonts/truetype/nerd-fonts/SymbolsNerdFont-Regular.ttf",
        ],
        "symbols",
        &[egui::FontFamily::Monospace, egui::FontFamily::Proportional],
    );

    if symbol_fallbacks.is_empty() {
        eprintln!("[Fonts] Warning: no symbol fallback font file could be loaded");
    }

    // Keep existing font priorities. International hostnames and filenames
    // need the same script coverage in the picker and the terminal atlas.
    let script_fallbacks = load_matching_fallback_fonts(
        &mut fonts,
        &mut loaded_font_paths,
        &[
            "Noto Sans Devanagari",
            "Noto Sans Bengali",
            "Noto Sans Thai",
        ],
        &[],
        "script",
        &[egui::FontFamily::Monospace, egui::FontFamily::Proportional],
    );

    // Try to load bold variant of the configured monospace font
    let bold_font_data: Option<Vec<u8>> = {
        let family = cfg.get_font_family();
        let bold_candidates = [
            family,
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Noto Sans Mono",
            "Noto Mono",
        ];
        let mut data = None;
        for candidate in &bold_candidates {
            if let Some(path) = fontconfig_match_bold_file(candidate) {
                match font_file::read_font_file(std::path::Path::new(&path)) {
                    Ok(bytes) => {
                        eprintln!("[Fonts] Loaded bold font: {}", path);
                        data = Some(bytes);
                        break;
                    }
                    Err(error) => {
                        eprintln!("[Fonts] Skipping bold candidate {}: {}", path, error);
                    }
                }
            }
        }
        if data.is_none() {
            eprintln!(
                "[Fonts] Warning: no bold font variant found, bold text will use regular weight"
            );
        }
        data
    };

    let mut organism_bold_fallbacks = fonts
        .families
        .get(&egui::FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();
    if let Some(bytes) = bold_font_data {
        fonts.font_data.insert(
            "organism-monospace-bold".to_owned(),
            egui::FontData::from_owned(bytes).into(),
        );
        organism_bold_fallbacks.insert(0, "organism-monospace-bold".to_owned());
    }
    fonts.families.insert(
        egui::FontFamily::Name("vim9-buffer-bold".into()),
        organism_bold_fallbacks.clone(),
    );
    fonts.families.insert(
        egui::FontFamily::Name("terminal-monospace-bold".into()),
        organism_bold_fallbacks.clone(),
    );
    fonts.families.insert(
        egui::FontFamily::Name("organism-monospace-bold".into()),
        organism_bold_fallbacks,
    );
    let chrome_fallbacks = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let chrome_bold = fonts
        .families
        .entry(egui::FontFamily::Name("reference-chrome-bold".into()))
        .or_default();
    for fallback in chrome_fallbacks {
        if !chrome_bold.contains(&fallback) {
            chrome_bold.push(fallback);
        }
    }
    if let (Some(render_state), Some(mono_font)) =
        (wgpu_render_state, fonts.font_data.get("monospace_unicode"))
    {
        let bold_font_data = fonts
            .font_data
            .get("organism-monospace-bold")
            .map(|font| font.font.as_ref());
        let fallback_font_data: Vec<_> = cjk_fallbacks
            .iter()
            .chain(symbol_fallbacks.iter())
            .chain(script_fallbacks.iter())
            .filter_map(|name| fonts.font_data.get(name))
            .cloned()
            .collect();
        if let Some(path) = fontconfig_match_family_file("Noto Color Emoji") {
            gpu::emoji::register(path.into());
        }
        let font_size_px = cfg.font_size * ctx.pixels_per_point();
        let atlas = create_font_backend(
            &render_state.device,
            &render_state.queue,
            cfg,
            mono_font.font.as_ref(),
            bold_font_data,
            &fallback_font_data,
            font_size_px,
        );
        let pipeline =
            gpu::pipeline::GridPipeline::new(&render_state.device, render_state.target_format);

        let mut renderer = render_state.renderer.write();
        if let Some(gpu_res) = renderer
            .callback_resources
            .get_mut::<gpu::callback::GpuResources>()
        {
            gpu_res.replace_font_resources(atlas, pipeline);
        } else {
            let gpu_resources =
                gpu::callback::GpuResources::new(atlas, pipeline, &render_state.device);
            renderer.callback_resources.insert(gpu_resources);
        }

        eprintln!(
            "[GPU] Configured GPU terminal renderer (font_size_px={:.1})",
            font_size_px
        );
    } else {
        eprintln!("[Renderer] Using low-memory Glow renderer; terminal GPU callbacks disabled");
    }
    ctx.set_fonts(fonts);
}

fn apply_theme_visuals(ctx: &egui::Context, _theme: &theme::Theme) {
    // The upgraded workspace has its own glass identity. Terminal themes are
    // applied by the terminal renderer, not by floating workspace controls.
    ctx.set_visuals(theme::workspace_visuals());
}

fn main() -> Result<(), eframe::Error> {
    if let Some(code) = jterm_core::agent_workspace::run_embedded_if_requested() {
        std::process::exit(code);
    }
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    if let Some(result) = jterm_core::vim9::forward_shell_vim(&args) {
        let status = result.unwrap_or_else(|error| {
            eprintln!("ember: {error}");
            1
        });
        std::process::exit(status);
    }
    if let Some(message) = terminal_launch::standalone_info(&args) {
        println!("{message}");
        return Ok(());
    }
    // Keep operational failures observable by default while allowing
    // `RUST_LOG=ember=debug` (or any normal env_logger filter) to opt into
    // deeper diagnostics.
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .format_timestamp_millis()
        .try_init();

    // 设置panic hook，记录panic信息
    // 注意：panic时Drop可能不会被调用，但我们依赖PR_SET_PDEATHSIG确保子进程退出
    std::panic::set_hook(Box::new(|panic_info| {
        eprintln!("[PANIC] ember panicked: {}", panic_info);
        eprintln!("[PANIC] Child jsh processes should exit due to PR_SET_PDEATHSIG");
    }));

    // 设置信号处理，确保收到SIGINT/SIGTERM时能正常清理
    setup_signal_handlers();

    // Shared jterm_core modules brand themselves per app (env prefixes,
    // prompt strings) from this identity.
    jterm_core::identity::init(jterm_core::identity::AppIdentity {
        app_name: "ember",
        app_id: "io.github.beamiter.ember",
        // Reported to every child shell as TERM_PROGRAM_VERSION by
        // jterm_core::child_env, so it has to be this crate's version and not
        // the core library's.
        app_version: env!("CARGO_PKG_VERSION"),
    });

    let launch = terminal_launch::Launch::current();
    let mut cfg = config::Config::load();
    cfg.active_tab_mode = launch.mode;

    let renderer = match cfg.app_renderer {
        config::AppRendererType::Glow => eframe::Renderer::Glow,
        config::AppRendererType::Wgpu => eframe::Renderer::Wgpu,
    };
    // Ask for an alpha-capable surface on both backends. Glow used to be
    // excluded, which silently turned the whole `opacity` feature into a no-op
    // whenever the config (or the wgpu fallback) picked it: the clear color
    // and background alpha are only visible through a transparent window.
    let transparent = true;

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([cfg.initial_width, cfg.initial_height])
        // The desktop shell matches a window to its .desktop entry by app_id,
        // so this has to be the entry's basename or the shell shows an
        // unbranded, unpinnable window instead of ember. egui sets it as
        // winit's Wayland window name, which winit also reports as the X11
        // WM_CLASS general class, so `StartupWMClass` in the entry is this same
        // string rather than the program name a GTK app would report.
        .with_app_id(WINDOW_APP_ID)
        .with_transparent(transparent)
        .with_decorations(false);

    // The .desktop entry only covers windows the shell can match to it. Without
    // an icon of its own the window has no _NET_WM_ICON at all, so anything
    // else — a bare `cargo run`, a session where the entry is not installed —
    // falls back to a blank placeholder in the dock and the window switcher.
    match eframe::icon_data::from_png_bytes(WINDOW_ICON_PNG) {
        Ok(icon) => viewport = viewport.with_icon(icon),
        Err(err) => log::warn!("Failed to decode the embedded window icon: {err}"),
    }

    // Request dual-source blending when the adapter offers it: the terminal
    // foreground pipeline then applies per-channel (LCD subpixel) glyph alpha
    // over transparent default-background cells. Wrap egui's default
    // device_descriptor so its limits/feature choices are preserved.
    // eframe's winit integration fills in the display handle automatically
    // when it is left empty.
    let mut wgpu_setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    let base_device_descriptor = std::sync::Arc::clone(&wgpu_setup.device_descriptor);
    wgpu_setup.device_descriptor = std::sync::Arc::new(move |adapter| {
        let mut descriptor = base_device_descriptor(adapter);
        if adapter
            .features()
            .contains(wgpu::Features::DUAL_SOURCE_BLENDING)
        {
            descriptor.required_features |= wgpu::Features::DUAL_SOURCE_BLENDING;
        }
        descriptor
    });

    let wgpu_setup = egui_wgpu::WgpuSetup::CreateNew(wgpu_setup);
    #[cfg(all(target_os = "linux", feature = "vaapi-dmabuf"))]
    let wgpu_setup = if matches!(renderer, eframe::Renderer::Wgpu) {
        ui::vaapi_setup(&wgpu_setup).unwrap_or(wgpu_setup)
    } else {
        wgpu_setup
    };
    let options = eframe::NativeOptions {
        viewport,
        renderer,
        wgpu_options: egui_wgpu::WgpuConfiguration {
            wgpu_setup,
            ..Default::default()
        },
        ..Default::default()
    };

    let cfg = std::sync::Arc::new(cfg);

    let result = eframe::run_native(
        "Ember",
        options,
        Box::new(move |cc| {
            let cfg_clone = cfg.clone();
            // Set UI scale: use config value if provided, otherwise use native DPI
            let scale = cfg_clone
                .ui_scale
                .unwrap_or_else(|| cc.egui_ctx.native_pixels_per_point().unwrap_or(1.0));
            cc.egui_ctx.set_pixels_per_point(scale);
            // Font/UI zoom is owned by the configurable `font:*` commands and
            // Ctrl+wheel. egui's built-in keyboard zoom must be off: its
            // shortcut matching tolerates extra modifiers, so it would also
            // fire on Ctrl+Alt+=/- (the opacity chords) and rescale the UI.
            cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
            configure_fonts_and_gpu(&cc.egui_ctx, cc.wgpu_render_state.as_ref(), &cfg_clone);
            let initial_theme = theme::Theme::get_theme(&cfg_clone.theme).unwrap_or_default();
            apply_theme_visuals(&cc.egui_ctx, &initial_theme);

            TerminalApp::new(
                &cfg_clone,
                launch.no_restore,
                cc.egui_ctx.clone(),
                cc.wgpu_render_state.clone(),
            )
            .map(|mut app| {
                app.renderer.configure_glow_wallpaper(cc);
                if !launch.terminal_only() {
                    let wake = crate::runtime_wake::egui_wake(cc.egui_ctx.clone());
                    if let Err(error) = jterm_core::vim9::set_shell_vim_wake(wake) {
                        log::warn!("Could not register the Vim9 shell host wake: {error}");
                    }
                }
                use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
                let native = cc
                    .window_handle()
                    .ok()
                    .and_then(|handle| match handle.as_raw() {
                        RawWindowHandle::Xlib(handle) => {
                            Some(widen_native_window_id(handle.window))
                        }
                        RawWindowHandle::Xcb(handle) => Some(handle.window.get() as u64),
                        _ => None,
                    });
                #[cfg(target_os = "linux")]
                {
                    if cc
                        .window_handle()
                        .is_ok_and(|h| matches!(h.as_raw(), RawWindowHandle::Wayland(_)))
                    {
                        app.last_wayland_frame = Some(Instant::now());
                    }
                    app.organism
                        .eva
                        .configure_native_x11_owner(native, cc.winit_window());
                    if native.is_some() {
                        app.output_redraw = cc.wgpu_render_state.as_ref().and_then(|state| {
                            let info = state.adapter.get_info();
                            app::output_redraw::OutputRedraw::for_x11(
                                info.backend,
                                info.vendor,
                                info.device_type,
                            )
                        });
                    }
                }
                app.init_desktop_sessions(native, &cc.egui_ctx);
                Box::new(app) as Box<dyn eframe::App>
            })
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })
        }),
    );
    if result.is_ok() {
        let code = VIM9_SHELL_EXIT_STATUS.load(Ordering::Relaxed);
        if code >= 0 {
            std::process::exit(code);
        }
    }
    result
}

// TerminalApp struct definition moved to app::state module
use app::state::TerminalApp;

// normalize_terminal_shortcut_events moved to app::events module

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PasteOrigin {
    Clipboard,
    PromptInsert,
    SelectionReplacement,
}

#[derive(Debug)]
enum PasteRequestError {
    Unsafe(crate::review_text::ReviewTextError),
    Write(PasteWriteError),
    ImageTargetChanged,
}

#[derive(Debug)]
enum PasteWriteError {
    /// An older session-scoped input edge/reply still owns delivery order.
    Busy,
    Write(crate::shell::ShellWriteError),
}

impl PasteWriteError {
    fn is_retryable(&self) -> bool {
        matches!(self, Self::Busy) || matches!(self, Self::Write(error) if error.is_backpressure())
    }
}

impl std::fmt::Display for PasteWriteError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => formatter.write_str("older terminal input is still pending"),
            Self::Write(error) => error.fmt(formatter),
        }
    }
}

fn ensure_direct_paste_route_available(
    direct_input_blocked: bool,
    pending_input: bool,
) -> Result<(), PasteWriteError> {
    if direct_input_blocked || pending_input {
        Err(PasteWriteError::Busy)
    } else {
        Ok(())
    }
}

impl std::fmt::Display for PasteRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsafe(error) => write!(formatter, "unsafe prompt text: {error}"),
            Self::Write(error) => error.fmt(formatter),
            Self::ImageTargetChanged => formatter.write_str("Codex image paste target changed"),
        }
    }
}

impl std::error::Error for PasteRequestError {}

fn paste_requires_confirmation(
    origin: PasteOrigin,
    configured: bool,
    risk: &jterm_core::pty_input::PasteRisk,
    had_visual_spoofing: bool,
) -> bool {
    (origin == PasteOrigin::Clipboard && had_visual_spoofing)
        || (configured
            && jterm_core::pty_input::should_confirm(
                risk,
                crate::app::state::PASTE_CONFIRM_THRESHOLD_BYTES,
            ))
}

/// ember's side of the shared paste policy.
///
/// `SendVerbatim` is this app's long-standing behaviour: a multiline payload is
/// never truncated, because the confirmation modal — not silent mangling — is
/// what stands between the clipboard and the shell.
///
/// The pinned core's `prompt_insert` policy preserves control bytes, so it is
/// a trusted *post-validation* boundary, never an input classifier. The Files
/// sidebar reaches it only after `sanitize_prompt_payload` strips C0/C1 and
/// rejects hidden Unicode; Agent commands reach it only after strict proposal
/// validation. Clipboard/search bytes use the de-fanging policy as well.
fn paste_policy(submit_after_paste: bool) -> jterm_core::pty_input::PastePolicy {
    use jterm_core::pty_input::{PastePolicy, UnbracketedMultiline::SendVerbatim};
    if submit_after_paste {
        PastePolicy {
            submit: true,
            ..PastePolicy::prompt_insert(SendVerbatim)
        }
    } else {
        PastePolicy::clipboard(SendVerbatim)
    }
}

/// The payload exactly as the child will receive it, minus the framing: line
/// endings folded and every embedded ESC[200~/ESC[201~ removed, however many
/// passes that takes.
///
/// `bracketed: false` with `SendVerbatim` is the combination that neither frames
/// nor truncates, so this is normalization only. It is what the confirmation
/// modal previews and what gets framed on delivery.
///
/// The loop is the load-bearing part. `jterm_core`'s de-fanging deletes a marker
/// and resumes *after* it, so deleting an inner marker can splice the bytes
/// around it into a new one: `ESC [` + `ESC [ 2 0 1 ~` + `2 0 1 ~` becomes a
/// live `ESC[201~` after a single pass. Under a policy that keeps control bytes
/// (`prompt_insert`: the sidebar `cd`, command replay, an approved agent
/// command) that reconstituted terminator would then be framed and would close
/// the frame early — the very bracketed-paste injection this encoder exists to
/// prevent. Nesting can be arbitrarily deep, so run to a fixed point.
fn defanged_paste_body(text: &str, policy: jterm_core::pty_input::PastePolicy) -> String {
    use jterm_core::pty_input::{encode_paste, PasteModes};
    let unframed = PasteModes { bracketed: false };
    let mut body = encode_paste(text, unframed, policy).echo_text;
    // Every pass that changes anything deletes at least six bytes, so the
    // original length bounds the iteration count; the cap only guards against a
    // future encoder whose passes are not strictly shrinking.
    for _ in 0..body.len() {
        let next = encode_paste(&body, unframed, policy).echo_text;
        if next == body {
            break;
        }
        body = next;
    }
    body
}

/// [`defanged_paste_body`] under the policy ember uses for a clipboard paste
/// (or, when `submit_after_paste`, for a command this app composed itself).
fn normalized_paste_body(text: &str, submit_after_paste: bool) -> String {
    defanged_paste_body(text, paste_policy(submit_after_paste))
}

/// Bytes for a command this app submits on the user's behalf — currently the
/// Agent panel's approved suggestion.
///
/// Goes through the shared encoder for the same reason every other writer does:
/// the text is model output that a human only skimmed, so an `ESC[201~` in it
/// must not be able to close the frame and turn the remainder into typed
/// commands. The submitting CR lands outside the frame.
fn encode_submitted_command(command: &str, bracketed: bool) -> Vec<u8> {
    let policy = paste_policy(true);
    jterm_core::pty_input::encode_paste(
        &defanged_paste_body(command, policy),
        jterm_core::pty_input::PasteModes { bracketed },
        policy,
    )
    .bytes
}

/// Encode `text` for the child's *current* bracketed-paste mode and atomically
/// admit it to the shell writer. A caller-provided session ordering gate keeps
/// this direct delivery behind older mouse/protocol traffic.
///
/// DECSET 2004 is read here, at delivery time, and nowhere else. The
/// confirmation modal can stay open for arbitrarily many frames, and a shell
/// that enters or leaves bracketed-paste mode while it is up (finishing a
/// `vim`, starting one) would otherwise have its payload framed for the mode
/// that was advertised when the dialog opened: an unframed body pasted with
/// ESC[200~ in front of it lands as literal garbage, and a framed body sent
/// unframed executes every line.
fn write_paste_to_session(
    session: &mut Session,
    text: &str,
    submit_after_paste: bool,
    direct_input_blocked: bool,
) -> Result<bool, PasteWriteError> {
    // Do not pre-encode into pending_input: DECSET 2004 can change while an
    // OSC paste worker or an older user-input retry owns the route. Keeping
    // normalized source in the confirmation flow lets retry encode against
    // the mode that is actually live at delivery time.
    ensure_direct_paste_route_available(direct_input_blocked, !session.pending_input.is_empty())?;
    let bracketed = {
        let terminal = session.terminal.lock();
        terminal.is_bracketed_paste_enabled()
    };
    let policy = paste_policy(submit_after_paste);
    // De-fanged to a fixed point *before* framing, so nothing this function
    // frames can still contain a terminator. Callers hand us an already-stable
    // body, which makes this pass a no-op for them; doing it here anyway is what
    // keeps the guarantee a property of the writer rather than of its callers.
    let paste = jterm_core::pty_input::encode_paste(
        &defanged_paste_body(text, policy),
        jterm_core::pty_input::PasteModes { bracketed },
        policy,
    );
    if paste.is_empty() {
        return Ok(false);
    }
    session
        .shell
        .write_paste(&paste.bytes)
        .map_err(PasteWriteError::Write)?;
    let mut terminal = session.terminal.lock();
    terminal.note_user_input(&paste.bytes);
    drop(terminal);
    session.scroll_after_input();
    Ok(true)
}

fn clipboard_paste(
    clipboard: Option<&ClipboardManager>,
    session: &Session,
    host_text: Option<String>,
) -> Result<TerminalPaste, String> {
    if let Some(text) = host_text {
        // The platform already read this paste. A second lookup could block,
        // fail without command-line helpers, or read a newer selection.
        if text.len() > clipboard::MAX_CLIPBOARD_READ_BYTES {
            return Err("Paste failed: clipboard text exceeds the size limit".into());
        }
        return Ok(TerminalPaste::Text(text));
    }
    let image_shortcut = session.terminal.lock().codex_image_paste_flags().is_some();
    clipboard
        .ok_or("Clipboard is unavailable")?
        .terminal_paste(image_shortcut)
        .map_err(|error| format!("Paste failed: {error}"))
}

fn paste_clipboard_into_session(
    session: &mut Session,
    paste: TerminalPaste,
    paste_confirm: bool,
    direct_input_blocked: bool,
    pending: &mut Option<crate::app::state::PendingPasteConfirm>,
    #[cfg(target_os = "linux")] remote: &mut Option<ssh_image::Pending>,
    #[cfg(target_os = "linux")] barriers: &crate::session_manager::SessionInputBarriers,
) -> Result<bool, PasteRequestError> {
    if let TerminalPaste::Text(text) = paste {
        return paste_text_into_session(
            session,
            text,
            paste_confirm,
            PasteOrigin::Clipboard,
            false,
            direct_input_blocked,
            pending,
        );
    }
    // Keep the entire synthetic chord behind older input. It is an application
    // key, never bracketed text, binary data or an OSC read capability.
    ensure_direct_paste_route_available(direct_input_blocked, !session.pending_input.is_empty())
        .map_err(PasteRequestError::Write)?;
    let flags = session
        .terminal
        .lock()
        .codex_image_paste_flags()
        .ok_or(PasteRequestError::ImageTargetChanged)?;
    #[cfg(target_os = "linux")]
    if let Some(target) = jterm_core::ssh_image::Target::observe(session.get_shell_pid()) {
        if remote.is_some() {
            return Err(PasteRequestError::Write(PasteWriteError::Busy));
        }
        *remote = Some(ssh_image::Pending::start(session, target, barriers)?);
        return Ok(true);
    }
    let key = jterm_engine::input::codex_image_paste(flags);
    session
        .shell
        .write(&key)
        .map_err(|e| PasteRequestError::Write(PasteWriteError::Write(e)))?;
    session.terminal.lock().note_user_input(&key);
    session.scroll_after_input();
    Ok(true)
}

fn paste_text_into_session(
    session: &mut Session,
    text: String,
    paste_confirm: bool,
    origin: PasteOrigin,
    submit_after_paste: bool,
    direct_input_blocked: bool,
    pending_paste_confirm: &mut Option<crate::app::state::PendingPasteConfirm>,
) -> Result<bool, PasteRequestError> {
    // Classify the clipboard as it arrived: `should_confirm` also trips on an
    // embedded paste marker, which the encoder below defuses but the user still
    // deserves to be told about.
    let risk = jterm_core::pty_input::classify_paste(&text);
    let (max_bytes, disposition) = match origin {
        PasteOrigin::Clipboard => (
            usize::MAX,
            crate::review_text::VisualSpoofDisposition::PreserveForConfirmation,
        ),
        PasteOrigin::PromptInsert | PasteOrigin::SelectionReplacement => (
            crate::review_text::MAX_PROMPT_INSERT_BYTES,
            crate::review_text::VisualSpoofDisposition::Reject,
        ),
    };
    let sanitized = crate::review_text::sanitize_prompt_payload(&text, max_bytes, disposition)
        .map_err(PasteRequestError::Unsafe)?;
    let body = normalized_paste_body(&sanitized.text, submit_after_paste);
    if body.is_empty() {
        return Ok(false);
    }
    let session_id = session.metadata.session_id.clone();

    if paste_requires_confirmation(origin, paste_confirm, &risk, sanitized.had_visual_spoofing) {
        *pending_paste_confirm = Some(crate::app::state::PendingPasteConfirm {
            origin,
            decision_armed: false,
            text: body,
            session_id,
            risk,
            submit_after_paste,
            had_visual_spoofing: sanitized.had_visual_spoofing,
        });
        return Ok(true);
    }

    // Retain the normalized source until the all-or-nothing shell enqueue
    // succeeds. On transient backpressure the confirmation flow becomes a
    // durable retry surface even when confirmations were otherwise off.
    match write_paste_to_session(session, &body, submit_after_paste, direct_input_blocked) {
        Ok(delivered) => Ok(delivered),
        Err(error) => {
            if error.is_retryable() {
                *pending_paste_confirm = Some(crate::app::state::PendingPasteConfirm {
                    origin,
                    decision_armed: false,
                    text: body,
                    session_id,
                    risk,
                    submit_after_paste,
                    had_visual_spoofing: sanitized.had_visual_spoofing,
                });
            }
            Err(PasteRequestError::Write(error))
        }
    }
}

fn osc_5522_packet(metadata: &str, payload: Option<&str>) -> Vec<u8> {
    let mut packet = Vec::new();
    packet.extend_from_slice(b"\x1b]5522;");
    packet.extend_from_slice(metadata.as_bytes());
    if let Some(payload) = payload {
        packet.extend_from_slice(b";");
        packet.extend_from_slice(payload.as_bytes());
    }
    packet.extend_from_slice(b"\x1b\\");
    packet
}

const OSC_5522_DATA_CHUNK_BYTES: usize = 4096;
const MAX_OSC_5522_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

struct ClipboardRequestGuard(Arc<std::sync::atomic::AtomicBool>);

impl Drop for ClipboardRequestGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn enqueue_terminal_protocol_response(
    response_tx: &ProtocolResponseSender,
    terminal: &Arc<ParkingMutex<TerminalState>>,
    response: Vec<u8>,
    context: &str,
) {
    if let Err((error, response)) = response_tx.try_enqueue_critical(response) {
        if error == ProtocolResponseQueueError::Full {
            // The parser pump stops while the per-session queue is non-empty,
            // so this bounded batch is retried before any newer PTY requests
            // are accepted. Prepend to preserve response order.
            let mut terminal = terminal.lock();
            response_tx.restore_terminal_output(&mut terminal, response);
        } else {
            log::debug!("{context} cancelled: {error}");
        }
    }
}

/// Worker responses wait for space in the bounded per-session protocol FIFO,
/// so transient shell-writer pressure cannot lose an accepted query. The
/// clipboard reader is globally single-flight and closing a session wakes the
/// waiter. Only a permanently oversized response is replaced with the small
/// protocol-specific failure response.
fn enqueue_worker_protocol_response(
    response_tx: &ProtocolResponseSender,
    response: Vec<u8>,
    fallback: Vec<u8>,
    context: &str,
) {
    match response_tx.enqueue_blocking(response) {
        Ok(()) => {}
        Err(ProtocolResponseQueueError::Closed) => {
            log::debug!("{context} target session closed before its response was queued");
        }
        Err(error) => {
            log::warn!("{context} response replaced by bounded fallback: {error}");
            if let Err(fallback_error) = response_tx.enqueue_blocking(fallback) {
                log::debug!("{context} fallback was cancelled: {fallback_error}");
            }
        }
    }
}

fn send_osc5522_worker_response(
    response_tx: &ProtocolResponseSender,
    read_allowed: &AtomicBool,
    response: Vec<u8>,
) {
    let refusal = osc_5522_packet("type=read:status=EPERM", None);
    // The MIME read may finish after settings revoke clipboard access. The
    // session FIFO rechecks this same permission after every capacity wait.
    match response_tx.enqueue_clipboard_response(response, refusal.clone(), read_allowed) {
        Ok(()) => {}
        Err(ProtocolResponseQueueError::Closed) => {
            log::debug!("OSC 5522 target session closed before its response was queued");
        }
        Err(error) => {
            log::warn!("OSC 5522 response replaced by bounded fallback: {error}");
            if let Err(fallback_error) = response_tx.enqueue_clipboard_response(
                osc_5522_packet("type=read:status=EBUSY", None),
                refusal,
                read_allowed,
            ) {
                log::debug!("OSC 5522 fallback was cancelled: {fallback_error}");
            }
        }
    }
}

fn service_osc5522_clipboard_requests(
    clipboard_available: bool,
    read_allowed: &Arc<AtomicBool>,
    in_flight: &Arc<AtomicBool>,
    terminal: Arc<ParkingMutex<TerminalState>>,
    response_tx: ProtocolResponseSender,
    mut requests: Vec<terminal::ClipboardReadRequest>,
) {
    if requests.is_empty() {
        return;
    }
    if !clipboard_available {
        for _ in &requests {
            enqueue_terminal_protocol_response(
                &response_tx,
                &terminal,
                osc_5522_packet("type=read:status=ENOSYS", None),
                "OSC 5522 ENOSYS response",
            );
        }
        return;
    }
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        for _ in &requests {
            enqueue_terminal_protocol_response(
                &response_tx,
                &terminal,
                osc_5522_packet("type=read:status=EBUSY", None),
                "OSC 5522 busy response",
            );
        }
        return;
    }

    let read_allowed = Arc::clone(read_allowed);
    let in_flight_for_thread = Arc::clone(in_flight);
    let error_tx = response_tx.clone();
    let error_terminal = Arc::clone(&terminal);
    let request_count = requests.len();
    let spawn_result = std::thread::Builder::new()
        .name("clipboard-request-handler".to_string())
        .spawn(move || {
            let _guard = ClipboardRequestGuard(in_flight_for_thread);
            let Ok(clipboard) = ClipboardManager::new() else {
                crate::debug_log!("[OSC5522] Failed to create clipboard manager");
                for _ in 0..request_count {
                    send_osc5522_worker_response(
                        &response_tx,
                        &read_allowed,
                        osc_5522_packet("type=read:status=ENOSYS", None),
                    );
                }
                return;
            };

            for request in requests.drain(..) {
                let terminal::ClipboardReadKind::MimeData(mime_type) = request.kind;
                let data = clipboard.read_mime(&mime_type).unwrap_or_default();
                let response = if data.is_empty() {
                    osc_5522_packet("type=read:status=ENOSYS", None)
                } else {
                    clipboard_5522_response_for_mime(&mime_type, &data)
                };
                crate::debug_log!(
                    "[OSC5522] responding to mime request mime={} bytes={}",
                    mime_type,
                    data.len()
                );
                send_osc5522_worker_response(&response_tx, &read_allowed, response);
            }
        });
    if let Err(error) = spawn_result {
        in_flight.store(false, Ordering::Release);
        log::warn!("failed to spawn OSC 5522 clipboard handler: {error}");
        for _ in 0..request_count {
            enqueue_terminal_protocol_response(
                &error_tx,
                &error_terminal,
                osc_5522_packet("type=read:status=ENOSYS", None),
                "OSC 5522 spawn-error response",
            );
        }
    }
}

fn clipboard_5522_response_for_mime(mime_type: &str, data: &[u8]) -> Vec<u8> {
    clipboard_5522_response_for_mime_with_limit(mime_type, data, MAX_OSC_5522_RESPONSE_BYTES)
}

fn clipboard_5522_response_for_mime_with_limit(
    mime_type: &str,
    data: &[u8],
    max_bytes: usize,
) -> Vec<u8> {
    if data.len() > max_bytes {
        // OSC 5522 has no dedicated "too large" read error. EPERM is the
        // closest truthful response: terminal policy denied this read.
        return osc_5522_packet("type=read:status=EPERM", None);
    }

    let encoded_mime = base64::engine::general_purpose::STANDARD.encode(mime_type.as_bytes());
    let mut output = Vec::new();
    output.extend_from_slice(&osc_5522_packet("type=read:status=OK", None));
    for chunk in data.chunks(OSC_5522_DATA_CHUNK_BYTES) {
        let encoded_data = base64::engine::general_purpose::STANDARD.encode(chunk);
        output.extend_from_slice(&osc_5522_packet(
            &format!("type=read:status=DATA:mime={}", encoded_mime),
            Some(&encoded_data),
        ));
    }
    output.extend_from_slice(&osc_5522_packet("type=read:status=DONE", None));
    output
}

fn link_at_pointer(
    links: &[link::Link],
    pointer: egui::Pos2,
    content_rect: egui::Rect,
    char_width: f32,
    line_height: f32,
    viewport: &terminal::ProjectedViewport,
) -> Option<link::Link> {
    let cols = viewport.columns();
    let rows = viewport.rows();
    if !content_rect.contains(pointer) || cols == 0 || rows == 0 {
        return None;
    }
    let (row, col) =
        grid_position_from_content(pointer, content_rect, char_width, line_height, cols, rows);
    if viewport.is_transformed()
        && viewport
            .raw_anchor_at(terminal::DisplayPoint::new(row, col))
            .is_none()
    {
        return None;
    }
    links
        .iter()
        .find(|link| link.line == row && col >= link.col_start && col < link.col_end)
        .cloned()
}

fn link_at_renderer_pointer(
    links: &[link::Link],
    renderer: &TerminalRenderer,
    position: egui::Pos2,
    viewport: &terminal::ProjectedViewport,
) -> Option<link::Link> {
    link_at_pointer(
        links,
        renderer.canvas_pointer_position(position),
        renderer.canvas_mapping_rect(renderer.last_content_rect?),
        renderer.char_width,
        renderer.line_height,
        viewport,
    )
}

fn sandbox_link_at_pointer(
    terminal: &TerminalState,
    viewport: &terminal::ProjectedViewport,
    renderer: &TerminalRenderer,
    origin: egui::Pos2,
) -> Option<link::Link> {
    let rect = renderer.last_content_rect?;
    if !rect.contains(origin) || !viewport.is_available() || viewport.is_transformed() {
        return None;
    }
    let (cols, rows) = terminal.get_dimensions();
    let (row, col) = ui::grid_position_from_content(
        renderer.canvas_pointer_position(origin),
        renderer.canvas_mapping_rect(rect),
        renderer.char_width,
        renderer.line_height,
        cols,
        rows,
    );
    let cells = viewport.cells().get(row)?;
    let mut text = String::new();
    let mut hit = None;
    for (x, cell) in cells.iter().enumerate() {
        if cell.flags.wide_continuation() {
            continue;
        }
        if cell.flags.concealed() {
            return None;
        }
        if x == col || (cell.flags.wide() && x + 1 == col) {
            hit = Some(text.chars().count());
        }
        if let Some(cluster) = terminal.native_grapheme_paint_text(viewport, row, x).ok()? {
            text.push_str(cluster);
        } else {
            text.push(cell.character);
        }
    }
    let uri = crate::codex_preview::sandbox::link_at(&text, hit?)?;
    Some(link::Link {
        group: None,
        line: row,
        col_start: col,
        col_end: col + 1,
        link_type: link::LinkType::Url,
        text: uri.into(),
        location: None,
    })
}

fn projected_viewport_for_session(
    session: &mut Session,
    renderer: &TerminalRenderer,
) -> terminal::ProjectedViewport {
    let terminal = Arc::clone(&session.terminal);
    // Native Block headers already separate commands. Do not add a whole
    // terminal-height blank row on top of their small paint-only edge gap.
    // Chat retains its independent capsule spacing.
    session
        .projection_policy
        .set_block_spacing(renderer.block_spacer_rows());
    session
        .projection_policy
        .set_block_chrome(renderer.block_mode && !renderer.continuous_block, 0);
    session
        .projection_policy
        .set_retain_identity_canvas(renderer.continuous_block);
    session.projection_policy.set_chat_mode(renderer.chat_mode);
    let policy = &session.projection_policy;
    let view_state = &mut session.projection_view_state;
    let mut terminal = terminal.lock();
    renderer.projected_viewport_with_state(&mut terminal, policy, view_state)
}

fn projected_cursor_visible_for_session(
    session: &mut Session,
    renderer: &TerminalRenderer,
) -> bool {
    let viewport = projected_viewport_for_session(session, renderer);
    session
        .terminal
        .lock()
        .is_projected_cursor_visible(&viewport)
}

fn application_cell_at_pointer(
    pointer: egui::Pos2,
    content_rect: egui::Rect,
    char_width: f32,
    line_height: f32,
    viewport: &terminal::ProjectedViewport,
) -> Option<(usize, usize)> {
    let cols = viewport.columns();
    let rows = viewport.rows();
    if cols == 0 || rows == 0 {
        return None;
    }
    let (row, col) =
        grid_position_from_content(pointer, content_rect, char_width, line_height, cols, rows);
    viewport.application_cell(terminal::DisplayPoint::new(row, col))
}

#[allow(clippy::too_many_arguments)]
fn application_mouse_position(
    space: MouseReportSpace,
    pointer: egui::Pos2,
    renderer: &TerminalRenderer,
    content_rect: egui::Rect,
    char_width: f32,
    line_height: f32,
    viewport: &terminal::ProjectedViewport,
    pixels_per_point: f32,
) -> Option<MousePosition> {
    let mapped_pointer = renderer.canvas_pointer_position(pointer);
    match space {
        MouseReportSpace::Cells => application_cell_at_pointer(
            mapped_pointer,
            renderer.canvas_mapping_rect(content_rect),
            char_width,
            line_height,
            viewport,
        )
        .map(|(row, column)| MousePosition::Cell { column, row }),
        MouseReportSpace::Pixels(Some(pixels)) => {
            let rect = renderer
                .last_content_rect
                .filter(|rect| rect.contains(pointer))?;
            pixels.position_at(
                mapped_pointer,
                renderer.canvas_mapping_rect(rect),
                egui::vec2(renderer.char_width, renderer.line_height),
                pixels_per_point,
                viewport,
            )
        }
        MouseReportSpace::Pixels(None) => None,
    }
}

/// Display-only block chrome cannot inject a PRIMARY/clipboard paste.
/// Real history rows remain eligible inside the terminal content rectangle.
fn pointer_is_block_decoration(
    pointer: egui::Pos2,
    content_rect: egui::Rect,
    char_width: f32,
    line_height: f32,
    viewport: &terminal::ProjectedViewport,
) -> bool {
    if !content_rect.contains(pointer) || !line_height.is_finite() || line_height <= 0.0 {
        return false;
    }
    let (row, _) = grid_position_from_content(
        pointer,
        content_rect,
        char_width,
        line_height,
        viewport.columns(),
        viewport.rows(),
    );
    matches!(
        viewport.row_kind(row),
        Some(
            terminal::ProjectedRowKind::BlockSpacer { .. }
                | terminal::ProjectedRowKind::BlockHeader { .. }
                | terminal::ProjectedRowKind::CompanionStatus { .. }
                | terminal::ProjectedRowKind::CollapsedSummary { .. }
        )
    )
}

/// Admission is evaluated at each native button event, including its own Shift
/// modifier. A later pointer position or modifier cannot turn an outside/app
/// press into a host paste gesture in the same frame. Motion has no modifier
/// payload (`None`), so it can only cancel on geometry/decoration; it never arms
/// a gesture or changes the button events' ownership decision.
fn middle_paste_event_eligible(
    renderer: &TerminalRenderer,
    terminal: &TerminalState,
    viewport: &terminal::ProjectedViewport,
    pos: egui::Pos2,
    modifiers: Option<egui::Modifiers>,
) -> bool {
    if terminal.projection_unavailable().is_some() || !viewport.is_available() {
        return false;
    }
    let Some(content_rect) = renderer.last_content_rect.filter(|rect| {
        rect.is_finite()
            && rect.contains(pos)
            && renderer.char_width.is_finite()
            && renderer.char_width > 0.0
            && renderer.line_height.is_finite()
            && renderer.line_height > 0.0
    }) else {
        return false;
    };
    let (row, column) = crate::ui::grid_position_from_content(
        renderer.canvas_pointer_position(pos),
        renderer.canvas_mapping_rect(content_rect),
        renderer.char_width,
        renderer.line_height,
        viewport.columns(),
        viewport.rows(),
    );
    (!viewport.is_transformed()
        || viewport
            .raw_anchor_at(terminal::DisplayPoint::new(row, column))
            .is_some())
        && !pointer_is_block_decoration(
            renderer.canvas_pointer_position(pos),
            renderer.canvas_mapping_rect(content_rect),
            renderer.char_width,
            renderer.line_height,
            viewport,
        )
        && modifiers.is_none_or(|modifiers| {
            !terminal.is_mouse_enabled()
                || modifiers.shift
                || !renderer.pointer_app_mouse_eligible_projected(terminal, viewport, pos)
        })
}

/// Host PRIMARY paste owns a gesture separately from the application's mouse
/// capture. Neither projection changes nor an initially synthetic press can
/// migrate into permission to paste on release.
#[derive(Clone, Debug, PartialEq)]
struct MiddlePastePress {
    session_id: String,
    terminal: usize,
    projection: terminal::ProjectionCacheKey,
    content_rect: egui::Rect,
    metrics: [u32; 2],
}

fn track_middle_paste_gesture(
    press: &mut Option<MiddlePastePress>,
    current: &MiddlePastePress,
    host_allowed: bool,
    eligible_at: impl Fn(egui::Pos2, Option<egui::Modifiers>) -> bool,
    events: &[egui::Event],
    clicked: bool,
    down: bool,
) -> bool {
    if !host_allowed || press.as_ref().is_some_and(|origin| origin != current) {
        *press = None;
    }
    let mut accepted = false;
    for event in events {
        match event {
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Middle,
                pressed: true,
                modifiers,
            } => {
                accepted = false;
                *press =
                    (host_allowed && eligible_at(*pos, Some(*modifiers))).then(|| current.clone());
            }
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Middle,
                pressed: false,
                modifiers,
            } => {
                accepted = clicked
                    && host_allowed
                    && eligible_at(*pos, Some(*modifiers))
                    && press.as_ref() == Some(current);
                *press = None;
            }
            egui::Event::PointerMoved(pos) if !eligible_at(*pos, None) => *press = None,
            egui::Event::PointerGone | egui::Event::WindowFocused(false) => {
                *press = None;
                accepted = false;
            }
            _ => {}
        }
    }
    if !down {
        *press = None;
    }
    accepted
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AppMouseFrameRoute<P> {
    /// A pointer position that may produce motion or wheel reports.
    current: Option<P>,
    /// The last real position is retained solely to pair an accepted press with
    /// its release when the pointer leaves the app surface or its session.
    release: Option<P>,
}

fn app_mouse_press_reports_from_snapshot<P>(
    route_requested: bool,
    application_position: Option<P>,
) -> bool {
    route_requested && application_position.is_some()
}

fn app_mouse_frame_route<P: Copy>(
    uses_active_projection: bool,
    project_current: impl FnOnce() -> Option<P>,
    project_release: impl FnOnce() -> Option<P>,
    captured_last_position: Option<P>,
) -> AppMouseFrameRoute<P> {
    if !uses_active_projection {
        return AppMouseFrameRoute {
            current: None,
            release: captured_last_position,
        };
    }

    AppMouseFrameRoute {
        current: project_current(),
        release: project_release().or(captured_last_position),
    }
}

const LINK_ACTIVATION_DRAG_THRESHOLD: f32 = 4.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinkPressIntent {
    Control,
    Sandbox,
}

impl LinkPressIntent {
    fn accepts(self, kind: link::LinkType, app_pointer: bool) -> bool {
        match self {
            Self::Control => link::host_activation_allowed(kind, app_pointer),
            Self::Sandbox => false,
        }
    }
}

fn ctrl_only_modifiers(modifiers: egui::Modifiers) -> bool {
    modifiers.matches_exact(egui::Modifiers::CTRL) && !modifiers.mac_cmd
}

// A hover popup must not cover the text currently being composed. Only its
// presentation is suppressed; hover detection and Ctrl-link activation remain
// unchanged, and the popup is eligible again after commit/cancel.
fn link_tooltip_visible(link_eligible: bool, has_preedit: bool) -> bool {
    link_eligible && !has_preedit
}

fn link_activation_press(
    input: &egui::InputState,
) -> Option<(Option<LinkPressIntent>, bool, egui::Pos2)> {
    input.events.iter().find_map(|event| {
        let egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers,
        } = event
        else {
            return None;
        };
        // Use the modifiers from the press rather than the end of the frame.
        // On Linux/Windows, `command` aliases Ctrl. Only a verified local
        // Codex artifact may activate without Ctrl. Keep PTY pointer input intact.
        let intent = if ctrl_only_modifiers(*modifiers) {
            Some(LinkPressIntent::Control)
        } else if modifiers.is_none() {
            Some(LinkPressIntent::Sandbox)
        } else {
            None
        };
        Some((
            intent,
            input
                .pointer
                .button_double_clicked(egui::PointerButton::Primary)
                || input
                    .pointer
                    .button_triple_clicked(egui::PointerButton::Primary),
            *pos,
        ))
    })
}

fn link_activation_dragged(origin: egui::Pos2, current: egui::Pos2) -> bool {
    current.distance(origin) > LINK_ACTIVATION_DRAG_THRESHOLD
}

fn link_activation_release_allowed(
    pressed_session: &str,
    active_session: &str,
    cancelled: bool,
    multiple_click: bool,
) -> bool {
    pressed_session == active_session && !cancelled && !multiple_click
}

fn link_activation_ready(released_at: Option<f64>, now: f64, double_click_delay: f64) -> bool {
    released_at.is_some_and(|released_at| {
        now.is_finite()
            && released_at.is_finite()
            && now - released_at >= double_click_delay.max(0.0)
    })
}

fn mouse_press_reports_to_app(
    mouse_enabled: bool,
    shift_bypass: bool,
    app_surface: bool,
    host_link_override: bool,
) -> bool {
    mouse_enabled && !shift_bypass && app_surface && !host_link_override
}

/// Xterm Cb modifier bits. Super/Command has no mouse-protocol bit.
fn app_mouse_button(button: u8, modifiers: egui::Modifiers) -> u8 {
    button
        | (u8::from(modifiers.shift) << 2)
        | (u8::from(modifiers.alt) << 3)
        | (u8::from(modifiers.ctrl) << 4)
}

/// Button edges carry their own snapshot: frame-final modifiers may already
/// differ after another key event. Synthetic cancellation uses the last snapshot.
fn app_mouse_edge_modifiers(
    events: &[egui::Event],
    button: u8,
    pressed: bool,
    fallback: egui::Modifiers,
) -> egui::Modifiers {
    app_mouse_button_edge(events, button, pressed).map_or(fallback, |(_, modifiers)| modifiers)
}

fn app_mouse_button_edge(
    events: &[egui::Event],
    button: u8,
    pressed: bool,
) -> Option<(egui::Pos2, egui::Modifiers)> {
    events.iter().find_map(|event| match event {
        egui::Event::PointerButton {
            pos,
            button: edge,
            pressed: down,
            modifiers,
        } if *down == pressed
            && match edge {
                egui::PointerButton::Primary => button == 0,
                egui::PointerButton::Middle => button == 1,
                egui::PointerButton::Secondary => button == 2,
                _ => false,
            } =>
        {
            Some((*pos, *modifiers))
        }
        _ => None,
    })
}

fn mouse_capture_accepts_new_press(capture_active: bool) -> bool {
    !capture_active
}

/// A slow render can batch the end of a click and the next press (and
/// possibly its release). The normal capture path already handles the first
/// release. Count only subsequent alternating edges at that exact point.
/// A moved pointer or changed gesture needs a new hit test and owner.
fn same_point_primary_tail(events: &[egui::Event], point: egui::Pos2, started_here: bool) -> usize {
    // A new capture already consumed a down and an up. A capture from
    // the previous frame consumed only the up. Never replay a stray up.
    let mut expect_down = started_here;
    let mut edges: usize = 0;
    for event in events {
        match event {
            egui::Event::PointerButton {
                button: egui::PointerButton::Primary,
                pos,
                pressed,
                modifiers,
            } if *pos == point && modifiers.is_none() && *pressed == expect_down => {
                edges += 1;
                expect_down = !expect_down;
            }
            egui::Event::PointerMoved(pos) if *pos == point => {}
            // Wayland can interleave a zero raw delta with every button edge.
            egui::Event::MouseMoved(delta) if *delta == egui::Vec2::ZERO => {}
            egui::Event::PointerButton { .. } => return 0,
            _ if edges > 0 => return 0,
            _ => {}
        }
    }
    edges.saturating_sub(if started_here { 2 } else { 1 })
}

/// Preserve the existing two-control retry queue. A batch ending in a
/// second down is still a press for the purpose of capture lifetime. If a
/// previous press has not reached the writer yet, append to that control.
fn queue_click_tail(
    controls: &mut std::collections::VecDeque<crate::app::state::PendingMouseControl>,
    release: &[u8],
    press: &[u8],
    edges: usize,
) -> bool {
    use crate::app::state::PendingMouseControlKind::{Press, Release};
    let held = edges % 2 == 1;
    let mut bytes = release.to_vec();
    for i in 0..edges {
        bytes.extend_from_slice(if i % 2 == 0 { press } else { release });
    }
    if held {
        if let Some(previous) = controls.back_mut().filter(|edge| edge.kind == Press) {
            previous.bytes.extend(bytes);
        } else {
            queue_mouse_control(controls, Press, bytes);
        }
    } else {
        queue_mouse_control(controls, Release, bytes);
    }
    held
}

#[cfg(test)]
fn mouse_cell_for_current_dimensions(
    pointer: Option<egui::Pos2>,
    fallback: Option<(usize, usize)>,
    content_rect: egui::Rect,
    char_width: f32,
    line_height: f32,
    cols: usize,
    rows: usize,
) -> (usize, usize) {
    pointer
        .map(|pos| {
            grid_position_from_content(pos, content_rect, char_width, line_height, cols, rows)
        })
        .or_else(|| {
            fallback.map(|(row, col)| {
                (
                    row.min(rows.saturating_sub(1)),
                    col.min(cols.saturating_sub(1)),
                )
            })
        })
        .unwrap_or((0, 0))
}

#[derive(Debug)]
pub(crate) struct DesktopNotification {
    title: String,
    body: String,
}

const DESKTOP_NOTIFICATION_QUEUE_CAPACITY: usize = 8;

fn desktop_notification_channel() -> (
    crossbeam_channel::Sender<DesktopNotification>,
    crossbeam_channel::Receiver<DesktopNotification>,
) {
    crossbeam_channel::bounded(DESKTOP_NOTIFICATION_QUEUE_CAPACITY)
}

fn spawn_desktop_notification_worker() -> Option<crossbeam_channel::Sender<DesktopNotification>> {
    let (tx, rx) = desktop_notification_channel();
    std::thread::Builder::new()
        .name("desktop-notification-worker".to_string())
        .spawn(move || {
            while let Ok(notification) = rx.recv() {
                // `helper::notify_send` resolves a trusted absolute binary and
                // owns the helper's process group under one deadline, so a
                // stuck D-Bus bridge cannot strand the worker.
                if let Err(error) =
                    jterm_core::helper::notify_send(&notification.title, &notification.body)
                {
                    log::debug!("desktop notification unavailable: {error}");
                }
            }
        })
        .ok()?;
    Some(tx)
}

/// Shared rate window for every desktop-notification source (OSC 9/777 and
/// long-command toasts), so their combined output stays bounded.
const NOTIFICATION_RATE_WINDOW: Duration = Duration::from_secs(5);
const MAX_NOTIFICATIONS_PER_WINDOW: usize = 4;

/// Restart the shared notification rate window once it has elapsed. Callers
/// then check `notifications_in_window` against [`MAX_NOTIFICATIONS_PER_WINDOW`]
/// and count their own successful sends.
fn roll_notification_rate_window(
    window_started: &mut std::time::Instant,
    notifications_in_window: &mut usize,
) {
    let now = std::time::Instant::now();
    if now.duration_since(*window_started) >= NOTIFICATION_RATE_WINDOW {
        *window_started = now;
        *notifications_in_window = 0;
    }
}

fn show_desktop_notification(
    notification_tx: Option<&crossbeam_channel::Sender<DesktopNotification>>,
    window_started: &mut std::time::Instant,
    notifications_in_window: &mut usize,
    title: String,
    body: String,
) {
    roll_notification_rate_window(window_started, notifications_in_window);
    if *notifications_in_window >= MAX_NOTIFICATIONS_PER_WINDOW {
        return;
    }
    let Some(notification_tx) = notification_tx else {
        return;
    };
    if notification_tx
        .try_send(DesktopNotification { title, body })
        .is_ok()
    {
        *notifications_in_window += 1;
    }
}

fn maybe_notify_bell(
    window_focused: bool,
    last_bell_toast: &mut Option<std::time::Instant>,
    title: &str,
) {
    let now = std::time::Instant::now();
    if !jterm_core::notify::bell_should_notify(window_focused, *last_bell_toast, now) {
        return;
    }
    *last_bell_toast = Some(now);
    jterm_core::notify::attention(title, "The terminal rang the bell");
}

/// anvil-parity gate for the long-command desktop toast
/// (`block_view`'s `notify_long_blocks` check): the command must be a real
/// foreground command (anvil skips background blocks, whose command line is
/// empty), the config flag must be on, and the measured duration must reach
/// the threshold. ember adds the egui window focus state: a completion the
/// user just watched on screen needs no toast.
fn should_notify_long_command(
    config: &config::Config,
    command: Option<&str>,
    duration_ms: Option<u64>,
    watched: bool,
) -> bool {
    if !config.notify_long_blocks {
        return false;
    }
    if command.map(str::trim).is_none_or(str::is_empty) {
        return false;
    }
    let Some(ms) = duration_ms else {
        return false;
    };
    // `watched` is "window focused and this pane is on screen". The family
    // gate is duration + (!window_active || !pane_mapped); a watched
    // completion is both active and mapped.
    jterm_core::notify::long_block_should_notify(
        ms,
        config.notify_long_block_threshold_ms,
        watched,
        true,
    )
}

/// Post the long-command-finished notification when the gates above and the
/// shared rate window allow it. Free function over disjoint fields because the
/// completion sites hold a mutable borrow of the session manager.
fn maybe_notify_long_command(
    config: &config::Config,
    window_started: &mut std::time::Instant,
    notifications_in_window: &mut usize,
    completed: &crate::terminal::CompletedCommandEvent,
    watched: bool,
) {
    if !completed.is_trusted_completion() {
        return;
    }
    let Some(exit_code) = completed.exit_code else {
        // The notification API requires a concrete status. A bare `D` is an
        // observed end with Unknown outcome, not permission to report success.
        return;
    };
    if !should_notify_long_command(
        config,
        completed.command.as_deref(),
        completed.duration_ms,
        watched,
    ) {
        return;
    }
    // An untrusted PTY can claim any `duration=` in OSC 133;D, so this path
    // shares the OSC 9/777 rate window instead of trusting the threshold to
    // keep notify-send spawns rare.
    roll_notification_rate_window(window_started, notifications_in_window);
    if *notifications_in_window >= MAX_NOTIFICATIONS_PER_WINDOW {
        return;
    }
    *notifications_in_window += 1;
    let command = completed.command.as_deref().unwrap_or_default().trim();
    jterm_core::notify::long_block_finished(command, exit_code, completed.duration_ms.unwrap_or(0));
}

/// 把每条 shell 上报的已完成命令追加到家族共享的 JSONL 历史索引（与
/// anvil/forge/frost 同键同格式），供 Ctrl+Shift+H 选择器跨重启召回。
/// 写入走 jterm_core 的有界后台写入器；多行 heredoc 等不安全的重建文本
/// 直接跳过而不是 noisy 报错。只记录命令行/cwd/exit code/结束时间——
/// 绝不记录输出。与 [`maybe_notify_long_command`] 同为自由函数，因为
/// 两个完成路径都持有 session manager 的可变借用。
fn record_command_history(
    config: &config::Config,
    completed: &crate::terminal::CompletedCommandEvent,
) {
    if completed.completion_provenance != crate::block_mode::CompletionProvenance::ShellReported {
        // 边界推断的结束只用于释放本地 UI/Agent 生命周期；持久化它会把
        // 缺失的 OSC 证据变成跨会话的伪完成记录。
        return;
    }
    let Some(path) = config.resolved_command_history_path() else {
        return;
    };
    let Some(command) = completed
        .command
        .as_deref()
        .and_then(history_picker::sanitized_command)
    else {
        return;
    };
    let Some(exit_code) = completed.exit_code else {
        // 共享历史 schema 要求确切的状态。缺失 OSC 状态是 Unknown，绝不
        // 当成隐式成功。
        return;
    };
    let cwd = completed
        .cwd
        .as_deref()
        .filter(|cwd| history_picker::sanitized_cwd(cwd).is_some());
    if let Err(error) = jterm_core::command_history::prepare_path(&path, true) {
        log::warn!("unsafe command-history path rejected: {error}");
        return;
    }
    let end_time_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok());
    if let Err(error) = jterm_core::command_history::enqueue(
        &path,
        config.command_history_max_entries as usize,
        command,
        cwd,
        exit_code,
        end_time_ms,
    ) {
        log::warn!("command history: {error}");
    }
}

fn reported_capture_button(capture: Option<(bool, u8)>) -> Option<u8> {
    capture.and_then(|(reported_to_app, button)| reported_to_app.then_some(button))
}

const MAX_MOUSE_WHEEL_REPORTS_PER_FRAME: isize = 64;

fn bounded_line_wheel_accumulate(
    acc: &mut jterm_core::wheel::WheelAccumulator,
    current: isize,
    delta: f32,
) -> isize {
    current
        .saturating_add(acc.push(delta as f64, false) as isize)
        .clamp(
            -MAX_MOUSE_WHEEL_REPORTS_PER_FRAME,
            MAX_MOUSE_WHEEL_REPORTS_PER_FRAME,
        )
}

/// winit can put real pixel travel on the first Wayland finger event.
/// egui only contributes Move events to smooth_scroll_delta. Native canvases
/// consume the raw batch, so admit that first event even if smoothing is zero.
/// Ordinary terminals retain their existing smoothed input and modifier rules.
fn has_vertical_wheel_input(canvas: bool, smoothed: f32, events: &[egui::Event]) -> bool {
    if !canvas {
        return smoothed != 0.0;
    }
    events.iter().any(|event| match event {
        egui::Event::MouseWheel {
            unit,
            delta,
            phase,
            modifiers,
        } => {
            delta.y.is_finite()
                && delta.y != 0.0
                && !modifiers.ctrl
                && (smoothed != 0.0
                    || (*unit == egui::MouseWheelUnit::Point
                        && *phase == egui::TouchPhase::Start
                        && !modifiers.shift
                        && !modifiers.command))
        }
        _ => false,
    })
}

fn bounded_point_wheel_accumulate(
    acc: &mut jterm_core::wheel::WheelAccumulator,
    current: isize,
    delta_px: f32,
    line_height: f32,
) -> isize {
    if delta_px.is_finite() && line_height.is_finite() && line_height > 0.0 {
        current
            .saturating_add(acc.push((delta_px as f64) / (line_height as f64), false) as isize)
            .clamp(
                -MAX_MOUSE_WHEEL_REPORTS_PER_FRAME,
                MAX_MOUSE_WHEEL_REPORTS_PER_FRAME,
            )
    } else {
        current
    }
}

/// Wheel on the alt screen becomes cursor keys when 1007 is on, mouse
/// reporting is off, Shift is not held, and the pointer is on the pane.
fn should_send_alternate_scroll(
    alt_screen: bool,
    alternate_scroll: bool,
    mouse_enabled: bool,
    shift: bool,
    pointer_over_terminal: bool,
) -> bool {
    alt_screen && alternate_scroll && !mouse_enabled && !shift && pointer_over_terminal
}

/// Positive steps are wheel-up / toward history → cursor up, matching the
/// X10 button-64 mapping used by application mouse reports.
#[cfg(test)]
fn alternate_scroll_cursor_bytes(steps: isize, application_cursor_keys: bool) -> Vec<u8> {
    if steps == 0 {
        return Vec::new();
    }
    let seq: &[u8] = match (steps > 0, application_cursor_keys) {
        (true, true) => b"\x1bOA",
        (true, false) => b"\x1b[A",
        (false, true) => b"\x1bOB",
        (false, false) => b"\x1b[B",
    };
    seq.repeat(
        steps
            .unsigned_abs()
            .min(MAX_MOUSE_WHEEL_REPORTS_PER_FRAME as usize),
    )
}

fn bounded_wheel_step_accumulate(current: isize, delta: f32, multiplier: usize) -> isize {
    let multiplier = isize::try_from(multiplier).unwrap_or(isize::MAX);
    current
        .saturating_add((delta.round() as isize).saturating_mul(multiplier))
        .clamp(
            -MAX_MOUSE_WHEEL_REPORTS_PER_FRAME,
            MAX_MOUSE_WHEEL_REPORTS_PER_FRAME,
        )
}

#[derive(Clone, Copy)]
struct MouseWheelGeometry {
    rect: egui::Rect,
    line_height: f32,
    rows: usize,
}

/// Preserve existing signed direction aggregation within one modifier run,
/// but never combine a fraction or completed run with another Alt binding.
fn mouse_wheel_runs(
    line: &mut jterm_core::wheel::WheelAccumulator,
    point: &mut jterm_core::wheel::WheelAccumulator,
    previous_alt: &mut Option<bool>,
    events: &[egui::Event],
    geometry: MouseWheelGeometry,
    inline_host: bool,
    frame_alt: bool,
) -> Vec<(bool, isize)> {
    let MouseWheelGeometry {
        rect,
        line_height,
        rows,
    } = geometry;
    fn flush(
        out: &mut Vec<(bool, isize)>,
        budget: &mut usize,
        alt: Option<bool>,
        steps: &mut isize,
    ) {
        if *steps != 0 && *budget != 0 {
            let count = steps.unsigned_abs().min(*budget);
            out.push((
                alt.unwrap_or(false),
                if *steps > 0 {
                    count as isize
                } else {
                    -(count as isize)
                },
            ));
            *budget -= count;
        }
        *steps = 0;
    }
    let mut out = Vec::new();
    let mut budget = MAX_MOUSE_WHEEL_REPORTS_PER_FRAME as usize;
    let mut run_alt = *previous_alt;
    let mut steps = 0;
    for event in events {
        let boundary = match event {
            egui::Event::PointerGone => true,
            egui::Event::WindowFocused(false) => true,
            egui::Event::PointerMoved(pos) => !rect.contains(*pos),
            _ => false,
        };
        if boundary {
            flush(&mut out, &mut budget, run_alt, &mut steps);
            line.reset();
            point.reset();
            *previous_alt = None;
            run_alt = None;
            continue;
        }
        if let egui::Event::MouseWheel {
            unit,
            delta,
            modifiers,
            ..
        } = event
        {
            if modifiers.ctrl || modifiers.shift || inline_host {
                flush(&mut out, &mut budget, run_alt, &mut steps);
                line.reset();
                point.reset();
                *previous_alt = None;
                run_alt = None;
                continue;
            }
            if *previous_alt != Some(modifiers.alt) {
                flush(&mut out, &mut budget, run_alt, &mut steps);
                line.reset();
                point.reset();
                *previous_alt = Some(modifiers.alt);
                run_alt = *previous_alt;
            }
            steps = match unit {
                egui::MouseWheelUnit::Line => bounded_line_wheel_accumulate(line, steps, delta.y),
                egui::MouseWheelUnit::Point => {
                    bounded_point_wheel_accumulate(point, steps, delta.y, line_height)
                }
                egui::MouseWheelUnit::Page => {
                    bounded_wheel_step_accumulate(steps, delta.y, rows.max(1))
                }
            };
        }
    }
    flush(&mut out, &mut budget, run_alt, &mut steps);
    if *previous_alt != Some(frame_alt) {
        line.reset();
        point.reset();
        *previous_alt = Some(frame_alt);
    }
    out
}

fn captured_release_button(
    capture: Option<(bool, u8)>,
    released: &[u8],
    pointer_any_down: bool,
) -> Option<u8> {
    reported_capture_button(capture).filter(|button| released.contains(button) || !pointer_any_down)
}

fn queue_mouse_control(
    queue: &mut std::collections::VecDeque<crate::app::state::PendingMouseControl>,
    kind: crate::app::state::PendingMouseControlKind,
    bytes: Vec<u8>,
) {
    if !queue.iter().any(|pending| pending.kind == kind) {
        queue.push_back(crate::app::state::PendingMouseControl { kind, bytes });
    }
}

fn flush_pending_mouse_controls<E>(
    queue: &mut std::collections::VecDeque<crate::app::state::PendingMouseControl>,
    press_accepted: &mut bool,
    mut send: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    while let Some(pending) = queue.front() {
        send(&pending.bytes)?;
        let accepted = queue.pop_front().expect("front existed above");
        if accepted.kind == crate::app::state::PendingMouseControlKind::Press {
            *press_accepted = true;
        }
    }
    Ok(())
}

fn flush_mouse_controls(
    capture: &mut crate::app::state::TerminalMouseCapture,
    protocol_input_barriers: &crate::session_manager::SessionInputBarriers,
) -> Result<bool, crate::shell::ShellWriteError> {
    if capture.pending_controls.is_empty() {
        return Ok(true);
    }
    let terminal = capture.terminal.lock();
    if capture.report_space != Some(MouseReportSpace::for_terminal(&terminal)) {
        drop(terminal);
        capture.retire_reporting();
        return Ok(true);
    }
    if mouse_protocol_input_is_blocked(
        &capture.session_id,
        protocol_input_barriers,
        &capture.protocol_responses,
    ) {
        return Ok(false);
    }
    let write_tx = capture.write_tx.clone();
    flush_pending_mouse_controls(
        &mut capture.pending_controls,
        &mut capture.press_accepted,
        |bytes| write_tx.try_send(bytes.to_vec()),
    )?;
    Ok(true)
}

fn mouse_protocol_input_is_blocked(
    session_id: &str,
    protocol_input_barriers: &crate::session_manager::SessionInputBarriers,
    protocol_responses: &crate::session_manager::ProtocolResponseSender,
) -> bool {
    crate::session_manager::user_input_flush_block(
        session_id,
        None,
        protocol_input_barriers,
        protocol_responses,
    )
    .is_some()
}

fn mouse_lossy_reports_allowed(protocol_input_blocked: bool, sequence_allows: bool) -> bool {
    !protocol_input_blocked && sequence_allows
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrimaryCopyRoute {
    None,
    CapturedLocal,
    Generic,
    SuppressCaptured,
}

fn primary_copy_route(
    capture: Option<(bool, bool, u8)>,
    capture_finished: bool,
    primary_released: bool,
) -> PrimaryCopyRoute {
    match capture {
        Some((reported_to_app, local_selection_cancelled, 0)) if capture_finished => {
            if !reported_to_app && !local_selection_cancelled {
                PrimaryCopyRoute::CapturedLocal
            } else {
                PrimaryCopyRoute::SuppressCaptured
            }
        }
        _ if primary_released => PrimaryCopyRoute::Generic,
        _ => PrimaryCopyRoute::None,
    }
}

fn take_tagged_cursor_move(
    target: &mut Option<usize>,
    bytes: &mut Vec<u8>,
) -> Option<(usize, Vec<u8>)> {
    let target = target.take();
    let bytes = std::mem::take(bytes);
    if bytes.is_empty() {
        None
    } else {
        target.map(|target| (target, bytes))
    }
}

fn mouse_capture_allows_lossy(capture: Option<&crate::app::state::TerminalMouseCapture>) -> bool {
    capture.is_none_or(|capture| {
        mouse_sequence_allows_lossy(
            capture.reported_to_app,
            capture.press_accepted && capture.report_space.is_some(),
            capture.release_observed,
            capture.pending_controls.is_empty(),
        )
    })
}

fn mouse_capture_is_complete(capture: &crate::app::state::TerminalMouseCapture) -> bool {
    mouse_sequence_is_complete(
        capture.report_space.is_some(),
        capture.press_accepted,
        capture.release_observed,
        capture.pending_controls.is_empty(),
    )
}

fn mouse_sequence_allows_lossy(
    reported_to_app: bool,
    press_accepted: bool,
    release_observed: bool,
    controls_empty: bool,
) -> bool {
    !reported_to_app || (press_accepted && !release_observed && controls_empty)
}

fn mouse_sequence_is_complete(
    reported_to_app: bool,
    press_accepted: bool,
    release_observed: bool,
    controls_empty: bool,
) -> bool {
    release_observed && (!reported_to_app || (press_accepted && controls_empty))
}

fn spawn_osc52_clipboard_writer(
    clipboard_available: bool,
) -> Option<crossbeam_channel::Sender<String>> {
    if !clipboard_available {
        return None;
    }
    let (tx, rx) = crossbeam_channel::bounded::<String>(1);
    std::thread::Builder::new()
        .name("osc52-clipboard-writer".to_string())
        .spawn(move || {
            let Ok(clipboard) = ClipboardManager::new() else {
                return;
            };
            while let Ok(text) = rx.recv() {
                if let Err(error) = clipboard.copy(&text) {
                    log::warn!("OSC 52 clipboard write failed: {error}");
                }
            }
        })
        .ok()?;
    Some(tx)
}

fn enqueue_osc52_clipboard_write(
    tx: Option<&crossbeam_channel::Sender<String>>,
    window_started: &mut std::time::Instant,
    writes_in_window: &mut usize,
    text: String,
) {
    const WINDOW: Duration = Duration::from_secs(1);
    const MAX_WRITES_PER_WINDOW: usize = 2;

    let now = std::time::Instant::now();
    if now.duration_since(*window_started) >= WINDOW {
        *window_started = now;
        *writes_in_window = 0;
    }
    let Some(tx) = tx else {
        return;
    };
    if *writes_in_window >= MAX_WRITES_PER_WINDOW {
        return;
    }
    if tx.try_send(text).is_ok() {
        *writes_in_window += 1;
    }
}

const MAX_OSC52_CLIPBOARD_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const OSC52_READ_RATE_WINDOW: Duration = Duration::from_secs(1);
const MAX_OSC52_READS_PER_WINDOW: usize = 2;

/// `terminator` is the one the query ended with (BEL or ST); xterm and VTE end
/// the reply the same way.
fn osc52_clipboard_response_with_limit(
    content: &str,
    max_response_bytes: usize,
    terminator: &[u8],
) -> Vec<u8> {
    const PREFIX: &[u8] = b"\x1b]52;c;";
    let overhead = PREFIX.len() + terminator.len();
    if max_response_bytes < overhead {
        return Vec::new();
    }

    let encoded_len = content
        .len()
        .checked_add(2)
        .map(|length| length / 3)
        .and_then(|length| length.checked_mul(4));
    let content = if encoded_len.is_some_and(|length| length <= max_response_bytes - overhead) {
        content
    } else {
        // OSC 52 has no standardized error response. Replying with an empty
        // selection is bounded and lets a querying application stop waiting.
        ""
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());
    let mut response = Vec::with_capacity(overhead + encoded.len());
    response.extend_from_slice(PREFIX);
    response.extend_from_slice(encoded.as_bytes());
    response.extend_from_slice(terminator);
    response
}

struct Osc52ReadRateLimit {
    window_started: std::time::Instant,
    reads_in_window: usize,
}

impl Default for Osc52ReadRateLimit {
    fn default() -> Self {
        Self {
            window_started: std::time::Instant::now(),
            reads_in_window: 0,
        }
    }
}

impl Osc52ReadRateLimit {
    fn allows(&mut self, now: std::time::Instant) -> bool {
        if now.duration_since(self.window_started) >= OSC52_READ_RATE_WINDOW {
            self.window_started = now;
            self.reads_in_window = 0;
        }
        if self.reads_in_window >= MAX_OSC52_READS_PER_WINDOW {
            return false;
        }
        self.reads_in_window += 1;
        true
    }
}

fn service_osc52_clipboard_query(
    clipboard_available: bool,
    read_allowed: &Arc<AtomicBool>,
    in_flight: &Arc<AtomicBool>,
    terminal: Arc<ParkingMutex<TerminalState>>,
    response_tx: ProtocolResponseSender,
    terminator: &'static [u8],
    rate_limit: &mut Osc52ReadRateLimit,
) {
    // This check precedes rate/availability refusals: all accepted replies
    // for this session must remain behind its outstanding untagged read.
    if response_tx.defer_osc52_query(terminator) {
        return;
    }
    let empty_response =
        || osc52_clipboard_response_with_limit("", MAX_OSC52_CLIPBOARD_RESPONSE_BYTES, terminator);
    if !clipboard_available {
        enqueue_terminal_protocol_response(
            &response_tx,
            &terminal,
            empty_response(),
            "OSC 52 empty response",
        );
        return;
    }
    // Busy refusals must not spend the rate budget: an in-flight host read is
    // temporary, and burning slots here would let a burst of GETs during that
    // window starve later accepted reads after it completes.
    if in_flight.load(Ordering::Acquire) {
        enqueue_terminal_protocol_response(
            &response_tx,
            &terminal,
            empty_response(),
            "OSC 52 busy response",
        );
        return;
    }
    if !rate_limit.allows(std::time::Instant::now()) {
        enqueue_terminal_protocol_response(
            &response_tx,
            &terminal,
            empty_response(),
            "OSC 52 empty response",
        );
        return;
    }
    if in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // Lost the race after the rate check; refund so a busy refusal still
        // cannot consume the per-window budget.
        rate_limit.reads_in_window = rate_limit.reads_in_window.saturating_sub(1);
        enqueue_terminal_protocol_response(
            &response_tx,
            &terminal,
            empty_response(),
            "OSC 52 busy response",
        );
        return;
    }

    response_tx.begin_osc52_read();
    let read_allowed = Arc::clone(read_allowed);
    let in_flight_for_thread = Arc::clone(in_flight);
    let error_tx = response_tx.clone();
    let spawn_result = std::thread::Builder::new()
        .name("osc52-clipboard-reader".to_string())
        .spawn(move || {
            let _guard = ClipboardRequestGuard(in_flight_for_thread);
            let content = ClipboardManager::new()
                .and_then(|clipboard| clipboard.paste())
                .unwrap_or_default();
            finish_osc52_clipboard_read(&response_tx, &read_allowed, &content, terminator);
        });
    if let Err(error) = spawn_result {
        in_flight.store(false, Ordering::Release);
        log::warn!("failed to spawn OSC 52 clipboard reader: {error}");
        enqueue_terminal_protocol_response(
            &error_tx,
            &terminal,
            empty_response(),
            "OSC 52 spawn-error response",
        );
        // No other UI query can run before this synchronous spawn failure.
        let pending = error_tx.next_osc52_refusal();
        debug_assert!(pending.is_none());
    }
}

fn finish_osc52_clipboard_read(
    response_tx: &ProtocolResponseSender,
    read_allowed: &AtomicBool,
    content: &str,
    terminator: &'static [u8],
) {
    let response = osc52_clipboard_response_with_limit(
        content,
        MAX_OSC52_CLIPBOARD_RESPONSE_BYTES,
        terminator,
    );
    let fallback =
        osc52_clipboard_response_with_limit("", MAX_OSC52_CLIPBOARD_RESPONSE_BYTES, terminator);
    if let Err(error) =
        response_tx.enqueue_clipboard_response(response, fallback.clone(), read_allowed)
    {
        log::debug!("OSC 52 response refused or cancelled: {error}");
        enqueue_worker_protocol_response(response_tx, fallback.clone(), fallback, "OSC 52");
    }
    while let Some((refusal_tx, terminator)) = response_tx.next_owned_osc52_refusal() {
        let refusal =
            osc52_clipboard_response_with_limit("", MAX_OSC52_CLIPBOARD_RESPONSE_BYTES, terminator);
        enqueue_worker_protocol_response(
            &refusal_tx,
            refusal.clone(),
            refusal,
            "OSC 52 deferred refusal",
        );
    }
}

// key_to_string and build_keybinding_string moved to app::events module

/// 文件树右键菜单收集到的动作（闭包结束后统一执行，见 draw_tree_node）。
#[derive(Clone, Debug)]
enum FsMenuAction {
    /// 目标父目录。
    NewFile(std::path::PathBuf),
    NewFolder(std::path::PathBuf),
    /// 被重命名的源路径。
    Rename(std::path::PathBuf),
    /// 批量删除目标（单选时长度为 1）。
    Delete {
        paths: Vec<(std::path::PathBuf, bool)>,
    },
    Copy {
        paths: Vec<(std::path::PathBuf, bool)>,
    },
    Cut {
        paths: Vec<(std::path::PathBuf, bool)>,
    },
    /// 粘贴目标目录。
    Paste(std::path::PathBuf),
    /// 把条目完整路径复制到系统剪贴板（多选时换行连接；远程行是纯路径）。
    CopyPath(Vec<std::path::PathBuf>),
    /// Open a local file with the trusted system opener.
    Open(std::path::PathBuf),
    Preview(std::path::PathBuf),
    /// 重新扫描该目录（若已加载）。
    Refresh(std::path::PathBuf),
}

/// 文件树右键菜单使用的条目、选择集与目标目录。
struct FsMenuTarget<'a> {
    entry: Option<(&'a std::path::Path, bool)>,
    targets: &'a [(std::path::PathBuf, bool)],
    target_dir: &'a std::path::Path,
}

/// 点击时的选择模式（修饰键语义）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FsSelectMode {
    /// 单选（无修饰键）。
    Single,
    /// ctrl+点击：切换该行。
    Toggle,
    /// shift+点击：锚点到该行的可见范围。
    Range,
}

pub(crate) struct FilesTreeKeyboardScope {
    panel: egui::Rect,
    rows: Vec<egui::Id>,
}

const FILES_PATH_ENTRY_ID: &str = "files-path-entry";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FilesTreeKey {
    Refresh,
    Parent,
    Home,
    Back,
    Forward,
    Path,
    Up,
    Down,
    ExtendUp,
    ExtendDown,
    Left,
    Right,
    Enter,
    Delete,
    Rename,
}

fn files_tree_key(event: &egui::Event) -> Option<FilesTreeKey> {
    use egui::{Key, Modifiers};
    let egui::Event::Key {
        key,
        modifiers,
        pressed: true,
        ..
    } = event
    else {
        return None;
    };
    [
        (Key::F5, Modifiers::NONE, FilesTreeKey::Refresh),
        (Key::ArrowUp, Modifiers::ALT, FilesTreeKey::Parent),
        (Key::Home, Modifiers::ALT, FilesTreeKey::Home),
        (Key::ArrowLeft, Modifiers::ALT, FilesTreeKey::Back),
        (Key::ArrowRight, Modifiers::ALT, FilesTreeKey::Forward),
        (Key::L, Modifiers::CTRL, FilesTreeKey::Path),
        (Key::ArrowUp, Modifiers::NONE, FilesTreeKey::Up),
        (Key::ArrowDown, Modifiers::NONE, FilesTreeKey::Down),
        (Key::ArrowUp, Modifiers::SHIFT, FilesTreeKey::ExtendUp),
        (Key::ArrowDown, Modifiers::SHIFT, FilesTreeKey::ExtendDown),
        (Key::ArrowLeft, Modifiers::NONE, FilesTreeKey::Left),
        (Key::ArrowRight, Modifiers::NONE, FilesTreeKey::Right),
        (Key::Enter, Modifiers::NONE, FilesTreeKey::Enter),
        (Key::Delete, Modifiers::NONE, FilesTreeKey::Delete),
        (Key::F2, Modifiers::NONE, FilesTreeKey::Rename),
    ]
    .into_iter()
    .find_map(|(binding, required_modifiers, action)| {
        (binding == *key && modifiers.matches_exact(required_modifiers)).then_some(action)
    })
}

impl FilesTreeKey {
    fn moves_selection(self) -> bool {
        matches!(
            self,
            Self::Up | Self::Down | Self::ExtendUp | Self::ExtendDown
        )
    }
}

#[derive(Default)]
struct FilesTreeKeyClaims {
    actions: smallvec::SmallVec<[FilesTreeKey; 4]>,
    clear_arrow_focus: bool,
}

fn route_files_tree_keys(
    events: &mut Vec<egui::Event>,
    clicked_row: bool,
    previously_focused: bool,
) -> FilesTreeKeyClaims {
    let click = clicked_row
        .then(|| {
            events.iter().rposition(|event| {
                matches!(
                    event,
                    egui::Event::PointerButton {
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        ..
                    }
                )
            })
        })
        .flatten();
    let mut claims = FilesTreeKeyClaims::default();
    let mut keep_focus_shortcuts = false;
    let mut index = 0;
    events.retain(|event| {
        let after_click = click.is_some_and(|release| index > release);
        let before_click = click.is_some_and(|release| index < release);
        index += 1;
        let owned = files_tree_key(event).filter(|_| previously_focused || after_click);

        if let egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            ..
        } = event
        {
            match key {
                egui::Key::ArrowUp
                | egui::Key::ArrowDown
                | egui::Key::ArrowLeft
                | egui::Key::ArrowRight
                    if !modifiers.any() =>
                {
                    // A later click also supersedes egui's queued focus move
                    // from an arrow that belonged to the previous control.
                    claims.clear_arrow_focus = owned.is_some() || before_click;
                }
                egui::Key::Tab if !modifiers.any() || modifiers.shift_only() => {
                    keep_focus_shortcuts = true;
                }
                _ => {}
            }
        }
        if let Some(action) = owned {
            // A later click supersedes selection movement on the old row.
            if !action.moves_selection() || click.is_none() || after_click {
                claims.actions.push(action);
            }
            false
        } else {
            true
        }
    });
    claims.clear_arrow_focus &= !keep_focus_shortcuts;
    claims
}

/// 粘贴菜单项的状态：空剪贴板禁用；同位置直接粘贴（copy/rename 探针）；
/// 跨位置走流式传输（下载/上传/中转）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FsPasteState {
    Empty,
    /// 同位置。
    Ready,
    /// 远程 → 本地。
    Download,
    /// 本地 → 远程。
    Upload,
    /// 远程 i → 远程 j（经本地临时文件中转）。
    Relay,
}

fn snapshot_age_label(age: std::time::Duration) -> String {
    let seconds = age.as_secs();
    match seconds {
        0..=1 => "just now".to_string(),
        2..=59 => format!("{seconds}s ago"),
        60..=3_599 => format!("{}m ago", seconds / 60),
        3_600..=86_399 => format!("{}h ago", seconds / 3_600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

fn files_icon_button(
    ui: &mut egui::Ui,
    enabled: bool,
    icon: &str,
    tooltip: &str,
) -> egui::Response {
    ui.add_enabled(enabled, egui::Button::new(icon))
        .on_hover_text(tooltip)
}

/// 文件树名称输入对话框（New File / New Folder / Rename 共用）。
#[derive(Clone, Debug)]
struct FsNameDialog {
    kind: FsNameDialogKind,
    /// New*：目标父目录；Rename：被重命名的源路径。
    base: std::path::PathBuf,
    input: String,
    error: Option<String>,
    needs_focus: bool,
    /// Exact Files root/location that produced this delayed intent.
    context: sidebar::FilesIntentContext,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FsNameDialogKind {
    NewFile,
    NewFolder,
    Rename,
}

/// 文件树删除确认对话框（支持多选批量）。
#[derive(Clone, Debug)]
struct FsDeleteDialog {
    paths: Vec<std::path::PathBuf>,
    /// 其中目录的数量（递归删除警告）。
    dir_count: usize,
    needs_focus: bool,
    /// Exact Files root/location that produced this delayed intent.
    context: sidebar::FilesIntentContext,
}

fn focus_files_name_field(ui: &egui::Ui, id: egui::Id, pending: &mut bool, name: &str) {
    // A window's hidden sizing pass must leave the first focus request pending.
    if ui.is_visible() && ui.is_enabled() && std::mem::take(pending) {
        ui.memory_mut(|memory| memory.request_focus(id));
        let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(name.chars().count()),
            )));
        state.store(ui.ctx(), id);
    }
}

// A covered Wayland surface can have no more paint opportunities. Keep
// at most one owner-bound request while the parser catches up to the bytes
// already observed at dispatch and one bounded reader refill.
#[cfg(target_os = "linux")]
struct CoveredPhoneJob {
    job: terminal_remote::Job,
    owner: Arc<ParkingMutex<TerminalState>>,
    output: Option<jterm_core::session_actor::CapturedOutputExtent>,
    refill: bool,
    started: Instant,
}

impl TerminalApp {
    #[cfg(target_os = "linux")]
    fn phone_portal<'a>(
        session: &'a session::Session,
        ctx: &egui::Context,
    ) -> &'a terminal_remote::Portal {
        session.phone.get_or_init(|| {
            // Avoid publishing a mirror or a sharing confirmation prompt
            // as another shareable terminal.
            if session.shared_session_helper {
                return terminal_remote::Portal::default();
            }
            let ctx = ctx.clone();
            terminal_remote::Portal::new(terminal_remote::App::Ember, move || {
                ctx.request_repaint_of(egui::ViewportId::ROOT)
            })
        })
    }

    #[cfg(target_os = "linux")]
    fn open_phone_tab(
        &mut self,
        ctx: &egui::Context,
        index: usize,
        source: &str,
        start: terminal_remote::wire::Start,
    ) -> Result<String, terminal_remote::Reply> {
        use terminal_remote::{wire::Start, Reply};
        let mode = match start {
            Start::Shell | Start::Codex | Start::Agy => config::TerminalMode::Shell,
            Start::Block => config::TerminalMode::Block,
            Start::Unified => config::TerminalMode::Unified,
            Start::Chat => config::TerminalMode::Chat,
        };
        let session = self
            .session_manager
            .sessions()
            .get(index)
            .filter(|s| s.phone.get().and_then(terminal_remote::Portal::id) == Some(source))
            .ok_or(Reply::Gone)?;
        let tab = self.tabs.tab_of_session(index).ok_or(Reply::Gone)?;
        if self.tabs.flags(tab).private_title
            || session.purpose == session::SessionPurpose::RetainedCommand
            || !session.shell.view_attached()
            || session.shell.output_finished()
            || session.shell.capture_output_extent().is_none()
        {
            return Err(Reply::ReadOnly);
        }
        let pid = session.get_shell_pid();
        let (cols, rows) = clamp_terminal_dimensions(self.cols, self.rows);
        let lines = self.config.scrollback_lines;
        let created = match start {
            Start::Shell | Start::Block | Start::Unified | Start::Chat => {
                let cwd = jterm_core::process::process_cwd(pid).ok_or(Reply::Gone)?;
                self.session_manager.new_session_in_cwd(
                    None,
                    None,
                    std::path::Path::new(&cwd),
                    cols,
                    rows,
                    lines,
                )
            }
            Start::Codex | Start::Agy => {
                let cli = if start == Start::Codex {
                    cli_tab::Cli::Codex
                } else {
                    cli_tab::Cli::Agy
                };
                let launch = cli.prepare(Some(pid)).map_err(|_| Reply::Unavailable)?;
                self.session_manager.new_command_session_in_cwd(
                    launch.label.into(),
                    launch.argv,
                    std::path::Path::new(&launch.cwd),
                    cols,
                    rows,
                    lines,
                )
            }
        }
        .map_err(|_| Reply::Unavailable)?;
        let index = created.session_index;
        self.tabs.on_session_inserted(index);
        self.insert_tab_and_suspend_canvas(index);
        self.tabs.set_active_presentation(mode);
        self.activate_session(index);
        self.sync_tab_presentation();
        self.force_resize_session = true;
        self.schedule_session_save();
        // Install the new portal now, even when this window is covered and
        // another paint is not guaranteed. Never infer it from the active tab.
        Self::phone_portal(&self.session_manager.sessions()[index], ctx)
            .id()
            .map(str::to_owned)
            .ok_or(Reply::Unconfirmed)
    }

    #[cfg(target_os = "linux")]
    fn service_phone(&mut self, ctx: &egui::Context) {
        // The first real paint after a gap also runs logic before parsing.
        // Finish a covered request on its original owner across that handoff.
        let mut catching_up = self.covered_phone.is_some()
            || self.last_wayland_frame.is_some_and(|last| {
                last.elapsed() >= Duration::from_millis(100)
                    && terminal_remote::connection().is_some()
            });
        for index in 0..self.session_manager.sessions().len() {
            let session = &self.session_manager.sessions()[index];
            let portal = Self::phone_portal(session, ctx);
            if catching_up {
                continue;
            }
            let Some(job) = portal.take() else {
                continue;
            };
            if job.is_write() {
                // Logic runs before this frame's parser. A queued screen or
                // keyboard mode change must precede the key. Only wait for
                // output already observed, even on a continuous stream.
                let output = session.shell.capture_output_extent();
                if matches!(output.as_ref().and_then(|o| o.remaining()), Some(1..)) {
                    self.covered_phone = Some(CoveredPhoneJob {
                        job,
                        owner: Arc::clone(&session.terminal),
                        output,
                        refill: false,
                        started: Instant::now(),
                    });
                    catching_up = true;
                    continue;
                }
            }
            self.answer_phone(ctx, index, job);
            // Creating a tab may have inserted a new session before index.
            // There is at most one broker request in flight per process.
            break;
        }
        if catching_up {
            self.service_covered_phone(ctx, None);
        }
    }

    #[cfg(target_os = "linux")]
    fn service_covered_phone(&mut self, ctx: &egui::Context, hidden: Option<&mut eframe::Frame>) {
        use terminal_remote::Reply;
        let Some(mut pending) = self.covered_phone.take().or_else(|| {
            self.session_manager.sessions().iter().find_map(|s| {
                Some(CoveredPhoneJob {
                    job: s.phone.get()?.take()?,
                    owner: Arc::clone(&s.terminal),
                    output: s.shell.capture_output_extent(),
                    refill: s.shell.has_pending_output(),
                    started: Instant::now(),
                })
            })
        }) else {
            // While the phone is reading history, the PTY writer must not
            // depend on another frame poll to free the bounded output queue.
            if let (Some(frame), Some(epoch)) = (hidden, terminal_remote::connection()) {
                if self
                    .session_manager
                    .sessions()
                    .iter()
                    .any(|s| s.phone_output_ready(epoch))
                {
                    let (more, advanced) =
                        self.pump_unpainted_output(ctx, SessionPumpScope::PhoneOutput(epoch));
                    if more && advanced {
                        frame.request_logic_after(Duration::from_millis(12));
                    }
                }
            }
            return;
        };
        // One normal parse budget per turn, including ordered protocol
        // replies, synchronized-output publication and process exit.
        if hidden.is_some() {
            self.pump_unpainted_sessions(ctx);
        }
        let Some(index) = self
            .session_manager
            .sessions()
            .iter()
            .position(|s| Arc::ptr_eq(&s.terminal, &pending.owner))
        else {
            pending.job.reject(Reply::Gone);
            return;
        };
        if pending.started.elapsed() >= Duration::from_millis(450) {
            pending.job.reject(Reply::Busy);
            return;
        }
        if pending.output.is_none() {
            pending.output = self.session_manager.sessions()[index]
                .shell
                .capture_output_extent();
        }
        let delay = match pending.output.as_ref().and_then(|o| o.remaining()) {
            Some(0) if pending.refill => {
                // Four queued events can block the reader while bytes still
                // wait in the PTY. Give it one turn to publish that backlog,
                // then take a final fixed extent, even on continuous output.
                pending.refill = false;
                pending.output = None;
                Some(5)
            }
            Some(1..) => Some(2),
            _ => None,
        };
        if let Some(delay) = delay {
            self.covered_phone = Some(pending);
            if let Some(frame) = hidden {
                frame.request_logic_after(Duration::from_millis(delay));
            } else {
                // A visible window parses in the normal UI pass.
                ctx.request_repaint_of(egui::ViewportId::ROOT);
            }
            return;
        }
        self.answer_phone(ctx, index, pending.job);
        if hidden.is_some() {
            // Flush admitted input even if no future compositor frame arrives.
            self.pump_unpainted_sessions(ctx);
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
    }

    #[cfg(target_os = "linux")]
    fn answer_phone(&mut self, ctx: &egui::Context, index: usize, job: terminal_remote::Job) {
        use terminal_remote::Reply;
        if job.tab().is_some() {
            job.open_tab(|source, start| self.open_phone_tab(ctx, index, source, start));
            return;
        }
        let mouse = self
            .terminal_mouse_capture
            .as_ref()
            .filter(|capture| capture.reported_to_app && !capture.pending_controls.is_empty())
            .map(|capture| capture.session_id.as_str());
        let history = job.history_cursor();
        let codex = job.wants_codex();
        let Some(responses) = self.session_manager.protocol_response_sender(index) else {
            job.reject(Reply::Gone);
            return;
        };
        let session = &mut self.session_manager.sessions_mut()[index];
        let writable = session.shell.view_attached()
            && !session.shell.output_finished()
            // A retired writer cannot issue an extent. This check is atomic
            // and does not contend with queued input on the writer's mutex.
            && session.shell.capture_output_extent().is_some()
            && session.purpose != session::SessionPurpose::RetainedCommand;
        let generation = session.shell.view_ticket().generation;
        job.answer(generation, writable, |input| {
            let Some(terminal) = session.terminal.try_lock() else {
                return Reply::Busy;
            };
            if session
                .terminal_presentation
                .holding_frame(&terminal, std::time::Instant::now())
            {
                return Reply::Busy;
            }
            let Some(write) = input else {
                let reply = Reply::native(&terminal.vt, &terminal.scrollback, history.as_deref())
                    .for_native_codex(&terminal.vt, || {
                        codex
                            && crate::codex_preview::foreground_codex(session.get_shell_pid())
                                .is_some()
                    });
                if matches!(reply, Reply::Frame { .. }) {
                    session.phone_read =
                        terminal_remote::connection().map(|epoch| (epoch, generation));
                }
                return reply;
            };
            if terminal.vt.screen.use_alt_buffer != write.alternate {
                return Reply::Gone;
            }
            if !session.pending_input.is_empty() || !terminal.preedit_text.is_empty() {
                return Reply::Busy;
            }
            let Some(bytes) = write.input.native_bytes(&terminal.vt, || {
                (terminal.is_bracketed_paste_enabled()
                    && crate::codex_preview::foreground_codex(session.get_shell_pid()).is_some())
                .then_some(jterm_engine::terminal::BracketedPasteFraming::SevenBit)
            }) else {
                return Reply::Invalid;
            };
            drop(terminal);
            // Preserve both asynchronous reply ordering and the pane's
            // normal input FIFO, even when a different tab is focused.
            let id = session.metadata.session_id.clone();
            Reply::admitted(self.osc_paste_input_barriers.try_admit_control(
                &id,
                mouse,
                &responses,
                || session.queue_input(&bytes),
            ))
        });
    }

    // Wayland may withhold frame callbacks indefinitely from a covered surface.
    // Keep a native logic deadline even if sharing starts after the last paint.
    // A previous connection cannot keep a newly shared PTY running.
    #[cfg(target_os = "linux")]
    fn schedule_wayland_phone(&self, frame: &mut eframe::Frame) {
        let delay = if terminal_remote::connection().is_some() {
            60
        } else {
            450
        };
        frame.request_logic_after(Duration::from_millis(delay));
    }

    fn pump_unpainted_sessions(&mut self, ctx: &egui::Context) -> bool {
        // Complete already-admitted mouse controls in order, without deriving
        // new controls from the stale last UI frame.
        let pending_mouse_result = self
            .terminal_mouse_capture
            .as_mut()
            .filter(|capture| capture.reported_to_app && !capture.pending_controls.is_empty())
            .map(|capture| flush_mouse_controls(capture, &self.osc_paste_input_barriers));
        let retire_mouse = pending_mouse_result.as_ref().is_some_and(|result| {
            result
                .as_ref()
                .err()
                .is_some_and(|error| !error.is_backpressure())
        }) || self
            .terminal_mouse_capture
            .as_ref()
            .is_some_and(mouse_capture_is_complete);
        if let Some(Err(error)) = pending_mouse_result {
            log::warn!("hidden terminal mouse report: {error}");
        }
        if retire_mouse {
            self.terminal_mouse_capture = None;
            self.last_terminal_mouse_motion = None;
        }
        self.pump_unpainted_output(ctx, SessionPumpScope::All).0
    }

    fn pump_unpainted_output(
        &mut self,
        ctx: &egui::Context,
        scope: SessionPumpScope<'_>,
    ) -> (bool, bool) {
        let barrier = self
            .terminal_mouse_capture
            .as_ref()
            .filter(|capture| capture.reported_to_app && !capture.pending_controls.is_empty())
            .map(|capture| capture.session_id.clone());
        let mut pump = self.session_manager.pump_session_events(
            self.adaptive_frame_budget,
            barrier.as_deref(),
            &self.osc_paste_input_barriers,
            scope,
        );
        self.dispatch_runtime_effects(ctx, &mut pump, &[], false, true);
        (pump.has_more, pump.had_output)
    }

    fn request_idle_repaint(&self, ctx: &egui::Context) {
        let next_publication = self
            .layout()
            .panes()
            .iter()
            .filter_map(|pane| {
                let terminal = self
                    .session_manager
                    .sessions()
                    .get(pane.session_idx)?
                    .terminal
                    .try_lock()?;
                terminal.sync_output_timeout_delay()
            })
            .min();
        if let Some(delay) = next_publication {
            // An earlier idle paint would still show the held frame and
            // could keep the renderer busy across the publication deadline.
            session::request_publication_repaint(ctx, delay);
        } else {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    /// Apply owner effects identically with or without a painted root frame.
    fn dispatch_runtime_effects(
        &mut self,
        ctx: &egui::Context,
        background_pump: &mut session_manager::BackgroundPumpResult,
        visible_sessions: &[usize],
        window_focused: bool,
        hidden: bool,
    ) -> bool {
        for (session_idx, completed) in background_pump.completed_command_events.drain(..) {
            if let Some(session) = self.session_manager.sessions().get(session_idx) {
                self.agent_panel
                    .handle_completed(&session.metadata.session_id, &completed);
                self.command_correction.handle_completed(
                    &self.config,
                    self.agent_panel.session_active(),
                    &session.metadata.session_id,
                    &completed,
                );
                self.git_strip_cache
                    .mark_command_finished(&session.metadata.session_id);
            }
            // A visible split pane is watched exactly when the window itself
            // has focus; a hidden tab is never watched.
            maybe_notify_long_command(
                &self.config,
                &mut self.notification_window_started,
                &mut self.notifications_in_window,
                &completed,
                window_focused && visible_sessions.contains(&session_idx),
            );
            record_command_history(&self.config, &completed);
            if let Err(error) = execution_journal::submit(completed) {
                log::warn!("jsh execution output journal queue rejected an event: {error:?}");
            }
        }
        for (session_idx, error) in background_pump.errors.drain(..) {
            log::warn!("background session {}: {}", session_idx + 1, error);
        }
        if self.config.osc52_clipboard_read {
            for (session_idx, requests, destination) in background_pump.clipboard_requests.drain(..)
            {
                if destination == crate::terminal::ReplyDestination::Unknown {
                    continue;
                }
                let response_tx = self
                    .session_manager
                    .protocol_response_sender(session_idx)
                    .map(|sender| sender.with_reply_destination(destination));
                if let Some(session) = self.session_manager.get_session_mut(session_idx) {
                    if let Some(response_tx) = response_tx {
                        service_osc5522_clipboard_requests(
                            self.clipboard.is_some(),
                            &self.osc52_read_allowed,
                            &self.clipboard_request_in_flight,
                            Arc::clone(&session.terminal),
                            response_tx,
                            requests,
                        );
                    }
                }
            }
        } else {
            for (session_idx, requests, destination) in background_pump.clipboard_requests.drain(..)
            {
                if destination == crate::terminal::ReplyDestination::Unknown {
                    continue;
                }
                let response_tx = self
                    .session_manager
                    .protocol_response_sender(session_idx)
                    .map(|sender| sender.with_reply_destination(destination));
                if let Some(session) = self.session_manager.get_session_mut(session_idx) {
                    if let Some(response_tx) = response_tx {
                        for _ in &requests {
                            enqueue_terminal_protocol_response(
                                &response_tx,
                                &session.terminal,
                                osc_5522_packet("type=read:status=EPERM", None),
                                "OSC 5522 read-disabled response",
                            );
                        }
                    }
                }
            }
        }
        if self.config.osc52_clipboard_write {
            for (_session_idx, text) in background_pump.osc52_writes.drain(..) {
                enqueue_osc52_clipboard_write(
                    self.osc52_clipboard_write_tx.as_ref(),
                    &mut self.osc52_write_window_started,
                    &mut self.osc52_writes_in_window,
                    text,
                );
            }
        }
        for (session_idx, terminator, destination) in background_pump.osc52_queries.drain(..) {
            if destination == crate::terminal::ReplyDestination::Unknown {
                continue;
            }
            let response_route = self
                .session_manager
                .protocol_response_sender(session_idx)
                .zip(
                    self.session_manager
                        .sessions()
                        .get(session_idx)
                        .map(|session| Arc::clone(&session.terminal)),
                );
            if let Some((response_tx, terminal)) = response_route {
                let response_tx = response_tx.with_reply_destination(destination);
                if self.config.osc52_clipboard_read {
                    service_osc52_clipboard_query(
                        self.clipboard.is_some(),
                        &self.osc52_read_allowed,
                        &self.clipboard_request_in_flight,
                        terminal,
                        response_tx,
                        terminator,
                        &mut self.osc52_read_rate_limit,
                    );
                } else {
                    enqueue_terminal_protocol_response(
                        &response_tx,
                        &terminal,
                        osc52_clipboard_response_with_limit(
                            "",
                            MAX_OSC52_CLIPBOARD_RESPONSE_BYTES,
                            terminator,
                        ),
                        "OSC 52 read-disabled response",
                    );
                }
            }
        }
        for (_session_idx, title, body) in background_pump.notifications.drain(..) {
            show_desktop_notification(
                self.notification_tx.as_ref(),
                &mut self.notification_window_started,
                &mut self.notifications_in_window,
                title,
                body,
            );
        }
        for session_idx in background_pump.bells.drain(..) {
            if let Some(session) = self.session_manager.get_session_mut(session_idx) {
                let title = session.metadata.name.clone();
                maybe_notify_bell(window_focused, &mut session.last_bell_toast, &title);
            }
        }
        // 按稳定 ID 而不是索引关闭:关掉一个会话会让它之后的索引整体左移,
        // 而关掉一个只剩一个窗格的 tab 还会连带关掉该 tab 的其他会话,索引
        // 可能往任意方向漂移。ID 查不到就说明它已经被前一次关闭带走了。
        // 在关闭 tab 前先把真实 child wait status 交给 TaskManager，否则
        // opaque Agent PTY 只能得到一个无意义的“消失了”状态。
        let mut background_exit_notice = None;
        for exited in std::mem::take(&mut background_pump.exited_sessions) {
            let had_exit_notice = exited.exit_output_notice.is_some();
            let session_id = exited.session_id;
            let exit_code = exited.exit_code;
            if exited.exit_output_notice.is_some() {
                background_exit_notice = exited.exit_output_notice;
            }
            if let Some(editor) = self.vim9_editors.remove(&session_id) {
                editor.session.revoke();
            }
            if self.finish_shell_vim_exit(&session_id, exit_code, ctx) {
                if let Some(notice) = background_exit_notice {
                    self.set_status_for(notice, Duration::from_secs(8));
                    ctx.request_repaint();
                }
                return true;
            }
            if self.handle_agent_session_terminal_exit(&session_id) {
                continue;
            }
            let terminal_role = self.task_manager.terminal_role_for_session(&session_id);
            let task_terminal = self.handle_task_terminal_exit(&session_id, exit_code);
            let Some(session_idx) = self.session_manager.index_of(&session_id) else {
                continue;
            };
            if terminal_role == Some(crate::agent::TaskTerminalRole::Agent) {
                self.session_manager.retain_exited_command(&session_id);
                continue;
            }
            if task_terminal && self.session_manager.retain_exited_command(&session_id) {
                continue;
            }
            if hidden && session_idx == self.session_manager.active_index() {
                if self.session_manager.len() == 1
                    && exit_code.is_some_and(|code| code != 0)
                    && self.session_manager.sessions()[session_idx].shell.uptime()
                        < SHELL_STARTUP_GRACE
                {
                    self.status_message = format!(
                        "Shell failed to start (exit code {}). Check the `shell` setting in the config panel.",
                        exit_code.unwrap()
                    );
                    if let Some(notice) = background_exit_notice.take() {
                        self.status_message.push(' ');
                        self.status_message.push_str(&notice);
                    }
                    self.status_expires_at = None;
                    self.session_manager.retain_failed_startup(&session_id);
                    continue;
                }
                if had_exit_notice
                    && self.session_manager.len() == 1
                    && self.session_manager.retain_incomplete_exit(&session_id)
                {
                    continue;
                }
                if self.session_manager.len() == 1 {
                    if self.organism.eva.can_close_now() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    } else {
                        ctx.request_repaint();
                    }
                    continue;
                }
            }
            if self.session_manager.len() > 1
                && (hidden || session_idx != self.session_manager.active_index())
            {
                self.close_session_or_owning_tab(session_idx);
                self.schedule_session_save();
            }
        }
        if let Some(notice) = background_exit_notice {
            self.set_status_for(notice, Duration::from_secs(8));
        }
        false
    }

    /// Route click-to-cursor arrows produced by the previous render before
    /// collecting any input from this frame. The terminal pointer is a stable
    /// identity tag while the session owns its `Arc`; stale/unroutable bytes
    /// are discarded instead of being delivered to a replacement PTY.
    fn stage_prior_cursor_moves(&mut self, terminal_input_blocked: bool) -> (bool, bool) {
        let mut tagged_moves = Vec::with_capacity(self.pane_renderers.len() + 1);
        if let Some(tagged) = take_tagged_cursor_move(
            &mut self.renderer.cursor_move_terminal_ptr,
            &mut self.renderer.cursor_move_input,
        ) {
            tagged_moves.push(tagged);
        }
        for renderer in &mut self.pane_renderers {
            if let Some(tagged) = take_tagged_cursor_move(
                &mut renderer.cursor_move_terminal_ptr,
                &mut renderer.cursor_move_input,
            ) {
                tagged_moves.push(tagged);
            }
        }

        if terminal_input_blocked {
            return (false, false);
        }

        let mut had_input = false;
        let mut overflow = false;
        for (target, bytes) in tagged_moves {
            // `data_ptr`, not `Arc::as_ptr`: the tag is taken at render time
            // from the `&mut TerminalState` the renderer holds, which is the
            // mutex's *contents*. Comparing it against the address of the
            // `Mutex` itself never matched, and every click-to-cursor move was
            // silently dropped here.
            let routed = self
                .session_manager
                .sessions_mut()
                .iter_mut()
                .find(|session| {
                    session.terminal.data_ptr() as usize == target
                        && session.purpose != crate::session::SessionPurpose::RetainedCommand
                });
            if let Some(session) = routed {
                had_input = true;
                overflow |= !session.queue_input(&bytes);
            }
        }
        (had_input, overflow)
    }

    fn new(
        cfg: &config::Config,
        no_restore: bool,
        repaint_ctx: egui::Context,
        wgpu_render_state: Option<egui_wgpu::RenderState>,
    ) -> std::result::Result<Self, String> {
        let terminal_font_pixels_per_point = repaint_ctx.pixels_per_point();
        #[cfg(target_os = "linux")]
        let workspace_ui_wake = runtime_wake::egui_wake(repaint_ctx.clone());
        let launch = terminal_launch::Launch::current();
        crate::pty::set_auto_vim_gui(launch.auto_vim_gui(cfg.vim9.auto_gui));
        let startup_request = vim9_ide::startup_target()?;
        let shell_entry = startup_request
            .as_ref()
            .is_some_and(|request| request.is_shell_command());
        let startup_editor = startup_request
            .map(jterm_core::vim9::Vim9Session::start)
            .transpose()
            .map_err(|e| format!("Vim9 IDE could not start: {e}"))?;
        let startup_root = startup_editor.as_ref().map(|s| s.root().to_path_buf());
        let startup_argv = startup_editor.as_ref().map(|s| s.launch_argv());
        let (cols, rows) = clamp_terminal_dimensions(cfg.cols, cfg.rows);
        crate::debug_log!(
            "[INIT] terminal dimensions cfg=({}, {}) clamped=({}, {})",
            cfg.cols,
            cfg.rows,
            cols,
            rows
        );

        // A --terminal window must not prevent a later normal window from restoring.
        let lock_file = if launch.terminal_only() {
            None
        } else {
            session_persistence::try_acquire_instance_lock().map(Arc::new)
        };
        let is_first_instance = lock_file.is_some();

        let mut session_restore_notice = None;
        let mut session_recovery = None;
        let mut session_persistence_blocked = no_restore || startup_editor.is_some();

        // 仅在首个实例且配置允许时恢复会话。损坏文件先移到旁路备份；
        // 若备份失败则禁止本进程保存，绝不让新建的单会话覆盖原始证据。
        let saved_snapshot = if cfg.restore_session
            && is_first_instance
            && !session_persistence_blocked
        {
            match cfg.resolved_session_history_path() {
                Ok(path) => {
                    let (loaded, recovery) = session_recovery::SessionRecovery::load(&path);
                    session_recovery = recovery;
                    match loaded {
                        Ok(snapshot) => snapshot,
                        Err(error) => {
                            eprintln!(
                                "[SessionPersistence] Failed to load {}: {error}",
                                path.display()
                            );
                            // ember donated this idea to the family; core's copy
                            // is a strict superset (a *dangling* symlink at a
                            // backup name no longer counts as free), so there is
                            // one scheme, not two.
                            match jterm_core::snapshot_file::quarantine_corrupt(&path) {
                                Ok(backup) => {
                                    session_restore_notice = Some(format!(
                                        "Session restore failed; original moved to {}",
                                        backup.display()
                                    ));
                                }
                                Err(backup_error) => {
                                    session_persistence_blocked = true;
                                    session_restore_notice = Some(format!(
                                        "Session restore failed and was not overwritten: {backup_error}"
                                    ));
                                }
                            }
                            None
                        }
                    }
                }
                Err(error) => {
                    session_persistence_blocked = true;
                    session_restore_notice =
                        Some(format!("Session persistence is unavailable: {error}"));
                    None
                }
            }
        } else {
            if !is_first_instance && !launch.terminal_only() {
                eprintln!("[SessionPersistence] Another instance is running, starting fresh");
            }
            None
        };

        // 创建首个会话，使用保存的 cwd 和 session_id（如果有）
        let first_cwd = startup_root
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .or_else(|| launch.terminal_directory.clone())
            .or_else(|| {
                saved_snapshot
                    .as_ref()
                    .and_then(|s| s.sessions.first()?.cwd.as_deref().map(String::from))
            });
        let first_session_id = saved_snapshot
            .as_ref()
            .and_then(|s| s.sessions.first()?.session_id.as_deref().map(String::from))
            .filter(|id| session::is_valid_jsh_session_id(id))
            .unwrap_or_else(session::generate_session_id);
        let saved_active_index = saved_snapshot.as_ref().and_then(|s| s.active_index);
        let saved_tab_layouts: Vec<session_persistence::LayoutSnapshot> = saved_snapshot
            .as_ref()
            .map(|snapshot| snapshot.tabs.clone())
            .unwrap_or_default();
        let saved_active_tab = saved_snapshot.as_ref().and_then(|s| s.active_tab);
        let mut terminal = TerminalState::new_native_session(cols, rows);
        if let Some(argv) = launch.execute.as_deref() {
            terminal.set_inline_cli_launch(crate::agent_cli::is_inline_launch(argv));
        }

        let configured_shell = std::env::var("EMBER_SHELL").ok().or(cfg.shell.clone());
        // Resolve once before spawning the first shell and restoring saved panes.
        let current_theme = theme::Theme::get_theme(&cfg.theme).unwrap_or_default();
        let colors = session_manager::terminal_default_colors(&current_theme);

        let shell = match ShellSession::new_with_pinned_cwd(
            cols,
            rows,
            first_cwd.as_deref(),
            Some(&first_session_id),
            configured_shell.as_deref(),
            startup_argv.as_deref().or(launch.execute.as_deref()),
            None,
            Some(colors.background),
            crate::runtime_wake::shell_wake(repaint_ctx.clone()),
        ) {
            Ok(session) => {
                eprintln!("✓ Shell session started successfully");
                session
            }
            Err(error) if startup_editor.is_some() => {
                return Err(format!("Vim9 editor process could not start: {error:#}"));
            }
            Err(error)
                if saved_snapshot.is_some()
                    && first_cwd.is_some()
                    && ShellSession::failed_working_directory(&error) =>
            {
                eprintln!("✗ Failed to start shell with saved cwd, falling back: {error:#}");
                ShellSession::new_with_pinned_cwd(
                    cols,
                    rows,
                    None,
                    Some(&first_session_id),
                    configured_shell.as_deref(),
                    None,
                    None,
                    Some(colors.background),
                    crate::runtime_wake::egui_wake(repaint_ctx.clone()),
                )
                .map_err(|retry| {
                    format!("Cannot create shell session: {retry} (after fallback from: {error:#})")
                })?
            }
            Err(error) => return Err(format!("Cannot create shell session: {error:#}")),
        };

        let mut session = Session::with_default_name_and_session_id(
            0,
            Arc::new(ParkingMutex::new(terminal)),
            shell,
            first_session_id.clone(),
        );
        let mut vim9_editors = std::collections::HashMap::new();
        let vim9_shell_entry_session = shell_entry.then(|| first_session_id.clone());
        if startup_editor.is_some() || launch.execute.is_some() {
            session.purpose = crate::session::SessionPurpose::EphemeralCommand;
        }
        if let Some(editor) = startup_editor {
            session.metadata.name = "Vim9 IDE".to_string();
            vim9_editors.insert(
                first_session_id,
                vim9_ide::Workbench::new(editor, &cfg.vim9),
            );
        } else if !launch.terminal_only() && saved_snapshot.is_none() && cfg.show_welcome_on_startup
        {
            session.entry = crate::session::EntryPhase::Welcome;
        }
        let mut session_manager = SessionManager::new(session, repaint_ctx, configured_shell);
        session_manager.set_terminal_default_colors(colors);

        let mut pane_history = completed_history::PaneHistory::default();
        // Attach history only to pane IDs admitted by the restored layout.
        if let Some(snap) = saved_snapshot {
            if !session_persistence_blocked
                && jterm_core::execution_journal::output_capture_enabled()
            {
                if let Ok(path) = cfg.resolved_session_history_path() {
                    pane_history.bind_layout(&path, &snap);
                }
            }
            session_manager.restore_from_snapshots(snap.sessions, saved_active_index);
            pane_history.restore(session_manager.sessions());
            eprintln!(
                "[SessionPersistence] Restored {} sessions",
                session_manager.len()
            );
        }

        for session in session_manager.sessions_mut() {
            let mut terminal = session.terminal.lock();
            terminal.set_max_scrollback(cfg.scrollback_lines);
        }

        let clipboard = ClipboardManager::new().ok();
        let osc52_clipboard_write_tx = spawn_osc52_clipboard_writer(clipboard.is_some());

        let keybindings = match keybindings::KeyBindings::load() {
            Ok(bindings) => bindings,
            Err(error) => {
                eprintln!("[Keybindings] Failed to load keybindings.toml; using defaults: {error}");
                keybindings::KeyBindings::default()
            }
        };

        let mut renderer = TerminalRenderer::new(
            cfg.font_size,
            cfg.padding + 12.0,
            cfg.line_spacing,
            cfg.scrollbar_visibility.clone(),
            current_theme.clone(),
        );
        renderer.opacity = cfg.opacity;
        renderer.font_ligatures = cfg.font_ligatures;
        renderer.set_native_rich_font_family(cfg.get_font_family());
        renderer.click_moves_cursor = cfg.click_moves_cursor;
        renderer.select_presentation(cfg.effective_terminal_mode());
        renderer.block_compact = cfg.block_compact;
        renderer.gpu_rendering = cfg.gpu_rendering;
        renderer.wgpu_render_state = wgpu_render_state.clone();
        let stream_audio = ui::WindowStreamAudio::default();
        renderer.set_window_stream_audio(stream_audio.clone());

        // 布局引用稳定 session ID，因此某个 shell 恢复失败时可以只折叠
        // 对应分支；旧版/损坏快照则从真正的活跃 session 回退到单 pane。
        let restored_session_ids: Vec<String> = session_manager
            .sessions()
            .iter()
            .map(|session| session.metadata.session_id.clone())
            .collect();
        let mut tabs = tab_manager::TabManager::restore(
            &saved_tab_layouts,
            &restored_session_ids,
            session_manager.active_index(),
            saved_active_tab,
        );
        if let Some(mode) = cfg.active_tab_mode {
            tabs.set_active_presentation(mode);
        }
        if let Some(focused_idx) = tabs.active_focused_session() {
            session_manager.switch_session(focused_idx);
        }

        // Multi-pane renderers are allocated on demand and trimmed when panes
        // close, avoiding four full GPU/text caches in the common one-pane case.
        let pane_renderers = Vec::new();

        // Retain a failed history load as paused state with a recovery notice,
        // so later palette/search events neither overwrite nor retry it.
        let (history, ui_history_persistence) =
            history_persistence::UiHistoryPersistence::restore(config::Config::ui_history_path());

        let mut command_palette = command_palette::CommandPalette::new();
        command_palette.restore_recent_commands(history.recent_commands);
        let mut search_state = search::SearchState::new();
        search_state.restore_history(history.search_history);
        // 配置读不出来时优先报告它:此后所有保存都被拒绝(见 Config::load_error),
        // 不说的话用户只会看到"设置改了但重启就没了"。
        let startup_notice = match &cfg.load_error {
            Some(error) => Some(format!(
                "Configuration was not applied and will not be overwritten: {error}"
            )),
            None => session_restore_notice,
        }
        .or_else(|| ui_history_persistence.notice().map(str::to_owned));
        let initial_status_expires_at = startup_notice
            .as_ref()
            .map(|_| std::time::Instant::now() + Duration::from_secs(10));
        let initial_status_message = startup_notice.unwrap_or_default();
        let agent_runtime =
            agent::AgentRuntimeManager::hosted(app::agent_sessions::workspace_task_namespace());
        #[cfg(target_os = "linux")]
        let workspace_wake =
            workspace_wake::WorkspaceWake::attach(&agent_runtime, workspace_ui_wake);

        Ok(TerminalApp {
            session_manager,
            #[cfg(target_os = "linux")]
            last_wayland_frame: None,
            #[cfg(target_os = "linux")]
            covered_phone: None,
            observers: Vec::new(),
            observer_serial: 0,
            vim9_editors,
            vim9_window_close_pending: false,
            window_close_confirmation: None,
            pane_close_confirmation: None,
            tab_close_confirmation: None,
            vim9_pending_tab_closes: Vec::new(),
            vim9_shell_entry_session,
            vim9_shell_tabs: Default::default(),
            codex_file: Default::default(),
            renderer,
            stream_audio,
            terminal_font_pixels_per_point,
            clipboard,
            clipboard_request_in_flight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            osc52_read_allowed: Arc::new(AtomicBool::new(cfg.osc52_clipboard_read)),
            #[cfg(target_os = "linux")]
            ssh_image: None,
            osc_paste_input_barriers: crate::session_manager::SessionInputBarriers::default(),
            osc52_clipboard_write_tx,
            osc52_write_window_started: std::time::Instant::now(),
            osc52_writes_in_window: 0,
            osc52_read_rate_limit: Osc52ReadRateLimit::default(),
            cols,
            rows,
            next_cursor_blink_time: std::time::Instant::now() + Duration::from_millis(1000),
            cursor_visible: true,
            last_activity_time: std::time::Instant::now(),
            status_message: initial_status_message,
            status_expires_at: initial_status_expires_at,
            last_window_title: String::new(),
            hovered_tab_index: None,
            dragging_tab: None,
            dragging_tab_session_id: None,
            tab_drag_pointer_origin: None,
            tab_drag_hover_session_id: None,
            tab_drag_hover_started_at: None,
            tab_drag_origin_history: None,
            drag_start_pos: None,
            tab_drag_origin: None,
            sidebar_drag_escape_held: false,
            current_mouse_x: 0.0,
            tab_scroll_offset: 0.0,
            renaming_tab: None,
            search_state,
            find_query_focus_id: None,
            deferred_find: Vec::new(),
            sidebar: {
                let mut sb = sidebar::Sidebar::new();
                sb.visible = true; // The reference workspace navigation is visible by default.

                // 三个视图在两种 tab 栏布局下都可用：Top 模式下侧边栏的
                // Sessions 列表与顶部 tab 栏并存(与 frost 一致)。
                sb.view = sidebar::effective_view(cfg.sidebar_view, cfg.experimental_task_sidebar);
                if let Some(root) = startup_root.filter(|_| cfg.vim9.project_panel) {
                    sb.visible = true;
                    sb.view = sidebar::SidebarView::Files;
                    if let Some(error) = sb.set_current_dir(root) {
                        eprintln!("[Vim9] file tree: {error}");
                    }
                }
                sb
            },
            reference_inspector: Default::default(),
            sidebar_name_dialog: None,
            sidebar_delete_dialog: None,
            sidebar_drop_rect: None,
            files_tree_keyboard_scope: None,
            files_tree_keys: Default::default(),
            last_pointer_pos: None,
            ssh_files_follow: Default::default(),
            active_session_epoch: 1,
            command_sidebar: Default::default(),
            task_sidebar: Default::default(),
            agent_sessions: Default::default(),
            block_review: None,
            reading_history: Default::default(),
            block_selection: None,
            block_bar_user_hidden: false,
            block_search: Default::default(),
            block_bookmarks: Default::default(),
            pending_session_export: None,
            search_replace_panel: search_replace_panel::SearchReplacePanel::new(),
            link_detector: link::LinkDetector::new(link::LinkDetectionConfig::default()),
            hovered_link: None,
            pending_link_activation: None,
            local_preview_panel: Default::default(),
            #[cfg(unix)]
            codex_ide_panel: Default::default(),
            #[cfg(unix)]
            notebook_panel: Default::default(),
            cached_links: Vec::new(),
            cached_links_projection_key: None,
            cached_links_terminal_ptr: usize::MAX,
            keybindings,
            held_recent_tab_key: None,
            held_tab_switcher_key: None,
            command_palette,
            palette_shortcuts: Default::default(),
            history_picker: None,
            history_library: jterm_core::workflows::BackgroundRefresh::new(Default::default()),
            prompt_fill_enter_latch: Default::default(),
            prompt_fill_enter_down: false,
            native_enter_ownership: Default::default(),
            terminal_ime: Default::default(),
            frame_ime_owner: None,
            ime_origin_terminal: None,
            workflow_picker: None,
            workflow_args: None,
            workflow_library: jterm_core::workflows::BackgroundRefresh::new(Default::default()),
            workflow_refusals: Vec::new(),
            force_resize_session: false,
            current_theme,
            tabs,
            pane_renderers,
            dragging_divider: None,
            pane_status_cache: pane_header::PaneStatusCache::new(),
            git_strip_cache: pane_header::GitStripCache::new(),
            pane_drag: None,
            tab_bar_drop_rects: Vec::new(),
            help_panel: help::HelpPanel::new(),
            remote_picker: Default::default(),
            remote_desktop: None,
            config_panel: config_panel::ConfigPanel::new(),
            organism: organism_ui::OrganismHost::default(),
            debug_panel: debug_panel::DebugPanel::new(),
            agent_panel: agent_panel::AgentPanel::new(),
            command_correction: command_correction::CorrectionMonitor::default(),
            // 与会话快照同一所有权规则：只有持实例锁的主窗口写共享聊天库文件，
            // 后开的窗口可以浏览/对话但落盘由主窗口负责。
            ai_chat_panel: ai_chat_panel::AiChatPanel::with_persistence_owner(is_first_instance),
            ai_command_suggestion: None,
            agent_diff: agent::AgentDiffPanel::new(),
            task_manager: agent::TaskManager::new(),
            agent_runtime,
            #[cfg(target_os = "linux")]
            workspace_wake,
            jsh_notice: jsh_ui::JshNotice::default(),
            config: cfg.clone(),
            config_save_pending: false,
            config_save_retry: Default::default(),
            config_save_deadline: std::time::Instant::now(),
            session_save_pending: !session_persistence_blocked,
            session_save_deadline: std::time::Instant::now() + std::time::Duration::from_secs(1),
            session_persistence_blocked,
            session_recovery,
            pane_history,
            ui_history_persistence,
            _lock_file: lock_file,
            mouse_line_wheel: jterm_core::wheel::WheelAccumulator::default(),
            mouse_point_wheel: jterm_core::wheel::WheelAccumulator::default(),
            mouse_wheel_alt_screen: None,
            mouse_wheel_alt_modifier: None,
            mouse_wheel_session_id: None,
            alternate_scroll_wheel: crate::alternate_scroll::AlternateScrollWheel::default(),
            terminal_mouse_capture: None,
            last_terminal_mouse_motion: None,
            font_zoom: font_zoom::FontZoom::default(),
            frame_events: Vec::new(),
            frame_keyboard: Default::default(),
            terminal_trace_prepared_pass: None,
            kitty_keyboard: Default::default(),
            paste_key_state: Default::default(),
            keyboard_input_buffer: Vec::new(),
            adaptive_frame_budget: 65536, // 初始值 64KB
            backlogged_frame: None,
            output_redraw: None,
            config_last_check: std::time::Instant::now(),
            smooth_scroll_velocity: 0.0,
            smooth_scroll_pixel_offset: 0.0,
            pending_paste_confirm: None,
            paste_dont_ask_again: false,
            notification_tx: spawn_desktop_notification_worker(),
            notification_window_started: std::time::Instant::now(),
            notifications_in_window: 0,
        })
    }

    fn sync_tab_presentation(&mut self) {
        let mode = self
            .tabs
            .active_presentation(self.config.default_terminal_mode());
        if self.config.active_tab_mode != Some(mode) {
            self.config.active_tab_mode = Some(mode);
            self.renderer.select_presentation(mode);
            for renderer in &mut self.pane_renderers {
                renderer.select_presentation(mode);
            }
            self.force_resize_session = true;
        }
    }

    fn apply_runtime_config(&mut self, ctx: &egui::Context) {
        self.sync_tab_presentation();
        crate::pty::set_auto_vim_gui(
            terminal_launch::Launch::current().auto_vim_gui(self.config.vim9.auto_gui),
        );
        self.osc52_read_allowed
            .store(self.config.osc52_clipboard_read, Ordering::Release);
        if !self.config.command_cards_enabled() {
            self.clear_block_selection();
        }
        let effective_sidebar_view =
            sidebar::effective_view(self.sidebar.view, self.config.experimental_task_sidebar);
        if effective_sidebar_view != self.sidebar.view {
            self.sidebar.note_files_user_intent();
            self.sidebar.view = effective_sidebar_view;
        }
        // Apply UI scale: use config value if provided, otherwise use native DPI
        let scale = self
            .config
            .ui_scale
            .unwrap_or_else(|| ctx.native_pixels_per_point().unwrap_or(1.0));
        ctx.set_pixels_per_point(scale);

        // eframe chooses Glow vs WGPU when the native window is created; that
        // backend cannot be swapped by hot reload. Keep the newly configured
        // value for the next launch, but apply all other settings against the
        // renderer that is actually alive in this process.
        let runtime_uses_wgpu = self.renderer.wgpu_render_state.is_some();
        let mut runtime_config = self.config.clone();
        runtime_config.app_renderer = if runtime_uses_wgpu {
            config::AppRendererType::Wgpu
        } else {
            config::AppRendererType::Glow
        };
        configure_fonts_and_gpu(
            ctx,
            self.renderer.wgpu_render_state.as_ref(),
            &runtime_config,
        );
        apply_theme_visuals(ctx, &self.current_theme);

        self.renderer.font_size = self.config.font_size;
        self.renderer.padding = self.config.padding + 12.0;
        self.renderer.line_spacing = self.config.line_spacing;
        self.renderer.scrollbar_visibility = self.config.scrollbar_visibility.clone();
        self.renderer.theme = self.current_theme.clone();
        self.renderer.opacity = self.config.opacity;
        self.renderer.font_ligatures = self.config.font_ligatures;
        self.renderer
            .set_native_rich_font_family(self.config.get_font_family());
        self.renderer.click_moves_cursor = self.config.click_moves_cursor;
        self.renderer
            .select_presentation(self.config.effective_terminal_mode());
        self.renderer.block_compact = self.config.block_compact;
        self.renderer.gpu_rendering = runtime_uses_wgpu && self.config.gpu_rendering;
        self.renderer.sync_font_metrics(ctx);
        self.renderer.invalidate_font_cache();

        for renderer in &mut self.pane_renderers {
            renderer.font_size = self.config.font_size;
            renderer.padding = self.config.padding + 12.0;
            renderer.line_spacing = self.config.line_spacing;
            renderer.scrollbar_visibility = self.config.scrollbar_visibility.clone();
            renderer.theme = self.current_theme.clone();
            renderer.opacity = self.config.opacity;
            renderer.font_ligatures = self.config.font_ligatures;
            renderer.set_native_rich_font_family(self.config.get_font_family());
            renderer.click_moves_cursor = self.config.click_moves_cursor;
            renderer.select_presentation(self.config.effective_terminal_mode());
            renderer.block_compact = self.config.block_compact;
            renderer.gpu_rendering = runtime_uses_wgpu && self.config.gpu_rendering;
            renderer.sync_font_metrics(ctx);
            renderer.invalidate_font_cache();
        }

        for session in self.session_manager.sessions_mut() {
            let mut terminal = session.terminal.lock();
            terminal.set_max_scrollback(self.config.scrollback_lines);
        }

        ctx.request_repaint();
    }

    /// Surgical apply for font-size-only changes (Ctrl+wheel / font:* keys).
    /// The full apply_runtime_config path re-resolves fonts through fontconfig
    /// (subprocess per candidate), re-reads the font files from disk and swaps
    /// the whole egui font atlas — none of which a size change needs, and all
    /// of which makes interactive zooming stutter. Resize the live GPU atlas in
    /// place and refresh the renderers' cell metrics instead. Native output
    /// scale changes also alter the atlas's physical raster size.
    fn apply_font_size_change(&mut self, ctx: &egui::Context) {
        let pixels_per_point = ctx.pixels_per_point();
        self.terminal_font_pixels_per_point = pixels_per_point;
        if let Some(render_state) = self.renderer.wgpu_render_state.as_ref() {
            let font_size_px = self.config.font_size * pixels_per_point;
            let mut renderer = render_state.renderer.write();
            if let Some(gpu_res) = renderer
                .callback_resources
                .get_mut::<gpu::callback::GpuResources>()
            {
                gpu_res.atlas.set_font_size_px(
                    &render_state.device,
                    &render_state.queue,
                    font_size_px,
                );
            }
        }

        self.renderer.font_size = self.config.font_size;
        self.renderer.sync_font_metrics(ctx);
        self.renderer.invalidate_font_cache();
        for renderer in &mut self.pane_renderers {
            renderer.font_size = self.config.font_size;
            renderer.sync_font_metrics(ctx);
            renderer.invalidate_font_cache();
        }

        ctx.request_repaint();
    }

    fn create_session_with_current_config(
        &mut self,
        name: Option<String>,
        tags: Option<Vec<String>>,
    ) -> usize {
        let (cols, rows) = clamp_terminal_dimensions(self.cols, self.rows);
        let old_len = self.session_manager.len();
        let new_idx =
            self.session_manager
                .new_session(name, tags, cols, rows, self.config.scrollback_lines);
        if self.session_manager.len() > old_len {
            // 会话索引是全局的，所以插入要在每个 tab 的树里重编号，不只是
            // 当前 tab。新会话本身还没有归属，由调用方决定是分屏还是开新 tab。
            self.tabs.on_session_inserted(new_idx);
        }
        new_idx
    }

    /// Files-header Local action: open a fresh interactive tab at the exact
    /// tree root. This is explicit rather than inheriting the active PTY's cwd,
    /// because the user may have browsed the tree independently.
    fn open_local_terminal_at_sidebar_root(&mut self, cwd: &std::path::Path) {
        let (cols, rows) = clamp_terminal_dimensions(self.cols, self.rows);
        let created = match self.session_manager.new_session_in_cwd(
            None,
            None,
            cwd,
            cols,
            rows,
            self.config.scrollback_lines,
        ) {
            Ok(created) => created,
            Err(error) => {
                self.set_status_for(
                    format!("Could not open a terminal from the Files directory: {error}"),
                    Duration::from_secs(5),
                );
                return;
            }
        };
        self.tabs.on_session_inserted(created.session_index);
        self.insert_tab_and_suspend_canvas(created.session_index);
        self.activate_session(created.session_index);
        self.force_resize_session = true;
        self.schedule_session_save();
        let display = jterm_core::review_input::safe_inline_display(&cwd.to_string_lossy(), 256);
        self.set_status_for(
            format!("Opened a local terminal in {display}"),
            Duration::from_secs(5),
        );
    }

    fn active_ssh_files_observation(&self) -> ssh_files_follow::Observation {
        self.session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .map(ssh_files_follow::observe_session)
            .unwrap_or(ssh_files_follow::Observation::None)
    }

    fn active_session_allows_local_files_cwd_follow(&self) -> bool {
        let Some(session) = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
        else {
            return false;
        };
        session.purpose == crate::session::SessionPurpose::Interactive
            && matches!(
                ssh_files_follow::observe_session(session),
                ssh_files_follow::Observation::None
            )
    }

    /// Advance the single-flight hand-written SSH observer. Probe completion
    /// is gated before *any* status/tree/sidebar mutation; a stale success or
    /// failure is silently discarded because the user's newer UI/session
    /// intent owns the surface.
    fn update_ssh_files_follow(&mut self, ctx: &egui::Context, frame_start_files_user_intent: u64) {
        while let Some(result) = self.ssh_files_follow.try_result() {
            if self
                .ssh_files_follow
                .pending
                .as_ref()
                .is_none_or(|pending| pending.token != result.token)
            {
                continue;
            }
            let pending = self
                .ssh_files_follow
                .pending
                .take()
                .expect("matching pending SSH Files probe");
            let observation = self.active_ssh_files_observation();
            let observation_epoch = self.ssh_files_follow.sync_observation(&observation);
            let sidebar_ui = ssh_files_follow::SidebarUiSnapshot::capture(
                &self.sidebar,
                self.sidebar_name_dialog.is_some() || self.sidebar_delete_dialog.is_some(),
            );
            let sidebar_ui_epoch = self.ssh_files_follow.sync_sidebar_ui(&sidebar_ui);
            let files_context_current =
                self.sidebar.files_intent_is_current(&pending.files_context)
                    && !self.sidebar.has_pending_op();
            if !ssh_files_follow::result_is_current(
                &pending,
                &observation,
                observation_epoch,
                self.active_session_epoch,
                self.sidebar.files_user_intent_generation(),
                sidebar_ui_epoch,
                files_context_current,
                &self.sidebar.current_dir,
                &sidebar_ui,
            ) {
                // A user file operation or Files UI change that happened while
                // the network probe was in flight owns the surface and
                // consumes this observation. Only a real process/focus
                // authority change re-arms it; ordinary UI cancellation must
                // not turn the same argv into a surprise automatic retry.
                if ssh_files_follow::stale_probe_should_rearm(
                    &pending,
                    &observation,
                    observation_epoch,
                    self.active_session_epoch,
                    self.sidebar.files_user_intent_generation(),
                    sidebar_ui_epoch,
                    files_context_current,
                    &self.sidebar.current_dir,
                    &sidebar_ui,
                ) {
                    // Focus/process ABA is not a user rejection of Files
                    // following. The old staged result is invalid, but when
                    // this exact session becomes active again it deserves a
                    // fresh probe rather than remaining deduped forever.
                    self.ssh_files_follow.rearm_after_stale_probe(&pending.key);
                }
                continue;
            }

            let label = crate::config::remote_host_runtime_label(&pending.profile);
            match pending.commit {
                ssh_files_follow::FollowCommit::RebindCurrentOverlay => {
                    match self.sidebar.finish_probed_execution_overlay(
                        pending.overlay,
                        result.outcome.map(|snapshot| snapshot.home),
                    ) {
                        Ok(()) => {
                            self.ssh_files_follow.clear_failure();
                            self.set_status_for(
                                format!("Files verified and switched the SSH connection: {label}"),
                                Duration::from_secs(5),
                            );
                        }
                        Err(error) => {
                            self.ssh_files_follow.record_failure(pending.key);
                            let error = jterm_core::review_input::safe_inline_display(&error, 320);
                            self.set_status_for(
                                format!(
                                    "Could not update the remote Files connection: {error}. The previous tree and connection are unchanged. Non-interactive BatchMode needs a usable SSH key, agent, or reusable ControlMaster/ControlPath socket; configure one and retry."
                                ),
                                Duration::from_secs(15),
                            );
                        }
                    }
                }
                ssh_files_follow::FollowCommit::ReplaceLocation => match result.outcome {
                    Ok(snapshot) => {
                        let Some(location) = pending
                            .authority
                            .current_location(&pending.profile, &self.config.remote_hosts)
                        else {
                            self.ssh_files_follow.record_failure(pending.key);
                            self.set_status_for(
                                "Could not open remote Files automatically: the matching saved profile was modified, deleted, or became non-unique during the connection. Click Retry.",
                                Duration::from_secs(12),
                            );
                            continue;
                        };
                        let Some(listing) = snapshot.listing else {
                            self.ssh_files_follow.record_failure(pending.key);
                            continue;
                        };
                        match self.sidebar.commit_probed_location_listing(
                            location,
                            pending.overlay,
                            snapshot.home,
                            listing,
                        ) {
                            Ok(()) => {
                                self.ssh_files_follow.clear_failure();
                                self.set_status_for(
                                    format!("Files followed SSH: {label}"),
                                    Duration::from_secs(5),
                                );
                            }
                            Err(error) => {
                                self.ssh_files_follow.record_failure(pending.key);
                                self.set_status_for(
                                    format!("Could not open remote Files automatically: {error}. Click Retry."),
                                    Duration::from_secs(12),
                                );
                            }
                        }
                    }
                    Err(error) => {
                        self.ssh_files_follow.record_failure(pending.key);
                        let error = jterm_core::review_input::safe_inline_display(&error, 320);
                        self.set_status_for(
                            format!(
                                "Could not open remote Files automatically: {error}. Non-interactive BatchMode needs a usable SSH key, agent, or reusable ControlMaster/ControlPath socket; configure one and retry."
                            ),
                            Duration::from_secs(15),
                        );
                    }
                },
            }
        }

        let observation = self.active_ssh_files_observation();
        let observation_epoch = self.ssh_files_follow.sync_observation(&observation);
        let sidebar_ui = ssh_files_follow::SidebarUiSnapshot::capture(
            &self.sidebar,
            self.sidebar_name_dialog.is_some() || self.sidebar_delete_dialog.is_some(),
        );
        let sidebar_ui_epoch = self.ssh_files_follow.sync_sidebar_ui(&sidebar_ui);
        if let Some(pending) = &self.ssh_files_follow.pending {
            if !ssh_files_follow::result_is_current(
                pending,
                &observation,
                observation_epoch,
                self.active_session_epoch,
                self.sidebar.files_user_intent_generation(),
                sidebar_ui_epoch,
                self.sidebar.files_intent_is_current(&pending.files_context)
                    && !self.sidebar.has_pending_op(),
                &self.sidebar.current_dir,
                &sidebar_ui,
            ) {
                pending
                    .cancellation
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        match observation {
            ssh_files_follow::Observation::None => {
                // SSH exiting only re-arms future observations; the transient
                // Files tree remains exactly where the user left it.
                self.ssh_files_follow.mark_observation_absent();
            }
            ssh_files_follow::Observation::Unsupported { key, reason } => {
                if self.ssh_files_follow.pending.is_none()
                    && !self.ssh_files_follow.was_handled(&key)
                {
                    self.ssh_files_follow.mark_handled(key);
                    self.set_status_for(
                        format!("Could not open remote Files automatically: {reason}"),
                        Duration::from_secs(7),
                    );
                }
            }
            ssh_files_follow::Observation::Target {
                key,
                profile,
                overlay,
            } => {
                let retry = self.ssh_files_follow.retry_requested_for(&key);
                if ssh_files_follow::same_frame_files_intent_suppresses_new_observation(
                    frame_start_files_user_intent,
                    self.sidebar.files_user_intent_generation(),
                ) {
                    // This frame's user action predates the first time the
                    // observation can be staged. Treat it exactly like an
                    // in-flight gate failure instead of letting end-of-frame
                    // ordering force-reveal Remote Files on a later callback.
                    self.ssh_files_follow.suppress_for_files_intent(&key);
                    return;
                }
                // Never let an automatic backend switch cancel work the user
                // had already started. This explicit Files intent consumes the
                // current observation; only the persistent Retry control can
                // ask for another probe of the same live process.
                if self.sidebar.has_pending_op()
                    || self.sidebar_name_dialog.is_some()
                    || self.sidebar_delete_dialog.is_some()
                {
                    self.ssh_files_follow.suppress_for_files_intent(&key);
                    return;
                }
                if self.ssh_files_follow.pending.is_some() {
                    return;
                }
                if self.ssh_files_follow.was_handled(&key) && !retry {
                    return;
                }
                let same_target_with_valid_tree = ssh_files_follow::location_matches_observed(
                    self.sidebar.location(),
                    &self.config.remote_hosts,
                    &profile,
                ) && self.sidebar.root.is_some()
                    && self.sidebar.current_dir.is_absolute()
                    && self.sidebar.location_error().is_none();
                let commit = match ssh_files_follow::same_target_action(
                    same_target_with_valid_tree,
                    self.sidebar.execution_overlay(),
                    &overlay,
                ) {
                    ssh_files_follow::SameTargetAction::RevealExisting => {
                        self.ssh_files_follow.mark_handled(key);
                        self.ssh_files_follow.clear_failure();
                        return;
                    }
                    ssh_files_follow::SameTargetAction::ProbeOverlayUpgrade => {
                        ssh_files_follow::FollowCommit::RebindCurrentOverlay
                    }
                    ssh_files_follow::SameTargetAction::DifferentLocation => {
                        ssh_files_follow::FollowCommit::ReplaceLocation
                    }
                };
                if let Err(problem) = crate::config::validate_remote_host(&profile) {
                    self.ssh_files_follow.mark_handled(key.clone());
                    self.ssh_files_follow.record_failure(key);
                    self.set_status_for(
                        format!("Could not open remote Files automatically: temporary SSH profile is unsafe: {problem}"),
                        Duration::from_secs(7),
                    );
                    return;
                }

                let authority =
                    ssh_files_follow::target_authority(&profile, &self.config.remote_hosts);
                if let Err(error) = remote_fs::validate_execution_endpoint(
                    &remote_fs::FsLocation::Transient(authority.profile().clone()),
                    &[],
                    &overlay,
                ) {
                    self.ssh_files_follow.mark_handled(key.clone());
                    self.ssh_files_follow.record_failure(key);
                    self.set_status_for(
                        format!("Could not open remote Files automatically: SSH execution overlay is unsafe: {error}"),
                        Duration::from_secs(12),
                    );
                    return;
                }

                let files_context = self.sidebar.files_intent_context();
                let root = self.sidebar.current_dir.clone();
                if retry {
                    self.ssh_files_follow.consume_retry_for(&key);
                }
                self.ssh_files_follow.mark_handled(key.clone());
                let pending = ssh_files_follow::PendingProbe {
                    cancellation: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    show_hidden: self.sidebar.show_hidden(),
                    token: 0,
                    observation_epoch,
                    active_session_epoch: self.active_session_epoch,
                    files_user_intent_generation: self.sidebar.files_user_intent_generation(),
                    sidebar_ui_epoch,
                    key: key.clone(),
                    authority,
                    profile: *profile,
                    overlay,
                    commit,
                    files_context,
                    root,
                    sidebar_ui,
                };
                if let Err(error) = self.ssh_files_follow.begin_probe(pending, ctx.clone()) {
                    self.ssh_files_follow.record_failure(key);
                    self.set_status_for(
                        format!("Could not open remote Files automatically: {error}. Click Retry."),
                        Duration::from_secs(12),
                    );
                }
            }
        }
    }

    /// 切换标签栏位置(顶部 ⇄ 侧边栏)，并同步侧边栏视图与配置。
    /// 由顶栏内的位置切换按钮调用(两种模式下均可触发)。
    fn toggle_tab_bar_position(&mut self) {
        self.sidebar.note_files_user_intent();
        self.config.tab_bar_position = match self.config.tab_bar_position {
            config::TabBarPosition::Top => config::TabBarPosition::Sidebar,
            config::TabBarPosition::Sidebar => config::TabBarPosition::Top,
        };
        if !matches!(self.config.tab_bar_position, config::TabBarPosition::Top) {
            // 标签移入侧边栏：恢复上次记住的视图并确保侧边栏可见，否则标签不可达
            self.sidebar.view = sidebar::effective_view(
                self.config.sidebar_view,
                self.config.experimental_task_sidebar,
            );
            self.sidebar.visible = true;
            if self.sidebar.view == sidebar::SidebarView::Files {
                if let Some(error) = self.sidebar.refresh() {
                    self.set_status_for(
                        format!("Files refresh failed: {error}"),
                        Duration::from_secs(5),
                    );
                }
            }
        }
        self.config_panel.sync_from_config(&self.config);
        self.schedule_config_save();
    }

    /// 渲染左侧文件树侧边栏。必须在 CentralPanel 之前调用，
    /// 否则中央区域不会正确收缩。
    #[allow(deprecated)]
    fn render_sidebar(&mut self, root_ui: &mut egui::Ui, preview_was_open: bool) {
        self.files_tree_keyboard_scope = None;
        // Configuration can change while the sidebar is hidden (and a Files
        // dialog can still be open). Reconcile before the visibility early
        // return so stale remote paths never retain a live dispatch context.
        if let Some(message) = self.sidebar.set_remote_hosts(&self.config.remote_hosts) {
            self.set_status_for(message, Duration::from_secs(6));
        }
        if let Some(error) = self.sidebar.poll_scan_results().into_iter().last() {
            self.set_status_for(
                format!("Files listing failed: {error}"),
                Duration::from_secs(5),
            );
        }
        // 文件操作 worker 的结果（新建/重命名/删除/粘贴、远程起始目录解析）。
        for message in self.sidebar.poll_op_results() {
            self.set_status_for(message, Duration::from_secs(5));
        }
        if self.sidebar.view == sidebar::SidebarView::Files
            && self.reference_inspector_visible(root_ui.ctx())
        {
            for error in self.sidebar.auto_revalidate_visible() {
                self.set_status_for(
                    format!("Remote Files background revalidation failed: {error}"),
                    Duration::from_secs(5),
                );
            }
            if self.sidebar.location().is_remote() {
                root_ui.ctx().request_repaint_after(Duration::from_secs(5));
            }
        }
        let files_selected = self.sidebar.view == sidebar::SidebarView::Files;
        if (files_selected
            && (!self.reference_inspector_visible(root_ui.ctx()) || preview_was_open))
            || (!files_selected && !self.reference_navigation_visible(root_ui.ctx()))
        {
            // 展开按钮统一由顶部栏内的 ☰ 负责(Top 模式在 tab 栏，Sidebar 模式在精简顶部栏)，
            // 不再使用浮动按钮，避免覆盖终端内容。后台结果仍需在上方收割，
            // 否则隐藏侧边栏会让自动 SSH follow 永久误判为“仍有操作”。
            self.sidebar_drop_rect = None;
            return;
        }
        // 拖拽导入的帧级输入：落下的文件（raw_input_hook 已按面板区域放行）、
        // OS 拖悬停状态与指针位置。只在 Files 视图消费。
        let (dropped_paths, hover_files_active, pointer_pos) =
            if self.sidebar.view == sidebar::SidebarView::Files {
                root_ui.ctx().input(|input| {
                    (
                        input
                            .raw
                            .dropped_files
                            .iter()
                            .map(|file| file.path().to_path_buf())
                            .collect::<Vec<std::path::PathBuf>>(),
                        !input.raw.hovered_files.is_empty(),
                        input
                            .pointer
                            .interact_pos()
                            .or_else(|| input.pointer.latest_pos()),
                    )
                })
            } else {
                (Vec::new(), false, None)
            };

        // Follow the shell's authoritative OSC 7 cwd (or the local process
        // cwd fallback) instead of guessing that a queued `cd` succeeded.
        // This also keeps the file tree correct after users type `cd` by hand.
        // 仅在浏览本机时跟随：本地 shell 的 cwd 对远程文件系统没有意义。
        if self.sidebar.view == sidebar::SidebarView::Files
            && matches!(self.sidebar.location(), remote_fs::FsLocation::Local)
            && self.sidebar.follow_local_cwd()
            && self.ssh_files_follow.pending.is_none()
            && self.ssh_files_follow.handled_observation.is_none()
            && self.active_session_allows_local_files_cwd_follow()
        {
            let reported_cwd = {
                let session = self.session_manager.get_active_session_mut();
                let osc7 = session.terminal.lock().current_working_dir.clone();
                osc7.or_else(|| jterm_core::process::process_cwd(session.get_shell_pid()))
            };
            let changed_directory = reported_cwd
                .map(std::path::PathBuf::from)
                .filter(|path| self.sidebar.current_dir != *path);
            if let Some(path) = changed_directory {
                if let Some(error) = self.sidebar.follow_to_dir(path) {
                    self.set_status_for(
                        format!("Files directory switch failed: {error}"),
                        Duration::from_secs(5),
                    );
                }
            }
        }

        // 树遍历期间只收集动作，闭包结束后再 mutate，规避借用冲突
        let mut toggle_path: Option<std::path::PathBuf> = None;
        let mut select_action: Option<(std::path::PathBuf, bool, FsSelectMode)> = None;
        let mut cd_path: Option<std::path::PathBuf> = None;
        let mut open_file_path: Option<std::path::PathBuf> = None;
        let mut show_more_path: Option<std::path::PathBuf> = None;
        let mut retry_path: Option<std::path::PathBuf> = None;
        let mut navigate_back = false;
        let mut navigate_forward = false;
        let mut open_path_entry = false;
        let mut submit_path_entry = false;
        let mut cancel_path_entry = false;
        let mut do_refresh = false;
        let ssh_retry_available = if self.sidebar.view == sidebar::SidebarView::Files {
            let observation = self.active_ssh_files_observation();
            self.ssh_files_follow
                .retry_available_for_observation(&observation)
        } else {
            false
        };
        let mut retry_ssh_files = false;
        let mut view_changed = false;
        let mut location_changed: Option<remote_fs::FsLocation> = None;
        let mut files_terminal_target: Option<sidebar::FilesTerminalTarget> = None;
        let mut fs_menu_action: Option<FsMenuAction> = None;
        // Every menu action is stamped before rendering. If a location/root
        // change is also applied later in this frame, dispatch fails closed.
        let fs_intent_context = self.sidebar.files_intent_context();
        let mut cancel_transfer = false;
        // 右键点在选中集之外：选中集先收缩为该行（闭包结束后写回）。
        let mut selection_apply: Option<std::collections::BTreeMap<std::path::PathBuf, bool>> =
            None;
        // 过滤开关本帧刚打开时给输入行焦点。
        let mut filter_request_focus = false;
        let mut filter_interacted = false;
        let mut filter_has_focus = false;
        let mut path_entry_has_focus = false;
        let mut tree_has_focus = false;
        let mut tree_row_ids = Vec::new();
        let mut show_hidden_changed: Option<bool> = None;
        let mut follow_toggled = false;
        let mut files_popup_open = false;
        // 本帧渲染出的文件树行矩形（拖放落点命中测试用，帧级、不持久）。
        let mut tree_row_rects: Vec<(egui::Rect, std::path::PathBuf, bool)> = Vec::new();
        // 粘贴状态：同位置直接粘贴；跨位置走流式传输（下载/上传/中转）。
        let paste_state = match &self.sidebar.clipboard {
            None => FsPasteState::Empty,
            Some(clipboard)
                if remote_fs::same_files_namespace(
                    &clipboard.loc,
                    self.sidebar.location(),
                    &self.config.remote_hosts,
                ) =>
            {
                FsPasteState::Ready
            }
            Some(clipboard) => match (
                clipboard.loc.is_remote(),
                self.sidebar.location().is_remote(),
            ) {
                (true, false) => FsPasteState::Download,
                (false, true) => FsPasteState::Upload,
                (true, true) => FsPasteState::Relay,
                (false, false) => FsPasteState::Ready,
            },
        };

        let files_inspector = self.sidebar.view == sidebar::SidebarView::Files
            && self.reference_inspector_visible(root_ui.ctx());
        let drawer = if files_inspector {
            self.reference_inspector_drawer_rect(root_ui.ctx())
        } else {
            self.reference_navigation_drawer_rect(root_ui.ctx())
        };
        let panel = if files_inspector {
            egui::Panel::right("file_tree")
        } else {
            egui::Panel::left("file_tree")
        };
        let glass_layout = self.reference_layout(root_ui.ctx());
        let short =
            root_ui.ctx().viewport_rect().height() < crate::glass_shell::token::SHORT_HEIGHT;
        let bottom = if short {
            crate::glass_shell::token::SHORT_BOTTOM_GAP
        } else {
            crate::glass_shell::token::NAVIGATION_BOTTOM_GAP
        };
        let width = if files_inspector {
            glass_layout.inspector.map_or_else(
                || drawer.map_or(crate::glass_shell::INSPECTOR_WIDTH, |rect| rect.width()),
                |rect| rect.width,
            ) + crate::glass_shell::token::INSPECTOR_GAP
                + crate::glass_shell::token::OUTER_RIGHT
        } else {
            glass_layout
                .navigation
                .map_or_else(|| drawer.map_or(0.0, |r| r.width()), |r| r.width)
        };
        let frame = egui::Frame::NONE.inner_margin(if files_inspector {
            egui::Margin {
                left: 2 + crate::glass_shell::token::INSPECTOR_GAP as i8,
                right: 10 + crate::glass_shell::token::OUTER_RIGHT as i8,
                top: 10,
                bottom: bottom as i8,
            }
        } else {
            egui::Margin {
                left: 10,
                right: 10,
                top: 10,
                bottom: bottom as i8,
            }
        });
        let mut render_body = |ui: &mut egui::Ui| {
            let expanded = self.config.agent_workspace_enabled;
            let restored_scroll = if files_inspector {
                None
            } else {
                self.agent_sessions
                    .workspace_scroll
                    .restore_offset(expanded)
            };
            let mut contents = |ui: &mut egui::Ui| {
                reference_workspace::chrome_style(
                    ui,
                    self.config.effective_ui_font_size() / config::DEFAULT_FONT_SIZE,
                );
                if files_inspector {
                    ui.horizontal_wrapped(|ui| {
                        let agent = ui.selectable_label(false, "Agent");
                        reference_workspace::remember_inspector_control(ui, &agent);
                        if agent.clicked() {
                            self.reference_request_inspector_tab(
                                crate::app::state::ReferenceInspectorTab::Agent,
                                ui.ctx(),
                            );
                        }
                        let context = ui.selectable_label(false, "Context");
                        reference_workspace::remember_inspector_control(ui, &context);
                        if context.clicked() {
                            self.reference_request_inspector_tab(
                                crate::app::state::ReferenceInspectorTab::Context,
                                ui.ctx(),
                            );
                        }
                        let files = ui.selectable_label(true, "Files");
                        reference_workspace::remember_inspector_control(ui, &files);
                    });
                } else {
                    view_changed |= self.render_reference_navigation(ui);
                }
                if self.sidebar.view == sidebar::SidebarView::Files {
                    ui.horizontal_wrapped(|ui| {
                        let (pending, queued) = self.sidebar.scan_activity();
                        let refresh_tip = match self.sidebar.last_scan_timing() {
                            Some(timing) => format!(
                                "Refresh (F5)\nLast read: {} ms (queued {} ms)\nPending {} · queued {}\n{}",
                                timing.run_time.as_millis(),
                                timing.queue_delay.as_millis(),
                                pending,
                                queued,
                                timing.path.display()
                            ),
                            None if pending > 0 => format!(
                                "Refresh (F5)\nPending {pending} · queued {queued}"
                            ),
                            None => "Refresh (F5)".to_string(),
                        };
                        if files_icon_button(ui, true, "⟳", &refresh_tip).clicked() {
                            do_refresh = true;
                        }
                        if files_icon_button(
                            ui,
                            self.sidebar.can_navigate_back(),
                            "←",
                            "Back (Alt+Left)",
                        )
                        .clicked()
                        {
                            navigate_back = true;
                        }
                        if files_icon_button(
                            ui,
                            self.sidebar.can_navigate_forward(),
                            "→",
                            "Forward (Alt+Right)",
                        )
                        .clicked()
                        {
                            navigate_forward = true;
                        }
                        let parent = self.sidebar.parent_dir();
                        if files_icon_button(ui, parent.is_some(), "↑", "Up (Alt+Up)").clicked() {
                            cd_path = parent;
                        }
                        let home = if self.sidebar.location().is_remote() {
                            self.sidebar.home_dir().map(std::path::Path::to_path_buf)
                        } else {
                            std::env::var_os("HOME")
                                .map(std::path::PathBuf::from)
                                .filter(|path| path.is_absolute())
                                .or_else(|| {
                                    self.sidebar.home_dir().map(std::path::Path::to_path_buf)
                                })
                        };
                        let at_home = home
                            .as_ref()
                            .is_none_or(|home| *home == self.sidebar.current_dir);
                        if files_icon_button(ui, !at_home, "⌂", "Home (Alt+Home)").clicked() {
                            cd_path = home;
                        }
                        if files_icon_button(ui, true, "⌘", "Go to path (Ctrl+L)").clicked() {
                            open_path_entry = true;
                        }
                        let follow_icon = if self.sidebar.follow_local_cwd()
                            && !self.sidebar.location().is_remote()
                        {
                            "◉"
                        } else {
                            "○"
                        };
                        if files_icon_button(
                            ui,
                            !self.sidebar.location().is_remote(),
                            follow_icon,
                            "Follow terminal working directory",
                        )
                        .clicked()
                        {
                            follow_toggled = true;
                        }
                        let filter_icon =
                            if self.sidebar.filter_open && !self.sidebar.filter.is_empty() {
                                egui::RichText::new("🔍").strong()
                            } else {
                                egui::RichText::new("🔍")
                            };
                        if ui
                            .button(filter_icon)
                            .on_hover_text("Filter by name substring (Esc closes)")
                            .clicked()
                        {
                            filter_interacted = true;
                            self.sidebar.filter_open = !self.sidebar.filter_open;
                            if !self.sidebar.filter_open {
                                self.sidebar.filter.clear();
                            } else {
                                filter_request_focus = true;
                            }
                        }
                        if ui
                            .selectable_label(self.sidebar.show_hidden(), "·")
                            .on_hover_text("Show hidden files")
                            .clicked()
                        {
                            show_hidden_changed = Some(!self.sidebar.show_hidden());
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ssh_retry_available
                            && ui
                                .button("Retry SSH")
                                .on_hover_text(
                                    "Retry the failed Files probe for the still-active SSH process",
                                )
                                .clicked()
                        {
                            retry_ssh_files = true;
                        }
                        let hosts = &self.config.remote_hosts;
                        let current = self.sidebar.location().clone();
                        let location_picker = egui::ComboBox::from_id_salt("sidebar-fs-location")
                            .popup_style(crate::theme::configure_popup_style.into())
                            .selected_text(current.label(hosts))
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(
                                        matches!(current, remote_fs::FsLocation::Local),
                                        "Local",
                                    )
                                    .clicked()
                                {
                                    location_changed = Some(remote_fs::FsLocation::Local);
                                }
                                for (index, _host) in
                                    hosts.iter().take(config::MAX_REMOTE_HOSTS).enumerate()
                                {
                                    let location = remote_fs::FsLocation::Remote(index);
                                    if ui
                                        .selectable_label(
                                            current == location,
                                            location.label(hosts),
                                        )
                                        .on_hover_text(location.detail(hosts))
                                        .clicked()
                                    {
                                        location_changed = Some(location);
                                    }
                                }
                                if matches!(current, remote_fs::FsLocation::Transient(_)) {
                                    ui.selectable_label(true, current.label(hosts)).on_hover_text(
                                        format!(
                                            "{}\nTemporary profile observed from the active SSH process",
                                            current.detail(hosts)
                                        ),
                                    );
                                }
                            });
                        if location_picker.inner.is_some() {
                            files_popup_open = true;
                        }
                        location_picker
                            .response
                            .on_hover_text(current.detail(hosts));
                        let terminal_target = self.sidebar.files_terminal_target();
                        let (terminal_label, terminal_hint, terminal_enabled) =
                            match &terminal_target {
                                Some(sidebar::FilesTerminalTarget::Local(path)) => (
                                    "Terminal here",
                                    format!("Open a new local terminal tab in {}", path.display()),
                                    true,
                                ),
                                Some(sidebar::FilesTerminalTarget::Remote {
                                    index,
                                    overlay,
                                }) => {
                                    let display = self
                                        .config
                                        .remote_hosts
                                        .get(*index)
                                        .map(|host| {
                                            crate::config::remote_host_display_name(host, *index)
                                        })
                                        .unwrap_or_else(|| format!("remote host #{}", index + 1));
                                    match crate::config::validate_remote_host_at(
                                        &self.config.remote_hosts,
                                        *index,
                                    ) {
                                        Ok(_) if !overlay.is_empty() => (
                                            "SSH login",
                                            format!(
                                                "Open {display} as a plain interactive SSH login using the live Files connection, not the current Files path"
                                            ),
                                            true,
                                        ),
                                        Ok(_) => (
                                            "Connect",
                                            format!(
                                                "Open {display} in a new terminal tab using the profile default directory, not the current Files path"
                                            ),
                                            true,
                                        ),
                                        Err(problem) => (
                                            "Connect",
                                            format!("{display} is unavailable: {problem}"),
                                            false,
                                        ),
                                    }
                                }
                                Some(sidebar::FilesTerminalTarget::Transient {
                                    host,
                                    overlay: _,
                                }) => {
                                    let display = crate::config::remote_host_runtime_label(host);
                                    match crate::config::validate_remote_host(host) {
                                        Ok(()) => (
                                            "SSH login",
                                            format!(
                                                "Open {display} in a new terminal tab using the observed SSH connection options and its default login directory, not the current Files path"
                                            ),
                                            true,
                                        ),
                                        Err(problem) => (
                                            "SSH login",
                                            format!("{display} is unavailable: {problem}"),
                                            false,
                                        ),
                                    }
                                }
                                None => (
                                    "Terminal here",
                                    "Wait for the local Files root to become available".to_string(),
                                    false,
                                ),
                            };
                        let terminal_response =
                            ui.add_enabled(terminal_enabled, egui::Button::new(terminal_label));
                        let terminal_clicked = terminal_response.clicked();
                        if terminal_enabled {
                            terminal_response.on_hover_text(terminal_hint);
                        } else {
                            terminal_response.on_disabled_hover_text(terminal_hint);
                        }
                        if terminal_clicked {
                            files_terminal_target = terminal_target;
                        }
                    });
                }
                ui.separator();

                match self.sidebar.view {
                    sidebar::SidebarView::Sessions => {
                        if self.config.agent_workspace_enabled
                            && jterm_core::reference_conversation::fixture_enabled()
                        {
                            self.render_reference_fixture_recent(ui);
                        } else {
                            ui.spacing_mut().interact_size.y =
                                crate::glass_shell::RECENT_ROW_HEIGHT;
                            self.render_workspace_sessions(ui);
                        }
                    }
                    sidebar::SidebarView::Commands => self.render_sidebar_commands(ui),
                    sidebar::SidebarView::Tasks => self.render_workspace_sessions(ui),
                    sidebar::SidebarView::Files => {
                        if self.sidebar.path_entry_open {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Path:");
                                let response = ui.add(
                                    egui::TextEdit::singleline(&mut self.sidebar.path_entry)
                                        .id(egui::Id::new(FILES_PATH_ENTRY_ID))
                                        .event_filter(egui::EventFilter {
                                            horizontal_arrows: true,
                                            vertical_arrows: true,
                                            escape: true,
                                            ..Default::default()
                                        })
                                        .return_key(None)
                                        .hint_text("/absolute/path")
                                        .desired_width(f32::INFINITY),
                                );
                                path_entry_has_focus = response.has_focus();
                                if response.has_focus()
                                    && ui.input(|input| input.key_pressed(egui::Key::Enter))
                                {
                                    submit_path_entry = true;
                                }
                                if response.has_focus()
                                    && ui.input(|input| input.key_pressed(egui::Key::Escape))
                                {
                                    cancel_path_entry = true;
                                }
                            });
                        } else {
                            let breadcrumbs = self.sidebar.breadcrumbs();
                            ui.horizontal_wrapped(|ui| {
                                for (index, (label, path)) in breadcrumbs.into_iter().enumerate() {
                                    if index > 0 {
                                        ui.label(egui::RichText::new("›").weak());
                                    }
                                    let at_current = path == self.sidebar.current_dir;
                                    if ui
                                        .add_enabled(
                                            !at_current,
                                            egui::Button::new(label).frame(false),
                                        )
                                        .on_hover_text(path.display().to_string())
                                        .clicked()
                                    {
                                        cd_path = Some(path);
                                    }
                                }
                            });
                        }
                        if let Some(target) = self.sidebar.navigation_pending_target() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Verifying {} (current tree stays usable)",
                                        target.display()
                                    ))
                                    .weak()
                                    .small(),
                                );
                            });
                        }
                        if self.sidebar.is_starting() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spinner();
                                ui.label("Verifying new location… (current tree stays usable)");
                            });
                        } else if let Some(error) = self.sidebar.location_error() {
                            ui.colored_label(
                                ui.visuals().error_fg_color,
                                format!("Could not open this location: {error}"),
                            );
                        }
                        if let Some(status) = self.sidebar.transfer_status() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spinner();
                                let amount = match status.total {
                                    Some(total) => format!(
                                        "{} / {}",
                                        remote_fs::format_bytes(status.bytes),
                                        remote_fs::format_bytes(total)
                                    ),
                                    None => remote_fs::format_bytes(status.bytes),
                                };
                                let verb = match status.direction {
                                    "download" => "Downloading",
                                    "upload" => "Uploading",
                                    _ => "Transferring",
                                };
                                ui.label(format!("{verb} {}… {amount}", status.name));
                                if ui
                                    .small_button("✕")
                                    .on_hover_text("Cancel transfer")
                                    .clicked()
                                {
                                    cancel_transfer = true;
                                }
                            });
                        }
                        if self.sidebar.filter_open {
                            ui.horizontal_wrapped(|ui| {
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut self.sidebar.filter)
                                        .hint_text("Filter names, Esc closes")
                                        .desired_width(f32::INFINITY),
                                );
                                if resp.changed() {
                                    filter_interacted = true;
                                }
                                if filter_request_focus {
                                    resp.request_focus();
                                }
                                filter_has_focus = resp.has_focus();
                                if resp.has_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    filter_interacted = true;
                                    self.sidebar.filter.clear();
                                    self.sidebar.filter_open = false;
                                }
                            });
                        }
                        let filter_query = if self.sidebar.filter_open {
                            self.sidebar.filter.trim().to_lowercase()
                        } else {
                            String::new()
                        };
                        let files_are_local = !self.sidebar.location().is_remote();
                        let indent_guide =
                            theme::Theme::rgb_to_color32(self.current_theme.ui.border);
                        let mut tree_contents = |ui: &mut egui::Ui| {
                            if let Some(root) = &self.sidebar.root {
                                let filtered_root;
                                let root = if filter_query.is_empty() {
                                    Some(root)
                                } else {
                                    filtered_root = root.filtered(&filter_query);
                                    filtered_root.as_ref()
                                };
                                let Some(root) = root else {
                                    ui.label("No matches");
                                    return;
                                };
                                let snapshot_age = root.snapshot_age().map(snapshot_age_label);
                                let root_dir = root.path.clone();
                                let snapshot_hint = snapshot_age
                                    .as_ref()
                                    .map(|age| format!("\nLast good snapshot: {age}"))
                                    .unwrap_or_default();
                                let root_selected = self.sidebar.selection.contains_key(&root_dir);
                                let root_resp = ui
                                    .selectable_label(root_selected, format!("📁 {}", root.name))
                                    .on_hover_text(format!(
                                        "{}{snapshot_hint}",
                                        root_dir.display()
                                    ));
                                tree_has_focus |=
                                    Self::remember_files_tree_row(&root_resp, &mut tree_row_ids);
                                tree_row_rects.push((root_resp.rect, root_dir.clone(), true));
                                if root_resp.clicked() {
                                    select_action =
                                        Some((root_dir.clone(), true, FsSelectMode::Single));
                                }
                                egui::Popup::context_menu(&root_resp)
                                    .style(crate::theme::configure_popup_style)
                                    .show(|ui| {
                                        Self::fs_context_menu(
                                            ui,
                                            FsMenuTarget {
                                                entry: None,
                                                targets: &[],
                                                target_dir: &root_dir,
                                            },
                                            &mut fs_menu_action,
                                            paste_state,
                                            files_are_local,
                                            self.config.effective_ui_font_size(),
                                        );
                                    });
                                files_popup_open |= root_resp.context_menu_opened();
                                if root.is_refreshing() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spinner();
                                        ui.label(match &snapshot_age {
                                            Some(age) => {
                                                format!("Refreshing… showing {age} snapshot")
                                            }
                                            None => "Refreshing… showing last results".to_string(),
                                        });
                                    });
                                } else if root.is_loading() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spinner();
                                        ui.label("Reading directory…");
                                    });
                                } else if let Some(error) = root.load_error() {
                                    let retry_cooldown = self.sidebar.retry_cooldown(&root.path);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.colored_label(
                                            ui.visuals().error_fg_color,
                                            if root.has_stale_error() {
                                                match &snapshot_age {
                                                    Some(age) => format!(
                                                        "Refresh failed, showing {age} snapshot: {error}"
                                                    ),
                                                    None => format!(
                                                        "Refresh failed, showing last results: {error}"
                                                    ),
                                                }
                                            } else {
                                                format!("Could not read directory: {error}")
                                            },
                                        );
                                        let retryable = root.load_error_retryable();
                                        let retry_label = retry_cooldown.map_or_else(
                                            || {
                                                if retryable {
                                                    "Retry".to_string()
                                                } else {
                                                    "Revalidate".to_string()
                                                }
                                            },
                                            |remaining| {
                                                format!(
                                                    "Retry (cooldown {}s)",
                                                    remaining.as_secs().max(1)
                                                )
                                            },
                                        );
                                        if ui
                                            .small_button(retry_label)
                                            .on_hover_text(if retryable {
                                                "Explicit retry bypasses one cooldown; existing rows stay visible"
                                            } else {
                                                "Path, permission, or protocol error: revalidate after fixing it"
                                            })
                                            .clicked()
                                        {
                                            retry_path = Some(root.path.clone());
                                        }
                                    });
                                } else if root.visible_children().is_empty()
                                    && root.remaining_children() == 0
                                    && !root.entries_truncated()
                                {
                                    ui.label(
                                        egui::RichText::new("This folder is empty")
                                            .weak()
                                            .italics(),
                                    );
                                }
                                for child in root.visible_children() {
                                    Self::draw_tree_node(
                                        ui,
                                        child,
                                        &self.sidebar.selection,
                                        &mut toggle_path,
                                        &mut select_action,
                                        &mut cd_path,
                                        &mut open_file_path,
                                        &mut retry_path,
                                        &mut show_more_path,
                                        &mut fs_menu_action,
                                        paste_state,
                                        files_are_local,
                                        self.config.effective_ui_font_size(),
                                        indent_guide,
                                        1,
                                        &mut tree_row_rects,
                                        &mut selection_apply,
                                        &mut files_popup_open,
                                        &mut tree_has_focus,
                                        &mut tree_row_ids,
                                    );
                                }
                                let remaining = root.remaining_children();
                                if remaining > 0
                                    && ui
                                        .button(format!("Show more ({remaining} remaining)"))
                                        .clicked()
                                {
                                    show_more_path = Some(root.path.clone());
                                }
                                if root.entries_truncated() {
                                    ui.colored_label(
                                        ui.visuals().warn_fg_color,
                                        format!(
                                            "Directory is too large: showing the first {} entries",
                                            sidebar::MAX_DIRECTORY_ENTRIES
                                        ),
                                    );
                                }
                            }
                        };
                        if files_inspector {
                            // The inspector scrolls tabs, actions and tree as
                            // one document, including at the largest UI size.
                            tree_contents(ui);
                        } else {
                            egui::ScrollArea::vertical().show(ui, tree_contents);
                        }
                    }
                }
                if self.sidebar.view != sidebar::SidebarView::Files {
                    self.render_reference_spaces(ui);
                }
            };
            if files_inspector {
                // The exact same Files widgets move between dock and drawer;
                // independent parent identity retains edits/scroll/selection.
                ui.scope_builder(
                    egui::UiBuilder::new().id(egui::Id::new("reference-files-inspector-body")),
                    |ui| {
                        let height = ui.available_height();
                        egui::ScrollArea::vertical()
                            .id_salt("reference-files-inspector-scroll")
                            .max_height(height)
                            .auto_shrink([false, false])
                            .show(ui, &mut contents);
                    },
                );
            } else {
                let bounds = ui.available_rect_before_wrap();
                let status = egui::Rect::from_min_max(
                    egui::pos2(
                        bounds.left(),
                        (bounds.bottom() - crate::glass_shell::NAVIGATION_STATUS_HEIGHT)
                            .max(bounds.top()),
                    ),
                    bounds.max,
                );
                let body =
                    egui::Rect::from_min_max(bounds.min, egui::pos2(bounds.right(), status.top()));
                let output = crate::navigation_drawer::body(ui, body, |ui| {
                    let mut scroll = egui::ScrollArea::vertical()
                        .id_salt("reference-navigation-scroll")
                        .min_scrolled_height(0.0)
                        .max_height(body.height())
                        .auto_shrink([false, false]);
                    if let Some(offset) = restored_scroll {
                        scroll = scroll.vertical_scroll_offset(offset);
                    }
                    scroll.show(ui, &mut contents).state.offset.y
                });
                self.agent_sessions.workspace_scroll.record(
                    expanded,
                    self.config.agent_workspace_enabled,
                    output.inner,
                );
                self.render_reference_status(ui, status);
            }
        };
        let panel_response = if let Some(rect) = drawer {
            reference_workspace::show_inspector_drawer(
                root_ui,
                rect,
                if files_inspector {
                    "reference-files-inspector-drawer"
                } else {
                    "reference-navigation-drawer"
                },
                frame,
                &mut render_body,
            )
        } else {
            panel
                .resizable(false)
                .exact_size(width)
                .show_separator_line(false)
                .frame(frame)
                .show_bounded(root_ui, &mut render_body)
        };

        // File-browser shortcuts require actual focus on a tree row as well as
        // pointer scope. Merely hovering Files must not steal keys from the PTY,
        // and a focused filter/path editor keeps ownership of its input.
        let pointer_over_files = root_ui
            .ctx()
            .pointer_hover_pos()
            .is_some_and(|pointer| panel_response.response.rect.contains(pointer));
        if files_inspector {
            self.files_tree_keyboard_scope = Some(FilesTreeKeyboardScope {
                panel: panel_response.response.rect,
                rows: tree_row_ids,
            });
        }
        let files_keyboard_enabled = Self::files_tree_keyboard_enabled(
            self.sidebar.view,
            pointer_over_files,
            tree_has_focus,
            filter_has_focus || path_entry_has_focus,
            files_popup_open,
        );
        let files_keys = std::mem::take(&mut self.files_tree_keys);
        let pressed = |key| files_keys.contains(&key);
        let mut pointer_selection_applied = false;
        if files_keyboard_enabled && files_keys.iter().any(|key| key.moves_selection()) {
            if let Some(action) = select_action.take() {
                self.apply_files_tree_selection(action, &tree_row_rects);
                pointer_selection_applied = true;
            }
        }
        if Self::files_panel_refresh_shortcut(
            self.sidebar.view,
            pointer_over_files,
            tree_has_focus,
            filter_has_focus || path_entry_has_focus,
            files_popup_open,
            pressed(FilesTreeKey::Refresh),
        ) {
            do_refresh = true;
        }
        if self.sidebar.view == sidebar::SidebarView::Files && files_keyboard_enabled {
            if pressed(FilesTreeKey::Parent) && cd_path.is_none() {
                cd_path = self.sidebar.parent_dir();
            }
            if pressed(FilesTreeKey::Home) && cd_path.is_none() {
                cd_path = if self.sidebar.location().is_remote() {
                    self.sidebar.home_dir().map(std::path::Path::to_path_buf)
                } else {
                    std::env::var_os("HOME")
                        .map(std::path::PathBuf::from)
                        .filter(|path| path.is_absolute())
                        .or_else(|| self.sidebar.home_dir().map(std::path::Path::to_path_buf))
                };
            }
            if pressed(FilesTreeKey::Back) {
                navigate_back = true;
            }
            if pressed(FilesTreeKey::Forward) {
                navigate_forward = true;
            }
            if pressed(FilesTreeKey::Path) {
                open_path_entry = true;
            }
        }
        if files_keyboard_enabled {
            let up = pressed(FilesTreeKey::Up);
            let down = pressed(FilesTreeKey::Down);
            let shift_up = pressed(FilesTreeKey::ExtendUp);
            let shift_down = pressed(FilesTreeKey::ExtendDown);
            let left = pressed(FilesTreeKey::Left);
            let right = pressed(FilesTreeKey::Right);
            let enter = pressed(FilesTreeKey::Enter);
            let delete = pressed(FilesTreeKey::Delete);
            let f2 = pressed(FilesTreeKey::Rename);
            let selected_index = self.sidebar.selected_path.as_ref().and_then(|selected| {
                tree_row_rects
                    .iter()
                    .position(|(_, path, _)| path == selected)
            });
            if up || down || shift_up || shift_down {
                let going_up = up || shift_up;
                let next = match (going_up, selected_index) {
                    (true, Some(index)) => index.saturating_sub(1),
                    (true, None) => tree_row_rects.len().saturating_sub(1),
                    (false, Some(index)) => index
                        .saturating_add(1)
                        .min(tree_row_rects.len().saturating_sub(1)),
                    (false, None) => 0,
                };
                if let Some((_, path, is_dir)) = tree_row_rects.get(next) {
                    let mode = if shift_up || shift_down {
                        FsSelectMode::Range
                    } else {
                        FsSelectMode::Single
                    };
                    select_action = Some((path.clone(), *is_dir, mode));
                }
            } else if left {
                if let Some(selected) = self.sidebar.selected_path.as_ref() {
                    if self.sidebar.directory_expanded(selected) == Some(true) {
                        toggle_path = Some(selected.clone());
                    } else if let Some(parent) = selected.parent() {
                        if let Some((_, path, is_dir)) = tree_row_rects
                            .iter()
                            .find(|(_, path, _)| path.as_path() == parent)
                        {
                            select_action = Some((path.clone(), *is_dir, FsSelectMode::Single));
                        }
                    }
                }
            } else if right {
                if let Some(selected) = self.sidebar.selected_path.as_ref() {
                    match self.sidebar.directory_expanded(selected) {
                        Some(false) => toggle_path = Some(selected.clone()),
                        Some(true) => {
                            if let Some(index) = selected_index {
                                if let Some((_, path, is_dir)) = tree_row_rects.get(index + 1) {
                                    if path.parent() == Some(selected.as_path()) {
                                        select_action =
                                            Some((path.clone(), *is_dir, FsSelectMode::Single));
                                    }
                                }
                            }
                        }
                        None => {}
                    }
                }
            } else if enter {
                if let Some(selected) = self.sidebar.selected_path.as_ref() {
                    if self.sidebar.directory_expanded(selected).is_some() {
                        cd_path = Some(selected.clone());
                    } else if !self.sidebar.location().is_remote() {
                        open_file_path = Some(selected.clone());
                    }
                }
            } else if f2 {
                if self.sidebar.selection.len() == 1 {
                    if let Some(path) = self.sidebar.selected_path.clone() {
                        if path != self.sidebar.current_dir {
                            fs_menu_action = Some(FsMenuAction::Rename(path));
                        }
                    }
                }
            } else if delete && !self.sidebar.selection.is_empty() {
                let paths: Vec<_> = self
                    .sidebar
                    .selection
                    .iter()
                    .filter(|(path, _)| **path != self.sidebar.current_dir)
                    .map(|(path, is_dir)| (path.clone(), *is_dir))
                    .collect();
                if !paths.is_empty() {
                    fs_menu_action = Some(FsMenuAction::Delete { paths });
                }
            }
        }

        // 闭包结束，安全 mutate
        let files_user_intent = toggle_path.is_some()
            || show_more_path.is_some()
            || retry_path.is_some()
            || navigate_back
            || navigate_forward
            || open_path_entry
            || submit_path_entry
            || cancel_path_entry
            || selection_apply.is_some()
            || select_action.is_some()
            || pointer_selection_applied
            || cd_path.is_some()
            || open_file_path.is_some()
            || follow_toggled
            || do_refresh
            || view_changed
            || location_changed.is_some()
            || files_terminal_target.is_some()
            || fs_menu_action.is_some()
            || cancel_transfer
            || filter_interacted
            || show_hidden_changed.is_some()
            || ssh_files_follow::ongoing_files_surface_is_user_intent(
                files_popup_open,
                hover_files_active,
            );
        if files_user_intent {
            self.sidebar.note_files_user_intent();
        }
        if open_path_entry {
            self.sidebar.open_path_entry();
            root_ui
                .ctx()
                .memory_mut(|memory| memory.request_focus(egui::Id::new(FILES_PATH_ENTRY_ID)));
            root_ui.ctx().request_repaint();
        }
        if cancel_path_entry {
            self.sidebar.cancel_path_entry();
        }
        if submit_path_entry {
            self.sidebar.pause_local_cwd_follow();
            if let Some(error) = self.sidebar.submit_path_entry() {
                self.set_status_for(
                    format!("Files path is invalid: {error}"),
                    Duration::from_secs(6),
                );
            }
        }
        if navigate_back {
            self.sidebar.pause_local_cwd_follow();
            if let Some(error) = self.sidebar.navigate_back() {
                self.set_status_for(
                    format!("Files back failed: {error}"),
                    Duration::from_secs(5),
                );
            }
        } else if navigate_forward {
            self.sidebar.pause_local_cwd_follow();
            if let Some(error) = self.sidebar.navigate_forward() {
                self.set_status_for(
                    format!("Files forward failed: {error}"),
                    Duration::from_secs(5),
                );
            }
        }
        self.execute_pending_command_sidebar_action();
        self.execute_pending_task_sidebar_action(root_ui.ctx());
        if let Some(p) = toggle_path {
            if let Some(error) = self.sidebar.toggle_node(&p) {
                self.set_status_for(
                    format!("Files listing failed: {error}"),
                    Duration::from_secs(5),
                );
            }
        }
        if let Some(p) = retry_path {
            if let Some(error) = self.sidebar.retry_node(&p) {
                self.set_status_for(
                    format!("Files retry failed: {error}"),
                    Duration::from_secs(5),
                );
            }
        }
        if let Some(p) = show_more_path {
            self.sidebar.show_more(&p);
        }
        if let Some(selection) = selection_apply {
            // 右键点在选中集之外：选中集收缩为该行（锚点一并跟过去）。
            self.sidebar.selection = selection;
            self.sidebar.selected_path = self.sidebar.selection.keys().next().cloned();
        }
        if let Some(action) = select_action {
            self.apply_files_tree_selection(action, &tree_row_rects);
        }
        if let Some(p) = cd_path.take() {
            self.sidebar.pause_local_cwd_follow();
            if let Some(error) = self.sidebar.set_current_dir(p.clone()) {
                self.set_status_for(
                    format!("Files navigation failed: {error}"),
                    Duration::from_secs(5),
                );
            } else if self.sidebar.location().is_remote() {
                self.set_status_for(format!("Verifying {}", p.display()), Duration::from_secs(3));
            }
        }
        if let Some(path) = open_file_path.take() {
            self.open_workspace_file(path, true);
        }
        if follow_toggled {
            let next = !self.sidebar.follow_local_cwd();
            self.sidebar.set_follow_local_cwd(next);
            if next {
                let reported_cwd = {
                    let session = self.session_manager.get_active_session_mut();
                    let osc7 = session.terminal.lock().current_working_dir.clone();
                    osc7.or_else(|| jterm_core::process::process_cwd(session.get_shell_pid()))
                };
                if let Some(path) = reported_cwd.map(std::path::PathBuf::from) {
                    if let Some(error) = self.sidebar.follow_to_dir(path) {
                        self.set_status_for(
                            format!("Files directory switch failed: {error}"),
                            Duration::from_secs(5),
                        );
                    }
                }
            }
        }
        if do_refresh {
            if let Some(error) = self.sidebar.refresh() {
                self.set_status_for(
                    format!("Files refresh failed: {error}"),
                    Duration::from_secs(5),
                );
            }
        }
        if let Some(show_hidden) = show_hidden_changed {
            if let Some(error) = self.sidebar.set_show_hidden(show_hidden) {
                self.set_status_for(
                    format!("Could not change hidden-file policy: {error}"),
                    Duration::from_secs(5),
                );
            }
        }
        if retry_ssh_files {
            self.ssh_files_follow.request_retry();
        }
        if let Some(location) = location_changed {
            self.sidebar.pause_local_cwd_follow();
            if let Some(error) = self.sidebar.set_location(location) {
                self.set_status_for(
                    format!("Could not switch Files location: {error}"),
                    Duration::from_secs(5),
                );
            }
        }
        if let Some(target) = files_terminal_target {
            match target {
                sidebar::FilesTerminalTarget::Local(path) => {
                    self.open_local_terminal_at_sidebar_root(&path);
                }
                sidebar::FilesTerminalTarget::Remote { index, overlay } => {
                    self.connect_files_remote_host(index, overlay);
                }
                sidebar::FilesTerminalTarget::Transient { host, overlay } => {
                    self.connect_transient_remote_host(host, overlay);
                }
            }
        }
        if let Some(action) = fs_menu_action {
            if matches!(action, FsMenuAction::Preview(_)) {
                root_ui.ctx().request_repaint();
            }
            self.apply_fs_menu_action(action, fs_intent_context);
        }
        if cancel_transfer && self.sidebar.cancel_transfers() > 0 {
            self.set_status("Cancelling transfer…");
        }
        if view_changed {
            // 记住用户选择的视图，下次默认沿用。
            self.config.sidebar_view = self.sidebar.view;
            self.schedule_config_save();
            if self.sidebar.view == sidebar::SidebarView::Files {
                if let Some(error) = self.sidebar.refresh() {
                    self.set_status_for(
                        format!("Files refresh failed: {error}"),
                        Duration::from_secs(5),
                    );
                }
            }
        }

        // 拖拽导入：面板矩形 + 行命中测试 + 悬停提示 + 落下分派。
        let panel_rect = panel_response.response.rect;
        self.font_zoom.register(
            panel_rect,
            panel_response.response.layer_id,
            font_zoom::FontGroup::Ui,
        );
        if drawer.is_some() {
            self.font_zoom
                .identify_inspector_drawer(panel_response.response.layer_id);
        }
        // Legacy Vim workbench width belongs to the left navigation only.
        // The right Files inspector must never overwrite that preference.
        if !files_inspector {
            self.sidebar.width = panel_rect.width().clamp(160.0, 640.0);
        }
        self.sidebar_drop_rect = (self.sidebar.view == sidebar::SidebarView::Files
            && !self.sidebar.current_dir.as_os_str().is_empty())
        .then_some(panel_rect);
        let drop_root = (!self.sidebar.current_dir.as_os_str().is_empty())
            .then_some(self.sidebar.current_dir.as_path());
        if hover_files_active && self.sidebar_drop_rect.is_some() {
            if let Some(pointer) = pointer_pos {
                if let Some(target) =
                    Self::resolve_drop_target(pointer, panel_rect, &tree_row_rects, drop_root)
                {
                    // 高亮命中的行 + 指针旁的悬停提示。
                    if let Some((rect, _, _)) = tree_row_rects
                        .iter()
                        .find(|(rect, _, _)| rect.contains(pointer))
                    {
                        root_ui.painter().rect_stroke(
                            *rect,
                            2.0,
                            egui::Stroke::new(1.5, root_ui.visuals().selection.stroke.color),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let hint = match self.sidebar.location() {
                        remote_fs::FsLocation::Local => {
                            format!("Release to import into {}", target.display())
                        }
                        location => format!(
                            "Release to upload into {} at {}",
                            location.label(&self.config.remote_hosts),
                            target.display()
                        ),
                    };
                    egui::Area::new(egui::Id::new("sidebar-drop-hint"))
                        .order(egui::Order::Foreground)
                        .interactable(false)
                        .fixed_pos(pointer + egui::vec2(12.0, 12.0))
                        .show(root_ui.ctx(), |ui| {
                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                ui.label(hint);
                            });
                        });
                }
            }
        }
        if !dropped_paths.is_empty() && self.sidebar_drop_rect.is_some() {
            if let Some(pointer) = pointer_pos {
                if let Some(target_dir) =
                    Self::resolve_drop_target(pointer, panel_rect, &tree_row_rects, drop_root)
                {
                    self.sidebar.note_files_user_intent();
                    match sidebar::plan_drop(&dropped_paths, &target_dir, self.sidebar.location()) {
                        Ok(plan) => self.execute_drop_plan(plan),
                        Err(reason) => self.set_status_for(reason, Duration::from_secs(5)),
                    }
                }
            }
        }
        if self.sidebar.has_pending_scan() || self.sidebar.has_pending_op() {
            root_ui
                .ctx()
                .request_repaint_after(Duration::from_millis(50));
        }
    }

    /// 拖放落点解析：指针在某行 → 目录行是它自己、文件行是它的父目录；
    /// 在面板空白处 → 当前根目录；面板外 → None（保持终端的拖放行为）。
    fn files_panel_refresh_shortcut(
        view: sidebar::SidebarView,
        panel_hovered: bool,
        tree_has_focus: bool,
        text_input_has_focus: bool,
        popup_open: bool,
        f5_pressed: bool,
    ) -> bool {
        Self::files_tree_keyboard_enabled(
            view,
            panel_hovered,
            tree_has_focus,
            text_input_has_focus,
            popup_open,
        ) && f5_pressed
    }

    fn files_tree_keyboard_enabled(
        view: sidebar::SidebarView,
        panel_hovered: bool,
        tree_has_focus: bool,
        text_input_has_focus: bool,
        popup_open: bool,
    ) -> bool {
        view == sidebar::SidebarView::Files
            && panel_hovered
            && tree_has_focus
            && !text_input_has_focus
            && !popup_open
    }

    fn remember_files_tree_row(response: &egui::Response, rows: &mut Vec<egui::Id>) -> bool {
        rows.push(response.id);
        if response.clicked() {
            response.request_focus();
        }
        let focused = response.has_focus();
        if focused {
            response.ctx.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
        }
        focused
    }

    fn apply_files_tree_selection(
        &mut self,
        (path, is_dir, mode): (std::path::PathBuf, bool, FsSelectMode),
        rows: &[(egui::Rect, std::path::PathBuf, bool)],
    ) {
        match mode {
            FsSelectMode::Single => self.sidebar.select_single(&path, is_dir),
            FsSelectMode::Toggle => self.sidebar.select_toggle(&path, is_dir),
            FsSelectMode::Range => {
                let row_order = rows
                    .iter()
                    .map(|(_, path, is_dir)| (path.clone(), *is_dir))
                    .collect::<Vec<_>>();
                self.sidebar.select_range(&row_order, &path, is_dir);
            }
        }
    }

    fn claim_files_tree_keys(&mut self, ctx: &egui::Context, terminal_input_blocked: bool) {
        self.files_tree_keys.clear();
        let Some(scope) = &self.files_tree_keyboard_scope else {
            return;
        };
        if terminal_input_blocked
            || self.active_file_preview_is_open()
            || !self.reference_inspector_visible(ctx)
        {
            return;
        }
        let primary_clicked =
            ctx.input(|input| input.pointer.button_clicked(egui::PointerButton::Primary));
        let focused_row = ctx.memory(|memory| memory.focused());
        let previously_focused = focused_row.is_some_and(|id| scope.rows.contains(&id));
        let row = if primary_clicked {
            ctx.interaction_snapshot(|interaction| interaction.clicked)
        } else {
            focused_row
        };
        if !Self::files_tree_keyboard_enabled(
            self.sidebar.view,
            ctx.pointer_hover_pos()
                .is_some_and(|position| scope.panel.contains(position)),
            row.is_some_and(|id| scope.rows.contains(&id)),
            ctx.text_edit_focused(),
            egui::Popup::is_any_open(ctx),
        ) {
            return;
        }

        // Terminal commands are dispatched before the Files panel is drawn.
        // Keep the pointer edge in both streams. The click establishes tree
        // ownership only for keys that follow it.
        let event_count = self.frame_events.len();
        let claims =
            route_files_tree_keys(&mut self.frame_events, primary_clicked, previously_focused);
        if self.frame_events.len() != event_count || claims.clear_arrow_focus {
            let ui_claims = ctx.input_mut(|input| {
                route_files_tree_keys(&mut input.events, primary_clicked, previously_focused)
            });
            // egui derives focus navigation before the UI gets its filtered
            // events. An arrow claimed by Files must not move widget focus.
            if claims.clear_arrow_focus && ui_claims.clear_arrow_focus {
                ctx.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
            }
        }
        self.files_tree_keys = claims.actions;
    }

    fn resolve_drop_target(
        pointer: egui::Pos2,
        panel_rect: egui::Rect,
        rows: &[(egui::Rect, std::path::PathBuf, bool)],
        root: Option<&std::path::Path>,
    ) -> Option<std::path::PathBuf> {
        if !panel_rect.contains(pointer) {
            return None;
        }
        // 行矩形互不重叠，直接取命中的那一行。
        for (rect, path, is_dir) in rows {
            if rect.contains(pointer) {
                return Some(if *is_dir {
                    path.clone()
                } else {
                    path.parent()
                        .map(std::path::Path::to_path_buf)
                        .unwrap_or_else(|| path.clone())
                });
            }
        }
        root.map(std::path::Path::to_path_buf)
    }

    /// 执行拖放导入计划：Local → 递归复制 op；Remote → 传输上传
    /// （进度/取消/状态与粘贴一致，每项的完成都会刷新落点父目录）。
    fn execute_drop_plan(&mut self, plan: sidebar::DropPlan) {
        let mut dispatch_errors = 0usize;
        let item_count = plan.items.len();
        for item in plan.items {
            let error = match item {
                sidebar::DropPlanItem::Copy { src, dst, .. } => self
                    .sidebar
                    .request_fs_op(sidebar::FsOpKind::Copy { src, dst }, false),
                sidebar::DropPlanItem::Upload {
                    src,
                    dst_dir,
                    is_dir,
                } => self.sidebar.request_transfer(
                    sidebar::FsTransfer {
                        src_endpoint: remote_fs::FsEndpointSnapshot::new(
                            remote_fs::FsLocation::Local,
                            remote_fs::SshExecutionOverlay::default(),
                        ),
                        src,
                        src_is_dir: is_dir,
                        dst_endpoint: remote_fs::FsEndpointSnapshot::new(
                            self.sidebar.location().clone(),
                            self.sidebar.execution_overlay().clone(),
                        ),
                        dst_dir,
                        cut: false,
                    },
                    false,
                ),
            };
            if error.is_some() {
                dispatch_errors += 1;
            }
        }
        let mut parts = vec![format!(
            "Starting import of {item_count} items ({})",
            remote_fs::format_bytes(plan.total_bytes)
        )];
        if !plan.refused_existing.is_empty() {
            parts.push(format!(
                "{} items skipped because the destination already exists",
                plan.refused_existing.len()
            ));
        }
        if dispatch_errors > 0 {
            parts.push(format!("{dispatch_errors} items failed to dispatch"));
        }
        self.set_status_for(parts.join("; "), Duration::from_secs(5));
    }

    /// 递归绘制文件树节点（关联函数，不持 &self 以避免借用冲突）。
    /// rows 收集本帧每行的矩形（拖放落点命中测试用）；selection 是多选集；
    /// 修饰键（ctrl/shift）按下时点击只改选中集（不展开/不 cd）。
    #[allow(clippy::too_many_arguments)]
    fn draw_tree_node(
        ui: &mut egui::Ui,
        node: &sidebar::FileTreeNode,
        selection: &std::collections::BTreeMap<std::path::PathBuf, bool>,
        toggle: &mut Option<std::path::PathBuf>,
        select: &mut Option<(std::path::PathBuf, bool, FsSelectMode)>,
        cd: &mut Option<std::path::PathBuf>,
        open_file: &mut Option<std::path::PathBuf>,
        retry: &mut Option<std::path::PathBuf>,
        show_more: &mut Option<std::path::PathBuf>,
        menu: &mut Option<FsMenuAction>,
        paste: FsPasteState,
        files_are_local: bool,
        font_size: f32,
        indent_guide: egui::Color32,
        depth: usize,
        rows: &mut Vec<(egui::Rect, std::path::PathBuf, bool)>,
        selection_apply: &mut Option<std::collections::BTreeMap<std::path::PathBuf, bool>>,
        files_popup_open: &mut bool,
        tree_has_focus: &mut bool,
        tree_row_ids: &mut Vec<egui::Id>,
    ) {
        let is_selected = selection.contains_key(&node.path);
        let modifiers = ui.input(|input| input.modifiers);
        let selection_only = modifiers.ctrl || modifiers.shift;
        let select_mode = if modifiers.ctrl {
            FsSelectMode::Toggle
        } else if modifiers.shift {
            FsSelectMode::Range
        } else {
            FsSelectMode::Single
        };
        let hover = if node.is_dir {
            format!(
                "{}\nClick to select · chevron expands · double-click enters · Ctrl/Shift multi-select",
                node.path.display()
            )
        } else if files_are_local {
            format!(
                "{}\nClick to select · double-click opens · Ctrl/Shift multi-select",
                node.path.display()
            )
        } else {
            format!(
                "{}\nClick to select · Ctrl/Shift multi-select",
                node.path.display()
            )
        };
        let row = ui.horizontal(|ui| {
            ui.add_space(depth as f32 * 12.0);
            if node.is_dir {
                let chevron = if node.expanded { "▾" } else { "▸" };
                if ui.add(egui::Button::new(chevron).frame(false)).clicked() && !selection_only {
                    *toggle = Some(node.path.clone());
                }
            } else {
                ui.add_space(14.0);
            }
            let icon = if node.is_dir { "📁" } else { "📄" };
            let resp = ui.selectable_label(is_selected, format!("{icon} {}", node.name));
            *tree_has_focus |= Self::remember_files_tree_row(&resp, tree_row_ids);
            rows.push((resp.rect, node.path.clone(), node.is_dir));
            if resp.clicked() {
                *select = Some((node.path.clone(), node.is_dir, select_mode));
            }
            if resp.double_clicked() && !selection_only {
                if node.is_dir {
                    *cd = Some(node.path.clone());
                } else if files_are_local {
                    *open_file = Some(node.path.clone());
                }
            }
            if resp.secondary_clicked() && !selection.contains_key(&node.path) {
                *selection_apply = Some(std::collections::BTreeMap::from([(
                    node.path.clone(),
                    node.is_dir,
                )]));
            }
            let target_dir = if node.is_dir {
                node.path.clone()
            } else {
                node.path
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(|| node.path.clone())
            };
            egui::Popup::context_menu(&resp)
                .style(crate::theme::configure_popup_style)
                .show(|ui| {
                    let (_, targets) =
                        sidebar::Sidebar::resolve_menu_targets(selection, &node.path, node.is_dir);
                    Self::fs_context_menu(
                        ui,
                        FsMenuTarget {
                            entry: Some((&node.path, node.is_dir)),
                            targets: &targets,
                            target_dir: &target_dir,
                        },
                        menu,
                        paste,
                        files_are_local,
                        font_size,
                    );
                });
            *files_popup_open |= resp.context_menu_opened();
            resp.on_hover_text(hover)
        });
        if depth > 0 {
            let rect = row.response.rect;
            let x = rect.left() + (depth as f32 * 12.0) - 6.0;
            ui.painter().line_segment(
                [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                egui::Stroke::new(1.0, indent_guide.gamma_multiply(0.45)),
            );
        }
        if node.is_dir && node.expanded {
            let snapshot_age = node.snapshot_age().map(snapshot_age_label);
            if node.is_refreshing() {
                ui.horizontal(|ui| {
                    ui.add_space((depth as f32 + 1.0) * 12.0);
                    ui.spinner();
                    ui.label(match &snapshot_age {
                        Some(age) => format!("Refreshing… showing {age} snapshot"),
                        None => "Refreshing… showing last results".to_string(),
                    });
                });
            } else if node.is_loading() {
                ui.horizontal(|ui| {
                    ui.add_space((depth as f32 + 1.0) * 12.0);
                    ui.spinner();
                    ui.label("Reading…");
                });
            } else if let Some(error) = node.load_error() {
                ui.horizontal(|ui| {
                    ui.add_space((depth as f32 + 1.0) * 12.0);
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        if node.has_stale_error() {
                            match &snapshot_age {
                                Some(age) => {
                                    format!("Refresh failed, showing {age} snapshot: {error}")
                                }
                                None => format!("Refresh failed, showing last results: {error}"),
                            }
                        } else {
                            format!("Could not read: {error}")
                        },
                    );
                    let retryable = node.load_error_retryable();
                    if ui
                        .small_button(if retryable { "Retry" } else { "Revalidate" })
                        .on_hover_text(if retryable {
                            "Retryable failure: reread this directory, keep existing rows"
                        } else {
                            "Path, permission, or protocol error: revalidate after fixing it"
                        })
                        .clicked()
                    {
                        *retry = Some(node.path.clone());
                    }
                });
            } else if node.visible_children().is_empty()
                && node.remaining_children() == 0
                && !node.entries_truncated()
            {
                ui.horizontal(|ui| {
                    ui.add_space((depth as f32 + 1.0) * 12.0);
                    ui.label(egui::RichText::new("This folder is empty").weak().italics());
                });
            }
            for child in node.visible_children() {
                Self::draw_tree_node(
                    ui,
                    child,
                    selection,
                    toggle,
                    select,
                    cd,
                    open_file,
                    retry,
                    show_more,
                    menu,
                    paste,
                    files_are_local,
                    font_size,
                    indent_guide,
                    depth + 1,
                    rows,
                    selection_apply,
                    files_popup_open,
                    tree_has_focus,
                    tree_row_ids,
                );
            }
            let remaining = node.remaining_children();
            if remaining > 0
                && ui
                    .button(format!("Show more ({remaining} remaining)"))
                    .clicked()
            {
                *show_more = Some(node.path.clone());
            }
            if node.entries_truncated() {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!(
                        "Directory is too large: showing the first {} entries",
                        sidebar::MAX_DIRECTORY_ENTRIES
                    ),
                );
            }
        }
    }

    fn fs_context_menu(
        ui: &mut egui::Ui,
        target: FsMenuTarget<'_>,
        menu: &mut Option<FsMenuAction>,
        paste: FsPasteState,
        files_are_local: bool,
        font_size: f32,
    ) {
        let FsMenuTarget {
            entry,
            targets,
            target_dir,
        } = target;
        crate::theme::configure_popup_text(ui, font_size);
        let multi = targets.len() > 1;
        if let Some((path, false)) = entry {
            if !multi && ui.button("Preview file").clicked() {
                *menu = Some(FsMenuAction::Preview(path.to_path_buf()));
                ui.close();
            }
            let open = ui.add_enabled(files_are_local && !multi, egui::Button::new("Open  Enter"));
            if files_are_local {
                if open.clicked() {
                    *menu = Some(FsMenuAction::Open(path.to_path_buf()));
                    ui.close();
                }
            } else {
                open.on_disabled_hover_text("Open is only available for local files");
            }
        }
        if ui
            .add_enabled(!multi, egui::Button::new("New File"))
            .clicked()
        {
            *menu = Some(FsMenuAction::NewFile(target_dir.to_path_buf()));
            ui.close();
        }
        if ui
            .add_enabled(!multi, egui::Button::new("New Folder"))
            .clicked()
        {
            *menu = Some(FsMenuAction::NewFolder(target_dir.to_path_buf()));
            ui.close();
        }
        if let Some((path, _)) = entry {
            if ui
                .add_enabled(targets.len() == 1, egui::Button::new("Rename  F2"))
                .clicked()
            {
                *menu = Some(FsMenuAction::Rename(path.to_path_buf()));
                ui.close();
            }
            let delete_label = if multi {
                format!("Delete {} items  Del", targets.len())
            } else {
                "Delete  Del".to_string()
            };
            if ui.button(delete_label).clicked() {
                *menu = Some(FsMenuAction::Delete {
                    paths: targets.to_vec(),
                });
                ui.close();
            }
            ui.separator();
            if ui.button("Copy  Ctrl+C").clicked() {
                *menu = Some(FsMenuAction::Copy {
                    paths: targets.to_vec(),
                });
                ui.close();
            }
            if ui.button("Cut  Ctrl+X").clicked() {
                *menu = Some(FsMenuAction::Cut {
                    paths: targets.to_vec(),
                });
                ui.close();
            }
        }
        let paste_label = match paste {
            FsPasteState::Download => "Paste (download)",
            FsPasteState::Upload => "Paste (upload)",
            FsPasteState::Relay => "Paste (relay)",
            FsPasteState::Ready | FsPasteState::Empty => "Paste",
        };
        let paste_button =
            ui.add_enabled(paste != FsPasteState::Empty, egui::Button::new(paste_label));
        match paste {
            FsPasteState::Empty => {
                paste_button.on_disabled_hover_text("Clipboard is empty: Copy or Cut first");
            }
            _ => {
                if paste_button.clicked() {
                    *menu = Some(FsMenuAction::Paste(target_dir.to_path_buf()));
                    ui.close();
                }
            }
        }
        ui.separator();
        let copy_paths: Vec<std::path::PathBuf> = if entry.is_some() {
            targets.iter().map(|(path, _)| path.clone()).collect()
        } else {
            vec![target_dir.to_path_buf()]
        };
        if ui.button("Copy Path").clicked() {
            let payload = copy_paths
                .iter()
                .map(|path| Self::fs_copy_path_payload(path))
                .collect::<Vec<_>>()
                .join("\n");
            ui.ctx().copy_text(payload);
            *menu = Some(FsMenuAction::CopyPath(copy_paths));
            ui.close();
        }
        ui.separator();
        if ui.button("Refresh  F5").clicked() {
            *menu = Some(FsMenuAction::Refresh(target_dir.to_path_buf()));
            ui.close();
        }
    }

    /// "复制路径"的剪贴板载荷：本地与远程行都是完整路径文本（远程不带前缀）。
    fn fs_copy_path_payload(path: &std::path::Path) -> String {
        path.to_string_lossy().into_owned()
    }

    /// 执行右键菜单收集到的动作（对话框/剪贴板/操作 worker 分派）。
    fn apply_fs_menu_action(&mut self, action: FsMenuAction, context: sidebar::FilesIntentContext) {
        if !self.sidebar.files_intent_is_current(&context) {
            self.set_status_for(
                "Files location changed; cancelled the previous location's action",
                Duration::from_secs(5),
            );
            return;
        }
        let uses_stale_snapshot = match &action {
            FsMenuAction::NewFile(path)
            | FsMenuAction::NewFolder(path)
            | FsMenuAction::Rename(path)
            | FsMenuAction::Paste(path)
            | FsMenuAction::Preview(path) => self.sidebar.path_uses_stale_snapshot(path),
            FsMenuAction::Delete { paths }
            | FsMenuAction::Copy { paths }
            | FsMenuAction::Cut { paths } => paths
                .iter()
                .any(|(path, _)| self.sidebar.path_uses_stale_snapshot(path)),
            // Retry/Refresh must remain available, and copying already-visible
            // text cannot mutate or later dereference the remote pathname.
            FsMenuAction::CopyPath(_) | FsMenuAction::Refresh(_) | FsMenuAction::Open(_) => false,
        };
        if uses_stale_snapshot {
            self.set_status_for(
                "This directory is showing last-good results; retry refresh before file operations",
                Duration::from_secs(5),
            );
            return;
        }
        match action {
            FsMenuAction::NewFile(dir) => {
                self.sidebar_name_dialog = Some(FsNameDialog {
                    kind: FsNameDialogKind::NewFile,
                    base: dir,
                    input: String::new(),
                    error: None,
                    needs_focus: true,
                    context,
                });
            }
            FsMenuAction::NewFolder(dir) => {
                self.sidebar_name_dialog = Some(FsNameDialog {
                    kind: FsNameDialogKind::NewFolder,
                    base: dir,
                    input: String::new(),
                    error: None,
                    needs_focus: true,
                    context,
                });
            }
            FsMenuAction::Rename(src) => {
                let input = src
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_string();
                self.sidebar_name_dialog = Some(FsNameDialog {
                    kind: FsNameDialogKind::Rename,
                    base: src,
                    input,
                    error: None,
                    needs_focus: true,
                    context,
                });
            }
            FsMenuAction::Delete { paths } => {
                let dir_count = paths.iter().filter(|(_, is_dir)| *is_dir).count();
                self.sidebar_delete_dialog = Some(FsDeleteDialog {
                    paths: paths.into_iter().map(|(path, _)| path).collect(),
                    dir_count,
                    needs_focus: true,
                    context,
                });
            }
            FsMenuAction::Copy { paths } => self.set_fs_clipboard(paths, false),
            FsMenuAction::Cut { paths } => self.set_fs_clipboard(paths, true),
            FsMenuAction::Paste(target_dir) => self.paste_fs_clipboard(&target_dir),
            FsMenuAction::CopyPath(paths) => {
                if paths.len() == 1 {
                    self.set_status(format!("Copied path: {}", paths[0].display()));
                } else {
                    self.set_status(format!("Copied {} paths", paths.len()));
                }
            }
            FsMenuAction::Open(path) => self.open_workspace_file(path, false),
            FsMenuAction::Preview(path) => {
                let session_id = self
                    .session_manager
                    .get_active_session_mut()
                    .metadata
                    .session_id
                    .clone();
                if self.sidebar.location().is_remote() {
                    match self.sidebar.preview_remote_target() {
                        Ok((host, label, context)) => self
                            .local_preview_panel
                            .open_remote_tree_file(session_id, path, host, label, context),
                        Err(error) => self.set_status(error),
                    }
                } else {
                    self.local_preview_panel.open_tree_file(session_id, path);
                }
            }
            FsMenuAction::Refresh(dir) => {
                if let Some(error) = self.sidebar.refresh_loaded_node(&dir) {
                    self.set_status_for(
                        format!("Files refresh failed: {error}"),
                        Duration::from_secs(5),
                    );
                }
            }
        }
    }

    fn open_workspace_file(&mut self, path: std::path::PathBuf, prefer_editor: bool) {
        #[cfg(unix)]
        if !self.sidebar.location().is_remote() && notebook::is_path(&path) {
            self.notebook_panel.open(path);
            return;
        }
        if prefer_editor && self.vim9_open_file(&path) {
            return;
        }
        match crate::link::open_local_path(&path) {
            Ok(()) => {
                self.set_status_for(format!("Opened {}", path.display()), Duration::from_secs(3))
            }
            Err(error) => self.set_status_for(
                format!("Could not open {}: {error}", path.display()),
                Duration::from_secs(5),
            ),
        }
    }

    /// Copy/Cut 进文件剪贴板（支持多选批量）。
    fn set_fs_clipboard(&mut self, paths: Vec<(std::path::PathBuf, bool)>, cut: bool) {
        let count = paths.len();
        self.sidebar.set_clipboard(remote_fs::FsClipboard {
            loc: self.sidebar.location().clone(),
            overlay: self.sidebar.execution_overlay().clone(),
            items: paths
                .into_iter()
                .map(|(path, is_dir)| remote_fs::FsClipboardItem { path, is_dir })
                .collect(),
            cut,
        });
        self.set_status(match (count, cut) {
            (1, false) => "Copied to the Files clipboard".to_string(),
            (1, true) => "Cut to the Files clipboard".to_string(),
            (_, false) => format!("Copied {count} items to the Files clipboard"),
            (_, true) => format!("Cut {count} items to the Files clipboard"),
        });
    }

    /// 粘贴：目标目录 + 源文件名。单项保持既有路径（同位置 rename/copy；
    /// 跨位置流式传输带进度/取消）；多项走批量任务（逐项、跳过失败、汇总，
    /// 跨位置逐项复用 transfer）。sidebar 会冻结这次粘贴的 Copy/Cut
    /// intent token；完成时仍匹配才清空/收缩剪贴板。
    fn paste_fs_clipboard(&mut self, target_dir: &std::path::Path) {
        let Some(clipboard) = self.sidebar.clipboard.clone() else {
            return;
        };
        if clipboard.items.is_empty() {
            return;
        }
        let current = self.sidebar.location().clone();
        let same_namespace =
            remote_fs::same_files_namespace(&clipboard.loc, &current, &self.config.remote_hosts);
        if clipboard.items.len() > 1 {
            // 多项：一个批量任务（同位置逐项 rename/copy，跨位置逐项 transfer）。
            let batch = sidebar::BatchIntent::Paste {
                src_endpoint: Box::new(remote_fs::FsEndpointSnapshot::new(
                    clipboard.loc.clone(),
                    clipboard.overlay.clone(),
                )),
                dst_endpoint: Box::new(remote_fs::FsEndpointSnapshot::new(
                    current,
                    self.sidebar.execution_overlay().clone(),
                )),
                dst_dir: target_dir.to_path_buf(),
                items: clipboard
                    .items
                    .iter()
                    .map(|item| (item.path.clone(), item.is_dir))
                    .collect(),
                cut: clipboard.cut,
            };
            if let Some(error) = self.sidebar.request_batch(batch, clipboard.cut) {
                self.set_status_for(format!("Paste failed: {error}"), Duration::from_secs(5));
            }
            return;
        }
        let item = clipboard.items[0].clone();
        if same_namespace {
            // 同位置：cut → rename，copy → copy（探针的 17/AlreadyExists 兜底）。
            let Some(dst) = item.paste_destination(target_dir) else {
                self.set_status("Cannot paste: source path has no file name");
                return;
            };
            if clipboard.cut && item.path == dst {
                self.set_status("Source and destination are the same; nothing moved");
                return;
            }
            let (kind, clear_clipboard_on_success) = if clipboard.cut {
                (
                    sidebar::FsOpKind::Rename {
                        src: item.path.clone(),
                        dst,
                    },
                    true,
                )
            } else {
                (
                    sidebar::FsOpKind::Copy {
                        src: item.path.clone(),
                        dst,
                    },
                    false,
                )
            };
            let overlay = remote_fs::same_namespace_execution_overlay(
                &clipboard.overlay,
                self.sidebar.execution_overlay(),
            )
            .clone();
            if let Some(error) =
                self.sidebar
                    .request_fs_op_with_overlay(kind, clear_clipboard_on_success, overlay)
            {
                self.set_status_for(format!("Paste failed: {error}"), Duration::from_secs(5));
            }
            return;
        }
        // 跨位置：FsOpService 上的流式传输（字节帽见 remote_fs::MAX_TRANSFER_BYTES）。
        if item.paste_destination(target_dir).is_none() {
            self.set_status("Cannot paste: source path has no file name");
            return;
        }
        let direction = match (clipboard.loc.is_remote(), current.is_remote()) {
            (true, false) => "download",
            (false, true) => "upload",
            _ => "relay",
        };
        let cut = clipboard.cut;
        let transfer = sidebar::FsTransfer {
            src_endpoint: remote_fs::FsEndpointSnapshot::new(
                clipboard.loc.clone(),
                clipboard.overlay.clone(),
            ),
            src: item.path.clone(),
            src_is_dir: item.is_dir,
            dst_endpoint: remote_fs::FsEndpointSnapshot::new(
                current,
                self.sidebar.execution_overlay().clone(),
            ),
            dst_dir: target_dir.to_path_buf(),
            cut,
        };
        if let Some(error) = self.sidebar.request_transfer(transfer, cut) {
            self.set_status_for(
                format!("{direction} failed: {error}"),
                Duration::from_secs(5),
            );
        } else {
            self.set_status(format!(
                "Started {direction} (running in the background; large files may take a few minutes)"
            ));
        }
    }

    /// 名称对话框提交：校验已在对话框内做过，这里负责组装操作并分派。
    fn submit_fs_name_dialog(&mut self, dialog: FsNameDialog) {
        if !self.sidebar.files_intent_is_current(&dialog.context) {
            self.set_status_for(
                "Files location changed; the previous location's file action was not run",
                Duration::from_secs(5),
            );
            return;
        }
        let name = dialog.input.trim().to_string();
        let (kind, verb) = match dialog.kind {
            FsNameDialogKind::NewFile => (
                sidebar::FsOpKind::CreateFile(dialog.base.join(&name)),
                "Create file",
            ),
            FsNameDialogKind::NewFolder => (
                sidebar::FsOpKind::CreateDir(dialog.base.join(&name)),
                "Create folder",
            ),
            FsNameDialogKind::Rename => {
                let dst = dialog.base.with_file_name(&name);
                if dst == dialog.base {
                    // 名字没变：静默关闭，不打扰用户也不发操作。
                    return;
                }
                (
                    sidebar::FsOpKind::Rename {
                        src: dialog.base.clone(),
                        dst,
                    },
                    "Rename",
                )
            }
        };
        if let Some(error) = self.sidebar.request_fs_op(kind, false) {
            self.set_status_for(format!("{verb} failed: {error}"), Duration::from_secs(5));
        }
    }

    /// 文件树的模态对话框：名称输入（New File / New Folder / Rename 共用）
    /// 与删除确认。浮动窗口，仿 remote_picker 的模式。
    pub fn render_sidebar_fs_dialogs(&mut self, ctx: &egui::Context) {
        let mut files_dialog_interacted = false;
        let stale_name = self
            .sidebar_name_dialog
            .as_ref()
            .is_some_and(|dialog| !self.sidebar.files_intent_is_current(&dialog.context));
        let stale_delete = self
            .sidebar_delete_dialog
            .as_ref()
            .is_some_and(|dialog| !self.sidebar.files_intent_is_current(&dialog.context));
        if stale_name {
            self.sidebar_name_dialog = None;
        }
        if stale_delete {
            self.sidebar_delete_dialog = None;
        }
        if stale_name || stale_delete {
            self.set_status_for(
                "Files location changed; closed the previous location's file action",
                Duration::from_secs(5),
            );
        }

        let mut submitted_dialog: Option<FsNameDialog> = None;
        if let Some(dialog) = &mut self.sidebar_name_dialog {
            let mut open = true;
            let mut cancel = false;
            let title = match dialog.kind {
                FsNameDialogKind::NewFile => "New File",
                FsNameDialogKind::NewFolder => "New Folder",
                FsNameDialogKind::Rename => "Rename",
            };
            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    match dialog.kind {
                        FsNameDialogKind::NewFile | FsNameDialogKind::NewFolder => {
                            ui.label(format!(
                                "Create in {}:",
                                crate::sidebar::bound_sidebar_path_label(&dialog.base)
                            ));
                        }
                        FsNameDialogKind::Rename => {
                            ui.label(format!(
                                "Rename {}:",
                                crate::sidebar::bound_sidebar_path_label(&dialog.base)
                            ));
                        }
                    }
                    let id = ui.make_persistent_id("files-dialog-name");
                    focus_files_name_field(ui, id, &mut dialog.needs_focus, &dialog.input);
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut dialog.input)
                            .id(id)
                            .return_key(None),
                    );
                    if response.changed() {
                        files_dialog_interacted = true;
                        dialog.input = remote_fs::bound_new_name(std::mem::take(&mut dialog.input));
                        dialog.error = None;
                    }
                    if let Some(error) = &dialog.error {
                        ui.colored_label(ui.visuals().error_fg_color, error.as_str());
                    }
                    let mut submitted = response.has_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    ui.horizontal(|ui| {
                        if ui.button("OK").clicked() {
                            files_dialog_interacted = true;
                            submitted = true;
                        }
                        if ui.button("Cancel").clicked() {
                            files_dialog_interacted = true;
                            cancel = true;
                        }
                    });
                    if submitted {
                        match remote_fs::validate_new_name(dialog.input.trim()) {
                            Ok(()) => submitted_dialog = Some(dialog.clone()),
                            Err(error) => dialog.error = Some(error),
                        }
                    }
                });
            if !open || cancel || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                files_dialog_interacted = true;
                self.sidebar_name_dialog = None;
            }
        }
        if let Some(dialog) = submitted_dialog {
            files_dialog_interacted = true;
            self.sidebar_name_dialog = None;
            self.submit_fs_name_dialog(dialog);
        }

        let mut confirmed_delete: Option<FsDeleteDialog> = None;
        if let Some(dialog) = &mut self.sidebar_delete_dialog {
            let mut open = true;
            let mut cancel = false;
            egui::Window::new("Delete")
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    if dialog.paths.len() == 1 {
                        ui.label("Delete this path?");
                    } else {
                        ui.label(format!("Delete these {} items?", dialog.paths.len()));
                    }
                    for path in dialog.paths.iter().take(5) {
                        ui.label(
                            egui::RichText::new(crate::sidebar::bound_sidebar_path_label(path))
                                .monospace(),
                        );
                    }
                    if dialog.paths.len() > 5 {
                        ui.label(format!("… and {} more", dialog.paths.len()));
                    }
                    if dialog.dir_count > 0 {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            if dialog.paths.len() == 1 {
                                "This is a directory; all of its contents will be deleted recursively.".to_string()
                            } else {
                                format!(
                                    "Contains {} directories; all of their contents will be deleted recursively.",
                                    dialog.dir_count
                                )
                            },
                        );
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Delete").clicked() {
                            files_dialog_interacted = true;
                            confirmed_delete = Some(dialog.clone());
                        }
                        let cancel_button = ui.button("Cancel");
                        if ui.is_visible() && ui.is_enabled() && std::mem::take(&mut dialog.needs_focus)
                        {
                            cancel_button.request_focus();
                        }
                        if cancel_button.clicked() {
                            files_dialog_interacted = true;
                            cancel = true;
                        }
                    });
                });
            if !open || cancel || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                files_dialog_interacted = true;
                self.sidebar_delete_dialog = None;
            }
        }
        if let Some(dialog) = confirmed_delete {
            files_dialog_interacted = true;
            self.sidebar_delete_dialog = None;
            if !self.sidebar.files_intent_is_current(&dialog.context) {
                self.sidebar.note_files_user_intent();
                self.set_status_for(
                    "Files location changed; the previous location's delete was not run",
                    Duration::from_secs(5),
                );
                return;
            }
            let paths = dialog.paths;
            if paths.len() == 1 {
                let path = paths.into_iter().next().expect("len == 1");
                if let Some(error) = self
                    .sidebar
                    .request_fs_op(sidebar::FsOpKind::Delete(path), false)
                {
                    self.set_status_for(format!("Delete failed: {error}"), Duration::from_secs(5));
                }
            } else {
                // 多选删除：一个批量任务逐项删除、跳过失败、汇总上报。
                let batch = sidebar::BatchIntent::Delete {
                    endpoint: Box::new(remote_fs::FsEndpointSnapshot::new(
                        self.sidebar.location().clone(),
                        self.sidebar.execution_overlay().clone(),
                    )),
                    items: paths,
                };
                if let Some(error) = self.sidebar.request_batch(batch, false) {
                    self.set_status_for(format!("Delete failed: {error}"), Duration::from_secs(5));
                }
            }
        }
        if files_dialog_interacted {
            self.sidebar.note_files_user_intent();
        }
    }

    #[allow(deprecated)]
    fn render_ui(
        &mut self,
        root_ui: &mut egui::Ui,
        frame_pointer_input_blocked: bool,
        frame_selection_input_blocked: bool,
        frame_companion_input_blocked: bool,
        trace_terminal_output: bool,
    ) {
        // egui 0.35 起 Panel/CentralPanel 都改成在 Ui 上 .show(ui, ...) 调用;
        // 但仍有部分代码(浮窗 Window、各种 input/viewport 操作)需要 &Context,
        // 这里克隆一份作为局部 ctx 供下游使用(Arc 引用计数,几乎零成本)。
        let ctx_owned = root_ui.ctx().clone();
        let ctx = &ctx_owned;
        // Apply every frame, including startup, hot reload and shortcut zoom.
        // Update the already-created root as well as future floating surfaces.
        for visual_theme in [egui::Theme::Dark, egui::Theme::Light] {
            ctx.style_mut_of(visual_theme, |style| {
                theme::configure_workspace_text(style, self.config.effective_ui_font_size())
            });
        }
        theme::configure_workspace_text(root_ui.style_mut(), self.config.effective_ui_font_size());
        self.font_zoom.begin_layout();
        let workspace_rect = root_ui.max_rect();

        // Bars register their pane-promotion targets before CentralPanel runs.
        // They are frame-local geometry and must never survive a resize or a
        // hidden sidebar. A release outside the viewport may not reach egui,
        // so lost focus (and a no-button frame without a release edge) must
        // cancel either gesture just like Escape does.
        self.tab_bar_drop_rects.clear();
        let workspace_drag_in_flight =
            self.dragging_tab_session_id.is_some() || self.pane_drag.is_some();
        let (escape_pressed, pointer_cancelled, window_focused) = ctx.input(|input| {
            let released = input.pointer.button_released(egui::PointerButton::Primary);
            (
                self.tab_drag_origin != Some(app::state::TabDragOrigin::Sidebar)
                    && input.key_pressed(egui::Key::Escape),
                workspace_drag_pointer_cancelled(
                    input.pointer.primary_down(),
                    released,
                    input.pointer.has_pointer(),
                ),
                input.viewport().focused.unwrap_or(true),
            )
        });
        if workspace_drag_in_flight && (escape_pressed || pointer_cancelled || !window_focused) {
            self.clear_workspace_drag();
        }

        // Resolve the active tab again after a mode-button press, before sizing its PTY.
        self.sync_tab_presentation();
        self.reference_inspector.alternate_owner = self
            .session_manager
            .sessions()
            .get(self.session_manager.active_index())
            .is_some_and(|session| session.terminal.lock().is_alt_buffer_active())
            .then_some(self.active_session_epoch);
        self.observe_reference_shell(ctx);
        self.render_reference_topbar(root_ui);
        let mode = self.config.effective_terminal_mode();
        let terminal_theme = &self.current_theme;
        self.renderer.theme = terminal_theme.clone();
        self.renderer.select_presentation(mode);
        for renderer in &mut self.pane_renderers {
            renderer.theme = terminal_theme.clone();
            renderer.select_presentation(mode);
        }
        self.render_reference_optional_controls(root_ui);
        self.render_reference_rail(root_ui);
        self.render_reference_navigation_scrim(root_ui);
        self.local_preview_panel
            .validate_files_source(&self.sidebar);
        let preview_was_open = self.active_file_preview_is_open();
        if !preview_was_open {
            self.local_preview_panel.cancel_page_navigation();
        }
        self.local_preview_panel.poll(root_ui.ctx());
        self.render_reference_inspector(root_ui);
        self.render_reference_files_navigation(root_ui);
        self.render_sidebar(root_ui, preview_was_open);
        let layout = self.reference_layout(ctx);
        self.render_organism(root_ui);
        self.render_vim9_workbench(root_ui);
        let frame =
            egui::Frame::NONE.inner_margin(crate::glass_shell::center_panel_margin(&layout));
        let main_panel = egui::CentralPanel::default()
            .frame(frame)
            .show_bounded(root_ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                // Capture the real allocated center before any child can
                // report an intrinsic minimum larger than its fixed surface.
                let bounds = ui.available_rect_before_wrap();
                self.render_reference_canvas_header(ui);
                let content = crate::glass_shell::terminal_content_rect(
                    bounds,
                    layout.header.height,
                    layout.inspector.is_some(),
                );
                ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| {
                    ui.set_clip_rect(content.intersect(ui.clip_rect()));
                    theme::configure_workspace_text(ui.style_mut(), self.config.font_size);
                    if self.codex_ide_open() {
                        #[cfg(unix)]
                        if let Some((owner, target, root)) = self.codex_ide_panel.show(ui) {
                            if let Err(error) = self
                                .local_preview_panel
                                .open_project_reference(owner, &target, &root)
                            {
                                self.status_message = error;
                            }
                        }
                    } else if self.ai_chat_panel.is_open {
                        self.ai_chat_panel.show_in_workspace(ui, &self.config);
                    } else if self.agent_sessions.workspace_task.is_some()
                        || self.sidebar.view == sidebar::SidebarView::Tasks
                    {
                        egui::ScrollArea::vertical()
                            .id_salt("workspace-task-canvas")
                            .show(ui, |ui| self.render_sidebar_tasks(ui));
                    } else {
                        self.render_terminal_content(
                            ui,
                            ctx,
                            frame_pointer_input_blocked,
                            frame_selection_input_blocked,
                            frame_companion_input_blocked,
                        );
                        if trace_terminal_output {
                            let pass = ctx.cumulative_pass_nr();
                            self.terminal_trace_prepared_pass = Some(pass);
                            eva_native_trace::trace_terminal_stage(
                                pass,
                                "terminal_widget_prepared",
                            );
                        }
                        self.render_reference_rich_canvas(ui);
                    }
                });
                content
            });

        if let Some(intent) =
            ctx.data_mut(|data| data.remove_temp::<String>(egui::Id::new("reference-tool-request")))
        {
            match intent.as_str() {
                "observer" => {
                    if let Some(index) = ctx.data_mut(|data| {
                        data.remove_temp::<usize>(egui::Id::new("read-only-observer-request"))
                    }) {
                        self.open_read_only_observer(index);
                    }
                }
                "terminal" => self.return_focus_to_terminal(ctx),
                "search" => self.search_state.open(),
                "files" => {
                    self.sidebar.visible = true;
                    self.sidebar.view = sidebar::SidebarView::Files;
                }
                "launcher" => self.open_command_palette(ctx),
                "settings" => self.config_panel.open(&self.config),
                _ => {}
            }
        }
        self.font_zoom
            .register_workspace(workspace_rect, main_panel.inner, root_ui.layer_id());
        self.render_floating_panels(ctx);
        #[cfg(unix)]
        self.notebook_panel.show(ctx);
        self.render_vim9_dialog(ctx);
        self.render_workspace_cli_delete_confirmation(ctx);
        self.render_terminal_close_confirmation(ctx);
        self.handle_font_zoom(ctx);
        self.sync_window_title(ctx);
    }

    // adjust_frame_budget moved to app::rendering module
    // Config and session save methods moved to app::window module
}

impl eframe::App for TerminalApp {
    #[cfg(target_os = "linux")]
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.organism.eva.clear_wayland_owner();
    }

    fn on_native_root_painter_returned(&mut self, pass: u64) {
        if self.terminal_trace_prepared_pass.take() == Some(pass) {
            eva_native_trace::trace_terminal_stage(pass, "wgpu_painter_returned");
        }
    }

    fn native_frame_feedback_required(&mut self, viewport: egui::ViewportId, pass: u64) -> bool {
        viewport == egui::ViewportId::ROOT && self.organism.eva.native_frame_feedback_required(pass)
    }
    fn on_native_frame_presented(&mut self, viewport: egui::ViewportId, pass: u64) {
        if viewport == egui::ViewportId::ROOT {
            self.organism.eva.presented(pass);
        }
    }
    fn on_native_key_event(
        &mut self,
        viewport_id: egui::ViewportId,
        event: &winit::event::KeyEvent,
        is_synthetic: bool,
    ) -> bool {
        viewport_id == egui::ViewportId::ROOT
            && self.native_enter_ownership.observe(
                event,
                is_synthetic,
                self.command_palette.quick_select.is_some() || self.search_state.is_open,
            )
    }

    fn cache_glow_frame(&self) -> bool {
        cfg!(target_os = "linux")
            && self.renderer.software_renderer()
            && std::env::var_os("EMBER_DISABLE_GLOW_DAMAGE").is_none()
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Fully transparent clear color to support window-level opacity
        [0.0, 0.0, 0.0, 0.0]
    }

    fn raw_input_hook_with_keyboard(
        &mut self,
        ctx: &egui::Context,
        raw_input: &mut egui::RawInput,
        keyboard: eframe::NativeKeyboardAnnotations,
    ) {
        if raw_input.viewport_id == egui::ViewportId::ROOT {
            if !raw_input.focused
                || raw_input
                    .events
                    .iter()
                    .any(|event| matches!(event, egui::Event::WindowFocused(false)))
            {
                self.kitty_keyboard.clear();
            }
            self.frame_keyboard =
                if !keyboard.events.is_empty() && !self.block_chrome_owns_keyboard(ctx) {
                    #[cfg(target_os = "linux")]
                    let keyboard = {
                        let mut keyboard = keyboard;
                        native_keypad::FrameKeyboard::restore_codex_paste(
                            &mut raw_input.events,
                            &mut keyboard,
                            || {
                                if !raw_input.focused || self.terminal_input_blocked(ctx) {
                                    return false;
                                }
                                self.session_manager
                                    .get_active_session_mut()
                                    .terminal
                                    .lock()
                                    .codex_image_paste_flags()
                                    .is_some()
                            },
                        );
                        keyboard
                    };
                    native_keypad::FrameKeyboard::capture(
                        raw_input,
                        keyboard,
                        self.kitty_keyboard.has_held_keys(),
                    )
                } else {
                    Default::default()
                };
        }
        self.raw_input_hook(ctx, raw_input);
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.stream_audio.observe_visibility(raw_input);
        if raw_input.viewport_id != egui::ViewportId::ROOT {
            // Child viewers have no keyboard, drop, scroll or global zoom authority.
            // Keep only pointer events for their own Close observer button.
            raw_input.events.retain(|event| {
                matches!(
                    event,
                    egui::Event::PointerMoved(_)
                        | egui::Event::PointerButton { .. }
                        | egui::Event::PointerGone
                )
            });
            raw_input.dropped_files.clear();
            raw_input.hovered_files.clear();
            return;
        }
        if raw_input.viewport().visible() == Some(false) {
            // eframe retains raw events until the next visible pass. A cached
            // focus gain cannot own the PTY while the viewport is hidden,
            // but egui still needs the blur to clear held input on restore.
            raw_input
                .events
                .retain(|event| !matches!(event, egui::Event::WindowFocused(true)));
        }
        if app::tabs::consume_sidebar_drag_escape(
            &mut raw_input.events,
            self.tab_drag_origin == Some(app::state::TabDragOrigin::Sidebar),
            &mut self.sidebar_drag_escape_held,
        ) {
            self.clear_workspace_drag();
        }
        for event in &raw_input.events {
            if let egui::Event::WindowFocused(focused) = event {
                self.sync_terminal_focus(ctx, *focused);
            }
        }
        // Preserve only route-relevant ordered events before font zoom removes
        // Ctrl+wheel, together with the real frame-start pointer position.
        self.alternate_scroll_wheel
            .capture_frame(self.last_pointer_pos, &raw_input.events);
        // Remove Ctrl+wheel before egui creates global zoom or scroll velocity.
        self.font_zoom
            .collect(&mut raw_input.events, raw_input.focused);
        // 记录最近一次指针位置：落下的拖放帧不一定带 PointerMoved。
        for event in &raw_input.events {
            match event {
                egui::Event::PointerMoved(pos) => self.last_pointer_pos = Some(*pos),
                egui::Event::PointerGone => self.last_pointer_pos = None,
                _ => {}
            }
        }
        // Modal/search/settings text fields need egui's semantic clipboard
        // events. They must bypass the terminal-specific Ctrl+C/X/V rewrite.
        let ui_owns_clipboard =
            self.terminal_input_blocked(ctx) || self.block_chrome_owns_keyboard(ctx);
        // 落在文件树面板上的拖放留给侧边栏（raw.dropped_files 原样保留给
        // egui 与本帧的 render_sidebar）；其余维持今天的行为：图片按 payload
        // 粘进终端。
        let drop_targets_sidebar = self
            .sidebar_drop_rect
            .zip(self.last_pointer_pos)
            .is_some_and(|(rect, pos)| rect.contains(pos));
        let dropped_paths = if drop_targets_sidebar {
            Vec::new()
        } else {
            std::mem::take(&mut raw_input.dropped_files)
                .into_iter()
                .map(|file| file.path().to_path_buf())
                .collect::<Vec<_>>()
        };
        if !dropped_paths.is_empty() {
            if self.active_projection_unavailable() {
                self.set_status("Image drop ignored: terminal content is not displayed");
            } else if ui_owns_clipboard {
                self.set_status("Image drop ignored: another panel is receiving input");
            } else {
                match image_drop::prompt_payload(&dropped_paths) {
                    Ok(payload) => {
                        let accepted = paste_text_into_session(
                            self.session_manager.get_active_session_mut(),
                            payload,
                            self.config.paste_confirm,
                            PasteOrigin::PromptInsert,
                            false,
                            false,
                            &mut self.pending_paste_confirm,
                        );
                        if let Err(error) = accepted {
                            self.set_status(format!("Image drop failed: {error}"));
                        }
                    }
                    Err(error) => self.set_status(format!("Image drop rejected: {error}")),
                }
            }
        }
        let preserve_paste_event = {
            let terminal = self
                .session_manager
                .get_active_session_mut()
                .terminal
                .lock();
            terminal.is_paste_events_enabled()
        };

        // Egui-winit swallows Ctrl+V press when clipboard has no text (e.g. image only),
        // leaving only V's release. Track real/semantic V presses across frames so only
        // a genuinely orphaned release restores the application-facing Ctrl+V event.
        if raw_input.focused && !ui_owns_clipboard {
            let active = self.session_manager.get_active_session_mut();
            self.paste_key_state.filter_submit(
                &active.metadata.session_id,
                &mut raw_input.events,
                std::time::Instant::now(),
            );
            restore_missing_image_paste_key_event(&mut raw_input.events, &mut self.paste_key_state);
        } else if raw_input.focused && self.codex_ide_open() {
            // Text paste stays semantic. The IDE consumes a restored Ctrl+V
            // only with a focused composer, never in search or the terminal.
            restore_missing_image_paste_key_event(&mut raw_input.events, &mut self.paste_key_state);
        } else {
            self.paste_key_state.reset();
        }

        // Semantic clipboard events carry no modifiers of their own. egui 0.36
        // only reports modifier *changes* in the event stream, so replay them
        // from the state egui carried out of the previous frame. Paste then
        // additionally recovers Shift from V's release, if it is in the batch.
        let batch_start_modifiers = ctx.input(|input| input.modifiers);
        let event_modifiers = semantic_shortcut_modifiers(&raw_input.events, batch_start_modifiers);
        let shortcut_modifiers = semantic_paste_modifiers(&raw_input.events, event_modifiers);

        // egui-winit turns Ctrl/Cmd+C/X/V into semantic clipboard events and skips the
        // corresponding Key press. Restore those as Key events so the terminal can receive
        // control bytes, while still preventing egui's default text-edit shortcut behavior.
        let restore_shortcuts = should_restore_terminal_shortcut_event(ctx, shortcut_modifiers);

        self.frame_keyboard.normalize_clipboard_shortcuts(
            &mut raw_input.events,
            shortcut_modifiers,
            restore_shortcuts,
            preserve_paste_event,
            ui_owns_clipboard,
        );
        self.prepare_terminal_ime_input(ctx, raw_input);
        self.service_terminal_ime_reset(ctx);
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.viewport_id() != egui::ViewportId::ROOT {
            return;
        }
        #[cfg(target_os = "linux")]
        if !SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
            self.service_phone(ctx);
            if let Some(last) = self.last_wayland_frame.as_mut() {
                *last = Instant::now();
                self.schedule_wayland_phone(_frame);
            }
        }
        self.poll_shell_vim();
        self.guard_window_close(ctx);
        self.observe_organism_visibility(ctx);
        self.service_terminal_ime_reset(ctx);
    }

    fn background_logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
            // An explicit SIGTERM/SIGINT can arrive while the compositor is
            // withholding frames. Do not wait for a paint to close a quiet
            // window. Leave editor, confirmation and withdrawal gates intact.
            #[cfg(target_os = "linux")]
            if let Some(last) = self.last_wayland_frame {
                if last.elapsed() >= Duration::from_millis(100)
                    && self.vim9_editors.is_empty()
                    && !self.terminal_close_confirmation_pending()
                    && self.organism.eva.can_close_now()
                    && frame.exit_native_loop()
                {
                    return;
                }
                frame.request_logic_after(Duration::from_millis(150));
                ctx.request_repaint_of(egui::ViewportId::ROOT);
            }
            return;
        }
        #[cfg(target_os = "linux")]
        if let Some(last) = self.last_wayland_frame {
            if last.elapsed() >= Duration::from_millis(100)
                && (self.covered_phone.is_some() || terminal_remote::connection().is_some())
            {
                self.service_covered_phone(ctx, Some(frame));
            }
            self.schedule_wayland_phone(frame);
        }
        if self.poll_native_agent_runtime(ctx, frame) {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
    }

    fn logic_only(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.logic(ctx, frame);
        if ctx.viewport_id() != egui::ViewportId::ROOT {
            return;
        }
        #[cfg(target_os = "linux")]
        self.organism.eva.clear_wayland_owner();
        self.kitty_keyboard.clear();
        self.codex_file = Default::default();
        // No UI pass runs: never replay the last frame's keyboard/IME events,
        // resize the PTY, publish a fake presentation, or touch observer input.
        if SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
            if self.organism.eva.can_close_now() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.request_repaint();
            }
            return;
        }
        self.background_logic(ctx, frame);
        for session in self.session_manager.sessions() {
            session.terminal.lock().set_host_window_focused(false);
        }
        let has_more = self.pump_unpainted_sessions(ctx);
        // PTY wakeups normally schedule us. A bounded timer also services silent
        // protocol timeouts and writer completion races without busy polling.
        if has_more {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn ui(&mut self, root_ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        if root_ui.ctx().viewport_id() != egui::ViewportId::ROOT {
            return;
        }
        #[cfg(target_os = "linux")]
        self.organism.eva.observe_native_x11_mapping(frame);
        let mut frame_keyboard = std::mem::take(&mut self.frame_keyboard);
        // eframe 0.35 起将原来的 App::update 拆成了 `logic` 和 `ui` 两段:
        // 这里把整个 update 的逻辑迁到 ui 中。许多下游代码(viewport 命令、输入查询、重绘请求)
        // 仍需要 &Context,从 root_ui 上 clone 一份(Arc 引用计数,几乎零成本)即可,
        // 与 root_ui 的可变借用互不冲突。
        let ctx_owned = root_ui.ctx().clone();
        let ctx = &ctx_owned;
        if self.terminal_font_pixels_per_point != ctx.pixels_per_point() {
            // Grid allocation uses logical cell metrics. Match the GPU atlas
            // to this frame's output before measuring cells or resizing PTYs.
            self.apply_font_size_change(ctx);
        }
        self.organism.eva.begin_trace_draw();
        let mut workspace_drawn = false;
        (|| {
            // Capture before any command, panel, dialog, or pane interaction in
            // this frame. SSH follow is drained only after rendering, so a first
            // observation must still yield to an explicit Files intent that ran
            // earlier in the same frame.
            self.sync_desktop_sessions(ctx);
            let frame_start_files_user_intent = self.sidebar.files_user_intent_generation();
            self.flush_vim9_tab_closes(ctx);

            // 检查是否收到退出信号（SIGINT/SIGTERM）
            if SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
                crate::debug_log!("[SIGNAL] Shutdown requested, exiting gracefully");
                if self.organism.eva.can_close_now() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    ctx.request_repaint();
                }
                return;
            }

            self.debug_panel.record_frame();
            // Terminals answer OSC 10/11/12/4 and DSR 996 from the theme colours;
            // a no-op unless the theme changed or a session has not seen it yet.
            self.session_manager.set_terminal_default_colors(
                session_manager::terminal_default_colors(&self.current_theme),
            );
            self.poll_task_creation(ctx);
            self.catch_up_native_agent_after_focus(ctx);
            self.poll_native_agent_runtime(ctx, frame);
            self.poll_session_export(ctx);
            self.poll_workflow_library(ctx);
            self.poll_history_library(ctx);

            // A stateful mouse edge admitted in an earlier frame is older than
            // every keyboard/IME event arriving now. Retry it before any session
            // gets a chance to flush user input. If capacity is still unavailable,
            // keep accepting bytes only into that session's bounded retry buffer
            // and hold a one-frame admission barrier for the captured writer.
            let mut retire_mouse_capture = false;
            let mut prior_mouse_write_error = None;
            let protocol_input_barriers = self.osc_paste_input_barriers.clone();
            let prior_mouse_control_result = self
                .terminal_mouse_capture
                .as_mut()
                .filter(|capture| capture.reported_to_app && !capture.pending_controls.is_empty())
                .map(|capture| flush_mouse_controls(capture, &protocol_input_barriers));
            if let Some(Err(error)) = prior_mouse_control_result {
                retire_mouse_capture = !error.is_backpressure();
                prior_mouse_write_error = Some(error);
            }
            if self
                .terminal_mouse_capture
                .as_ref()
                .is_some_and(mouse_capture_is_complete)
            {
                retire_mouse_capture = true;
            }
            if retire_mouse_capture {
                self.terminal_mouse_capture = None;
                self.last_terminal_mouse_motion = None;
            }
            let mouse_input_barrier_session_id = self
                .terminal_mouse_capture
                .as_ref()
                .filter(|capture| capture.reported_to_app && !capture.pending_controls.is_empty())
                .map(|capture| capture.session_id.clone());
            if let Some(error) = prior_mouse_write_error {
                self.set_status_for(
                    format!("Mouse report failed: {error}"),
                    Duration::from_secs(3),
                );
                if error.is_backpressure() {
                    ctx.request_repaint_after(Duration::from_millis(10));
                }
            }

            // Render-time click navigation is tagged with its originating
            // terminal and staged now, before this frame's IME, Ctrl commands, or
            // keyboard bytes. A modal that already owned input when the frame
            // began discards the stale navigation instead.
            let initially_blocked =
                self.terminal_input_blocked(ctx) || self.active_terminal_is_read_only();
            let (has_cursor_move_input, cursor_move_retry_overflow) =
                self.stage_prior_cursor_moves(initially_blocked);

            // Keep every PTY moving, not just the focused tab. All visible panes
            // receive priority, while hidden tabs rotate fairly. Background
            // parsing consumes at most half of the global adaptive byte budget;
            // whatever it does not use remains available to the active session.
            let visible_sessions = self.layout().visible_session_indices();
            let background_budget = if self.session_manager.len() > 1 {
                self.adaptive_frame_budget / 2
            } else {
                0
            };
            let background_parse_started = std::time::Instant::now();
            let window_focused = ctx.input(|input| input.viewport().focused.unwrap_or(true));
            self.sync_terminal_focus(ctx, window_focused);
            #[cfg(target_os = "linux")]
            self.poll_ssh_image(ctx, window_focused && !initially_blocked);
            let mut background_pump = self.session_manager.pump_session_events(
                background_budget,
                mouse_input_barrier_session_id.as_deref(),
                &self.osc_paste_input_barriers,
                SessionPumpScope::Inactive {
                    visible_session_indices: &visible_sessions,
                    window_focused,
                },
            );
            let mut terminal_parse_time = background_parse_started.elapsed();
            if self.dispatch_runtime_effects(
                ctx,
                &mut background_pump,
                &visible_sessions,
                window_focused,
                false,
            ) {
                return;
            }
            let background_processed_bytes = background_pump.bytes_processed;
            let background_has_more = background_pump.has_more;

            // Collect events once per frame to avoid multiple clones
            self.frame_events.clear();
            ctx.input(|i| self.frame_events.extend(i.events.iter().cloned()));
            let eva_owns_keyboard = self.eva_card_owns_terminal_input(ctx);
            let palette_owns_keyboard = self.command_palette.is_open;
            if self.organism.eva.route_card_shortcut(
                ctx,
                &mut self.frame_events,
                eva_owns_keyboard,
                palette_owns_keyboard,
            ) {
                self.return_focus_to_terminal(ctx);
            }
            if palette_owns_keyboard {
                let before = self.frame_events.len();
                if self
                    .command_palette
                    .guard_ime_confirmation(&mut self.frame_events)
                {
                    self.native_enter_ownership.claim_pressed();
                }
                if self.frame_events.len() != before {
                    ctx.input_mut(|input| input.events.clone_from(&self.frame_events));
                }
            }
            self.discard_stale_frame_ime();
            if self.advance_vim9_deferred_input(ctx) {
                // Replayed input belongs to a different native batch.
                frame_keyboard = Default::default();
                self.kitty_keyboard.clear();
            }
            app::input::guard_prompt_fill_enter(
                ctx,
                &mut self.prompt_fill_enter_down,
                &mut self.prompt_fill_enter_latch,
                &mut self.frame_events,
            );

            let mut ui_input_blocked = self.terminal_input_blocked(ctx);
            self.claim_files_tree_keys(ctx, ui_input_blocked);
            let terminal_input_blocked_at_frame_start =
                ui_input_blocked || self.active_terminal_is_read_only();
            let mut terminal_input_blocked = terminal_input_blocked_at_frame_start;
            let has_preedit = if terminal_input_blocked {
                // UI text fields and modal dialogs own IME/keyboard input while open.
                // In particular, an IME commit must never be mirrored into the PTY.
                self.session_manager
                    .get_active_session_mut()
                    .terminal
                    .lock()
                    .clear_preedit();
                false
            } else {
                self.handle_ime_events()
            };

            // Step 2: 处理快捷键 - 使用可配置的快捷键系统。
            // 命令面板与帮助面板也通过 Command 派发，确保按键会被消费且
            // 帮助文案始终反映当前绑定。

            let agent_sessions_owned_input = self.handle_agent_sessions_input(ctx);
            let (palette_requested_close, palette_owned_input) = if agent_sessions_owned_input {
                (false, false)
            } else {
                self.handle_command_palette_input(ctx)
            };
            if palette_requested_close {
                return;
            }

            // Block-search picker keys (Enter/Escape/arrows), routed like the
            // palette's so the overlay owns the whole frame's keyboard input.
            let block_search_owned_input = !agent_sessions_owned_input
                && !palette_owned_input
                && self.handle_block_search_input();
            // 历史命令选择器同理：浮层打开期间拥有整帧键盘输入。
            let history_picker_owned_input = !agent_sessions_owned_input
                && !palette_owned_input
                && !block_search_owned_input
                && self.handle_history_picker_input(ctx);
            // 工作流选择器与参数对话框同理。
            let workflow_picker_owned_input = !agent_sessions_owned_input
                && !palette_owned_input
                && !block_search_owned_input
                && !history_picker_owned_input
                && self.handle_workflow_picker_input(ctx);
            let remote_picker_owned_input = !agent_sessions_owned_input
                && !palette_owned_input
                && !block_search_owned_input
                && !history_picker_owned_input
                && !workflow_picker_owned_input
                && self.handle_remote_picker_input();
            let vim9_dialog_owned_input = !agent_sessions_owned_input
                && !palette_owned_input
                && !block_search_owned_input
                && !history_picker_owned_input
                && !workflow_picker_owned_input
                && !remote_picker_owned_input
                && self.handle_vim9_dialog_input(ctx);
            let overlay_owned_input = agent_sessions_owned_input
                || palette_owned_input
                || block_search_owned_input
                || history_picker_owned_input
                || workflow_picker_owned_input
                || remote_picker_owned_input
                || vim9_dialog_owned_input;

            if !frame_keyboard.is_empty() && self.block_chrome_owns_keyboard(ctx) {
                frame_keyboard = Default::default();
                self.kitty_keyboard.clear();
            }
            // An Escape can close the preview while this batch still contains a
            // pointer edge that was over the drawer at the start of the frame.
            let inspector_owned_pointer_at_frame_start =
                self.reference_inspector_drawer_owns_pointer(ctx);
            let mut deferred_pastes = app::input::DeferredPastes::default();
            let (
                keybinding_requested_close,
                selection_postdates_terminal_input,
                accepted_ime_input,
            ) = self.handle_keybindings(
                ctx,
                ui_input_blocked || overlay_owned_input,
                terminal_input_blocked || overlay_owned_input,
                overlay_owned_input,
                &mut frame_keyboard,
                &mut deferred_pastes,
            );
            if keybinding_requested_close {
                return;
            }

            // A command handled above may have opened or closed a modal. Re-evaluate
            // newly opened surfaces, but never release a frame that a UI surface
            // owned at its start: later events in the same OS batch must not escape
            // into the PTY after the modal-closing shortcut.
            ui_input_blocked = app::input::terminal_input_blocked_after_commands(
                ui_input_blocked,
                overlay_owned_input,
                self.terminal_input_blocked(ctx),
            );
            terminal_input_blocked = app::input::terminal_input_blocked_after_commands(
                terminal_input_blocked_at_frame_start,
                overlay_owned_input,
                self.terminal_input_blocked(ctx) || self.active_terminal_is_read_only(),
            );
            if terminal_input_blocked {
                let mut terminal = self
                    .session_manager
                    .get_active_session_mut()
                    .terminal
                    .lock();
                app::input::clear_terminal_preedit_for_ui_owner(&mut terminal, true);
            }

            let sidebar_resize_pointer_claimed = self.handle_reference_sidebar_resize(
                ctx,
                !ui_input_blocked
                    && !egui::Popup::is_any_open(ctx)
                    && self.dragging_tab_session_id.is_none()
                    && self.pane_drag.is_none(),
            );
            // The compact inspector overlays live cells without resizing the PTY.
            let inspector_drawer_owns_pointer = inspector_owned_pointer_at_frame_start
                || self.reference_inspector_drawer_owns_pointer(ctx);
            let terminal_mouse_press = ctx.input(|input| {
                [0, 2, 1].into_iter().find_map(|button| {
                    app_mouse_button_edge(&input.events, button, true)
                        .map(|(position, modifiers)| (button, position, modifiers))
                })
            });

            // Route pointer input to the pane under the pointer before taking the
            // active-session borrow below. The renderer used to switch focus only
            // at the end of the frame, which sent a click (and mouse protocol
            // coordinates) to the previously focused PTY.
            let pointer_targets_terminal = !ui_input_blocked
                && !sidebar_resize_pointer_claimed
                && !inspector_drawer_owns_pointer
                && deferred_pastes.session_id.is_none()
                && !app::input::semantic_paste_precedes_mouse_input(&self.frame_events)
                && (terminal_mouse_press.is_some()
                    || ctx.input(|input| {
                        input
                            .events
                            .iter()
                            .any(|event| matches!(event, egui::Event::MouseWheel { .. }))
                    }));
            let session_before_pointer_focus = self.session_manager.active_index();
            if pointer_targets_terminal && self.layout().panes().len() > 1 {
                let pane_focused = if let Some((_, pos, _)) = terminal_mouse_press {
                    self.layout().divider_at(pos).is_none()
                        && self.layout_mut().focus_pane_at(pos).is_some()
                } else {
                    ctx.input(|input| input.pointer.interact_pos().or(input.pointer.hover_pos()))
                        .and_then(|pos| self.split_terminal_wheel_pane_at(pos))
                        .is_some_and(|index| self.layout_mut().focus_session(index))
                };
                if pane_focused {
                    self.sync_active_session_to_focused_pane();
                }
            }

            let native_vim9_pointer_claimed = self.handle_vim9_input(
                ctx,
                !ui_input_blocked
                    && !terminal_input_blocked
                    && !sidebar_resize_pointer_claimed
                    && !inspector_drawer_owns_pointer,
            );
            self.prepare_organism(ctx);
            let active_session_idx = self.session_manager.active_index();
            let active_pane_renderer_idx = (self.layout().panes().len() > 1).then(|| {
                self.layout()
                    .panes()
                    .iter()
                    .position(|pane| pane.id == self.layout().focused_pane_id)
            });
            let active_pane_renderer_idx = active_pane_renderer_idx.flatten();
            // A native Vim gesture suppresses the terminal's mouse handler.
            // The resulting hover-only egui widget loses its keyboard lock.
            // Reclaim it on the next interactive paint, before repeated Tab
            // presses can walk the sidebar while browsing completion items.
            if native_vim9_pointer_claimed && pointer_targets_terminal {
                if let Some(index) = active_pane_renderer_idx {
                    if let Some(renderer) = self.pane_renderers.get_mut(index) {
                        renderer.request_keyboard_focus();
                    }
                } else {
                    self.renderer.request_keyboard_focus();
                }
                ctx.request_repaint();
            }
            let active_terminal_content_rect = if let Some(index) = active_pane_renderer_idx {
                self.pane_renderers
                    .get(index)
                    .and_then(|renderer| renderer.last_content_rect)
            } else {
                self.renderer.last_content_rect
            };
            let pointer_over_active_terminal = ctx
                .input(|input| input.pointer.interact_pos().or(input.pointer.hover_pos()))
                .zip(active_terminal_content_rect)
                .is_some_and(|(pointer, rect)| rect.contains(pointer));

            // 获取当前活跃会话（在所有快捷键处理完后）
            let session_count_before = self.session_manager.len();
            let mut shell_exited = false;
            let mut shell_exit_observed = false;
            let mut shell_exit_code = None;
            let mut retain_exited_terminal = false;
            // A shell that dies before it could ever have shown a prompt is a
            // startup failure, not the user leaving. Closing the window on it
            // makes ember look like it "exits as soon as it runs", hiding the
            // real cause (bad `shell =` config, unusable cwd, wrong binary).
            let mut shell_startup_failed = false;

            // Step 2.5: 搜索面板事件处理
            self.deferred_find.clear();
            if self.pending_paste_confirm.is_none() && !self.search_replace_panel.is_open {
                self.handle_search_panel_input(ctx);
            }

            if let Some(Err(error)) = self
                .session_manager
                .flush_protocol_responses(active_session_idx)
            {
                if !error.is_backpressure() {
                    log::warn!("active protocol response queue stopped: {error}");
                }
            }
            let active_protocol_responses = self
                .session_manager
                .protocol_response_sender(active_session_idx)
                .expect("active session has an aligned protocol response queue");

            self.discard_stale_frame_ime();

            // Snapshot active session index before mutably borrowing session_manager;
            // we use it to tag pending-paste confirmations so they only deliver to
            // the same tab if the user hasn't switched away.
            // A dismissed modal can still own this input batch. Reacquire focus
            // at the final reconciliation, after its keys have been consumed.
            let active_terminal_focus_allowed =
                self.sync_terminal_focus(ctx, window_focused && !terminal_input_blocked);
            let session = self.session_manager.get_active_session_mut();
            let active_session_id = session.metadata.session_id.clone();
            // The prefix belongs to the same pane as its deferred host paste.
            // A focus change must not send either part to a different split.
            if let Some(origin) = &deferred_pastes.session_id {
                terminal_input_blocked |= !window_focused || origin != &active_session_id;
            }
            let active_task_terminal = self
                .task_manager
                .task_and_role_for_terminal_session(&active_session_id)
                .map(|(task, role)| (task.provider.display_name(), role));

            // Step 3: semantic application paste events. Host copy/paste keyboard
            // shortcuts are dispatched above through configurable commands.
            let events_copy =
                app::input::routed_terminal_events(&self.frame_events, terminal_input_blocked);
            let mut consumed_keys = std::collections::HashSet::new();

            let mut accepted_paste_input = false;
            let paste_confirmation_was_open = self.pending_paste_confirm.is_some();
            let mut semantic_paste_claims_rest = false;
            let mut rejected_mouse_prefix_allows_pointer = false;
            let saw_semantic_paste = events_copy
                .iter()
                .find_map(|event| match event {
                    egui::Event::Paste(content) => Some(content),
                    _ => None,
                })
                .inspect(|_content| {
                    crate::debug_log!(
                        "[EVENT] detected Paste event: {:?}",
                        if _content.is_empty() {
                            "empty"
                        } else {
                            "has content"
                        }
                    );
                })
                .is_some();

            if saw_semantic_paste {
                crate::debug_log!("[PASTE] ===== Semantic Paste triggered =====");
                if app::input::semantic_paste_has_mouse_prefix(&events_copy) {
                    // Pointer input is dispatched later in the frame and cannot be
                    // staged ahead of an asynchronous OSC 5522 notification. Keep
                    // that older pointer input intact and reject this Paste. The
                    // Paste and its keyboard/IME suffix remain claimed so retrying
                    // cannot accidentally duplicate or submit them.
                    semantic_paste_claims_rest = true;
                    rejected_mouse_prefix_allows_pointer = true;
                    self.status_message =
                        "Earlier mouse input is still in this frame; retry paste".to_string();
                    self.status_expires_at =
                        Some(std::time::Instant::now() + Duration::from_secs(3));
                    consumed_keys.insert("PasteEvent".to_string());
                } else {
                    let paste_events_enabled = {
                        let terminal = session.terminal.lock();
                        let paste_events_enabled = terminal.is_paste_events_enabled();
                        crate::debug_log!(
                            "[PASTE] terminal paste_events_enabled (mode 5522): {}",
                            paste_events_enabled
                        );
                        paste_events_enabled
                    };

                    if paste_events_enabled && self.clipboard.is_some() {
                        // An asynchronous paste notification may only establish its
                        // protocol barrier at a clean FIFO boundary. Otherwise an
                        // older Text/IME/key prefix (or pending input from a prior
                        // frame) would be forced behind the notification.
                        semantic_paste_claims_rest = true;
                        let route_blocked = crate::session_manager::user_input_flush_block(
                            &session.metadata.session_id,
                            mouse_input_barrier_session_id.as_deref(),
                            &self.osc_paste_input_barriers,
                            &active_protocol_responses,
                        )
                        .is_some();
                        let clean_route = app::input::osc_paste_route_is_clean(
                            !session.pending_input.is_empty(),
                            route_blocked,
                            &events_copy,
                        );
                        // MIME discovery is host clipboard I/O and build_paste_event
                        // replaces the terminal's single-use grant. Serialize it with
                        // OSC reads so concurrent Paste events cannot race tokens or
                        // create an unbounded helper/thread population.
                        if !clean_route {
                            self.status_message =
                            "The terminal still has earlier input; retry paste after it is delivered".to_string();
                            self.status_expires_at =
                                Some(std::time::Instant::now() + Duration::from_secs(3));
                        } else if self
                            .clipboard_request_in_flight
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            crate::debug_log!(
                                "[PASTE] app supports paste events, building paste event"
                            );
                            let terminal = Arc::clone(&session.terminal);
                            let response_tx = active_protocol_responses.clone();
                            let in_flight = Arc::clone(&self.clipboard_request_in_flight);
                            let paste_input_barrier = self
                                .osc_paste_input_barriers
                                .acquire(active_session_id.clone());
                            let spawn_result = std::thread::Builder::new()
                                .name("paste-event-sender".to_string())
                                .spawn(move || {
                                    let _guard = ClipboardRequestGuard(in_flight);
                                    // Release only after enqueue_blocking returns. Until
                                    // then this stable session's pending_input cannot
                                    // overtake the asynchronous paste notification.
                                    let _paste_input_barrier = paste_input_barrier;
                                    let mime_types = ClipboardManager::new()
                                        .and_then(|clipboard| clipboard.available_mime_types())
                                        .unwrap_or_default();
                                    crate::debug_log!(
                                        "[PASTE] available MIME types: {:?}",
                                        mime_types
                                    );
                                    let bytes = terminal.lock().build_paste_event(&mime_types);
                                    crate::debug_log!(
                                        "[OSC5522] sending unsolicited paste MIME list ({} bytes)",
                                        bytes.len()
                                    );
                                    if let Err(error) = response_tx.enqueue_blocking(bytes) {
                                        log::debug!(
                                            "OSC 5522 unsolicited paste event cancelled: {error}"
                                        );
                                    }
                                });
                            match spawn_result {
                                Ok(_) => {
                                    accepted_paste_input = true;
                                }
                                Err(error) => {
                                    self.clipboard_request_in_flight
                                        .store(false, Ordering::Release);
                                    log::warn!(
                                        "failed to spawn OSC 5522 paste event worker: {error}"
                                    );
                                    self.status_message =
                                        "Clipboard is busy; retry paste".to_string();
                                    self.status_expires_at =
                                        Some(std::time::Instant::now() + Duration::from_secs(3));
                                }
                            }
                        } else {
                            self.status_message =
                                "Clipboard is busy; retry paste shortly".to_string();
                            self.status_expires_at =
                                Some(std::time::Instant::now() + Duration::from_secs(3));
                        }
                        consumed_keys.insert("PasteEvent".to_string());
                    } else {
                        if self.clipboard.is_none() {
                            crate::debug_log!("[PASTE] clipboard not available");
                        } else {
                            crate::debug_log!("[PASTE] app does NOT support paste events");
                        }
                        // 应用不支持粘贴事件协议，需要特殊处理不同类型的内容
                        crate::debug_log!(
                            "[PASTE] fallback: app doesn't support paste events, handling content directly"
                        );
                        if let Some(clipboard) = &self.clipboard {
                            if let Ok(content) = clipboard.paste_contents() {
                                match content {
                                    ClipboardContent::Text(text) => {
                                        crate::debug_log!(
                                            "[PASTE] fallback: TEXT content ({} chars)",
                                            text.len()
                                        );
                                        match paste_text_into_session(
                                            session,
                                            text,
                                            self.config.paste_confirm,
                                            PasteOrigin::Clipboard,
                                            false,
                                            app::input::semantic_paste_direct_input_blocked(
                                                crate::session_manager::user_input_flush_block(
                                                    &session.metadata.session_id,
                                                    mouse_input_barrier_session_id.as_deref(),
                                                    &self.osc_paste_input_barriers,
                                                    &active_protocol_responses,
                                                )
                                                .is_some(),
                                                &events_copy,
                                            ),
                                            &mut self.pending_paste_confirm,
                                        ) {
                                            Ok(true) => {
                                                accepted_paste_input =
                                                    self.pending_paste_confirm.is_none();
                                                consumed_keys.insert("PasteEvent".to_string());
                                            }
                                            Ok(false) => {
                                                crate::debug_log!(
                                                    "[PASTE] fallback: text is empty"
                                                );
                                            }
                                            Err(error) => {
                                                self.status_message =
                                                    format!("Paste failed: {error}");
                                                self.status_expires_at = Some(
                                                    std::time::Instant::now()
                                                        + Duration::from_secs(4),
                                                );
                                            }
                                        }
                                    }
                                    ClipboardContent::Binary(_bytes) => {
                                        crate::debug_log!(
                                            "[PASTE] fallback: BINARY content ({} bytes)",
                                            _bytes.len()
                                        );
                                        crate::debug_log!(
                                            "[PASTE] refusing to send {} binary bytes as PTY input; app did not negotiate OSC 5522",
                                            _bytes.len()
                                        );
                                        self.status_message =
                                        "Image paste requires the application to support OSC 5522"
                                            .to_string();
                                        self.status_expires_at = Some(
                                            std::time::Instant::now() + Duration::from_secs(4),
                                        );
                                        consumed_keys.insert("PasteEvent".to_string());
                                    }
                                }
                            } else {
                                crate::debug_log!(
                                    "[PASTE] fallback: failed to get clipboard content"
                                );
                            }
                        } else {
                            crate::debug_log!("[PASTE] fallback: clipboard not available");
                        }
                    }
                }
                crate::debug_log!("[PASTE] ===== Semantic Paste finished =====");
            }

            if !paste_confirmation_was_open && self.pending_paste_confirm.is_some() {
                // Confirmation owns every event after the Paste that opened it,
                // including Enter and IME lifecycle/commit events.
                semantic_paste_claims_rest = true;
            }
            let semantic_paste_blocks_pointer = deferred_pastes.session_id.is_some()
                || accepted_paste_input
                || (!paste_confirmation_was_open && self.pending_paste_confirm.is_some());
            let mut terminal_keyboard_events =
                app::input::terminal_events_before_semantic_paste_claim(
                    &events_copy,
                    semantic_paste_claims_rest,
                );
            if semantic_paste_claims_rest {
                terminal_input_blocked = true;
                app::input::clear_terminal_preedit_for_ui_owner(&mut session.terminal.lock(), true);
            }
            let mut terminal_pointer_input_blocked =
                app::input::semantic_paste_pointer_input_blocked(
                    terminal_input_blocked,
                    rejected_mouse_prefix_allows_pointer,
                    semantic_paste_blocks_pointer,
                );
            terminal_pointer_input_blocked |=
                crate::codex_gui::owns_pointer(ctx, &session.metadata.session_id);
            // An exited task terminal is read-only at the PTY boundary, but its
            // local buffer must remain selectable and scrollable for review.
            terminal_pointer_input_blocked = app::input::retained_terminal_pointer_input_blocked(
                terminal_pointer_input_blocked,
                session.purpose == crate::session::SessionPurpose::RetainedCommand,
                ui_input_blocked,
                semantic_paste_blocks_pointer,
            );

            terminal_pointer_input_blocked |= native_vim9_pointer_claimed
                || sidebar_resize_pointer_claimed
                || inspector_drawer_owns_pointer;
            // An admitted organism control is GUI chrome, so its pointer gesture
            // must not become terminal selection/input or trigger typing retreat.
            let organism_pointer_claimed = !terminal_pointer_input_blocked
                && self
                    .organism
                    .native_control_owns_pointer(ctx, &active_session_id);
            terminal_pointer_input_blocked |= organism_pointer_claimed;
            let frame_selection_input_blocked = terminal_pointer_input_blocked;

            // Claim just the focused sidebar action. Keep its reversible path
            // request outside both the keyboard retry queue and mouse reports.
            let codex_gesture = if active_terminal_focus_allowed
                && !terminal_input_blocked
                && !has_preedit
                && !accepted_ime_input
                && !has_cursor_move_input
                && !saw_semantic_paste
                && deferred_pastes.session_id.is_none()
                && (self.terminal_mouse_capture.is_none() || self.codex_file.tracking())
                && mouse_input_barrier_session_id.is_none()
            {
                let renderer = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer);
                app::codex_file::route(
                    &mut self.codex_file,
                    &terminal_keyboard_events,
                    (!terminal_pointer_input_blocked).then_some(renderer),
                    session,
                    &self.osc_paste_input_barriers,
                    &active_protocol_responses,
                )
            } else {
                self.codex_file = Default::default();
                None
            };
            if matches!(
                codex_gesture,
                Some(app::codex_file::Gesture::Key(_) | app::codex_file::Gesture::Held)
            ) {
                // Only a fully matched batch is claimed. Leave unrelated
                // held Kitty keys intact and withhold the paired text too.
                frame_keyboard = Default::default();
                terminal_keyboard_events.clear();
            }

            // Step 4: 处理普通键盘输入
            // 当搜索面板或配置面板打开时，不处理普通键盘输入（面板会处理输入）
            // 复用缓冲区减少内存分配
            self.keyboard_input_buffer.clear();
            let mut held_keys = ui::HeldKittyKeys::default();
            let mut native_keys = Default::default();
            let mut key_flags = 0;
            let mut paste_events = Vec::new();
            if !terminal_input_blocked || semantic_paste_claims_rest {
                app::input::guard_terminal_tab(ctx, &terminal_keyboard_events);
                let (
                    (keyboard_enhancement_flags, keyboard_generation),
                    report_all_keys_mode,
                    xterm_modify_other_keys,
                    xterm_format_other_keys,
                    application_cursor_keys,
                    application_keypad,
                    backarrow_mode,
                    alt_screen,
                    meta_sends_escape,
                ) = {
                    let terminal = session.terminal.lock();
                    (
                        terminal.keyboard_report_state(),
                        terminal.is_report_all_keys_enabled(),
                        terminal.xterm_modify_other_keys(),
                        terminal.xterm_format_other_keys(),
                        terminal.is_application_cursor_keys(),
                        terminal.is_application_keypad(),
                        terminal.backarrow_mode(),
                        terminal.is_alt_buffer_active(),
                        terminal.is_meta_sends_escape(),
                    )
                };
                // 转换 consumed_keys 为需要的格式（HashSet<&str>）
                let consumed_keys_refs: std::collections::HashSet<&str> =
                    consumed_keys.iter().map(|s| s.as_str()).collect();
                let input_renderer = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer);
                key_flags = keyboard_enhancement_flags;
                native_keys = if has_preedit {
                    Default::default()
                } else {
                    frame_keyboard.route(
                        &terminal_keyboard_events,
                        application_keypad,
                        keyboard_enhancement_flags,
                    )
                };
                held_keys = self.kitty_keyboard.begin_batch(
                    &active_session_id,
                    keyboard_enhancement_flags,
                    keyboard_generation,
                    window_focused && !has_preedit,
                );
                input_renderer.encode_native_keyboard_input(
                    &native_keys,
                    &mut held_keys,
                    &mut self.keyboard_input_buffer,
                    &consumed_keys_refs,
                    has_preedit,
                    keyboard_enhancement_flags,
                    report_all_keys_mode,
                    xterm_modify_other_keys,
                    xterm_format_other_keys,
                    application_cursor_keys,
                    backarrow_mode,
                    alt_screen,
                    meta_sends_escape,
                    meta_sends_escape && ctx.input(|input| input.modifiers.alt),
                    |event, offset, held| deferred_pastes.mark(event, offset, held),
                    &terminal_keyboard_events,
                );
            } else {
                self.kitty_keyboard.clear();
            }

            // Disarm on every ineligible frame, not only while keyboard input is
            // enabled. Pointer/modifier/UI gaps must not lend a fraction to later input.
            let wheel_renderer = active_pane_renderer_idx
                .and_then(|index| self.pane_renderers.get(index))
                .unwrap_or(&self.renderer);
            let line_height = wheel_renderer.line_height.max(1.0);
            let wheel_ui_allowed = !terminal_input_blocked && !terminal_pointer_input_blocked;
            let wheel_snapshot = if wheel_ui_allowed {
                let terminal = session.terminal.lock();
                let eligible = should_send_alternate_scroll(
                    terminal.is_alt_buffer_active(),
                    terminal.is_alternate_scroll(),
                    terminal.is_mouse_enabled(),
                    false,
                    true,
                ) && session.purpose
                    != crate::session::SessionPurpose::RetainedCommand;
                eligible
                    .then(|| {
                        terminal.alternate_scroll_generation().map(|generation| {
                            (
                                generation,
                                terminal.get_dimensions().1,
                                terminal.keyboard_enhancement_flags(),
                                terminal.is_report_all_keys_enabled(),
                                terminal.is_application_cursor_keys(),
                            )
                        })
                    })
                    .flatten()
            } else {
                None
            };
            let route = wheel_snapshot.map(|(generation, ..)| {
                (
                    active_session_id.as_str(),
                    generation,
                    line_height.to_bits(),
                )
            });
            let mouse_rows = wheel_snapshot.map_or(1, |(_, rows, ..)| rows);
            let frame_override = ctx.input(|i| i.modifiers.shift || i.modifiers.ctrl);
            let steps = self.alternate_scroll_wheel.collect_frame(
                route,
                active_terminal_content_rect,
                pointer_over_active_terminal,
                frame_override,
                |acc, steps, unit, delta| match unit {
                    egui::MouseWheelUnit::Line => {
                        bounded_line_wheel_accumulate(acc, steps, delta.y)
                    }
                    egui::MouseWheelUnit::Point => {
                        bounded_point_wheel_accumulate(acc, steps, delta.y, line_height)
                    }
                    egui::MouseWheelUnit::Page => {
                        acc.reset();
                        bounded_wheel_step_accumulate(steps, delta.y, mouse_rows.max(1))
                    }
                },
            );
            let alternate_scroll_owns_wheel =
                steps != 0 || (route.is_some() && pointer_over_active_terminal && !frame_override);
            if steps != 0 {
                // Revalidate only when a whole pulse exists. Idle frames do not
                // allocate arrow sequences or borrow an encoder unnecessarily.
                if let Some((generation, _, flags, report_all, app_cursor)) = wheel_snapshot {
                    if session.terminal.lock().alternate_scroll_generation() == Some(generation) {
                        if let Some(bytes) = crate::ui::alternate_scroll_arrow_bytes(
                            steps > 0,
                            flags,
                            report_all,
                            app_cursor,
                        ) {
                            self.keyboard_input_buffer.extend(
                                bytes.repeat(
                                    steps
                                        .unsigned_abs()
                                        .min(MAX_MOUSE_WHEEL_REPORTS_PER_FRAME as usize),
                                ),
                            );
                        }
                    } else {
                        self.alternate_scroll_wheel.sync(None);
                    }
                }
            }

            let has_keyboard_input = !self.keyboard_input_buffer.is_empty();
            let retrying_input = !session.pending_input.is_empty();

            // The retry buffer is per-session and sent as one FIFO message. Do not
            // split arbitrary bytes into frame-sized chunks: terminal replies could
            // otherwise interleave inside a UTF-8/key escape/paste sequence.
            let mut terminal_write_error = None;
            let mut input_retry_overflow = cursor_move_retry_overflow;
            let mut keyboard_input_accepted = false;
            // Flush each complete keyboard prefix before its explicit host
            // paste. Never put pre-framed clipboard bytes in the retry FIFO.
            let mut start = 0;
            let mut withheld_suffix = false;
            let all_pastes_marked = deferred_pastes.all_marked();
            for boundary in deferred_pastes
                .boundaries
                .into_iter()
                .map(Some)
                .chain([None])
            {
                let end = boundary
                    .as_ref()
                    .map_or(self.keyboard_input_buffer.len(), |paste| paste.offset);
                if start < end {
                    let queued = session.queue_input(&self.keyboard_input_buffer[start..end]);
                    keyboard_input_accepted |= queued;
                    input_retry_overflow |= !queued;
                }
                let user_input_flush_blocked = crate::session_manager::user_input_flush_block(
                    &session.metadata.session_id,
                    mouse_input_barrier_session_id.as_deref(),
                    &self.osc_paste_input_barriers,
                    &active_protocol_responses,
                )
                .is_some();
                #[cfg(target_os = "linux")]
                if self.ssh_image.is_some() {
                    ctx.request_repaint_after(Duration::from_millis(30));
                }
                if !user_input_flush_blocked && !session.pending_input.is_empty() {
                    session.scroll_after_input();
                    match session.shell.write(&session.pending_input) {
                        Ok(()) => session.pending_input.clear(),
                        Err(error) => {
                            if !error.is_backpressure() {
                                session.pending_input.clear();
                            }
                            terminal_write_error = Some(error);
                        }
                    }
                }
                let Some(paste) = boundary else {
                    break;
                };
                paste_events.push(paste.event);
                withheld_suffix = true;
                if input_retry_overflow
                    || terminal_write_error
                        .as_ref()
                        .is_some_and(|error| !error.is_backpressure())
                    || self.pending_paste_confirm.is_some()
                {
                    break;
                }
                let result = paste.clipboard.and_then(|content| {
                    paste_clipboard_into_session(
                        session,
                        content,
                        self.config.paste_confirm,
                        user_input_flush_blocked,
                        &mut self.pending_paste_confirm,
                        #[cfg(target_os = "linux")]
                        &mut self.ssh_image,
                        #[cfg(target_os = "linux")]
                        &self.osc_paste_input_barriers,
                    )
                    .map_err(|error| format!("Paste failed: {error}"))
                });
                match result {
                    Ok(true) if self.pending_paste_confirm.is_none() => {
                        accepted_paste_input = true;
                        withheld_suffix = false;
                        start = end;
                    }
                    Ok(true) => break,
                    result => {
                        // A failed read must not discard ownership of keys in
                        // the accepted prefix or admit keys from its suffix.
                        held_keys = paste.held;
                        if self.pending_paste_confirm.is_none() {
                            self.paste_key_state.rejected_paste(
                                &active_session_id,
                                &terminal_keyboard_events[paste.event + 1..],
                                std::time::Instant::now(),
                            );
                        }
                        let releases =
                            held_keys.release_after_paste(&native_keys, paste.event, key_flags);
                        if !releases.is_empty() && !session.queue_input(&releases) {
                            input_retry_overflow = true;
                        }
                        self.status_message = result
                            .err()
                            .unwrap_or_else(|| "Clipboard contains no text".into());
                        self.status_expires_at =
                            Some(std::time::Instant::now() + Duration::from_secs(4));
                        break;
                    }
                }
            }
            if all_pastes_marked
                && accepted_paste_input
                && !withheld_suffix
                && !input_retry_overflow
                && !terminal_input_blocked
                && terminal_write_error
                    .as_ref()
                    .is_none_or(|error| error.is_backpressure())
                && deferred_pastes.session_id.as_deref() == Some(active_session_id.as_str())
            {
                if let Some((command, following)) = deferred_pastes.editor_action {
                    if let Some(editor) = self.vim9_editors.get_mut(&active_session_id) {
                        editor.defer_vim9_action(ctx, command, following);
                    }
                }
            }
            if withheld_suffix {
                terminal_input_blocked = true;
                terminal_pointer_input_blocked = true;
            }
            let accepted_terminal_input =
                keyboard_input_accepted || accepted_ime_input || accepted_paste_input;
            if (!withheld_suffix || self.pending_paste_confirm.is_none())
                && !input_retry_overflow
                && (!has_keyboard_input || keyboard_input_accepted || withheld_suffix)
                && terminal_write_error
                    .as_ref()
                    .is_none_or(|error| error.is_backpressure())
            {
                self.kitty_keyboard.admit_batch(held_keys);
            } else {
                self.kitty_keyboard.clear();
            }
            if accepted_terminal_input || has_cursor_move_input {
                self.organism.accepted_input(&active_session_id);
            }

            // 本帧真正接受的终端输入（键盘、IME 或 paste）都遵循同一时序：
            // 只有输入之后又显式建立的新选区才能保留。Retry-buffer cap 拒绝
            // 是全-or-nothing，不得因为仅生成了 bytes 就误清 selection。
            if app::input::accepted_terminal_input_clears_block_selection(
                accepted_terminal_input,
                selection_postdates_terminal_input,
            ) {
                app::commands::clear_block_selection_state(
                    &mut self.block_selection,
                    &mut self.command_sidebar.selected,
                );
            }

            // 有输入活动时更新最后活动时间
            if accepted_terminal_input || has_cursor_move_input {
                self.last_activity_time = std::time::Instant::now();
            }
            // Only a fully submitted interactive key may ask for an extra
            // pass. A paste, IME commit, deferred suffix or retry must retain
            // its normal admission order.
            let submitted_key = keyboard_input_accepted
                && !accepted_ime_input
                && !accepted_paste_input
                && !input_retry_overflow
                && !withheld_suffix
                && terminal_write_error.is_none()
                && session.pending_input.is_empty()
                && !active_protocol_responses.has_pending();
            if let Some(error) = terminal_write_error {
                if error.is_backpressure() {
                    self.status_message = "Terminal input is busy; retrying…".to_string();
                    ctx.request_repaint_after(Duration::from_millis(10));
                } else {
                    self.status_message = format!("Terminal input failed: {error}");
                }
                self.status_expires_at = Some(std::time::Instant::now() + Duration::from_secs(3));
            }
            if input_retry_overflow {
                self.status_message =
                    "Terminal input retry buffer is full; new input was not sent".to_string();
                self.status_expires_at = Some(std::time::Instant::now() + Duration::from_secs(4));
            }
            if !session.pending_input.is_empty() {
                ctx.request_repaint_after(Duration::from_millis(10));
            }

            // Ordinary keyboard input is handled by the post-paint check.
            if accepted_paste_input || accepted_ime_input || has_cursor_move_input {
                ctx.request_repaint();
            }

            // The shared output owner keeps any unparsed bytes with this PTY.
            // A paste confirmation opened during this batch also owns focus before
            // any following output can re-enable mode 1004.
            let (primary, cli_input) = {
                let mut terminal = session.terminal.lock();
                terminal.set_host_window_focused(
                    active_terminal_focus_allowed && !terminal_input_blocked,
                );
                let primary = !terminal.is_alt_buffer_active();
                let cli_input = submitted_key
                    && active_terminal_focus_allowed
                    && !terminal_input_blocked
                    && (!primary || terminal.inline_cli_scope_floor().is_some());
                (primary, cli_input)
            };
            let poll_at = std::time::Instant::now();
            let uninterrupted = !accepted_terminal_input
                && !has_cursor_move_input
                && !has_keyboard_input
                && session.pending_input.is_empty()
                && self.frame_events.is_empty();
            session.shell.begin_output_pass(
                poll_at,
                primary && uninterrupted,
                accepted_terminal_input,
            );
            // The plain-key burst is experimental. Leave the normal parser
            // budget intact on interactive frames unless explicitly enabled.
            static KEY_BURST: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
                std::env::var_os("EMBER_EXPERIMENTAL_KEY_BURST").as_deref()
                    == Some(std::ffi::OsStr::new("1"))
            });
            let primary_batch = *KEY_BURST
                && primary
                && active_terminal_focus_allowed
                && !terminal_input_blocked
                && !has_preedit
                && !has_cursor_move_input
                && !retrying_input
                && self.terminal_mouse_capture.is_none()
                && ctx.current_pass_index() == 0
                && (uninterrupted || (submitted_key && app::output_redraw::plain_input(ctx)));
            let nominal = self.adaptive_frame_budget;
            let active_output_budget = self
                .backlogged_frame
                .take()
                .filter(|_| (uninterrupted || primary_batch) && session.shell.has_pending_output())
                .map_or(nominal, |prior| {
                    prior.budget(nominal, poll_at, uninterrupted, primary_batch)
                })
                .saturating_sub(background_processed_bytes)
                .max(1);
            let progress = if session.purpose == crate::session::SessionPurpose::RetainedCommand {
                OutputProgress::default()
            } else {
                session.shell.poll_output(
                    active_output_budget,
                    || !active_protocol_responses.has_pending(),
                    |data, backlogged| {
                        let mut terminal = session.terminal.lock();
                        let active_parse_started = std::time::Instant::now();
                        terminal.process_output_buffer(data, |update| {
                            self.organism
                                .watch_parsed(&active_session_id, update, backlogged);
                        });
                        session
                            .terminal_presentation
                            .note_output(std::time::Instant::now());
                        terminal.check_sync_output_timeout();
                        terminal_parse_time += active_parse_started.elapsed();
                        let completed_outputs = terminal.take_completed_command_events();
                        self.organism.batch(
                            &active_session_id,
                            terminal.command_records(),
                            &completed_outputs,
                            terminal.is_alt_buffer_active(),
                            backlogged,
                        );
                        let rang_bell = terminal.take_pending_bell();
                        // 不再每帧清空 status_message:它由 set_status*/current_status_for_display
                        // 按时长自动过期,否则任何快速输出都会把瞬时反馈瞬间吞掉。
                        // 有输出时更新最后活动时间
                        self.last_activity_time = std::time::Instant::now();
                        drop(terminal);
                        if rang_bell {
                            if crate::session_manager::bell_sets_unseen(window_focused, true) {
                                session.metadata.unseen_output = true;
                            }
                            maybe_notify_bell(
                                window_focused,
                                &mut session.last_bell_toast,
                                &session.metadata.name,
                            );
                        }
                        for completed in completed_outputs {
                            self.agent_panel
                                .handle_completed(&session.metadata.session_id, &completed);
                            self.command_correction.handle_completed(
                                &self.config,
                                self.agent_panel.session_active(),
                                &session.metadata.session_id,
                                &completed,
                            );
                            self.git_strip_cache
                                .mark_command_finished(&session.metadata.session_id);
                            // The active pane is on screen, so its completion was
                            // watched whenever the window itself had focus.
                            maybe_notify_long_command(
                                &self.config,
                                &mut self.notification_window_started,
                                &mut self.notifications_in_window,
                                &completed,
                                window_focused,
                            );
                            record_command_history(&self.config, &completed);
                            if let Err(error) = execution_journal::submit(completed) {
                                log::warn!(
                                "jsh execution output journal queue rejected an event: {error:?}"
                            );
                            }
                        }
                    },
                )
            };
            let mut has_more_data = progress.has_more;
            let active_processed_bytes = progress.bytes_applied;
            self.backlogged_frame = app::rendering::BackloggedFrame::after_poll(
                poll_at,
                &progress,
                active_output_budget,
                terminal_parse_time,
                uninterrupted,
                primary_batch,
            );
            let trace_terminal_output = active_processed_bytes != 0
                && log::log_enabled!(target: "eva_terminal_latency", log::Level::Trace);
            if trace_terminal_output {
                log::trace!(
                    target: "eva_terminal_latency",
                    "poll pass={} key_burst={} uninterrupted={uninterrupted} primary_batch={primary_batch} key={submitted_key} nominal={nominal} grant={active_output_budget} background={background_processed_bytes} applied={active_processed_bytes} more={has_more_data} parse_ns={}",
                    ctx.cumulative_pass_nr(),
                    *KEY_BURST,
                    terminal_parse_time.as_nanos(),
                );
                eva_native_trace::trace_terminal_stage(
                    ctx.cumulative_pass_nr(),
                    "pty_output_applied",
                );
            }
            let mut output_followup_needed = progress.parked;
            if progress.parked {
                self.organism.watch_parked(&active_session_id);
            }
            match progress.notice {
                Some(OutputNotice::Exited {
                    code,
                    observed_at,
                    tail,
                }) => {
                    session.exit_tail = tail;
                    if let Some(editor) = self.vim9_editors.remove(&session.metadata.session_id) {
                        editor.session.revoke();
                    }
                    shell_exit_observed = true;
                    shell_exit_code = code;
                    retain_exited_terminal = active_task_terminal.is_some();
                    output_followup_needed |= code.is_some();
                    shell_exited = true;
                    if let Some(code) = code {
                        crate::debug_log!("[SHELL EXIT] shell exited with code: {}", code);
                        let uptime = session.shell.uptime_at(observed_at);
                        if active_task_terminal.is_some() {
                            // Task feedback is composed after applying the authoritative exit below.
                        } else if code != 0 && uptime < SHELL_STARTUP_GRACE {
                            shell_startup_failed = true;
                            self.status_message = format!(
                                "Shell failed to start (exit code {code}). Check the `shell` setting in the config panel."
                            );
                            self.status_expires_at = None;
                        } else {
                            self.status_message = format!("Shell exited with code: {code}");
                            self.status_expires_at = Some(Instant::now() + Duration::from_secs(6));
                        }
                    }
                }
                Some(OutputNotice::Error(error)) => {
                    self.status_message = format!("Error: {error}");
                    self.status_expires_at = Some(Instant::now() + Duration::from_secs(6));
                    output_followup_needed = true;
                }
                None => {}
            }

            let processed_bytes = background_processed_bytes.saturating_add(active_processed_bytes);
            let output_backlogged = background_has_more
                || has_more_data
                || processed_bytes >= self.adaptive_frame_budget.saturating_mul(3) / 4;
            if log::log_enabled!(target: "eva_workspace_latency", log::Level::Trace)
                && terminal_parse_time >= Duration::from_millis(8)
            {
                log::trace!(target: "eva_workspace_latency", "workspace stage=terminal_parse pass={} elapsed_ns={} processed_bytes={processed_bytes}",
                    ctx.cumulative_pass_nr(), terminal_parse_time.as_nanos());
            }
            self.adaptive_frame_budget = app::rendering::adapt_frame_budget(
                self.adaptive_frame_budget,
                processed_bytes,
                terminal_parse_time,
                output_backlogged,
            );

            // Step 7: 发送终端输出回 shell（DSR 响应等）
            let clipboard_destination;
            let clipboard_responses;
            {
                let mut terminal = session.terminal.lock();
                terminal.check_sync_output_timeout();
                if let Err(error) = active_protocol_responses.capture_terminal_output(&mut terminal)
                {
                    if error == ProtocolResponseQueueError::Full {
                        has_more_data = true;
                    } else {
                        log::warn!("terminal protocol response queue rejected output: {error}");
                    }
                }
                clipboard_destination = terminal.take_clipboard_reply_destination();
                clipboard_responses =
                    active_protocol_responses.with_reply_destination(clipboard_destination);
                let mut clipboard_requests = terminal.take_clipboard_read_requests();
                if clipboard_destination == crate::terminal::ReplyDestination::Unknown {
                    clipboard_requests.clear();
                }
                drop(terminal);
                if let Err(error) = active_protocol_responses.flush(&session.shell) {
                    if !error.is_backpressure() {
                        log::warn!("terminal protocol response queue stopped: {error}");
                    }
                }
                if self.config.osc52_clipboard_read {
                    service_osc5522_clipboard_requests(
                        self.clipboard.is_some(),
                        &self.osc52_read_allowed,
                        &self.clipboard_request_in_flight,
                        Arc::clone(&session.terminal),
                        clipboard_responses.clone(),
                        clipboard_requests,
                    );
                } else if !clipboard_requests.is_empty() {
                    for _ in &clipboard_requests {
                        enqueue_terminal_protocol_response(
                            &clipboard_responses,
                            &session.terminal,
                            osc_5522_packet("type=read:status=EPERM", None),
                            "OSC 5522 read-disabled response",
                        );
                    }
                }
            }

            // OSC 52 clipboard handling
            {
                let mut terminal = session.terminal.lock();
                if let Some(text) = terminal.take_osc52_clipboard_set() {
                    if self.config.osc52_clipboard_write {
                        enqueue_osc52_clipboard_write(
                            self.osc52_clipboard_write_tx.as_ref(),
                            &mut self.osc52_write_window_started,
                            &mut self.osc52_writes_in_window,
                            text,
                        );
                    }
                }
                let mut osc52_queries: Vec<_> =
                    std::iter::from_fn(|| terminal.take_osc52_clipboard_query()).collect();
                if clipboard_destination == crate::terminal::ReplyDestination::Unknown {
                    osc52_queries.clear();
                }
                drop(terminal);
                // Reading the clipboard exposes user data to a terminal program,
                // so it remains opt-in. Even when enabled, the external helper
                // and base64 encoding run only on the bounded background path.
                for terminator in osc52_queries {
                    if self.config.osc52_clipboard_read {
                        service_osc52_clipboard_query(
                            self.clipboard.is_some(),
                            &self.osc52_read_allowed,
                            &self.clipboard_request_in_flight,
                            Arc::clone(&session.terminal),
                            clipboard_responses.clone(),
                            terminator,
                            &mut self.osc52_read_rate_limit,
                        );
                    } else {
                        enqueue_terminal_protocol_response(
                            &clipboard_responses,
                            &session.terminal,
                            osc52_clipboard_response_with_limit(
                                "",
                                MAX_OSC52_CLIPBOARD_RESPONSE_BYTES,
                                terminator,
                            ),
                            "OSC 52 read-disabled response",
                        );
                    }
                }
            }

            // OSC 9/777 desktop notifications
            {
                let mut terminal = session.terminal.lock();
                let notifications = std::mem::take(&mut terminal.pending_notifications);
                let rang_bell = terminal.take_pending_bell();
                drop(terminal);
                for (title, body) in notifications {
                    show_desktop_notification(
                        self.notification_tx.as_ref(),
                        &mut self.notification_window_started,
                        &mut self.notifications_in_window,
                        title,
                        body,
                    );
                }
                if rang_bell {
                    if crate::session_manager::bell_sets_unseen(window_focused, true) {
                        session.metadata.unseen_output = true;
                    }
                    maybe_notify_bell(
                        window_focused,
                        &mut session.last_bell_toast,
                        &session.metadata.name,
                    );
                }
            }

            // Step 8: 光标闪烁
            // 优化逻辑：只有在完全空闲时才闪烁，有活动时保持常显
            {
                let renderer = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer);
                let app_wants_cursor_visible =
                    projected_cursor_visible_for_session(session, renderer);

                if app_wants_cursor_visible {
                    let now = std::time::Instant::now();
                    let idle_duration = now.duration_since(self.last_activity_time);
                    const IDLE_THRESHOLD: Duration = Duration::from_millis(1500); // 1.5秒空闲后才开始闪烁

                    if idle_duration < IDLE_THRESHOLD {
                        // 有活动或刚有活动，光标保持常显
                        self.cursor_visible = true;
                        // 重置下次闪烁时间为空闲阈值后
                        self.next_cursor_blink_time = self.last_activity_time + IDLE_THRESHOLD;
                    } else if now >= self.next_cursor_blink_time {
                        // 完全空闲，开始闪烁
                        self.cursor_visible = !self.cursor_visible;

                        debug_log!(
                            "[CURSOR] idle blink toggle: {}, next in 1000ms",
                            self.cursor_visible
                        );

                        // 计算下一次改变的时间
                        self.next_cursor_blink_time = now + Duration::from_millis(1000);
                    }
                } else {
                    self.cursor_visible = false;
                }
            }

            // Step 9: 滚动处理
            // 优化：批量处理键盘滚动，只获取一次锁
            if !ui_input_blocked && !withheld_suffix {
                for (index, event) in terminal_keyboard_events.iter().enumerate() {
                    // A custom PageUp/PageDown paste is already a host action.
                    if paste_events.binary_search(&index).is_ok() {
                        continue;
                    }
                    let egui::Event::Key {
                        key,
                        modifiers,
                        pressed: true,
                        ..
                    } = event
                    else {
                        continue;
                    };
                    let (rows, alt_screen, inline_scope) = {
                        let terminal = session.terminal.lock();
                        (
                            terminal.get_dimensions().1,
                            terminal.is_alt_buffer_active(),
                            terminal.inline_text_scope(),
                        )
                    };
                    if !crate::ui::viewport_owns_page_key(*key, *modifiers, alt_screen) {
                        continue;
                    }
                    let Some(amount) = app::input::viewport_scroll_delta(*key, *modifiers, rows)
                    else {
                        continue;
                    };
                    let renderer = active_pane_renderer_idx
                        .and_then(|index| self.pane_renderers.get(index))
                        .unwrap_or(&self.renderer);
                    let viewport = projected_viewport_for_session(session, renderer);
                    let reader_rows = codex_gui::native_page_rows(
                        ctx,
                        &session.metadata.session_id,
                        inline_scope,
                    );
                    if viewport.is_transformed()
                        && inline_scope.is_some()
                        && session
                            .terminal
                            .lock()
                            .kitty_graphics
                            .get_placements()
                            .is_empty()
                        && renderer.native_vim9_identity.is_none()
                    {
                        if let Some(native_rows) = reader_rows {
                            session
                                .transcript_canvas
                                .reader_page_on_present(amount, native_rows);
                        } else {
                            session.transcript_canvas.page_on_present(amount);
                        }
                        ctx.request_repaint();
                        continue;
                    }
                    let amount = reader_rows.map_or(amount, |n| {
                        codex_conversation::reader_page_delta(viewport.scroll_offset(), amount, n)
                    });
                    if viewport.is_transformed() {
                        if !session.transcript_canvas.page(amount, renderer.line_height) {
                            session.projection_view_state.scroll(amount, &viewport);
                        }
                    } else {
                        session.terminal.lock().scroll(amount);
                    }
                    ctx.request_repaint();
                }
            }

            let scroll_delta = ctx.input(|i| i.smooth_scroll_delta.y);
            let ctrl_scroll_this_frame = self.frame_events.iter().any(
            |event| matches!(event, egui::Event::MouseWheel { modifiers, .. } if modifiers.ctrl),
        );

            // 检查是否启用鼠标报告
            let mouse_enabled = {
                let terminal = session.terminal.lock();
                session.purpose != crate::session::SessionPurpose::RetainedCommand
                    && terminal.application_owns_pointer()
            };
            let shift_mouse_bypass = ctx.input(|input| input.modifiers.shift);
            let pointer_pos =
                ctx.input(|input| input.pointer.interact_pos().or(input.pointer.hover_pos()));
            let mut mouse_projection_viewport = {
                let renderer = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer);
                projected_viewport_for_session(session, renderer)
            };

            let pointer_coordinates_held = {
                let terminal = session.terminal.lock();
                session
                    .terminal_presentation
                    .holding_frame(&terminal, std::time::Instant::now())
                    || terminal.inline_drag_holds_frame()
            };
            if !mouse_projection_viewport.is_available() || pointer_coordinates_held {
                terminal_pointer_input_blocked = true;
                self.terminal_mouse_capture = None;
                self.last_terminal_mouse_motion = None;
                self.pending_link_activation = None;
                self.hovered_link = None;
                self.smooth_scroll_velocity = 0.0;
                self.smooth_scroll_pixel_offset = 0.0;
            }

            // Apply velocity already admitted by an earlier frame before taking
            // ownership decisions for this frame. A wheel event admitted below is
            // intentionally applied on the next frame, so no viewport mutation can
            // split one pointer batch across two projection snapshots.
            let inline_cli_reading = session.terminal.lock().inline_cli_scope_floor().is_some();
            let canvas_scroll = (self.config.command_cards_enabled() || inline_cli_reading)
                && mouse_projection_viewport.is_transformed()
                && session
                    .terminal
                    .lock()
                    .kitty_graphics
                    .get_placements()
                    .is_empty()
                && active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer)
                    .native_vim9_identity
                    .is_none();
            let inline_cli_host_wheel = inline_cli_reading && canvas_scroll;
            if canvas_scroll {
                if !terminal_pointer_input_blocked
                    && pointer_over_active_terminal
                    && ctx.input(|input| input.pointer.any_pressed())
                {
                    session.transcript_canvas.stop();
                    let renderer = active_pane_renderer_idx
                        .and_then(|index| self.pane_renderers.get(index))
                        .unwrap_or(&self.renderer);
                    let local_history_press = ctx
                        .input(|input| input.pointer.button_pressed(egui::PointerButton::Primary))
                        && pointer_pos.is_some_and(|point| {
                            renderer.canvas_history_contains(point)
                                && (!mouse_enabled
                                    || shift_mouse_bypass
                                    || !renderer.pointer_app_mouse_eligible_projected(
                                        &session.terminal.lock(),
                                        &mouse_projection_viewport,
                                        point,
                                    ))
                        });
                    if local_history_press {
                        session
                            .transcript_canvas
                            .begin_history_press(session.projection_view_state.follows_bottom());
                        session.projection_view_state.pause_canvas_follow();
                    }
                }
                self.smooth_scroll_velocity = 0.0;
                self.smooth_scroll_pixel_offset = 0.0;
            }
            let mut viewport_changed_by_smooth_scroll = false;
            if !canvas_scroll && self.smooth_scroll_velocity.abs() > 0.1 {
                self.smooth_scroll_velocity *= 0.88;

                let line_h = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer)
                    .line_height
                    .max(1.0);

                // 抵达边界检测：在累积偏移前先看当前是否已到顶/到底(或处于备用屏幕)。
                // 若惯性继续往边界外推，会出现"跨行 → scroll 被钳制 → 偏移回弹"的逐帧抖动。
                let transformed_scroll = mouse_projection_viewport.is_transformed();
                let mut hit_boundary = if transformed_scroll {
                    let offset = session.projection_view_state.offset_from_bottom();
                    let at_top = offset >= mouse_projection_viewport.max_scroll_offset();
                    let at_bottom = offset == 0;
                    (self.smooth_scroll_velocity > 0.0 && at_top)
                        || (self.smooth_scroll_velocity < 0.0 && at_bottom)
                } else {
                    let terminal = session.terminal.lock();
                    let at_top = terminal.scroll_offset >= terminal.scrollback_len();
                    let at_bottom = terminal.scroll_offset == 0;
                    let alt = terminal.is_alt_buffer();
                    alt || (self.smooth_scroll_velocity > 0.0 && at_top)
                        || (self.smooth_scroll_velocity < 0.0 && at_bottom)
                };

                if !hit_boundary {
                    self.smooth_scroll_pixel_offset += self.smooth_scroll_velocity;
                    let lines = (self.smooth_scroll_pixel_offset / line_h) as isize;
                    if lines != 0 {
                        self.smooth_scroll_pixel_offset -= lines as f32 * line_h;
                        if transformed_scroll {
                            let before = session.projection_view_state.offset_from_bottom();
                            session
                                .projection_view_state
                                .scroll(lines, &mouse_projection_viewport);
                            let after = session.projection_view_state.offset_from_bottom();
                            viewport_changed_by_smooth_scroll = after != before;
                            let moved_fully = if lines > 0 {
                                after.saturating_sub(before) == lines as usize
                            } else {
                                before.saturating_sub(after) == lines.unsigned_abs()
                            };
                            if !moved_fully {
                                hit_boundary = true;
                            }
                        } else {
                            let mut terminal = session.terminal.lock();
                            let before = terminal.scroll_offset as isize;
                            terminal.scroll(lines);
                            viewport_changed_by_smooth_scroll =
                                terminal.scroll_offset as isize != before;
                            // 实际移动行数不等于请求行数 => 在本帧触及边界，立即停下惯性。
                            if terminal.scroll_offset as isize - before != lines {
                                hit_boundary = true;
                            }
                        }
                    }
                }

                if hit_boundary {
                    self.smooth_scroll_velocity = 0.0;
                    self.smooth_scroll_pixel_offset = 0.0;
                }

                // 渲染偏移取负：shader 中 +offset 使内容上移，而 terminal.scroll(+lines)
                // 是向历史滚动(内容下移)。两者方向必须一致，否则每跨一行就会出现约
                // 2*行高的回跳——滚轮停下后的低速惯性阶段表现为上下抖动。
                if let Some(index) = active_pane_renderer_idx {
                    if let Some(renderer) = self.pane_renderers.get_mut(index) {
                        renderer.scroll_pixel_offset = -self.smooth_scroll_pixel_offset;
                    }
                } else {
                    self.renderer.scroll_pixel_offset = -self.smooth_scroll_pixel_offset;
                }
                if !hit_boundary {
                    ctx.request_repaint();
                }
            } else if self.smooth_scroll_velocity.abs() > 0.0 {
                self.smooth_scroll_velocity = 0.0;
                self.smooth_scroll_pixel_offset = 0.0;
                if let Some(index) = active_pane_renderer_idx {
                    if let Some(renderer) = self.pane_renderers.get_mut(index) {
                        renderer.scroll_pixel_offset = 0.0;
                    }
                } else {
                    self.renderer.scroll_pixel_offset = 0.0;
                }
            }

            if viewport_changed_by_smooth_scroll {
                let renderer = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer);
                mouse_projection_viewport = projected_viewport_for_session(session, renderer);
                if !mouse_projection_viewport.is_available() {
                    terminal_pointer_input_blocked = true;
                    self.terminal_mouse_capture = None;
                    self.last_terminal_mouse_motion = None;
                    self.pending_link_activation = None;
                    self.hovered_link = None;
                    self.smooth_scroll_velocity = 0.0;
                    self.smooth_scroll_pixel_offset = 0.0;
                }
            }

            // Mouse ownership, coordinate mapping and link hit-testing below all
            // consume this one post-scroll snapshot. Nothing below may mutate the
            // raw or projected viewport until the pointer batch has been routed.
            let pointer_app_mouse_eligible = pointer_over_active_terminal
                && pointer_pos.is_some_and(|pos| {
                    let renderer = active_pane_renderer_idx
                        .and_then(|index| self.pane_renderers.get(index))
                        .unwrap_or(&self.renderer);
                    let terminal = session.terminal.lock();
                    renderer.pointer_app_mouse_eligible_projected(
                        &terminal,
                        &mouse_projection_viewport,
                        pos,
                    )
                });

            // Resolve the link at press time. Explicit Ctrl links can claim the
            // gesture. Plain local previews leave selection and click counting
            // on their normal host route until a completed single click.
            let link_press = ctx.input(link_activation_press);
            let mut link_press_override =
                matches!(codex_gesture, Some(app::codex_file::Gesture::Click(_)));
            if let Some((intent, multiple_click, origin)) = link_press {
                self.pending_link_activation = None;
                if let Some(intent) =
                    intent.filter(|_| !terminal_pointer_input_blocked && !multiple_click)
                {
                    let renderer = active_pane_renderer_idx
                        .and_then(|index| self.pane_renderers.get(index))
                        .unwrap_or(&self.renderer);
                    let link = {
                        let terminal_ptr = Arc::as_ptr(&session.terminal) as usize;
                        let terminal = session.terminal.lock();
                        let app_pointer = terminal.application_owns_pointer();
                        if intent == LinkPressIntent::Sandbox
                            && crate::codex_preview::foreground_codex(session.get_shell_pid())
                                .is_some()
                            && terminal.is_alt_buffer_active()
                            && !terminal.vt.sync_output.active
                            && !session
                                .terminal_presentation
                                .holding_frame(&terminal, Instant::now())
                        {
                            sandbox_link_at_pointer(
                                &terminal,
                                &mouse_projection_viewport,
                                renderer,
                                origin,
                            )
                        } else if intent == LinkPressIntent::Control
                            && renderer.pointer_link_eligible_projected(
                                &terminal,
                                &mouse_projection_viewport,
                                origin,
                            )
                        {
                            let (cached, cached_key, cached_terminal) =
                                if active_pane_renderer_idx.is_some() {
                                    (
                                        renderer.cached_links.as_slice(),
                                        renderer.cached_links_projection_key,
                                        renderer.cached_links_terminal_ptr,
                                    )
                                } else {
                                    (
                                        self.cached_links.as_slice(),
                                        self.cached_links_projection_key,
                                        self.cached_links_terminal_ptr,
                                    )
                                };
                            let links = if cached_key == Some(mouse_projection_viewport.key())
                                && cached_terminal == terminal_ptr
                            {
                                std::borrow::Cow::Borrowed(cached)
                            } else {
                                std::borrow::Cow::Owned(
                                    self.link_detector.detect_links_in_projected_viewport(
                                        &mouse_projection_viewport,
                                        |id| terminal.hyperlink_uri(id).map(str::to_owned),
                                    ),
                                )
                            };
                            link_at_renderer_pointer(
                                &links,
                                renderer,
                                origin,
                                &mouse_projection_viewport,
                            )
                            .filter(|link| intent.accepts(link.link_type, app_pointer))
                        } else {
                            None
                        }
                    };
                    if let Some(link) = link {
                        let local_cwd = (link.link_type == link::LinkType::FilePath
                            && session.purpose == crate::session::SessionPurpose::Interactive
                            && matches!(
                                ssh_files_follow::observe_session(session),
                                ssh_files_follow::Observation::None
                            ))
                        .then(|| {
                            session
                                .shell
                                .foreground_pgid()
                                .and_then(jterm_core::process::process_cwd)
                                .map(std::path::PathBuf::from)
                        })
                        .flatten();
                        self.pending_link_activation =
                            Some(crate::app::state::PendingLinkActivation {
                                session_id: active_session_id.clone(),
                                local_cwd,
                                hold_block_workspace_geometry: session_before_pointer_focus
                                    != active_session_idx,
                                link,
                                origin,
                                cancelled: false,
                                released_at: None,
                            });
                        link_press_override = intent == LinkPressIntent::Control;
                    }
                }
            }

            // Host-owned wheel input is admitted only after the post-scroll
            // snapshot has decided surface ownership. Its velocity starts next
            // frame; applying it now could invalidate this same pointer batch.
            if !terminal_pointer_input_blocked
                && pointer_over_active_terminal
                && has_vertical_wheel_input(canvas_scroll, scroll_delta, &self.frame_events)
                && !ctrl_scroll_this_frame
                && (inline_cli_host_wheel
                    || !mouse_enabled
                    || shift_mouse_bypass
                    || !pointer_app_mouse_eligible)
                && !alternate_scroll_owns_wheel
            {
                if canvas_scroll {
                    let renderer = active_pane_renderer_idx
                        .and_then(|index| self.pane_renderers.get(index))
                        .unwrap_or(&self.renderer);
                    for event in &self.frame_events {
                        if let egui::Event::MouseWheel {
                            unit,
                            delta,
                            modifiers,
                            ..
                        } = event
                        {
                            if modifiers.ctrl {
                                continue;
                            }
                            let (pixels, precision) = match unit {
                                egui::MouseWheelUnit::Point => (delta.y, true),
                                egui::MouseWheelUnit::Line => (
                                    delta.y
                                        * renderer.line_height
                                        * self.config.scroll_speed as f32,
                                    false,
                                ),
                                egui::MouseWheelUnit::Page => (
                                    delta.y
                                        * renderer.line_height
                                        * mouse_projection_viewport.visible_rows() as f32,
                                    false,
                                ),
                            };
                            session
                                .transcript_canvas
                                .scroll(f64::from(pixels), precision);
                        }
                    }
                } else {
                    const SCROLL_VELOCITY_DAMPING: f32 = 0.35;
                    self.smooth_scroll_velocity +=
                        scroll_delta * self.config.scroll_speed as f32 * SCROLL_VELOCITY_DAMPING;
                }
                ctx.request_repaint();
            }

            let middle_host_allowed = session.purpose
                != crate::session::SessionPurpose::RetainedCommand
                && !terminal_pointer_input_blocked
                && pointer_over_active_terminal;
            let middle_gesture_id = egui::Id::new("terminal-host-middle-paste-gesture");
            let mut middle_press =
                ctx.data(|data| data.get_temp::<MiddlePastePress>(middle_gesture_id));
            let renderer = active_pane_renderer_idx
                .and_then(|index| self.pane_renderers.get(index))
                .unwrap_or(&self.renderer);
            let middle_paste_requested = if let Some(content_rect) =
                renderer.last_content_rect.filter(|rect| {
                    rect.is_finite()
                        && renderer.char_width.is_finite()
                        && renderer.char_width > 0.0
                        && renderer.line_height.is_finite()
                        && renderer.line_height > 0.0
                }) {
                let current = MiddlePastePress {
                    session_id: active_session_id.clone(),
                    terminal: Arc::as_ptr(&session.terminal) as usize,
                    projection: mouse_projection_viewport.key(),
                    content_rect,
                    metrics: [
                        renderer.char_width.to_bits(),
                        renderer.line_height.to_bits(),
                    ],
                };
                let (clicked, down) = ctx.input(|input| {
                    (
                        input.pointer.button_clicked(egui::PointerButton::Middle),
                        input.pointer.button_down(egui::PointerButton::Middle),
                    )
                });
                let terminal = session.terminal.lock();
                track_middle_paste_gesture(
                    &mut middle_press,
                    &current,
                    middle_host_allowed,
                    |pos, modifiers| {
                        middle_paste_event_eligible(
                            renderer,
                            &terminal,
                            &mouse_projection_viewport,
                            pos,
                            modifiers,
                        )
                    },
                    &self.frame_events,
                    clicked,
                    down,
                )
            } else {
                middle_press = None;
                false
            };
            ctx.data_mut(|data| {
                if let Some(press) = middle_press {
                    data.insert_temp(middle_gesture_id, press);
                } else {
                    data.remove::<MiddlePastePress>(middle_gesture_id);
                }
            });

            if !terminal_pointer_input_blocked
                && pointer_over_active_terminal
                && ctx.input(|input| {
                    input.pointer.any_pressed()
                        || input.pointer.any_down()
                        || input
                            .events
                            .iter()
                            .any(|event| matches!(event, egui::Event::MouseWheel { .. }))
                })
            {
                self.organism.accepted_input(&active_session_id);
            }

            // Step 11: 鼠标处理（包括滚轮）
            let terminal_buttons_released = ctx.input(|input| {
                let mut buttons: SmallVec<[u8; 3]> = SmallVec::new();
                if input.pointer.button_released(egui::PointerButton::Primary) {
                    buttons.push(0);
                }
                if input
                    .pointer
                    .button_released(egui::PointerButton::Secondary)
                {
                    buttons.push(2);
                }
                if input.pointer.button_released(egui::PointerButton::Middle) {
                    buttons.push(1);
                }
                buttons
            });
            let mouse_cancelled = ctx.input(|input| {
                input.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::PointerGone | egui::Event::WindowFocused(false)
                    )
                })
            });
            let mut mouse_capture_started = false;
            if let Some((button, press_pointer, modifiers)) =
                terminal_mouse_press.filter(|(button, position, _)| {
                    !mouse_cancelled
                        && mouse_capture_accepts_new_press(self.terminal_mouse_capture.is_some())
                        && (mouse_enabled || *button == 0)
                        && !terminal_pointer_input_blocked
                        && active_terminal_content_rect.is_some_and(|rect| rect.contains(*position))
                })
            {
                let pointer_renderer = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer);
                let content_rect = pointer_renderer
                    .last_content_rect
                    .unwrap_or_else(|| ctx.viewport_rect());
                let (space, route_requested) = {
                    let terminal = session.terminal.lock();
                    let app_surface = pointer_renderer.pointer_app_mouse_eligible_projected(
                        &terminal,
                        &mouse_projection_viewport,
                        press_pointer,
                    );
                    (
                        MouseReportSpace::for_terminal(&terminal),
                        mouse_press_reports_to_app(
                            mouse_enabled,
                            modifiers.shift,
                            app_surface,
                            link_press_override,
                        ),
                    )
                };
                let last_position = route_requested
                    .then_some(press_pointer)
                    .and_then(|pointer| {
                        application_mouse_position(
                            space,
                            pointer,
                            pointer_renderer,
                            content_rect,
                            pointer_renderer.char_width,
                            pointer_renderer.line_height,
                            &mouse_projection_viewport,
                            ctx.pixels_per_point(),
                        )
                    });
                let reported_to_app =
                    app_mouse_press_reports_from_snapshot(route_requested, last_position)
                        || (route_requested && space != MouseReportSpace::Cells);
                self.terminal_mouse_capture = Some(crate::app::state::TerminalMouseCapture {
                    session_id: active_session_id.clone(),
                    reported_to_app,
                    button,
                    last_modifiers: modifiers,
                    terminal: Arc::clone(&session.terminal),
                    write_tx: session.shell.write_sender(),
                    protocol_responses: active_protocol_responses.clone(),
                    content_rect,
                    char_width: pointer_renderer.char_width,
                    line_height: pointer_renderer.line_height,
                    report_space: last_position.map(|_| space),
                    last_position,
                    pending_controls: std::collections::VecDeque::new(),
                    press_accepted: false,
                    release_observed: false,
                    // A host Ctrl-link owns the complete primary-button gesture.
                    // Suppress the local-selection release path as well as PTY
                    // reporting so an older terminal selection cannot overwrite
                    // PRIMARY when the link opens.
                    local_selection_cancelled: link_press_override,
                });
                mouse_capture_started = true;
            }

            // Captures can belong to an inactive pane. Never drain queued coordinates
            // from that pane after its projection has become unavailable.
            if self
                .terminal_mouse_capture
                .as_ref()
                .is_some_and(|capture| capture.terminal.lock().projection_unavailable().is_some())
            {
                self.terminal_mouse_capture = None;
                self.last_terminal_mouse_motion = None;
            }

            let pointer_any_down = !mouse_cancelled && ctx.input(|input| input.pointer.any_down());
            if let Some(capture) = self.terminal_mouse_capture.as_mut() {
                capture.last_modifiers = ctx.input(|input| {
                    app_mouse_edge_modifiers(
                        &input.events,
                        capture.button,
                        false,
                        if mouse_cancelled {
                            capture.last_modifiers
                        } else {
                            input.modifiers
                        },
                    )
                });
                if mouse_cancelled {
                    capture.local_selection_cancelled = true;
                }
            }
            let capture_button_explicitly_released = self
                .terminal_mouse_capture
                .as_ref()
                .is_some_and(|capture| terminal_buttons_released.contains(&capture.button));
            let capture_finished = self.terminal_mouse_capture.is_some()
                && (capture_button_explicitly_released || !pointer_any_down);
            let first_primary_release = capture_button_explicitly_released
                && self.terminal_mouse_capture.as_ref().is_some_and(|capture| {
                    capture.button == 0 && !capture.release_observed && capture.reported_to_app
                });
            if capture_finished {
                if let Some(capture) = self.terminal_mouse_capture.as_mut() {
                    capture.release_observed = true;
                }
            }
            let primary_copy_route = primary_copy_route(
                self.terminal_mouse_capture.as_ref().map(|capture| {
                    (
                        capture.reported_to_app,
                        capture.local_selection_cancelled,
                        capture.button,
                    )
                }),
                capture_finished,
                terminal_buttons_released.contains(&0),
            );
            let local_primary_selection_terminal =
                if primary_copy_route == PrimaryCopyRoute::CapturedLocal {
                    self.terminal_mouse_capture
                        .as_ref()
                        .map(|capture| Arc::clone(&capture.terminal))
                } else {
                    None
                };
            let capture_for_route = self.terminal_mouse_capture.as_ref();
            let capture_route_state =
                capture_for_route.map(|capture| (capture.reported_to_app, capture.button));
            let pointer_routes_to_terminal =
                pointer_over_active_terminal || capture_for_route.is_some();
            let sequence_reports_to_app = capture_route_state
                .map(|(reported_to_app, _)| reported_to_app)
                .unwrap_or(!shift_mouse_bypass && pointer_app_mouse_eligible);
            let reported_capture_release = captured_release_button(
                capture_route_state,
                &terminal_buttons_released,
                pointer_any_down,
            );
            let only_release = terminal_pointer_input_blocked || mouse_cancelled;

            let (
                mouse_terminal,
                mouse_write_tx,
                mouse_protocol_responses,
                mouse_session_id,
                content_rect,
                char_width,
                line_height,
                fallback_position,
            ) = if let Some(capture) = capture_for_route {
                (
                    Arc::clone(&capture.terminal),
                    capture.write_tx.clone(),
                    capture.protocol_responses.clone(),
                    capture.session_id.clone(),
                    capture.content_rect,
                    capture.char_width,
                    capture.line_height,
                    capture.last_position,
                )
            } else {
                let pointer_renderer = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer);
                (
                    Arc::clone(&session.terminal),
                    session.shell.write_sender(),
                    active_protocol_responses.clone(),
                    active_session_id.clone(),
                    pointer_renderer
                        .last_content_rect
                        .unwrap_or_else(|| ctx.viewport_rect()),
                    pointer_renderer.char_width,
                    pointer_renderer.line_height,
                    None,
                )
            };
            let mouse_uses_active_projection = mouse_session_id == active_session_id
                && Arc::ptr_eq(&mouse_terminal, &session.terminal);
            let mut mouse_route_closed = false;
            let mut lossy_mouse_space = None;
            let mut pending_motion = None;
            let raw_wheel_frame = self.alternate_scroll_wheel.take_tracking_events();
            let lossy_mouse_reports: Vec<Vec<u8>> = if (!sequence_reports_to_app
                || !pointer_routes_to_terminal
                || (terminal_pointer_input_blocked && reported_capture_release.is_none()))
                || (pointer_pos.is_none() && fallback_position.is_none())
            {
                self.mouse_line_wheel.reset();
                self.mouse_point_wheel.reset();
                self.mouse_wheel_alt_screen = None;
                self.mouse_wheel_alt_modifier = None;
                self.mouse_wheel_session_id = None;
                Vec::new()
            } else {
                let terminal = mouse_terminal.lock();
                let space = MouseReportSpace::for_terminal(&terminal);
                let capture_reports = self.terminal_mouse_capture.as_mut().is_none_or(|capture| {
                    if capture.report_space != Some(space) {
                        capture.retire_reporting();
                    }
                    capture.report_space.is_some()
                });
                if !capture_reports || !terminal.is_mouse_enabled() {
                    self.mouse_line_wheel.reset();
                    self.mouse_point_wheel.reset();
                    self.mouse_wheel_alt_screen = None;
                    self.mouse_wheel_alt_modifier = None;
                    self.mouse_wheel_session_id = None;
                    // A legacy release already encoded behind backpressure still
                    // follows its press. A retired pixel gesture only absorbs button-up.
                    if capture_reports {
                        mouse_route_closed =
                            self.terminal_mouse_capture.as_ref().is_some_and(|capture| {
                                !capture.pending_controls.iter().any(|pending| {
                                    pending.kind
                                        == crate::app::state::PendingMouseControlKind::Release
                                })
                            });
                    }
                    Vec::new()
                } else {
                    let mut reports = Vec::new();
                    let modes = terminal.vt.protocol.modes();
                    lossy_mouse_space = Some(space);
                    let alt_screen = terminal.is_alt_buffer();
                    if self.mouse_wheel_session_id.as_deref() != Some(mouse_session_id.as_str()) {
                        self.mouse_line_wheel.reset();
                        self.mouse_point_wheel.reset();
                        self.mouse_wheel_alt_modifier = None;
                        self.mouse_wheel_session_id = Some(mouse_session_id.clone());
                    }
                    if self.mouse_wheel_alt_screen != Some(alt_screen) {
                        if self.mouse_wheel_alt_screen.is_some() {
                            self.mouse_line_wheel.reset();
                            self.mouse_point_wheel.reset();
                            self.mouse_wheel_alt_modifier = None;
                        }
                        self.mouse_wheel_alt_screen = Some(alt_screen);
                    }
                    let (_, mouse_rows) = terminal.get_dimensions();
                    let renderer = active_pane_renderer_idx
                        .and_then(|index| self.pane_renderers.get(index))
                        .unwrap_or(&self.renderer);
                    let position_at = |point| {
                        application_mouse_position(
                            space,
                            point,
                            renderer,
                            content_rect,
                            char_width,
                            line_height,
                            &mouse_projection_viewport,
                            ctx.pixels_per_point(),
                        )
                    };
                    let pixel_mode = space != MouseReportSpace::Cells;
                    let frame_route = app_mouse_frame_route(
                        mouse_uses_active_projection,
                        || {
                            pointer_pos
                                .filter(|_| !inspector_drawer_owns_pointer)
                                .filter(|_| !pixel_mode || pointer_app_mouse_eligible)
                                .and_then(position_at)
                        },
                        || {
                            let button = reported_capture_release.filter(|_| !only_release)?;
                            let (position, _) = ctx.input(|input| {
                                app_mouse_button_edge(&input.events, button, false)
                            })?;
                            renderer
                                .pointer_app_mouse_eligible_projected(
                                    &terminal,
                                    &mouse_projection_viewport,
                                    position,
                                )
                                .then(|| position_at(position))
                                .flatten()
                        },
                        fallback_position,
                    );

                    if !only_release {
                        if let Some(capture) = self.terminal_mouse_capture.as_mut() {
                            if mouse_capture_started {
                                if let Some(report) = capture.last_position.and_then(|position| {
                                    let modifiers = ctx.input(|input| {
                                        app_mouse_edge_modifiers(
                                            &input.events,
                                            capture.button,
                                            true,
                                            input.modifiers,
                                        )
                                    });
                                    modes.get_mouse_report_at(
                                        app_mouse_button(capture.button, modifiers),
                                        position,
                                    )
                                }) {
                                    queue_mouse_control(
                                        &mut capture.pending_controls,
                                        crate::app::state::PendingMouseControlKind::Press,
                                        report,
                                    );
                                }
                            } else if !capture.release_observed {
                                if let Some(position) = frame_route.current {
                                    capture.last_position = Some(position);
                                }
                            }
                        }
                    }

                    if let Some(position) = (!only_release).then_some(frame_route.current).flatten()
                    {
                        let wheel_rect = if pixel_mode {
                            renderer.last_content_rect.unwrap_or(content_rect)
                        } else {
                            content_rect
                        };
                        let runs = raw_wheel_frame
                            .as_ref()
                            .map(|(_, events)| {
                                mouse_wheel_runs(
                                    &mut self.mouse_line_wheel,
                                    &mut self.mouse_point_wheel,
                                    &mut self.mouse_wheel_alt_modifier,
                                    events,
                                    MouseWheelGeometry {
                                        rect: wheel_rect,
                                        line_height: line_height.max(1.0),
                                        rows: mouse_rows,
                                    },
                                    inline_cli_host_wheel,
                                    ctx.input(|input| input.modifiers.alt),
                                )
                            })
                            .unwrap_or_default();
                        for (alt, steps) in runs {
                            let button =
                                (if steps > 0 { 64 } else { 65 }) | if alt { 8 } else { 0 };
                            if let Some(report) = modes.get_mouse_report_at(button, position) {
                                reports.extend(std::iter::repeat_n(report, steps.unsigned_abs()));
                            }
                        }

                        let pointer_moved =
                            ctx.input(|input| input.pointer.delta() != egui::Vec2::ZERO);
                        let motion_button = reported_capture_button(capture_route_state);
                        if pointer_moved
                            && terminal.should_report_mouse_motion(motion_button.is_some())
                        {
                            let button = app_mouse_button(
                                motion_button.unwrap_or(3) | 32,
                                ctx.input(|input| input.modifiers),
                            );
                            let motion = MouseMotion::new(space, position, button);
                            let duplicate = self.last_terminal_mouse_motion.as_ref().is_some_and(
                                |(session_id, last)| {
                                    session_id == &mouse_session_id && *last == motion
                                },
                            );
                            if !duplicate {
                                if let Some(report) = modes.get_mouse_report_at(button, position) {
                                    reports.push(report);
                                    pending_motion = Some(motion);
                                }
                            }
                        }
                    } else {
                        // Summary/padding rows and inactive panes have no app
                        // surface. Discard wheel fractions so they cannot fire on re-entry.
                        self.mouse_line_wheel.reset();
                        self.mouse_point_wheel.reset();
                        self.mouse_wheel_alt_screen = None;
                        self.mouse_wheel_alt_modifier = None;
                        self.mouse_wheel_session_id = None;
                    }

                    if let (Some(button), Some(capture)) = (
                        reported_capture_release,
                        self.terminal_mouse_capture.as_mut(),
                    ) {
                        let has_press = capture.press_accepted
                            || capture.pending_controls.iter().any(|pending| {
                                pending.kind == crate::app::state::PendingMouseControlKind::Press
                            });
                        let release = if has_press {
                            frame_route.release
                        } else {
                            capture.retire_reporting();
                            None
                        };
                        if let Some((position, report)) = release.and_then(|position| {
                            modes
                                .get_mouse_release_report_at(
                                    app_mouse_button(button, capture.last_modifiers),
                                    position,
                                )
                                .map(|bytes| (position, bytes))
                        }) {
                            let tail = if first_primary_release
                                && !only_release
                                && mouse_enabled
                                && !link_press_override
                                && pointer_app_mouse_eligible
                                && mouse_uses_active_projection
                                && renderer.last_content_rect == Some(content_rect)
                                && renderer.char_width == char_width
                                && renderer.line_height == line_height
                                && frame_route.current == Some(position)
                            {
                                pointer_pos.map_or(0, |point| {
                                    ctx.input(|input| {
                                        same_point_primary_tail(
                                            &input.events,
                                            point,
                                            mouse_capture_started,
                                        )
                                    })
                                })
                            } else {
                                0
                            };
                            if let Some(press) = (tail > 0)
                                .then(|| modes.get_mouse_report_at(0, position))
                                .flatten()
                            {
                                let held = queue_click_tail(
                                    &mut capture.pending_controls,
                                    &report,
                                    &press,
                                    tail,
                                );
                                if held {
                                    // A delta from before the new press is not a drag.
                                    if pending_motion.take().is_some() {
                                        reports.pop();
                                    }
                                    self.last_terminal_mouse_motion = None;
                                    capture.release_observed = false;
                                    capture.last_position = Some(position);
                                }
                            } else {
                                queue_mouse_control(
                                    &mut capture.pending_controls,
                                    crate::app::state::PendingMouseControlKind::Release,
                                    report,
                                );
                            }
                        }
                    }

                    reports
                }
            };

            if let Some((_, events)) = raw_wheel_frame {
                self.alternate_scroll_wheel.recycle_tracking_events(events);
            }
            let has_mouse_input = !lossy_mouse_reports.is_empty()
                || self
                    .terminal_mouse_capture
                    .as_ref()
                    .is_some_and(|capture| !capture.pending_controls.is_empty());
            let mouse_protocol_input_blocked = mouse_protocol_input_is_blocked(
                &mouse_session_id,
                &self.osc_paste_input_barriers,
                &mouse_protocol_responses,
            );
            let mut mouse_write_error = None;
            if !mouse_route_closed {
                if let Some(capture) = self.terminal_mouse_capture.as_mut() {
                    if capture.reported_to_app {
                        if let Err(error) =
                            flush_mouse_controls(capture, &self.osc_paste_input_barriers)
                        {
                            if !error.is_backpressure() {
                                mouse_route_closed = true;
                            }
                            mouse_write_error = Some(error);
                        }
                    }
                }
            }

            if !mouse_route_closed
                && mouse_write_error.is_none()
                && !lossy_mouse_reports.is_empty()
                && mouse_lossy_reports_allowed(
                    mouse_protocol_input_blocked,
                    mouse_capture_allows_lossy(self.terminal_mouse_capture.as_ref()),
                )
            {
                let terminal = mouse_terminal.lock();
                if lossy_mouse_space == Some(MouseReportSpace::for_terminal(&terminal)) {
                    for report in lossy_mouse_reports {
                        if let Err(error) = mouse_write_tx.try_send(report) {
                            if !error.is_backpressure() && self.terminal_mouse_capture.is_some() {
                                mouse_route_closed = true;
                            }
                            mouse_write_error = Some(error);
                            break;
                        }
                    }
                    if mouse_write_error.is_none() {
                        if let Some(motion) = pending_motion {
                            self.last_terminal_mouse_motion = Some((mouse_session_id, motion));
                        }
                    }
                }
            }
            if let Some(error) = mouse_write_error {
                // Motion/wheel are deliberately lossy. Press/release remain queued
                // on the capture and are retried in order on the next frame.
                self.status_message = format!("Mouse report failed: {error}");
                self.status_expires_at = Some(std::time::Instant::now() + Duration::from_secs(3));
                if error.is_backpressure() && self.terminal_mouse_capture.is_some() {
                    ctx.request_repaint_after(Duration::from_millis(10));
                }
            }
            let capture_complete = self
                .terminal_mouse_capture
                .as_ref()
                .is_some_and(mouse_capture_is_complete);
            if mouse_route_closed || capture_complete {
                self.terminal_mouse_capture = None;
                self.last_terminal_mouse_motion = None;
            }

            // Step 12: 链接检测和交互
            if terminal_pointer_input_blocked {
                self.hovered_link = None;
                self.pending_link_activation = None;
            } else {
                let terminal_ptr = Arc::as_ptr(&session.terminal) as usize;
                let terminal = session.terminal.lock();
                let pointer = ctx.input(|input| input.pointer.hover_pos());

                self.hovered_link = if let Some(renderer_idx) = active_pane_renderer_idx {
                    let projection_key = mouse_projection_viewport.key();
                    let needs_refresh =
                        self.pane_renderers
                            .get(renderer_idx)
                            .is_some_and(|renderer| {
                                renderer.cached_links_projection_key != Some(projection_key)
                                    || terminal_ptr != renderer.cached_links_terminal_ptr
                            });
                    if needs_refresh {
                        let links = self
                            .link_detector
                            .detect_links_in_projected_viewport(&mouse_projection_viewport, |id| {
                                terminal.hyperlink_uri(id).map(str::to_owned)
                            });
                        if let Some(renderer) = self.pane_renderers.get_mut(renderer_idx) {
                            renderer.cached_links = Arc::new(links);
                            renderer.cached_links_projection_key = Some(projection_key);
                            renderer.cached_links_terminal_ptr = terminal_ptr;
                        }
                    }
                    self.pane_renderers
                        .get(renderer_idx)
                        .and_then(|renderer| {
                            Some((renderer, pointer?, renderer.last_content_rect?))
                        })
                        .and_then(|(renderer, pointer, rect)| {
                            link_at_pointer(
                                &renderer.cached_links,
                                renderer.canvas_pointer_position(pointer),
                                renderer.canvas_mapping_rect(rect),
                                renderer.char_width,
                                renderer.line_height,
                                &mouse_projection_viewport,
                            )
                        })
                } else {
                    let projection_key = mouse_projection_viewport.key();
                    if self.cached_links_projection_key != Some(projection_key)
                        || terminal_ptr != self.cached_links_terminal_ptr
                    {
                        self.cached_links = self
                            .link_detector
                            .detect_links_in_projected_viewport(&mouse_projection_viewport, |id| {
                                terminal.hyperlink_uri(id).map(str::to_owned)
                            });
                        self.cached_links_projection_key = Some(projection_key);
                        self.cached_links_terminal_ptr = terminal_ptr;
                    }
                    pointer
                        .zip(self.renderer.last_content_rect)
                        .and_then(|(pointer, rect)| {
                            link_at_pointer(
                                &self.cached_links,
                                self.renderer.canvas_pointer_position(pointer),
                                self.renderer.canvas_mapping_rect(rect),
                                self.renderer.char_width,
                                self.renderer.line_height,
                                &mouse_projection_viewport,
                            )
                        })
                };
                let ctrl_hover = ctx.input(|input| ctrl_only_modifiers(input.modifiers));
                self.hovered_link = if ctrl_hover {
                    self.hovered_link.take().filter(|link| {
                        link::host_activation_allowed(
                            link.link_type,
                            terminal.application_owns_pointer(),
                        )
                    })
                } else {
                    None
                };
                let hovered_link_eligible = pointer.is_some_and(|pos| {
                    let renderer = active_pane_renderer_idx
                        .and_then(|index| self.pane_renderers.get(index))
                        .unwrap_or(&self.renderer);
                    renderer.pointer_link_eligible_projected(
                        &terminal,
                        &mouse_projection_viewport,
                        pos,
                    )
                });
                // Sample the rendered session after any same-frame pane focus
                // change, rather than reusing the frame-start keyboard owner.
                let link_has_preedit = !terminal.preedit_text.is_empty();
                let sandbox_hover = !link_has_preedit
                    && terminal.is_alt_buffer_active()
                    && !terminal.vt.sync_output.active
                    && !terminal.has_text_selection()
                    && ctx.input(|input| input.modifiers.is_none() && !input.pointer.any_down())
                    && pointer.is_some_and(|point| {
                        let renderer = active_pane_renderer_idx
                            .and_then(|i| self.pane_renderers.get(i))
                            .unwrap_or(&self.renderer);
                        sandbox_link_at_pointer(
                            &terminal,
                            &mouse_projection_viewport,
                            renderer,
                            point,
                        )
                        .is_some()
                    });
                drop(terminal);
                let sandbox_hover = sandbox_hover
                    && crate::codex_preview::foreground_codex(session.get_shell_pid()).is_some();
                if !hovered_link_eligible {
                    self.hovered_link = None;
                }
                if self.hovered_link.is_some() || sandbox_hover {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }

                // Ctrl links show the full target popup. Local Codex sandbox
                // links also expose a hand cursor for their single-click action.
                if let Some(link) = self
                    .hovered_link
                    .as_ref()
                    .filter(|_| link_tooltip_visible(hovered_link_eligible, link_has_preedit))
                {
                    if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
                        egui::Area::new(egui::Id::new("link_hover_tooltip"))
                            .order(egui::Order::Tooltip)
                            .fixed_pos(pos + egui::vec2(14.0, 18.0))
                            .interactable(false)
                            .show(ctx, |ui| {
                                egui::Frame::popup(ui.style()).show(ui, |ui| {
                                    ui.set_max_width(520.0);
                                    ui.label(egui::RichText::new(&link.text).monospace());
                                    let hint = if link.link_type == link::LinkType::FilePath {
                                        "Ctrl+Click to preview local file"
                                    } else {
                                        "Ctrl+Click to open"
                                    };
                                    ui.label(egui::RichText::new(hint).small().weak());
                                });
                            });
                    }
                }

                // Retain the press target across modifier changes.
                if let Some(pending) = self.pending_link_activation.as_mut() {
                    if (pending.link.text.starts_with("sandbox:")
                        && !ctx.input(|input| input.modifiers.is_none()))
                        || pending.session_id != active_session_id
                        || (pending.released_at.is_none()
                            && ctx.input(|input| {
                                let start = input
                                    .events
                                    .iter()
                                    .rposition(|event| {
                                        matches!(event, egui::Event::PointerButton {
                                    button: egui::PointerButton::Primary,
                                    pressed: true,
                                    pos,
                                    ..
                                } if *pos == pending.origin)
                                    })
                                    .map_or(0, |index| index + 1);
                                input.events[start..].iter().any(|event| match event {
                                    egui::Event::PointerMoved(pos)
                                    | egui::Event::PointerButton {
                                        button: egui::PointerButton::Primary,
                                        pressed: false,
                                        pos,
                                        ..
                                    } => link_activation_dragged(pending.origin, *pos),
                                    egui::Event::PointerGone
                                    | egui::Event::WindowFocused(false) => true,
                                    _ => false,
                                })
                            }))
                    {
                        pending.cancelled = true;
                    }
                }
                let link_release = ctx.input(|input| {
                    let awaiting_release = self
                        .pending_link_activation
                        .as_ref()
                        .is_some_and(|pending| pending.released_at.is_none());
                    let released = input.pointer.button_released(egui::PointerButton::Primary)
                        || (!input.pointer.any_down() && awaiting_release);
                    (
                        released,
                        input
                            .pointer
                            .button_double_clicked(egui::PointerButton::Primary)
                            || input
                                .pointer
                                .button_triple_clicked(egui::PointerButton::Primary),
                    )
                });
                if link_release.0 {
                    let releasable = self
                        .pending_link_activation
                        .as_ref()
                        .is_some_and(|pending| {
                            link_activation_release_allowed(
                                &pending.session_id,
                                &active_session_id,
                                pending.cancelled,
                                link_release.1,
                            )
                        });
                    if releasable {
                        let released_at = ctx.input(|input| input.time);
                        if let Some(pending) = self.pending_link_activation.as_mut() {
                            pending.released_at = Some(released_at);
                        }
                        let raw_delay =
                            ctx.options(|options| options.input_options.max_double_click_delay);
                        let delay = if raw_delay.is_finite() {
                            raw_delay.max(0.0)
                        } else {
                            0.3
                        };
                        ctx.request_repaint_after(Duration::from_secs_f64(delay));
                    } else {
                        self.pending_link_activation = None;
                    }
                }
                let raw_delay = ctx.options(|options| options.input_options.max_double_click_delay);
                let double_click_delay = if raw_delay.is_finite() {
                    raw_delay.max(0.0)
                } else {
                    0.3
                };
                let now = ctx.input(|input| input.time);
                if self
                    .pending_link_activation
                    .as_ref()
                    .is_some_and(|pending| pending.cancelled)
                {
                    self.pending_link_activation = None;
                }
                let link = self
                    .pending_link_activation
                    .as_ref()
                    .filter(|pending| {
                        link_activation_ready(pending.released_at, now, double_click_delay)
                    })
                    .is_some()
                    .then(|| self.pending_link_activation.take())
                    .flatten();
                if let Some(pending) = link {
                    let link = pending.link;
                    let result: Result<(), Box<dyn std::error::Error>> = if link
                        .text
                        .starts_with("sandbox:")
                    {
                        if crate::codex_preview::foreground_codex(session.get_shell_pid()).is_none()
                        {
                            Err(std::io::Error::other("Codex session is no longer active").into())
                        } else {
                            crate::codex_document::artifact(&link.text)
                                .map(|path| {
                                    self.local_preview_panel
                                        .open_codex_file(pending.session_id, path);
                                })
                                .map_err(|e| std::io::Error::other(e).into())
                        }
                    } else if link.link_type == link::LinkType::FilePath {
                        pending.local_cwd.as_deref()
                        .ok_or_else(|| "Local session working directory is unavailable; remote preview is not supported".to_string())
                        .and_then(|cwd| {
                            self.local_preview_panel.open_reference(
                                pending.session_id,
                                &link.text,
                                cwd,
                                link.location,
                            )
                        })
                        .map_err(|error| std::io::Error::other(error).into())
                    } else if link.text.to_ascii_lowercase().starts_with("file:") {
                        Err(std::io::Error::other(
                            "file URI preview is not supported; use a local path",
                        )
                        .into())
                    } else {
                        link::open_link(&link)
                    };
                    let (msg, dur) = match result {
                        Ok(_) => (
                            if link.link_type == link::LinkType::FilePath
                                || link.text.starts_with("sandbox:")
                            {
                                ctx.request_repaint();
                                "Review the local file in the inspector".to_string()
                            } else {
                                format!("Opened: {}", link.text)
                            },
                            Duration::from_millis(2500),
                        ),
                        Err(e) => (
                            format!("Failed to open link: {}", e),
                            Duration::from_secs(4),
                        ),
                    };
                    self.status_message = msg;
                    self.status_expires_at = Some(std::time::Instant::now() + dur);
                }
            }

            // A host-owned middle click may scroll both raw and projected views to
            // the bottom. Run it only after every consumer of the immutable mouse
            // snapshot above has finished, so it cannot retarget this pointer batch.
            if middle_paste_requested {
                if let Some(clipboard) = &self.clipboard {
                    let primary_text = clipboard.paste_primary().unwrap_or_default();
                    let text = if primary_text.is_empty() {
                        clipboard.paste().unwrap_or_default()
                    } else {
                        primary_text
                    };
                    let paste_result = paste_text_into_session(
                        session,
                        text,
                        self.config.paste_confirm,
                        PasteOrigin::Clipboard,
                        false,
                        crate::session_manager::user_input_flush_block(
                            &session.metadata.session_id,
                            mouse_input_barrier_session_id.as_deref(),
                            &self.osc_paste_input_barriers,
                            &active_protocol_responses,
                        )
                        .is_some(),
                        &mut self.pending_paste_confirm,
                    );
                    match paste_result {
                        Ok(true) if self.pending_paste_confirm.is_none() => {
                            app::commands::clear_block_selection_state_for_session(
                                &mut self.block_selection,
                                &mut self.command_sidebar.selected,
                                &active_session_id,
                            );
                        }
                        Ok(_) => {}
                        Err(error) => {
                            self.status_message = format!("Paste failed: {error}");
                            self.status_expires_at =
                                Some(std::time::Instant::now() + Duration::from_secs(4));
                        }
                    }
                }
            }

            // 检查光标闪烁是否需要进行（在render_ui之前完成）
            let app_wants_cursor_visible = {
                let renderer = active_pane_renderer_idx
                    .and_then(|index| self.pane_renderers.get(index))
                    .unwrap_or(&self.renderer);
                projected_cursor_visible_for_session(session, renderer)
            };

            let exit_output_notice = if shell_exit_observed && shell_startup_failed {
                session
                    .exit_tail
                    .notice()
                    .map(|notice| format!("{} {notice}", self.status_message))
            } else if shell_exit_observed {
                session.exit_output_notice(shell_exit_code)
            } else {
                None
            };

            // 结束 session 的可变借用，render_ui 需要 &mut self
            #[allow(dropping_references)]
            drop(session);

            if shell_exit_observed {
                if self.finish_shell_vim_exit(&active_session_id, shell_exit_code, ctx) {
                    if let Some(notice) = exit_output_notice {
                        self.set_status_for(notice, Duration::from_secs(8));
                        ctx.request_repaint();
                    }
                    return;
                }
                self.handle_task_terminal_exit(&active_session_id, shell_exit_code);
                if retain_exited_terminal {
                    self.session_manager
                        .retain_exited_command(&active_session_id);
                }
                if let Some(notice) = exit_output_notice {
                    if session_count_before == 1 && !retain_exited_terminal {
                        retain_exited_terminal = self
                            .session_manager
                            .retain_incomplete_exit(&active_session_id);
                    }
                    if shell_startup_failed {
                        self.status_message = notice;
                    } else {
                        self.set_status_for(notice, Duration::from_secs(8));
                    }
                }
            }

            self.sync_organism_window_activity();

            // Bookmark truth follows retained semantic records, not scrollback or
            // captured-output availability. The version-gated pass is O(1) on
            // static frames and scans only bookmarked sessions after a real deque
            // insertion/rotation.
            self.prune_block_bookmarks_to_retained_records();

            // A catalog or snapshot reply can arrive during busy PTY output
            // after the frame's first drain. Give the visible card one more
            // nonblocking drain before it paints the task facts.
            #[cfg(target_os = "linux")]
            if self.organism.eva.card_owns_input()
                && self
                    .workspace_wake
                    .as_ref()
                    .is_some_and(workspace_wake::WorkspaceWake::ready_before_render)
            {
                self.poll_native_agent_runtime(ctx, frame);
            }

            // Both checks use the same foreground budget. Background output
            // rules out a speculative pass, but a known fresh reply would
            // discard the first layout anyway. Keep the focus/IME safeguards.
            let check_echo = submitted_key
                && !has_cursor_move_input
                && !has_mouse_input
                && !output_followup_needed;
            let discard_layout = check_echo
                && !terminal_input_blocked
                && !shell_exit_observed
                && !has_more_data
                && self
                    .session_manager
                    .sessions()
                    .get(self.session_manager.active_index())
                    .is_some_and(|current| {
                        current.metadata.session_id == active_session_id
                            && current.purpose != crate::session::SessionPurpose::RetainedCommand
                            && current.shell.has_pending_output()
                    })
                && app::output_redraw::discard_before_layout(ctx);
            if !discard_layout {
                // 渲染 UI
                // A host-owned Ctrl-link press must not start renderer-local text
                // selection in the same frame. The mouse capture already suppresses
                // PTY reporting and PRIMARY-copy release for this gesture.
                self.render_ui(
                    root_ui,
                    // Keep recomputing the creature's same-frame blank-region proof
                    // during its own pointer-only control. Every other barrier stays
                    // active; the main PTY pointer route above remains blocked.
                    (terminal_pointer_input_blocked && !organism_pointer_claimed)
                        || link_press_override,
                    frame_selection_input_blocked || link_press_override,
                    self.eva_body_input_blocked(ctx)
                        || semantic_paste_blocks_pointer
                        || native_vim9_pointer_claimed
                        || sidebar_resize_pointer_claimed
                        || inspector_drawer_owns_pointer
                        || pointer_coordinates_held
                        || !mouse_projection_viewport.is_available()
                        || link_press_override,
                    trace_terminal_output,
                );
                workspace_drawn = true;
            }
            #[cfg(target_os = "linux")]
            self.organism.eva.register_wayland_owner(ctx, frame);

            if !terminal_pointer_input_blocked && !self.terminal_input_blocked(ctx) {
                let selection_for_primary = match primary_copy_route {
                    PrimaryCopyRoute::CapturedLocal => local_primary_selection_terminal
                        .and_then(|terminal| terminal.lock().copy_selection()),
                    PrimaryCopyRoute::Generic => {
                        let session = self.session_manager.get_active_session_mut();
                        let terminal = session.terminal.lock();
                        if terminal.application_owns_pointer() {
                            None
                        } else {
                            terminal.copy_selection()
                        }
                    }
                    PrimaryCopyRoute::None | PrimaryCopyRoute::SuppressCaptured => None,
                };
                if let (Some(clipboard), Some(text)) = (&self.clipboard, selection_for_primary) {
                    if !text.is_empty() {
                        let _ = clipboard.copy_primary(&text);
                    }
                }
            }

            // Check the foreground again after painting. Earlier bytes may have
            // been unrelated to the key, and a busy background tab does not
            // imply the foreground still has a backlog. Only collect a fresh
            // publication here, never drain a budget-limited foreground twice.
            let session = self.session_manager.get_active_session_mut();
            let live = session.purpose != crate::session::SessionPurpose::RetainedCommand;
            let has_pending_data = live && session.shell.has_pending_output();
            if live
                && check_echo
                && app::output_redraw::can_collect_echo(
                    has_more_data,
                    background_has_more,
                    processed_bytes,
                    has_pending_data,
                )
                && session.metadata.session_id == active_session_id
            {
                app::output_redraw::request_echo_pass(
                    ctx,
                    has_pending_data,
                    self.output_redraw.as_mut(),
                    cli_input && !shell_exit_observed,
                );
            }

            if has_more_data || background_has_more {
                runtime_wake::repaint_output(ctx, Duration::ZERO);
            } else {
                // PTY publication already wakes us, including for a delayed
                // reply. A silent program needs no stream of keyboard paints.
                let should_repaint = output_followup_needed
                    || has_cursor_move_input
                    || has_mouse_input
                    || self.debug_panel.is_open;

                if should_repaint {
                    ctx.request_repaint();
                } else if has_pending_data {
                    let delay = self
                        .session_manager
                        .get_active_session_mut()
                        .shell
                        .output_repaint_delay();
                    runtime_wake::repaint_output(ctx, delay);
                } else if app_wants_cursor_visible {
                    let now = std::time::Instant::now();
                    let time_until_next =
                        self.next_cursor_blink_time.saturating_duration_since(now);
                    if time_until_next.as_millis() == 0 {
                        ctx.request_repaint();
                    } else {
                        ctx.request_repaint_after(time_until_next);
                    }
                } else {
                    // 安全网：1000ms 超时防止极端竞态
                    self.request_idle_repaint(ctx);
                }
            }

            if !ctx.will_discard() {
                if let Some(redraw) = &mut self.output_redraw {
                    if let Some(wait) =
                        redraw.after_frame(std::time::Instant::now(), active_processed_bytes != 0)
                    {
                        runtime_wake::repaint_output(ctx, wait);
                    }
                }
            }

            // Debounce 保存配置和会话
            self.flush_config_save();
            self.flush_session_save();
            if self.config.restore_session
                && !self.session_persistence_blocked
                && jterm_core::execution_journal::output_capture_enabled()
            {
                if let Some(owner) = self._lock_file.as_ref() {
                    self.pane_history
                        .tick(self.session_manager.sessions(), owner, ctx);
                }
            }
            self.check_config_hot_reload(ctx);

            // Handle shell exit: close current session
            if shell_exited {
                crate::debug_log!(
                    "[SHELL EXIT] handling shell exit, session_count: {}",
                    session_count_before
                );
                if retain_exited_terminal {
                    crate::debug_log!("[SHELL EXIT] retaining terminal for review");
                } else if let Some(index) = self.session_manager.index_of(&active_session_id) {
                    // A close confirmation may change tab membership after
                    // this frame has observed the exit.
                    if self.session_manager.len() > 1 {
                        self.close_session_or_owning_tab(index);
                        self.schedule_session_save();
                        crate::debug_log!(
                            "[SHELL EXIT] closed session, remaining: {}",
                            self.session_manager.len()
                        );
                    } else if shell_startup_failed {
                        // Leave a failed startup visible so the user can read why.
                        crate::debug_log!("[SHELL EXIT] startup failure, keeping window open");
                    } else if self.organism.eva.can_close_now() {
                        crate::debug_log!("[SHELL EXIT] closing window");
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    } else {
                        ctx.request_repaint();
                    }
                }
            }

            // Drain/stage only after every frame interaction *and* scheduled shell
            // exit/active-session transition. Publishing next frame is harmless;
            // observing the closing session before close_session_synced bumps its
            // focus epoch would let a dead A commit immediately before B becomes
            // active. A retained/only exited session is never a follow authority.
            let active_session_id_after_close = self
                .session_manager
                .sessions()
                .get(self.session_manager.active_index())
                .map(|session| session.metadata.session_id.as_str());
            let active_session_is_live_for_follow = ssh_files_follow::poll_allowed_after_shell_exit(
                shell_exited,
                &active_session_id,
                active_session_id_after_close,
            );
            if active_session_is_live_for_follow {
                self.update_ssh_files_follow(ctx, frame_start_files_user_intent);
            }
            self.render_read_only_observers(ctx);
            self.retire_terminal_view_focus(ctx);
            self.finish_terminal_ime_reset(ctx);
            self.poll_codex_file(ctx);
        })();
        // Include every split and any request_discard made after painting.
        self.stream_audio.end_pass(ctx, workspace_drawn);
        self.sync_terminal_focus(
            ctx,
            ctx.input(|input| input.viewport().focused.unwrap_or(true)),
        );
    }
}

impl Drop for TerminalApp {
    fn drop(&mut self) {
        // 保存 agent 会话（取消/清空会话时会删除快照文件）
        self.agent_panel.persist();

        // Closing this window releases its views. The shared host continues
        // running admitted API work and keeps its durable drafts and results.
        self.ai_chat_panel.detach_hosted_views();
        self.ai_chat_panel.persist();

        // 保存配置
        if self.config_save_pending {
            if let Err(e) = self.config.save() {
                eprintln!("[Config] Failed to save on exit: {}", e);
            }
        }

        // 保存当前会话到持久化存储（包含每个 session 的 cwd）。只有持有实例锁
        // 的主实例能更新共享快照，避免后开的临时窗口在退出时覆盖完整状态。
        if let Some(owner) = self
            ._lock_file
            .as_ref()
            .filter(|_| !self.session_persistence_blocked)
        {
            if let Ok(session_history_path) = self.config.resolved_session_history_path() {
                let _ = session_persistence::ensure_session_history_dir(&session_history_path);

                let snapshot = self.current_sessions_snapshot();
                if let Err(e) = snapshot.save(&session_history_path) {
                    eprintln!("[SessionPersistence] Failed to save sessions: {}", e);
                } else if self.config.restore_session
                    && jterm_core::execution_journal::output_capture_enabled()
                {
                    self.pane_history
                        .bind_layout(&session_history_path, &snapshot);
                    self.pane_history.flush(
                        self.session_manager.sessions(),
                        owner,
                        Duration::from_secs(2),
                    );
                }
            }
        }

        // A completed command's rendered output is written off the UI thread.
        // Give already accepted snapshots a bounded chance to reach the shared
        // jsh journal before process teardown terminates that worker.
        if !execution_journal::flush(Duration::from_secs(2)) {
            log::warn!(
                "jsh execution output journal did not fully flush (write failure or timeout)"
            );
        }
        // 命令历史同样由后台写入器落盘；退出前给已接受的记录一个有界冲刷
        // 窗口（与 frost 相同的 2 秒）。
        if let Err(error) =
            jterm_core::command_history::flush_pending(std::time::Duration::from_secs(2))
        {
            log::warn!("command history did not flush before exit: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn link_tooltip_yields_to_preedit_and_returns_after_composition() {
        assert!(super::link_tooltip_visible(true, false));
        assert!(!super::link_tooltip_visible(true, true));
        assert!(super::link_tooltip_visible(true, false));
        assert!(!super::link_tooltip_visible(false, false));
        assert!(!super::link_tooltip_visible(false, true));
    }

    use super::{
        alternate_scroll_cursor_bytes, app_mouse_frame_route,
        app_mouse_press_reports_from_snapshot, application_cell_at_pointer,
        bounded_line_wheel_accumulate, bounded_point_wheel_accumulate,
        bounded_wheel_step_accumulate, captured_release_button, clipboard_5522_response_for_mime,
        clipboard_5522_response_for_mime_with_limit, desktop_notification_channel,
        encode_submitted_command, ensure_direct_paste_route_available,
        flush_pending_mouse_controls, fontconfig_match_family_file, kitty_graphics_payload,
        link_activation_dragged, link_activation_press, link_activation_ready,
        link_activation_release_allowed, link_at_pointer, maybe_notify_long_command,
        middle_paste_event_eligible, mouse_capture_accepts_new_press,
        mouse_cell_for_current_dimensions, mouse_lossy_reports_allowed, mouse_press_reports_to_app,
        mouse_protocol_input_is_blocked, mouse_sequence_allows_lossy, mouse_sequence_is_complete,
        normalized_paste_body, osc52_clipboard_response_with_limit, parse_bold_match, paste_policy,
        paste_requires_confirmation, pointer_is_block_decoration, primary_copy_route,
        queue_mouse_control, reported_capture_button, roll_notification_rate_window,
        should_notify_long_command, should_send_alternate_scroll, show_desktop_notification,
        snapshot_age_label, take_tagged_cursor_move, track_middle_paste_gesture,
        workspace_drag_pointer_cancelled, ClipboardRequestGuard, DesktopNotification,
        LinkPressIntent, MiddlePastePress, Osc52ReadRateLimit, PasteOrigin, PasteWriteError,
        PrimaryCopyRoute, DESKTOP_NOTIFICATION_QUEUE_CAPACITY, KITTY_BASE64_CHUNK_BYTES,
        MAX_OSC52_READS_PER_WINDOW, OSC52_READ_RATE_WINDOW, OSC_5522_DATA_CHUNK_BYTES,
    };
    use crate::app::events::{
        normalize_terminal_shortcut_events, restore_missing_image_paste_key_event,
        semantic_paste_modifiers, semantic_shortcut_modifiers, shortcut_event_to_key_event,
        should_restore_terminal_shortcut_event, PasteKeyState,
    };
    use crate::{ProtocolResponseSender, TerminalState};
    use base64::Engine as _;
    use eframe::egui;
    use image::ImageEncoder as _;
    use parking_lot::Mutex as ParkingMutex;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn files_row_acquires_only_keys_after_its_click() {
        use super::{route_files_tree_keys, FilesTreeKey};

        let key = |key| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let release = egui::Event::PointerButton {
            pos: egui::pos2(75.0, 48.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        let up = key(egui::Key::ArrowUp);
        let down = key(egui::Key::ArrowDown);
        let mut events = vec![up.clone(), release.clone(), down.clone()];
        let claims = route_files_tree_keys(&mut events, true, false);
        assert_eq!(events, [up.clone(), release.clone()]);
        assert_eq!(claims.actions.as_slice(), [FilesTreeKey::Down]);
        assert!(claims.clear_arrow_focus);

        let mut events = vec![up.clone(), release.clone()];
        let claims = route_files_tree_keys(&mut events, true, false);
        assert_eq!(events, [up.clone(), release.clone()]);
        assert!(claims.actions.is_empty());
        assert!(claims.clear_arrow_focus);

        let mut events = vec![up, release.clone(), down.clone(), key(egui::Key::Tab)];
        let claims = route_files_tree_keys(&mut events, true, true);
        assert_eq!(events, [release, key(egui::Key::Tab)]);
        assert_eq!(claims.actions.as_slice(), [FilesTreeKey::Down]);
        assert!(!claims.clear_arrow_focus);

        let mut events = vec![down];
        let claims = route_files_tree_keys(&mut events, false, true);
        assert!(events.is_empty());
        assert_eq!(claims.actions.as_slice(), [FilesTreeKey::Down]);
    }

    #[test]
    fn files_click_and_arrow_in_one_egui_pass_keep_the_file_row_focused() {
        use super::{route_files_tree_keys, FilesTreeKey};

        let ctx = egui::Context::default();
        let mut ids = [egui::Id::NULL; 3];
        let file_pos = egui::pos2(75.0, 48.0);
        let primary = |pressed| egui::Event::PointerButton {
            pos: file_pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let down = egui::Event::Key {
            key: egui::Key::ArrowDown,
            physical_key: Some(egui::Key::ArrowDown),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for (pass, events) in [
            vec![],
            vec![egui::Event::PointerMoved(file_pos), primary(true)],
            vec![primary(false), down],
        ]
        .into_iter()
        .enumerate()
        {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    ids = std::array::from_fn(|index| ui.id().with(("file-row-fixture", index)));
                    if pass == 2 {
                        assert_eq!(
                            ctx.interaction_snapshot(|interaction| interaction.clicked),
                            Some(ids[1])
                        );
                        let claims = ui.input_mut(|input| {
                            route_files_tree_keys(&mut input.events, true, false)
                        });
                        assert_eq!(claims.actions.as_slice(), [FilesTreeKey::Down]);
                        if claims.clear_arrow_focus {
                            ctx.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
                        }
                    }
                    for (index, id) in ids.into_iter().enumerate() {
                        let point = egui::pos2(75.0, 14.0 + 34.0 * index as f32);
                        let response = ui.interact(
                            egui::Rect::from_center_size(point, egui::vec2(75.0, 28.0)),
                            id,
                            egui::Sense::click(),
                        );
                        if index == 1 {
                            crate::TerminalApp::remember_files_tree_row(&response, &mut Vec::new());
                        }
                    }
                },
            );
            output.textures_delta.clear();
            if pass == 0 {
                ctx.memory_mut(|memory| memory.request_focus(ids[0]));
            }
        }
        assert_eq!(ctx.memory(|memory| memory.focused()), Some(ids[1]));
    }

    #[test]
    fn files_panel_f5_refresh_requires_tree_focus_and_rejects_text_or_popup_focus() {
        assert!(crate::TerminalApp::files_panel_refresh_shortcut(
            crate::sidebar::SidebarView::Files,
            true,
            true,
            false,
            false,
            true,
        ));
        for (view, hovered, tree_focused, text_focused, popup_open) in [
            (
                crate::sidebar::SidebarView::Files,
                true,
                false,
                false,
                false,
            ),
            (
                crate::sidebar::SidebarView::Files,
                false,
                true,
                false,
                false,
            ),
            (crate::sidebar::SidebarView::Files, true, true, true, false),
            (crate::sidebar::SidebarView::Files, true, true, false, true),
            (
                crate::sidebar::SidebarView::Sessions,
                true,
                true,
                false,
                false,
            ),
        ] {
            assert!(!crate::TerminalApp::files_panel_refresh_shortcut(
                view,
                hovered,
                tree_focused,
                text_focused,
                popup_open,
                true,
            ));
        }
    }

    #[test]
    fn files_tree_shortcuts_never_capture_terminal_text_or_popup_input() {
        // Del/F2/Enter-open share this same gate so they stay inert when the
        // PTY, a Files text field, or a popup owns focus.
        assert!(crate::TerminalApp::files_tree_keyboard_enabled(
            crate::sidebar::SidebarView::Files,
            true,
            true,
            false,
            false,
        ));
        for (view, hovered, tree_focused, text_focused, popup_open) in [
            (
                crate::sidebar::SidebarView::Files,
                false,
                true,
                false,
                false,
            ),
            (
                crate::sidebar::SidebarView::Files,
                true,
                false,
                false,
                false,
            ),
            (crate::sidebar::SidebarView::Files, true, true, true, false),
            (crate::sidebar::SidebarView::Files, true, true, false, true),
            (
                crate::sidebar::SidebarView::Sessions,
                true,
                true,
                false,
                false,
            ),
        ] {
            assert!(!crate::TerminalApp::files_tree_keyboard_enabled(
                view,
                hovered,
                tree_focused,
                text_focused,
                popup_open,
            ));
        }
    }

    #[test]
    fn directory_snapshot_age_uses_stable_human_scale_buckets() {
        assert_eq!(snapshot_age_label(Duration::ZERO), "just now");
        assert_eq!(snapshot_age_label(Duration::from_secs(59)), "59s ago");
        assert_eq!(snapshot_age_label(Duration::from_secs(60)), "1m ago");
        assert_eq!(snapshot_age_label(Duration::from_secs(3_600)), "1h ago");
        assert_eq!(snapshot_age_label(Duration::from_secs(86_400)), "1d ago");
    }

    #[test]
    fn drop_target_resolves_rows_blank_space_and_outside() {
        use egui::{pos2, vec2, Rect};
        use std::path::{Path, PathBuf};
        let panel = Rect::from_min_size(pos2(0.0, 0.0), vec2(200.0, 400.0));
        let dir_rect = Rect::from_min_size(pos2(0.0, 20.0), vec2(200.0, 18.0));
        let file_rect = Rect::from_min_size(pos2(0.0, 38.0), vec2(200.0, 18.0));
        let rows = vec![
            (dir_rect, PathBuf::from("/base/docs"), true),
            (file_rect, PathBuf::from("/base/notes.md"), false),
        ];
        let root = Path::new("/base");

        // 目录行 → 目录本身；文件行 → 父目录；空白处 → 根；面板外 → None。
        assert_eq!(
            crate::TerminalApp::resolve_drop_target(pos2(50.0, 25.0), panel, &rows, Some(root)),
            Some(PathBuf::from("/base/docs"))
        );
        assert_eq!(
            crate::TerminalApp::resolve_drop_target(pos2(50.0, 45.0), panel, &rows, Some(root)),
            Some(PathBuf::from("/base"))
        );
        assert_eq!(
            crate::TerminalApp::resolve_drop_target(pos2(50.0, 300.0), panel, &rows, Some(root)),
            Some(PathBuf::from("/base"))
        );
        assert_eq!(
            crate::TerminalApp::resolve_drop_target(pos2(500.0, 25.0), panel, &rows, Some(root)),
            None
        );
        // 没有根（远程起始目录未就绪）时，空白处不落点。
        assert_eq!(
            crate::TerminalApp::resolve_drop_target(pos2(50.0, 300.0), panel, &rows, None),
            None
        );
    }

    #[test]
    fn copy_path_payload_is_the_plain_full_path() {
        // 本地与远程行都是完整路径文本；远程行没有 ssh:/docker: 前缀。
        assert_eq!(
            crate::TerminalApp::fs_copy_path_payload(std::path::Path::new("/home/yj/notes.md")),
            "/home/yj/notes.md"
        );
        assert_eq!(
            crate::TerminalApp::fs_copy_path_payload(std::path::Path::new("/var/log/syslog")),
            "/var/log/syslog"
        );
        assert_eq!(
            crate::TerminalApp::fs_copy_path_payload(std::path::Path::new("/")),
            "/"
        );
    }

    #[test]
    fn font_fallback_loop_skips_a_non_regular_candidate() {
        let root = std::env::temp_dir().join(format!("ember-font-fallback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        // A directory behind a font-looking name fails the descriptor's
        // regular-file check and must fall through to the next candidate.
        let bad = root.join("bad.ttf");
        std::fs::create_dir(&bad).unwrap();
        let good = root.join("good.ttf");
        std::fs::write(&good, b"fallback-font-bytes").unwrap();

        let mut fonts = egui::FontDefinitions::default();
        let mut loaded_paths = std::collections::HashMap::new();
        assert!(super::load_first_matching_font(
            &mut fonts,
            &mut loaded_paths,
            &[],
            &[bad.to_str().unwrap(), good.to_str().unwrap()],
            "fallback_test",
            &[egui::FontFamily::Monospace],
            false,
        ));
        assert_eq!(
            fonts.font_data["fallback_test"].font.as_ref(),
            b"fallback-font-bytes".as_slice()
        );
        assert!(fonts.families[&egui::FontFamily::Monospace]
            .iter()
            .any(|name| name == "fallback_test"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn chat_review_middle_paste_rejects_capsule_horizontal_padding() {
        let mut terminal = crate::terminal::TerminalState::new(80, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n\x1b]133;C\x07hi\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07next");
        let mut policy = crate::terminal::ProjectionPolicy::new();
        policy.set_chat_mode(true);
        policy.set_block_spacing(true);
        policy.set_block_chrome(true, 0);
        let viewport = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut crate::terminal::ProjectionViewState::new(),
        );
        let mut renderer = crate::ui::TerminalRenderer::new(
            16.0,
            12.0,
            1.3,
            crate::config::ScrollbarVisibility::Always,
            crate::theme::Theme::default(),
        );
        renderer.char_width = 10.0;
        renderer.line_height = 20.0;
        renderer.last_content_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 480.0),
        ));
        let command = &viewport.chat_command_spans()[0];
        assert!(command.column > 0);
        let point = |column| {
            egui::pos2(
                (column as f32 + 0.5) * 10.0,
                (command.rows.start as f32 + 0.5) * 20.0,
            )
        };
        for modifiers in [
            None,
            Some(egui::Modifiers::NONE),
            Some(egui::Modifiers::SHIFT),
        ] {
            assert!(!middle_paste_event_eligible(
                &renderer,
                &terminal,
                &viewport,
                point(command.column - 1),
                modifiers
            ));
            assert!(middle_paste_event_eligible(
                &renderer,
                &terminal,
                &viewport,
                point(command.column),
                modifiers
            ));
        }
    }

    #[test]
    fn middle_paste_rejects_block_spacing_but_keeps_real_rows_and_paired_release() {
        let mut terminal = crate::terminal::TerminalState::new(24, 8);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ");
        let mut policy = crate::terminal::ProjectionPolicy::new();
        policy.set_block_spacing(true);
        let mut state = crate::terminal::ProjectionViewState::new();
        let viewport = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut state,
        );
        let spacer = viewport
            .row_kinds()
            .iter()
            .position(|kind| matches!(kind, crate::terminal::ProjectedRowKind::BlockSpacer { .. }))
            .unwrap();
        for line_height in [12.0, 20.0, 32.0] {
            let content = egui::Rect::from_min_size(
                egui::pos2(30.0, 40.0),
                egui::vec2(240.0, line_height * 8.0),
            );
            let point = |row: usize| {
                egui::pos2(
                    content.left() + 4.0,
                    content.top() + (row as f32 + 0.5) * line_height,
                )
            };
            assert!(pointer_is_block_decoration(
                point(spacer),
                content,
                10.0,
                line_height,
                &viewport
            ));
            assert!(!pointer_is_block_decoration(
                point(spacer + 1),
                content,
                10.0,
                line_height,
                &viewport
            ));
            assert!(!pointer_is_block_decoration(
                content.min - egui::vec2(1.0, 1.0),
                content,
                10.0,
                line_height,
                &viewport
            ));
            let last_real = (2, 3);
            let route = app_mouse_frame_route(true, || None, || None, Some(last_real));
            assert_eq!(route.current, None);
            assert_eq!(route.release, Some(last_real));
        }
        policy.set_block_spacing(false);
        let compact = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut state,
        );
        let content = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(240.0, 160.0));
        for row in 0..8 {
            assert!(!pointer_is_block_decoration(
                egui::pos2(5.0, row as f32 * 20.0 + 10.0),
                content,
                10.0,
                20.0,
                &compact
            ));
        }
    }

    #[test]
    fn middle_paste_rejects_all_native_block_decorations_and_keeps_app_release_pairing() {
        let mut terminal = crate::terminal::TerminalState::new(24, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07two\r\n\x1b]133;C\x07out2\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ");
        let sequence = terminal.command_records()[0].sequence;
        let mut policy = crate::terminal::ProjectionPolicy::new();
        policy.set_block_spacing(true);
        policy.set_block_chrome(true, 4);
        policy.collapse(sequence);
        let viewport = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut crate::terminal::ProjectionViewState::new(),
        );
        let mut seen = [false; 4];
        for line_height in [12.0, 20.0, 32.0] {
            let content = egui::Rect::from_min_size(
                egui::pos2(30.0, 40.0),
                egui::vec2(240.0, line_height * 24.0),
            );
            for (row, kind) in viewport.row_kinds().iter().enumerate() {
                let index = match kind {
                    crate::terminal::ProjectedRowKind::BlockSpacer { .. } => Some(0),
                    crate::terminal::ProjectedRowKind::BlockHeader { .. } => Some(1),
                    crate::terminal::ProjectedRowKind::CompanionStatus { .. } => Some(2),
                    crate::terminal::ProjectedRowKind::CollapsedSummary { .. } => Some(3),
                    _ => None,
                };
                let point = content.min + egui::vec2(5.0, (row as f32 + 0.5) * line_height);
                assert_eq!(
                    pointer_is_block_decoration(point, content, 10.0, line_height, &viewport),
                    index.is_some()
                );
                if let Some(index) = index {
                    seen[index] = true;
                    let cell =
                        application_cell_at_pointer(point, content, 10.0, line_height, &viewport);
                    assert_eq!(cell, None);
                    assert!(!app_mouse_press_reports_from_snapshot(true, cell));
                    let route = app_mouse_frame_route(true, || cell, || cell, Some((3, 7)));
                    assert_eq!(route.current, None);
                    assert_eq!(route.release, Some((3, 7)));
                }
            }
        }
        assert!(seen.into_iter().all(|seen| seen));
    }

    #[test]
    fn middle_paste_synthetic_press_cannot_migrate_to_raw_on_release() {
        let mut terminal = crate::terminal::TerminalState::new(24, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ");
        let mut policy = crate::terminal::ProjectionPolicy::new();
        policy.set_block_spacing(true);
        policy.set_block_chrome(true, 4);
        policy.collapse(terminal.command_records()[0].sequence);
        let synthetic = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut crate::terminal::ProjectionViewState::new(),
        );
        let raw =
            terminal.projected_viewport(crate::terminal::HistoryProjection::identity(), false);
        let content = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(240.0, 480.0));
        let identity = |view: &crate::terminal::ProjectedViewport| MiddlePastePress {
            session_id: "same-session".into(),
            terminal: 7,
            projection: view.key(),
            content_rect: content,
            metrics: [10.0f32.to_bits(), 20.0f32.to_bits()],
        };
        let down = |pos| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Middle,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        };
        let up = |pos| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Middle,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut checked = 0;
        for row in 0..synthetic.rows() {
            let pos = egui::pos2(5.0, row as f32 * 20.0 + 10.0);
            if !pointer_is_block_decoration(pos, content, 10.0, 20.0, &synthetic) {
                continue;
            }
            checked += 1;
            let mut press = None;
            assert!(!track_middle_paste_gesture(
                &mut press,
                &identity(&synthetic),
                true,
                |point, _| !pointer_is_block_decoration(point, content, 10.0, 20.0, &synthetic),
                &[down(pos)],
                false,
                true
            ));
            assert!(press.is_none());
            assert!(raw
                .raw_anchor_at(crate::terminal::DisplayPoint::new(row, 0))
                .is_some());
            assert!(!track_middle_paste_gesture(
                &mut press,
                &identity(&raw),
                true,
                |_, _| true,
                &[up(pos)],
                true,
                false
            ));
            let route = app_mouse_frame_route(true, || None, || None, Some((4, 9)));
            assert_eq!(route.release, Some((4, 9)));
        }
        assert!(checked >= 4);
        let pos = egui::pos2(5.0, 10.0);
        let raw_identity = identity(&raw);
        for mutation in 0..6 {
            let mut press = None;
            assert!(!track_middle_paste_gesture(
                &mut press,
                &raw_identity,
                true,
                |_, _| true,
                &[down(pos)],
                false,
                true
            ));
            let mut release = raw_identity.clone();
            match mutation {
                0 => release.session_id.push('2'),
                1 => release.terminal += 1,
                2 => release.projection = synthetic.key(),
                3 => release.content_rect = release.content_rect.translate(egui::vec2(1.0, 0.0)),
                4 => release.metrics[1] = 21.0f32.to_bits(),
                _ => {}
            }
            assert_eq!(
                track_middle_paste_gesture(
                    &mut press,
                    &release,
                    true,
                    |_, _| true,
                    &[up(pos)],
                    true,
                    false
                ),
                mutation == 5
            );
            assert!(press.is_none());
        }
        let mut app_press = None;
        assert!(!track_middle_paste_gesture(
            &mut app_press,
            &raw_identity,
            false,
            |_, _| true,
            &[down(pos)],
            false,
            true
        ));
        assert!(!track_middle_paste_gesture(
            &mut app_press,
            &raw_identity,
            true,
            |_, _| true,
            &[up(pos)],
            true,
            false
        ));
        let mut interrupted = None;
        assert!(!track_middle_paste_gesture(
            &mut interrupted,
            &raw_identity,
            true,
            |_, _| true,
            &[down(pos)],
            false,
            true
        ));
        assert!(!track_middle_paste_gesture(
            &mut interrupted,
            &raw_identity,
            true,
            |_, _| true,
            &[egui::Event::WindowFocused(false), up(pos)],
            true,
            false
        ));
        let mut press = None;
        assert!(!track_middle_paste_gesture(
            &mut press,
            &raw_identity,
            true,
            |point, _| point.y > 20.0,
            &[down(pos), up(egui::pos2(5.0, 30.0))],
            true,
            false
        ));
    }

    fn middle_paste_event_test_surface() -> (
        crate::ui::TerminalRenderer,
        TerminalState,
        crate::terminal::ProjectedViewport,
        MiddlePastePress,
    ) {
        let mut terminal = TerminalState::new(24, 24);
        terminal.process_input(b"\x1b]133;A\x07$ \x1b]133;B\x07one\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ ");
        terminal.process_input(b"\x1b[?1000h");
        let mut policy = crate::terminal::ProjectionPolicy::new();
        policy.set_block_spacing(true);
        policy.set_block_chrome(true, 4);
        let viewport = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut crate::terminal::ProjectionViewState::new(),
        );
        let mut renderer = crate::ui::TerminalRenderer::new(
            14.0,
            0.0,
            1.0,
            crate::config::ScrollbarVisibility::Always,
            crate::theme::Theme::default(),
        );
        renderer.block_mode = true;
        renderer.char_width = 10.0;
        renderer.line_height = 20.0;
        let content = egui::Rect::from_min_size(egui::pos2(30.0, 40.0), egui::vec2(240.0, 480.0));
        renderer.last_content_rect = Some(content);
        let identity = MiddlePastePress {
            session_id: "event-local-session".into(),
            terminal: 7,
            projection: viewport.key(),
            content_rect: content,
            metrics: [10.0f32.to_bits(), 20.0f32.to_bits()],
        };
        (renderer, terminal, viewport, identity)
    }

    #[test]
    fn middle_paste_same_batch_outside_press_cannot_migrate_inside() {
        let (renderer, terminal, viewport, identity) = middle_paste_event_test_surface();
        let content = identity.content_rect;
        let eligible = |pos, modifiers| {
            middle_paste_event_eligible(&renderer, &terminal, &viewport, pos, modifiers)
        };
        let host = (0..viewport.rows())
            .map(|row| content.min + egui::vec2(5.0, row as f32 * 20.0 + 10.0))
            .find(|pos| eligible(*pos, Some(egui::Modifiers::NONE)))
            .expect("a real finished command row is host-owned");
        for outside in [
            egui::pos2(content.left() - 1.0, host.y),
            egui::pos2(content.right() + 1.0, host.y),
            egui::pos2(host.x, content.top() - 1.0),
            egui::pos2(host.x, content.bottom() + 1.0),
        ] {
            assert!(!eligible(outside, Some(egui::Modifiers::NONE)));
            let events = [
                egui::Event::PointerButton {
                    pos: outside,
                    button: egui::PointerButton::Middle,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: host,
                    button: egui::PointerButton::Middle,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let mut press = None;
            assert!(!track_middle_paste_gesture(
                &mut press, &identity, true, eligible, &events, true, false,
            ));
            assert!(press.is_none());
        }
    }

    #[test]
    fn middle_paste_same_batch_ownership_uses_each_button_events_shift() {
        let (renderer, terminal, viewport, identity) = middle_paste_event_test_surface();
        let content = identity.content_rect;
        let eligible = |pos, modifiers| {
            middle_paste_event_eligible(&renderer, &terminal, &viewport, pos, modifiers)
        };
        let mut points =
            (0..viewport.rows()).map(|row| content.min + egui::vec2(5.0, row as f32 * 20.0 + 10.0));
        let host = points
            .clone()
            .find(|pos| eligible(*pos, Some(egui::Modifiers::NONE)))
            .expect("a real finished command row is host-owned");
        let app = points
            .find(|pos| renderer.pointer_app_mouse_eligible_projected(&terminal, &viewport, *pos))
            .expect("the live prompt is app-owned");
        assert!(!eligible(app, Some(egui::Modifiers::NONE)));
        assert!(eligible(app, Some(egui::Modifiers::SHIFT)));
        for (origin, down_modifiers, target, up_modifiers, expected) in [
            (
                app,
                egui::Modifiers::NONE,
                host,
                egui::Modifiers::NONE,
                false,
            ),
            (
                app,
                egui::Modifiers::NONE,
                host,
                egui::Modifiers::SHIFT,
                false,
            ),
            (
                app,
                egui::Modifiers::NONE,
                app,
                egui::Modifiers::SHIFT,
                false,
            ),
            (
                app,
                egui::Modifiers::SHIFT,
                app,
                egui::Modifiers::NONE,
                false,
            ),
            (
                app,
                egui::Modifiers::SHIFT,
                app,
                egui::Modifiers::SHIFT,
                true,
            ),
            (
                host,
                egui::Modifiers::NONE,
                host,
                egui::Modifiers::NONE,
                true,
            ),
        ] {
            let events = [
                egui::Event::PointerButton {
                    pos: origin,
                    button: egui::PointerButton::Middle,
                    pressed: true,
                    modifiers: down_modifiers,
                },
                egui::Event::PointerButton {
                    pos: target,
                    button: egui::PointerButton::Middle,
                    pressed: false,
                    modifiers: up_modifiers,
                },
            ];
            let mut press = None;
            assert_eq!(
                track_middle_paste_gesture(
                    &mut press, &identity, true, eligible, &events, true, false,
                ),
                expected,
                "origin={origin:?} down={down_modifiers:?} target={target:?} up={up_modifiers:?}"
            );
            assert!(press.is_none());
        }
        // Native motion has no modifier payload. A sub-threshold movement
        // must not cancel a Shift-owned host gesture over an app mouse surface.
        let shifted_motion = [
            egui::Event::PointerButton {
                pos: app,
                button: egui::PointerButton::Middle,
                pressed: true,
                modifiers: egui::Modifiers::SHIFT,
            },
            egui::Event::PointerMoved(app + egui::vec2(0.5, 0.5)),
            egui::Event::PointerButton {
                pos: app + egui::vec2(0.5, 0.5),
                button: egui::PointerButton::Middle,
                pressed: false,
                modifiers: egui::Modifiers::SHIFT,
            },
        ];
        let mut press = None;
        assert!(track_middle_paste_gesture(
            &mut press,
            &identity,
            true,
            eligible,
            &shifted_motion,
            true,
            false,
        ));
        // Motion still cancels outside the content rectangle and cannot arm an
        // initially app-owned down, even when the eventual release uses Shift.
        for (down_modifiers, motion) in [
            (egui::Modifiers::NONE, app + egui::vec2(0.5, 0.5)),
            (egui::Modifiers::SHIFT, content.min - egui::vec2(1.0, 1.0)),
        ] {
            let events = [
                egui::Event::PointerButton {
                    pos: app,
                    button: egui::PointerButton::Middle,
                    pressed: true,
                    modifiers: down_modifiers,
                },
                egui::Event::PointerMoved(motion),
                shifted_motion[2].clone(),
            ];
            let mut press = None;
            assert!(!track_middle_paste_gesture(
                &mut press, &identity, true, eligible, &events, true, false,
            ));
        }
        // Host admission never consumes or cancels the separate PTY release.
        let route = app_mouse_frame_route(true, || None, || None, Some((4, 9)));
        assert_eq!(route.release, Some((4, 9)));
    }

    #[test]
    fn transformed_pointer_mapping_rejects_summary_and_reports_raw_grid_coordinates() {
        let mut terminal = crate::terminal::TerminalState::new(12, 6);
        terminal.process_input(
            b"\x1b]133;A\x07$ \x1b]133;C;id=fold\x07OUT\r\nMORE\x1b]133;D;0;id=fold\x07",
        );
        let zone_id = terminal.command_records().back().unwrap().sequence;
        let mut policy = crate::terminal::ProjectionPolicy::new();
        assert!(policy.collapse(zone_id));
        let mut view_state = crate::terminal::ProjectionViewState::new();
        let bottom = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut view_state,
        );
        view_state.set_offset(bottom.max_scroll_offset(), &bottom);
        let viewport = terminal.projected_viewport_with_state(
            crate::terminal::HistoryProjection::identity(),
            true,
            &policy,
            &mut view_state,
        );
        let summary_row = viewport
            .row_kinds()
            .iter()
            .position(|kind| {
                matches!(
                    kind,
                    crate::terminal::ProjectedRowKind::CollapsedSummary { .. }
                )
            })
            .expect("collapsed output should have a visible summary");
        let (live_row, raw_cell) = (0..viewport.rows())
            .find_map(|row| {
                viewport
                    .application_cell(crate::terminal::DisplayPoint::new(row, 0))
                    .map(|raw| (row, raw))
            })
            .expect("the transformed viewport should retain a live grid row");
        let char_width = 10.0;
        let line_height = 10.0;
        let rect = egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(
                viewport.columns() as f32 * char_width,
                viewport.rows() as f32 * line_height,
            ),
        );
        let pointer = |row| egui::pos2(5.0, row as f32 * line_height + 5.0);

        assert_eq!(
            application_cell_at_pointer(
                pointer(summary_row),
                rect,
                char_width,
                line_height,
                &viewport,
            ),
            None
        );
        assert_eq!(
            application_cell_at_pointer(
                pointer(live_row),
                rect,
                char_width,
                line_height,
                &viewport,
            ),
            Some(raw_cell)
        );

        let link = crate::link::Link {
            group: None,
            location: None,
            line: summary_row,
            col_start: 0,
            col_end: 1,
            link_type: crate::link::LinkType::Url,
            text: "https://example.test".to_owned(),
        };
        assert_eq!(
            link_at_pointer(
                &[link],
                pointer(summary_row),
                rect,
                char_width,
                line_height,
                &viewport,
            ),
            None
        );

        let live_link = crate::link::Link {
            group: None,
            location: None,
            line: live_row,
            col_start: 0,
            col_end: 1,
            link_type: crate::link::LinkType::Url,
            text: "https://visible.example.test".to_owned(),
        };
        assert_eq!(
            link_at_pointer(
                std::slice::from_ref(&live_link),
                pointer(live_row),
                rect,
                char_width,
                line_height,
                &viewport,
            ),
            Some(live_link)
        );

        assert!(!app_mouse_press_reports_from_snapshot(
            true,
            application_cell_at_pointer(
                pointer(summary_row),
                rect,
                char_width,
                line_height,
                &viewport,
            )
        ));
        assert!(app_mouse_press_reports_from_snapshot(
            true,
            application_cell_at_pointer(
                pointer(live_row),
                rect,
                char_width,
                line_height,
                &viewport,
            )
        ));

        let summary_route = app_mouse_frame_route(true, || None, || None, Some(raw_cell));
        assert_eq!(summary_route.current, None);
        assert_eq!(summary_route.release, Some(raw_cell));
    }

    #[test]
    fn inactive_mouse_capture_uses_only_its_last_raw_cell_for_release() {
        let last_raw_cell = (2, 7);
        let route = app_mouse_frame_route(
            false,
            || panic!("inactive capture must not project motion"),
            || panic!("inactive capture must not project release"),
            Some(last_raw_cell),
        );

        assert_eq!(route.current, None);
        assert_eq!(route.release, Some(last_raw_cell));
    }

    #[test]
    fn cell_mouse_edges_keep_their_positions_when_motion_follows_in_the_same_frame() {
        use super::{app_mouse_button, app_mouse_button_edge, app_mouse_edge_modifiers};
        use crate::terminal::HistoryProjection;

        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(80.0, 40.0));
        let mut terminal = crate::terminal::TerminalState::new(8, 4);
        terminal.process_input(b"\x1b[?1002;1006h");
        let viewport = terminal.projected_viewport(HistoryProjection::identity(), false);
        let cell = |position| application_cell_at_pointer(position, rect, 10.0, 10.0, &viewport);
        let press = egui::pos2(15.0, 5.0);
        let release = egui::pos2(35.0, 15.0);
        let latest = egui::pos2(75.0, 35.0);
        let control = egui::Modifiers {
            ctrl: true,
            ..Default::default()
        };
        let alt = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        let edge = |pos, pressed, modifiers| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers,
        };
        let events = [
            edge(press, true, control),
            edge(release, false, alt),
            egui::Event::PointerMoved(latest),
        ];
        let (press_position, press_modifiers) = app_mouse_button_edge(&events, 0, true).unwrap();
        let press_cell = cell(press_position).unwrap();
        let route = app_mouse_frame_route(
            true,
            || cell(latest),
            || app_mouse_button_edge(&events, 0, false).and_then(|(position, _)| cell(position)),
            Some(press_cell),
        );
        let release_cell = route.release.unwrap();
        assert_eq!(route.current, Some((3, 7)));
        assert_eq!(
            terminal
                .get_mouse_report(
                    app_mouse_button(0, press_modifiers),
                    press_cell.1,
                    press_cell.0
                )
                .as_deref(),
            Some(b"\x1b[<16;2;1M".as_slice()),
        );
        assert_eq!(
            terminal
                .get_mouse_release_report(
                    app_mouse_button(
                        0,
                        app_mouse_edge_modifiers(&events, 0, false, egui::Modifiers::NONE)
                    ),
                    release_cell.1,
                    release_cell.0,
                )
                .as_deref(),
            Some(b"\x1b[<8;4;2m".as_slice()),
        );
    }

    #[test]
    fn pointer_gone_cancels_a_held_workspace_drag_but_release_gets_one_frame_to_commit() {
        assert!(workspace_drag_pointer_cancelled(true, false, false));
        assert!(workspace_drag_pointer_cancelled(false, false, true));
        assert!(!workspace_drag_pointer_cancelled(true, false, true));
        assert!(!workspace_drag_pointer_cancelled(false, true, false));
    }

    #[test]
    fn long_command_notification_gates_mirror_anvil() {
        let config = crate::config::Config {
            notify_long_blocks: true,
            notify_long_block_threshold_ms: 10_000,
            ..crate::config::Config::default()
        };

        // Long enough, unwatched, real command: notify.
        assert!(should_notify_long_command(
            &config,
            Some("cargo build"),
            Some(10_000),
            false,
        ));
        // Below the threshold, or with no measured duration: stay silent.
        assert!(!should_notify_long_command(
            &config,
            Some("cargo build"),
            Some(9_999),
            false,
        ));
        assert!(!should_notify_long_command(
            &config,
            Some("cargo build"),
            None,
            false,
        ));
        // anvil's background blocks carry an empty command line and never
        // notify; the same holds for a missing or whitespace-only command.
        assert!(!should_notify_long_command(
            &config,
            None,
            Some(60_000),
            false
        ));
        assert!(!should_notify_long_command(
            &config,
            Some("   "),
            Some(60_000),
            false,
        ));
        // A completion the user watched on a focused visible pane is silent.
        assert!(!should_notify_long_command(
            &config,
            Some("cargo build"),
            Some(60_000),
            true,
        ));
        assert_eq!(
            should_notify_long_command(&config, Some("cargo build"), Some(10_000), false),
            jterm_core::notify::long_block_should_notify(10_000, 10_000, false, true)
        );

        let degraded = crate::terminal::CompletedCommandEvent {
            start_mark_seen: false,
            completion_provenance: crate::block_mode::CompletionProvenance::ShellReported,
            completed: crate::terminal::CompletedCommandOutput {
                id: "bare-d".into(),
                session_id: None,
                seq: None,
                started_at_ms: None,
                command: Some("cargo build".into()),
                cwd: None,
                exit_code: Some(0),
                duration_ms: Some(60_000),
                output: String::new(),
                output_available: true,
                truncated: false,
                total_bytes: 0,
                agent_generation: None,
            },
        };
        let mut window_started = std::time::Instant::now();
        let mut notifications_in_window = 0;
        maybe_notify_long_command(
            &config,
            &mut window_started,
            &mut notifications_in_window,
            &degraded,
            false,
        );
        assert_eq!(notifications_in_window, 0);

        let disabled = crate::config::Config {
            notify_long_blocks: false,
            ..config
        };
        assert!(!should_notify_long_command(
            &disabled,
            Some("cargo build"),
            Some(60_000),
            false,
        ));
    }

    #[test]
    fn notification_rate_window_resets_only_after_it_elapses() {
        let mut window_started = std::time::Instant::now();
        let mut in_window = super::MAX_NOTIFICATIONS_PER_WINDOW;

        // Inside the window the exhausted counter stays exhausted.
        roll_notification_rate_window(&mut window_started, &mut in_window);
        assert_eq!(in_window, super::MAX_NOTIFICATIONS_PER_WINDOW);

        // Once the window has elapsed the counter resets.
        window_started = std::time::Instant::now() - super::NOTIFICATION_RATE_WINDOW;
        roll_notification_rate_window(&mut window_started, &mut in_window);
        assert_eq!(in_window, 0);
        assert!(window_started.elapsed() < super::NOTIFICATION_RATE_WINDOW);
    }

    #[test]
    fn desktop_notification_queue_is_bounded_without_spending_failed_rate_slots() {
        let (production_tx, _production_rx) = desktop_notification_channel();
        for index in 0..DESKTOP_NOTIFICATION_QUEUE_CAPACITY {
            production_tx
                .try_send(DesktopNotification {
                    title: index.to_string(),
                    body: String::new(),
                })
                .unwrap();
        }
        assert!(matches!(
            production_tx.try_send(DesktopNotification {
                title: "overflow".to_string(),
                body: String::new(),
            }),
            Err(crossbeam_channel::TrySendError::Full(_))
        ));

        let (tx, rx) = crossbeam_channel::bounded(1);
        let mut window_started = std::time::Instant::now();
        let mut sent = 0;

        show_desktop_notification(
            Some(&tx),
            &mut window_started,
            &mut sent,
            "title".to_string(),
            "body".to_string(),
        );
        assert_eq!(sent, 1);
        let notification = rx.recv().unwrap();
        assert_eq!(notification.title, "title");
        assert_eq!(notification.body, "body");

        tx.try_send(DesktopNotification {
            title: "queue filler".to_string(),
            body: String::new(),
        })
        .unwrap();
        show_desktop_notification(
            Some(&tx),
            &mut window_started,
            &mut sent,
            "dropped".to_string(),
            "full queue".to_string(),
        );
        assert_eq!(sent, 1);

        drop(rx);
        show_desktop_notification(
            Some(&tx),
            &mut window_started,
            &mut sent,
            "dropped".to_string(),
            "closed queue".to_string(),
        );
        assert_eq!(sent, 1);
    }

    /// The confirmation trigger is now `jterm_core`'s, but it must trip at the
    /// same points ember's own predicate did — plus on an embedded paste
    /// marker, which is an injection attempt worth surfacing.
    #[test]
    fn risky_paste_detection_covers_newlines_and_large_single_lines() {
        use jterm_core::pty_input::{classify_paste, should_confirm};
        let risky = |text: &str| {
            should_confirm(
                &classify_paste(text),
                crate::app::state::PASTE_CONFIRM_THRESHOLD_BYTES,
            )
        };

        assert!(!risky("printf safe"));
        assert!(risky("first\nsecond"));
        assert!(risky(
            &"x".repeat(crate::app::state::PASTE_CONFIRM_THRESHOLD_BYTES + 1)
        ));
        assert!(!risky(
            &"x".repeat(crate::app::state::PASTE_CONFIRM_THRESHOLD_BYTES)
        ));
        assert!(risky("ok\x1b[201~rm -rf ~"));
    }

    #[test]
    fn clipboard_visual_spoofing_forces_confirmation_even_when_disabled() {
        let ordinary_unicode = jterm_core::pty_input::classify_paste("printf '雪🙂'");
        assert!(!paste_requires_confirmation(
            PasteOrigin::Clipboard,
            false,
            &ordinary_unicode,
            false,
        ));

        let hidden = jterm_core::pty_input::classify_paste("printf safe\u{202e}hidden");
        assert!(paste_requires_confirmation(
            PasteOrigin::Clipboard,
            false,
            &hidden,
            true,
        ));
    }

    #[test]
    fn paste_normalization_cannot_hide_enter_as_a_carriage_return() {
        use jterm_core::pty_input::{classify_paste, should_confirm};
        assert_eq!(
            normalized_paste_body("first\rsecond\r\nthird", false),
            "first\nsecond\nthird"
        );
        // A lone CR is an executable Enter, so it has to count as a second line
        // for the confirmation policy too.
        assert!(should_confirm(
            &classify_paste("printf risky\r"),
            crate::app::state::PASTE_CONFIRM_THRESHOLD_BYTES
        ));
    }

    #[test]
    fn bracketed_paste_cannot_embed_an_early_terminator() {
        use jterm_core::pty_input::{encode_paste, PasteModes};
        let paste = encode_paste(
            "safe\x1b[201~injected",
            PasteModes { bracketed: true },
            paste_policy(false),
        );
        assert_eq!(paste.bytes, b"\x1b[200~safeinjected\x1b[201~");
        assert_eq!(
            paste
                .bytes
                .windows(b"\x1b[201~".len())
                .filter(|window| *window == b"\x1b[201~")
                .count(),
            1
        );
        // The body kept for the confirmation modal is already defused, so the
        // preview shows exactly what the shell will receive.
        assert_eq!(
            normalized_paste_body("safe\x1b[201~injected", false),
            "safeinjected"
        );
    }

    #[test]
    fn submitted_ui_command_places_enter_after_bracketed_paste() {
        use jterm_core::pty_input::{encode_paste, PasteModes};
        assert_eq!(
            encode_paste(
                "cd '/tmp'\n",
                PasteModes { bracketed: true },
                paste_policy(true)
            )
            .bytes,
            b"\x1b[200~cd '/tmp'\x1b[201~\r"
        );
        assert_eq!(
            encode_paste(
                "cd '/tmp'\n",
                PasteModes { bracketed: false },
                paste_policy(true)
            )
            .bytes,
            b"cd '/tmp'\r"
        );
    }

    /// An approved agent suggestion is still model output: it must be framed
    /// like any other payload so an embedded terminator cannot end the frame and
    /// leave the rest as typed commands. Its Enter stays outside the frame.
    #[test]
    fn a_submitted_agent_command_is_framed_and_cannot_break_out() {
        assert_eq!(
            encode_submitted_command("ls -la", true),
            b"\x1b[200~ls -la\x1b[201~\r"
        );
        assert_eq!(encode_submitted_command("ls -la", false), b"ls -la\r");
        assert_eq!(
            encode_submitted_command("ls\x1b[201~\rrm -rf ~", true),
            b"\x1b[200~ls\nrm -rf ~\x1b[201~\r"
        );
        // Nothing to run means nothing is written — not a bare Enter.
        assert!(encode_submitted_command("", true).is_empty());
    }

    /// One de-fanging pass is not a security boundary: `jterm_core` deletes a
    /// marker and resumes after it, so `ESC [` + `ESC[201~` + `201~` collapses
    /// into a *fresh* `ESC[201~`. The paths that keep control bytes (an approved
    /// agent command, the sidebar `cd`) would then frame that terminator and hand
    /// the shell an early frame close followed by executable lines. Exactly one
    /// terminator may ever leave these encoders.
    #[test]
    fn a_nested_paste_terminator_cannot_be_spliced_back_into_the_frame() {
        let terminators = |bytes: &[u8]| {
            bytes
                .windows(b"\x1b[201~".len())
                .filter(|window| *window == b"\x1b[201~")
                .count()
        };
        // Two levels of nesting; the payload after it is what a single pass
        // would have let the shell run.
        let nested = "\x1b[\x1b[\x1b[201~201~201~\rrm -rf ~";

        let submitted = encode_submitted_command(nested, true);
        assert_eq!(terminators(&submitted), 1, "{submitted:?}");
        assert_eq!(submitted, b"\x1b[200~\nrm -rf ~\x1b[201~\r");

        // Same for the body a paste keeps: no marker survives to be framed, and
        // the preview therefore shows what the shell will really receive.
        for submit_after_paste in [false, true] {
            let body = normalized_paste_body(nested, submit_after_paste);
            assert!(!body.contains("\x1b[201~"), "{body:?}");
            assert_eq!(
                normalized_paste_body(&body, submit_after_paste),
                body,
                "the stored body must be a fixed point of the encoder"
            );
        }
    }

    /// The shared prompt boundary strips terminal controls before either
    /// framing branch, while the local validation still rejects visual spoofing.
    #[test]
    fn control_preserving_prompt_policy_is_post_validation_only() {
        assert_eq!(normalized_paste_body("a\x1b[31mb", false), "a[31mb");
        assert_eq!(normalized_paste_body("a\x1b[31mb", true), "a[31mb");

        let sanitized = crate::review_text::sanitize_prompt_payload(
            "a\x1b[31mb",
            crate::review_text::MAX_PROMPT_INSERT_BYTES,
            crate::review_text::VisualSpoofDisposition::Reject,
        )
        .unwrap();
        assert_eq!(normalized_paste_body(&sanitized.text, true), "a[31mb");
        assert!(matches!(
            crate::review_text::sanitize_prompt_payload(
                "safe\u{2066}hidden",
                crate::review_text::MAX_PROMPT_INSERT_BYTES,
                crate::review_text::VisualSpoofDisposition::Reject,
            ),
            Err(crate::review_text::ReviewTextError::VisualSpoof)
        ));
        // Multiline payloads are never truncated: the modal, not silent
        // mangling, is what protects the user here.
        assert_eq!(normalized_paste_body("one\ntwo", false), "one\ntwo");
    }

    /// The stored body is what the accept path re-encodes, in whichever
    /// bracketed-paste mode is live *then*. Both framings must therefore be
    /// reachable from one pending paste, and re-encoding must be a fixed point
    /// so a backpressure retry sends the same bytes rather than a doubly
    /// processed payload.
    #[test]
    fn barrier_retry_reencodes_pending_paste_for_the_delivery_time_mode() {
        use jterm_core::pty_input::{encode_paste, PasteModes};
        let body = normalized_paste_body("echo one\r\necho \x1b[201~two", false);
        assert_eq!(body, "echo one\necho two");

        assert!(matches!(
            ensure_direct_paste_route_available(true, false),
            Err(PasteWriteError::Busy)
        ));
        assert!(matches!(
            ensure_direct_paste_route_available(false, true),
            Err(PasteWriteError::Busy)
        ));
        ensure_direct_paste_route_available(false, false).unwrap();

        // No framed bytes were staged while the route was blocked. A retry
        // after DECSET 2004 changes therefore uses the mode live *now*.
        let framed = encode_paste(&body, PasteModes { bracketed: true }, paste_policy(false));
        assert_eq!(framed.bytes, b"\x1b[200~echo one\necho two\x1b[201~");
        let unframed = encode_paste(&body, PasteModes { bracketed: false }, paste_policy(false));
        assert_eq!(unframed.bytes, body.as_bytes());

        assert_eq!(normalized_paste_body(&body, false), body);
        assert_eq!(
            encode_paste(
                &framed.echo_text,
                PasteModes { bracketed: true },
                paste_policy(false)
            )
            .bytes,
            framed.bytes
        );
    }

    #[test]
    fn synthetic_wheel_deltas_are_saturating_and_bounded() {
        assert_eq!(
            bounded_wheel_step_accumulate(0, f32::INFINITY, usize::MAX),
            64
        );
        assert_eq!(
            bounded_wheel_step_accumulate(0, f32::NEG_INFINITY, usize::MAX),
            -64
        );
        assert_eq!(bounded_wheel_step_accumulate(63, 1000.0, 512), 64);
        assert_eq!(bounded_wheel_step_accumulate(-63, -1000.0, 512), -64);
        assert_eq!(bounded_wheel_step_accumulate(7, f32::NAN, 512), 7);
    }

    #[test]
    fn line_wheel_fractions_emit_after_a_full_notch() {
        let mut acc = jterm_core::wheel::WheelAccumulator::default();
        assert_eq!(bounded_line_wheel_accumulate(&mut acc, 0, 0.4), 0);
        assert_eq!(bounded_line_wheel_accumulate(&mut acc, 0, 0.4), 0);
        assert_eq!(bounded_line_wheel_accumulate(&mut acc, 0, 0.4), 1);
        acc.reset();
        assert_eq!(bounded_line_wheel_accumulate(&mut acc, 63, 1000.0), 64);
        assert_eq!(bounded_line_wheel_accumulate(&mut acc, -63, -1000.0), -64);
    }

    #[test]
    fn point_wheel_fractions_use_cell_height_as_a_notch() {
        let mut acc = jterm_core::wheel::WheelAccumulator::default();
        assert_eq!(bounded_point_wheel_accumulate(&mut acc, 0, 4.0, 10.0), 0);
        assert_eq!(bounded_point_wheel_accumulate(&mut acc, 0, 4.0, 10.0), 0);
        assert_eq!(bounded_point_wheel_accumulate(&mut acc, 0, 4.0, 10.0), 1);
        assert_eq!(
            bounded_point_wheel_accumulate(&mut acc, 7, f32::NAN, 10.0),
            7
        );
        assert_eq!(bounded_point_wheel_accumulate(&mut acc, 7, 4.0, 0.0), 7);
    }

    #[test]
    fn touchpad_start_uses_its_real_travel_even_if_egui_only_changed_phase() {
        use egui::{Event, Modifiers, MouseWheelUnit, TouchPhase};
        let wheel = |dy: f32, phase, modifiers| Event::MouseWheel {
            unit: MouseWheelUnit::Point,
            delta: egui::vec2(0.0, dy),
            phase,
            modifiers,
        };
        let start = wheel(3.0, TouchPhase::Start, Modifiers::NONE);
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(start.clone());
        ctx.begin_pass(raw);
        let smoothed = ctx.input(|i| i.smooth_scroll_delta.y);
        ctx.end_pass().textures_delta.clear();
        assert_eq!(smoothed, 0.0);
        assert!(super::has_vertical_wheel_input(
            true,
            smoothed,
            std::slice::from_ref(&start)
        ));
        assert!(!super::has_vertical_wheel_input(false, smoothed, &[start]));
        assert!(!super::has_vertical_wheel_input(true, 1.0, &[]));
        for modifiers in [Modifiers::CTRL, Modifiers::SHIFT, Modifiers::COMMAND] {
            assert!(!super::has_vertical_wheel_input(
                true,
                0.0,
                &[wheel(3.0, TouchPhase::Start, modifiers)]
            ));
        }
        for dy in [0.0, f32::NAN, f32::INFINITY] {
            assert!(!super::has_vertical_wheel_input(
                true,
                0.0,
                &[wheel(dy, TouchPhase::Start, Modifiers::NONE)]
            ));
        }
        assert!(super::has_vertical_wheel_input(
            true,
            0.375,
            &[wheel(0.375, TouchPhase::Move, Modifiers::NONE)]
        ));
    }

    #[test]
    fn forwarded_alt_wheel_runs_preserve_order_fraction_and_wire_encodings() {
        use egui::{Event, Modifiers, MouseWheelUnit, TouchPhase};
        let event = |delta, alt| Event::MouseWheel {
            unit: MouseWheelUnit::Line,
            phase: TouchPhase::Move,
            delta: egui::vec2(0.0, delta),
            modifiers: Modifiers {
                alt,
                ..Default::default()
            },
        };
        let mut line = jterm_core::wheel::WheelAccumulator::default();
        let mut point = jterm_core::wheel::WheelAccumulator::default();
        let mut alt = None;
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 100.0));
        let geometry = super::MouseWheelGeometry {
            rect,
            line_height: 14.0,
            rows: 24,
        };
        let runs = super::mouse_wheel_runs(
            &mut line,
            &mut point,
            &mut alt,
            &[event(1.0, false), event(1.0, true), event(-1.0, false)],
            geometry,
            false,
            false,
        );
        assert_eq!(runs, vec![(false, 1), (true, 1), (false, -1)]);
        assert_eq!(
            super::mouse_wheel_runs(
                &mut line,
                &mut point,
                &mut alt,
                &[event(2.0, false), event(-1.0, false)],
                geometry,
                false,
                false
            ),
            vec![(false, 1)]
        );
        let capped = super::mouse_wheel_runs(
            &mut line,
            &mut point,
            &mut alt,
            &[event(1000.0, false), event(1000.0, true)],
            geometry,
            false,
            true,
        );
        assert_eq!(
            capped
                .iter()
                .map(|(_, steps)| steps.unsigned_abs())
                .sum::<usize>(),
            64
        );
        let mut terminal = TerminalState::new(20, 4);
        terminal.process_input(b"\x1b[?1000;1006h");
        let encode = |terminal: &TerminalState, runs: &[(bool, isize)]| {
            runs.iter()
                .flat_map(|(alt, steps)| {
                    terminal
                        .get_mouse_report(
                            (if *steps > 0 { 64 } else { 65 }) | if *alt { 8 } else { 0 },
                            1,
                            1,
                        )
                        .unwrap()
                        .repeat(steps.unsigned_abs())
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            encode(&terminal, &runs),
            b"\x1b[<64;2;2M\x1b[<72;2;2M\x1b[<65;2;2M"
        );
        terminal.process_input(b"\x1b[?1006l");
        assert_eq!(
            encode(&terminal, &runs),
            b"\x1b[M`\"\"\x1b[Mh\"\"\x1b[Ma\"\""
        );
        line.reset();
        point.reset();
        alt = None;
        assert!(super::mouse_wheel_runs(
            &mut line,
            &mut point,
            &mut alt,
            &[event(0.6, false), event(0.6, true)],
            geometry,
            false,
            true
        )
        .is_empty());
        assert_eq!(
            super::mouse_wheel_runs(
                &mut line,
                &mut point,
                &mut alt,
                &[event(0.5, true)],
                geometry,
                false,
                true
            ),
            vec![(true, 1)]
        );
        let mut blocked = event(0.6, true);
        if let Event::MouseWheel { modifiers, .. } = &mut blocked {
            modifiers.ctrl = true;
        }
        assert!(super::mouse_wheel_runs(
            &mut line,
            &mut point,
            &mut alt,
            &[blocked],
            geometry,
            false,
            true
        )
        .is_empty());
        assert!(super::mouse_wheel_runs(
            &mut line,
            &mut point,
            &mut alt,
            &[event(0.6, true)],
            geometry,
            false,
            true
        )
        .is_empty());
    }

    #[test]
    fn alternate_scroll_sends_cursor_keys_only_on_an_unfocused_mouse_alt_screen() {
        assert!(should_send_alternate_scroll(true, true, false, false, true));
        assert!(!should_send_alternate_scroll(
            false, true, false, false, true
        ));
        assert!(!should_send_alternate_scroll(
            true, false, false, false, true
        ));
        assert!(!should_send_alternate_scroll(true, true, true, false, true));
        assert!(!should_send_alternate_scroll(true, true, false, true, true));
        assert!(!should_send_alternate_scroll(
            true, true, false, false, false
        ));
        assert_eq!(alternate_scroll_cursor_bytes(2, false), b"\x1b[A\x1b[A");
        assert_eq!(alternate_scroll_cursor_bytes(-1, true), b"\x1bOB");
        assert!(alternate_scroll_cursor_bytes(0, false).is_empty());
    }
    fn encoded_test_png(width: u32, height: u32) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        let mut value = 0x1234_5678_u32;
        for _ in 0..width as usize * height as usize {
            value = value.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            pixels.extend_from_slice(&value.to_le_bytes());
        }

        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(&pixels, width, height, image::ExtendedColorType::Rgba8)
            .unwrap();
        png
    }

    fn kitty_packet_bodies(packet: &[u8]) -> Vec<&str> {
        std::str::from_utf8(packet)
            .unwrap()
            .split("\x1b\\")
            .filter(|body| !body.is_empty())
            .collect()
    }

    #[test]
    fn clipboard_request_guard_releases_the_single_flight_slot() {
        let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        drop(ClipboardRequestGuard(std::sync::Arc::clone(&in_flight)));
        assert!(!in_flight.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn osc52_slow_read_precedes_later_batch_refusals_on_its_own_route() {
        use std::sync::atomic::AtomicBool;
        let responses = ProtocolResponseSender::new(egui::Context::default());
        let other = ProtocolResponseSender::new(egui::Context::default());
        let terminal = Arc::new(ParkingMutex::new(TerminalState::new(80, 24)));
        let busy = Arc::new(AtomicBool::new(true));
        let mut rate_limit = Osc52ReadRateLimit::default();
        responses.begin_osc52_read();

        // Exercise the real UI service across separate pump calls. Even a
        // rate/availability refusal belongs behind the older clipboard read.
        for terminator in [b"\x07".as_slice(), b"\x1b\\".as_slice()] {
            crate::service_osc52_clipboard_query(
                false,
                &Arc::new(AtomicBool::new(true)),
                &busy,
                Arc::clone(&terminal),
                responses.clone(),
                terminator,
                &mut rate_limit,
            );
        }
        assert!(!responses.has_pending(), "no refusal may overtake the read");
        assert!(!other.defer_osc52_query(b"\x07"));
        crate::finish_osc52_clipboard_read(
            &responses,
            &std::sync::atomic::AtomicBool::new(true),
            "first",
            b"\x1b\\",
        );
        let bytes = responses.pending_bytes_for_test();
        assert_eq!(
            bytes,
            b"\x1b]52;c;Zmlyc3Q=\x1b\\\x1b]52;c;\x07\x1b]52;c;\x1b\\"
        );
        assert!(!responses.defer_osc52_query(b"\x07"));
        assert!(!other.has_pending());
    }

    #[test]
    fn osc5522_permission_revoked_while_reading_refuses_data_in_fifo_order() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let responses = ProtocolResponseSender::new(egui::Context::default());
        let other = ProtocolResponseSender::new(egui::Context::default());
        let allowed = AtomicBool::new(true);
        let older = b"older protocol response".to_vec();
        responses.enqueue_blocking(older.clone()).unwrap();
        let data = crate::clipboard_5522_response_for_mime("text/plain", b"secret");
        allowed.store(false, Ordering::Release);
        crate::send_osc5522_worker_response(&responses, &allowed, data);
        let mut expected = older;
        expected.extend(crate::osc_5522_packet("type=read:status=EPERM", None));
        assert_eq!(responses.pending_bytes_for_test(), expected);
        assert!(!other.has_pending());
    }

    #[test]
    fn osc5522_allowed_worker_preserves_exact_mime_response() {
        let responses = ProtocolResponseSender::new(egui::Context::default());
        let allowed = std::sync::atomic::AtomicBool::new(true);
        let response = crate::clipboard_5522_response_for_mime("image/png", &[0, 255, 1]);
        crate::send_osc5522_worker_response(&responses, &allowed, response.clone());
        assert_eq!(responses.pending_bytes_for_test(), response);
    }

    #[test]
    fn osc5522_revocation_also_replaces_worker_error_responses() {
        let responses = ProtocolResponseSender::new(egui::Context::default());
        let allowed = std::sync::atomic::AtomicBool::new(false);
        crate::send_osc5522_worker_response(
            &responses,
            &allowed,
            crate::osc_5522_packet("type=read:status=ENOSYS", None),
        );
        assert_eq!(
            responses.pending_bytes_for_test(),
            crate::osc_5522_packet("type=read:status=EPERM", None)
        );
    }

    #[test]
    fn osc52_permission_revoked_while_reading_refuses_secret_in_fifo_order() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let responses = ProtocolResponseSender::new(egui::Context::default());
        let read_allowed = AtomicBool::new(true);
        responses.begin_osc52_read();
        assert!(responses.defer_osc52_query(b"\x07"));
        // Config changes while the external clipboard owner is still serving
        // the read. Its eventual nonempty result must not cross the PTY.
        read_allowed.store(false, Ordering::Release);
        crate::finish_osc52_clipboard_read(&responses, &read_allowed, "secret", b"\x1b\\");
        let bytes = responses.pending_bytes_for_test();
        assert_eq!(bytes, b"\x1b]52;c;\x1b\\\x1b]52;c;\x07");
        assert!(!responses.defer_osc52_query(b"\x07"));
    }

    #[test]
    fn osc52_response_is_bounded_before_base64_allocation() {
        let normal = osc52_clipboard_response_with_limit("hello", 64, b"\x1b\\");
        assert_eq!(normal, b"\x1b]52;c;aGVsbG8=\x1b\\");
        let bel = osc52_clipboard_response_with_limit("hello", 64, b"\x07");
        assert_eq!(bel, b"\x1b]52;c;aGVsbG8=\x07");

        let capped = osc52_clipboard_response_with_limit(&"x".repeat(128), 16, b"\x1b\\");
        assert_eq!(capped, b"\x1b]52;c;\x1b\\");
        assert!(capped.len() <= 16);
        assert!(osc52_clipboard_response_with_limit("x", 4, b"\x1b\\").is_empty());
    }

    #[test]
    fn osc52_read_rate_limit_resets_after_its_window() {
        let base = std::time::Instant::now();
        let mut rate_limit = Osc52ReadRateLimit {
            window_started: base,
            reads_in_window: 0,
        };
        for _ in 0..MAX_OSC52_READS_PER_WINDOW {
            assert!(rate_limit.allows(base));
        }
        assert!(!rate_limit.allows(base));
        assert!(rate_limit.allows(base + OSC52_READ_RATE_WINDOW));
        assert_eq!(rate_limit.reads_in_window, 1);
    }

    #[test]
    fn mouse_modifier_edges_preserve_event_snapshots_and_shift_ownership() {
        use super::{app_mouse_button, app_mouse_edge_modifiers};
        let press = egui::Modifiers {
            ctrl: true,
            alt: true,
            ..Default::default()
        };
        let release = egui::Modifiers {
            shift: true,
            ..press
        };
        let events = [
            egui::Event::PointerButton {
                pos: egui::Pos2::ZERO,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: press,
            },
            egui::Event::PointerButton {
                pos: egui::Pos2::ZERO,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: release,
            },
        ];
        let down = app_mouse_edge_modifiers(&events, 2, true, egui::Modifiers::NONE);
        let up = app_mouse_edge_modifiers(&events, 2, false, egui::Modifiers::NONE);
        assert_eq!(app_mouse_button(2, down), 26);
        assert_eq!(app_mouse_button(2 | 32, up), 62);
        assert_eq!(app_mouse_button(2, up), 30);
        assert!(mouse_press_reports_to_app(true, down.shift, true, false));
        assert!(!mouse_press_reports_to_app(true, up.shift, true, false));
        // A Shift-started selection stays local even when Shift is later lifted.
        assert_eq!(captured_release_button(Some((false, 2)), &[2], false), None);
        // Conversely a captured app gesture still releases after Shift is added.
        assert_eq!(
            captured_release_button(Some((true, 2)), &[2], false),
            Some(2)
        );
        for cancel in [egui::Event::PointerGone, egui::Event::WindowFocused(false)] {
            let snapshot = app_mouse_edge_modifiers(&[cancel], 2, false, release);
            assert_eq!(app_mouse_button(2, snapshot), 30);
            assert_eq!(
                captured_release_button(Some((true, 2)), &[], false),
                Some(2)
            );
        }
        assert_eq!(
            app_mouse_button(
                0,
                egui::Modifiers {
                    mac_cmd: true,
                    command: true,
                    ..Default::default()
                }
            ),
            0
        );
    }

    #[test]
    fn mouse_drag_reports_require_the_press_time_capture() {
        assert_eq!(reported_capture_button(None), None);
        assert_eq!(reported_capture_button(Some((false, 0))), None);
        assert_eq!(reported_capture_button(Some((true, 2))), Some(2));

        assert_eq!(captured_release_button(None, &[0], false), None);
        assert_eq!(captured_release_button(Some((false, 0)), &[0], false), None);
        assert_eq!(captured_release_button(Some((true, 0)), &[2], true), None);
        assert_eq!(
            captured_release_button(Some((true, 0)), &[0], false),
            Some(0)
        );
        // Some backends only report the button-up state after the pointer
        // leaves the window. The captured last cell still receives release.
        assert_eq!(
            captured_release_button(Some((true, 2)), &[], false),
            Some(2)
        );
    }

    #[test]
    fn captured_mouse_route_uses_current_dimensions_after_output_and_resize() {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 80.0));
        let pointer = egui::pos2(99.0, 79.0);
        let mut terminal = crate::terminal::TerminalState::new(10, 8);
        terminal.process_input(b"\x1b[?1000h\x1b[?1006h");

        let (cols, rows) = terminal.get_dimensions();
        let press_cell =
            mouse_cell_for_current_dimensions(Some(pointer), None, rect, 10.0, 10.0, cols, rows);
        assert_eq!(press_cell, (7, 9));
        assert_eq!(
            terminal.get_mouse_report(0, press_cell.1, press_cell.0),
            Some(b"\x1b[<0;10;8M".to_vec())
        );

        // Ordinary PTY output does not retire the captured sequence. After a
        // resize, an outside-window release uses the captured last cell but
        // clamps it to the origin terminal's current dimensions.
        terminal.process_batch(b"output");
        terminal.on_resize(4, 3);
        let (cols, rows) = terminal.get_dimensions();
        let release_cell =
            mouse_cell_for_current_dimensions(None, Some(press_cell), rect, 10.0, 10.0, cols, rows);
        assert_eq!(release_cell, (2, 3));
        assert_eq!(
            terminal.get_mouse_release_report(0, release_cell.1, release_cell.0),
            Some(b"\x1b[<0;4;3m".to_vec())
        );
    }

    #[test]
    fn captured_mouse_route_survives_alt_screen_swap_with_current_dimensions() {
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(80.0, 40.0));
        let pointer = egui::pos2(79.0, 39.0);
        let mut terminal = crate::terminal::TerminalState::new(8, 4);
        terminal.process_input(b"\x1b[?1000h\x1b[?1006h");
        let press_cell =
            mouse_cell_for_current_dimensions(Some(pointer), None, rect, 10.0, 10.0, 8, 4);
        let press = terminal
            .get_mouse_report(0, press_cell.1, press_cell.0)
            .unwrap();

        terminal.process_input(b"\x1b[?47h");
        terminal.on_resize(3, 2);
        let (cols, rows) = terminal.get_dimensions();
        let release_cell = mouse_cell_for_current_dimensions(
            Some(pointer),
            Some(press_cell),
            rect,
            10.0,
            10.0,
            cols,
            rows,
        );
        let release = terminal
            .get_mouse_release_report(0, release_cell.1, release_cell.0)
            .unwrap();

        assert_eq!(press, b"\x1b[<0;8;4M");
        assert_eq!(release_cell, (1, 2));
        assert_eq!(release, b"\x1b[<0;3;2m");
    }

    #[test]
    fn mouse_same_point_clicks_can_straddle_frames() {
        use super::same_point_primary_tail;

        let pos = egui::pos2(35.5, 73.25);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for (events, expected) in [
            ("d", 0),
            ("du", 0),
            ("ud", 1),
            ("dud", 1),
            ("udu", 2),
            ("dudu", 2),
            ("ududu", 4),
        ] {
            let started_here = events.starts_with('d');
            let events: Vec<_> = events.chars().map(|ch| button(ch == 'd')).collect();
            assert_eq!(
                same_point_primary_tail(&events, pos, started_here),
                expected
            );
            assert_eq!(same_point_primary_tail(&events, pos, !started_here), 0);
        }
        let repeated = [true, false, true, false]
            .map(|pressed| [egui::Event::MouseMoved(egui::Vec2::ZERO), button(pressed)]);
        assert_eq!(same_point_primary_tail(&repeated.concat(), pos, true), 2);
        for change in [
            egui::Event::PointerGone,
            egui::Event::MouseMoved(egui::vec2(1.0, 0.0)),
            egui::Event::PointerMoved(egui::pos2(36.0, pos.y)),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::CTRL,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ] {
            let events = [button(false), change.clone(), button(true), button(false)];
            assert_eq!(same_point_primary_tail(&events, pos, false), 0);
            let events = [button(false), button(true), change, button(false)];
            assert_eq!(same_point_primary_tail(&events, pos, false), 0);
        }
    }

    #[test]
    fn mouse_click_tail_survives_backpressure_and_a_later_release() {
        use super::queue_click_tail;
        use crate::app::state::PendingMouseControlKind::{Press, Release};

        for sent in [false, true] {
            for edges in [1, 2] {
                let mut controls = std::collections::VecDeque::new();
                let mut admitted = Vec::new();
                let mut accepted = sent;
                if sent {
                    admitted.push(b'd');
                } else {
                    queue_mouse_control(&mut controls, Press, b"d".to_vec());
                }
                let held = queue_click_tail(&mut controls, b"u", b"d", edges);
                assert_eq!(held, edges == 1);
                if held {
                    queue_mouse_control(&mut controls, Release, b"u".to_vec());
                }
                assert!(controls.len() <= 2);
                assert_eq!(
                    flush_pending_mouse_controls(&mut controls, &mut accepted, |_| Err(())),
                    Err(())
                );
                flush_pending_mouse_controls(&mut controls, &mut accepted, |bytes| {
                    admitted.extend_from_slice(bytes);
                    Ok::<_, ()>(())
                })
                .unwrap();
                assert_eq!(admitted, b"dudu");
                assert!(accepted && controls.is_empty());
            }
        }
    }

    #[test]
    fn mouse_control_edges_remain_ordered_and_gate_lossy_reports() {
        use crate::app::state::PendingMouseControlKind::{Press, Release};

        let mut controls = std::collections::VecDeque::new();
        queue_mouse_control(&mut controls, Press, b"press".to_vec());
        queue_mouse_control(&mut controls, Release, b"release".to_vec());
        queue_mouse_control(&mut controls, Press, b"duplicate".to_vec());
        assert_eq!(controls.len(), 2);
        assert_eq!(controls[0].kind, Press);
        assert_eq!(controls[1].kind, Release);

        assert!(!mouse_sequence_allows_lossy(true, false, false, false));
        assert!(mouse_sequence_allows_lossy(true, true, false, true));
        assert!(!mouse_sequence_allows_lossy(true, true, true, true));
        assert!(!mouse_sequence_is_complete(true, true, true, false));
        assert!(mouse_sequence_is_complete(true, true, true, true));
        assert!(mouse_sequence_is_complete(false, false, true, true));
    }

    #[test]
    fn backpressured_mouse_edges_stay_at_the_front_until_both_are_accepted() {
        use crate::app::state::PendingMouseControlKind::{Press, Release};

        let mut controls = std::collections::VecDeque::new();
        queue_mouse_control(&mut controls, Press, b"press".to_vec());
        queue_mouse_control(&mut controls, Release, b"release".to_vec());
        let mut press_accepted = false;

        let blocked: Result<(), ()> =
            flush_pending_mouse_controls(&mut controls, &mut press_accepted, |_| Err(()));
        assert_eq!(blocked, Err(()));
        assert!(!press_accepted);
        assert_eq!(controls.len(), 2);

        let mut admitted = Vec::new();
        flush_pending_mouse_controls(&mut controls, &mut press_accepted, |bytes| {
            admitted.extend_from_slice(bytes);
            Ok::<_, ()>(())
        })
        .unwrap();
        assert_eq!(admitted, b"pressrelease");
        assert!(press_accepted);
        assert!(controls.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn queued_pixel_mouse_edges_retire_behind_protocol_barrier_after_rescale() {
        use super::{flush_mouse_controls, mouse_capture_is_complete, MouseReportSpace};
        use crate::app::state::{PendingMouseControlKind, TerminalMouseCapture};
        use crate::terminal::PtyWindowPixels;
        let ctx = egui::Context::default();
        let shell = crate::shell::ShellSession::new_with_cwd(
            12,
            8,
            None,
            None,
            None,
            Some(&["/bin/sh".into(), "-c".into(), "read line".into()]),
            crate::runtime_wake::egui_wake(ctx.clone()),
        )
        .unwrap();
        let mut terminal = crate::terminal::TerminalState::new(12, 8);
        terminal.enable_pixel_mouse();
        terminal.process_input(b"\x1b[?1002;1016h");
        let geometry = PtyWindowPixels {
            grid: (12, 8),
            pixels: (120, 144),
        };
        terminal.install_pty_window_pixels(Some(geometry));
        let mut capture = TerminalMouseCapture {
            session_id: "mouse-session".into(),
            reported_to_app: true,
            button: 0,
            last_modifiers: egui::Modifiers::NONE,
            write_tx: shell.write_sender(),
            protocol_responses: crate::session_manager::ProtocolResponseSender::new(ctx),
            content_rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(120.0, 144.0)),
            char_width: 10.0,
            line_height: 18.0,
            report_space: Some(MouseReportSpace::for_terminal(&terminal)),
            last_position: Some(jterm_engine::mouse::MousePosition::Pixel { x: 35, y: 47 }),
            terminal: std::sync::Arc::new(parking_lot::Mutex::new(terminal)),
            pending_controls: std::collections::VecDeque::new(),
            press_accepted: false,
            release_observed: false,
            local_selection_cancelled: false,
        };
        queue_mouse_control(
            &mut capture.pending_controls,
            PendingMouseControlKind::Press,
            b"\x1b[<0;36;48M".to_vec(),
        );
        let barriers = crate::session_manager::SessionInputBarriers::default();
        let _protocol = barriers.acquire(capture.session_id.clone());
        assert!(!flush_mouse_controls(&mut capture, &barriers).unwrap());
        assert_eq!(capture.pending_controls.len(), 1);
        capture
            .terminal
            .lock()
            .install_pty_window_pixels(Some(PtyWindowPixels {
                pixels: (240, 288),
                ..geometry
            }));
        assert!(flush_mouse_controls(&mut capture, &barriers).unwrap());
        assert!(capture.pending_controls.is_empty());
        assert!(!capture.press_accepted);
        assert!(!mouse_capture_is_complete(&capture));
        assert!(capture.reported_to_app);
        capture.release_observed = true;
        assert!(mouse_capture_is_complete(&capture));
    }

    #[test]
    fn slow_osc_paste_holds_click_edges_and_drops_wheel_until_its_reply_is_ahead() {
        use crate::app::state::PendingMouseControlKind::{Press, Release};

        let barriers = crate::session_manager::SessionInputBarriers::default();
        let responses =
            crate::session_manager::ProtocolResponseSender::new(egui::Context::default());
        let guard = barriers.acquire("mouse-session".to_owned());
        let mut controls = std::collections::VecDeque::new();
        queue_mouse_control(&mut controls, Press, b"click".to_vec());
        queue_mouse_control(&mut controls, Release, b"release".to_vec());
        let mut press_accepted = false;
        let mut admitted = Vec::new();

        let producer_blocked =
            mouse_protocol_input_is_blocked("mouse-session", &barriers, &responses);
        if !producer_blocked {
            flush_pending_mouse_controls(&mut controls, &mut press_accepted, |bytes| {
                admitted.extend_from_slice(bytes);
                Ok::<_, ()>(())
            })
            .unwrap();
        }
        assert!(admitted.is_empty());
        assert_eq!(controls.len(), 2, "click/release are durable edges");
        assert!(!mouse_lossy_reports_allowed(producer_blocked, true));

        // Publication happens before the producer guard is released. Even
        // after release, a backpressured protocol response remains the gate.
        responses.try_enqueue(b"paste reply".to_vec()).unwrap();
        drop(guard);
        assert!(mouse_protocol_input_is_blocked(
            "mouse-session",
            &barriers,
            &responses
        ));
        assert!(!mouse_lossy_reports_allowed(true, true));

        // Once that route has no producer or pending response, the original
        // stateful sequence is admitted in order; lossy wheel becomes eligible.
        let drained_responses =
            crate::session_manager::ProtocolResponseSender::new(egui::Context::default());
        let blocked =
            mouse_protocol_input_is_blocked("mouse-session", &barriers, &drained_responses);
        assert!(!blocked);
        flush_pending_mouse_controls(&mut controls, &mut press_accepted, |bytes| {
            admitted.extend_from_slice(bytes);
            Ok::<_, ()>(())
        })
        .unwrap();
        assert_eq!(admitted, b"clickrelease");
        assert!(press_accepted);
        assert!(mouse_lossy_reports_allowed(blocked, true));
    }

    #[test]
    fn prior_render_cursor_bytes_keep_their_route_and_precede_current_input() {
        let mut target = Some(17);
        let mut cursor = b"\x1b[C".to_vec();
        let (routed_to, mut ordered) =
            take_tagged_cursor_move(&mut target, &mut cursor).expect("tagged cursor input");
        assert_eq!(routed_to, 17);
        ordered.extend_from_slice("中".as_bytes());
        ordered.push(0x03);
        assert_eq!(
            ordered,
            [b"\x1b[C".as_slice(), "中".as_bytes(), &[0x03]].concat()
        );
        assert!(target.is_none());
        assert!(cursor.is_empty());

        let mut stale_target = None;
        let mut stale = b"\x1b[D".to_vec();
        assert!(take_tagged_cursor_move(&mut stale_target, &mut stale).is_none());
        assert!(stale.is_empty());
    }

    #[test]
    fn captured_primary_release_never_falls_back_to_the_replacement_terminal() {
        assert_eq!(
            primary_copy_route(Some((false, false, 0)), true, true),
            PrimaryCopyRoute::CapturedLocal
        );
        assert_eq!(
            primary_copy_route(Some((true, false, 0)), true, true),
            PrimaryCopyRoute::SuppressCaptured
        );
        assert_eq!(
            primary_copy_route(Some((false, true, 0)), true, true),
            PrimaryCopyRoute::SuppressCaptured
        );
        assert_eq!(
            primary_copy_route(None, false, true),
            PrimaryCopyRoute::Generic
        );
        assert_eq!(
            primary_copy_route(Some((true, false, 2)), true, false),
            PrimaryCopyRoute::None
        );
    }

    #[test]
    fn osc_5522_response_chunks_data_at_4096_bytes() {
        let data = vec![0x5a; OSC_5522_DATA_CHUNK_BYTES + 1];
        let response = clipboard_5522_response_for_mime("application/octet-stream", &data);
        let response = String::from_utf8(response).unwrap();
        let packets: Vec<&str> = response
            .split("\x1b\\")
            .filter(|packet| packet.contains("status=DATA"))
            .collect();
        assert_eq!(packets.len(), 2);

        let decoded: Vec<Vec<u8>> = packets
            .iter()
            .map(|packet| {
                let payload = packet.rsplit_once(';').unwrap().1;
                base64::engine::general_purpose::STANDARD
                    .decode(payload)
                    .unwrap()
            })
            .collect();
        assert_eq!(decoded[0].len(), OSC_5522_DATA_CHUNK_BYTES);
        assert_eq!(decoded[1].len(), 1);
        assert_eq!(decoded.concat(), data);
        assert_eq!(response.matches("status=OK").count(), 1);
        assert_eq!(response.matches("status=DONE").count(), 1);
    }

    #[test]
    fn osc_5522_response_rejects_data_over_policy_limit() {
        let response = clipboard_5522_response_for_mime_with_limit("text/plain", b"12345", 4);
        assert_eq!(
            String::from_utf8(response).unwrap(),
            "\x1b]5522;type=read:status=EPERM\x1b\\"
        );
    }

    #[test]
    fn kitty_png_payload_uses_standard_bounded_chunks_and_put() {
        let png = encoded_test_png(64, 64);
        let packet = kitty_graphics_payload("image/png", &png).unwrap();
        let bodies = kitty_packet_bodies(&packet);
        assert!(
            bodies.len() >= 3,
            "expected multiple transfer chunks plus put"
        );

        let transfer_bodies = &bodies[..bodies.len() - 1];
        let mut encoded = String::new();
        let mut image_id = None;
        for (index, body) in transfer_bodies.iter().enumerate() {
            let body = body.strip_prefix("\x1b_G").unwrap();
            let (control, payload) = body.split_once(';').unwrap();
            assert!(payload.len() <= KITTY_BASE64_CHUNK_BYTES);
            let expected_more = u8::from(index + 1 < transfer_bodies.len());
            let expected_more_control = format!("m={expected_more}");
            assert!(control.split(',').any(|part| part == expected_more_control));

            if index == 0 {
                assert!(control.split(',').any(|part| part == "a=t"));
                assert!(control.split(',').any(|part| part == "f=100"));
                image_id = control
                    .split(',')
                    .find_map(|part| part.strip_prefix("i="))
                    .map(str::to_owned);
            } else {
                assert_eq!(control, expected_more_control);
            }
            encoded.push_str(payload);
        }

        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&encoded)
                .unwrap(),
            png
        );
        let expected_put = format!("\x1b_Ga=p,i={}", image_id.unwrap());
        assert_eq!(bodies.last().copied(), Some(expected_put.as_str()));
    }

    #[test]
    fn kitty_png_payload_marks_a_single_transfer_final_and_keeps_padding() {
        let mut png = encoded_test_png(1, 1);
        while png.len().is_multiple_of(3) {
            png.push(0);
        }
        let packet = kitty_graphics_payload("image/png", &png).unwrap();
        let bodies = kitty_packet_bodies(&packet);
        assert_eq!(bodies.len(), 2);
        let (_, payload) = bodies[0].split_once(';').unwrap();
        assert!(bodies[0].contains("a=t,f=100"));
        assert!(bodies[0].contains("m=0"));
        assert!(payload.ends_with('='));
        assert!(bodies[1].contains("a=p"));
    }

    #[test]
    fn kitty_image_paste_rejects_non_png_and_invalid_png() {
        assert!(kitty_graphics_payload("image/jpeg", b"\xff\xd8\xff\xe0").is_none());
        assert!(kitty_graphics_payload("image/png", b"not a png").is_none());
    }

    #[test]
    fn copy_event_becomes_ctrl_c_key_event() {
        let modifiers = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };

        let event = shortcut_event_to_key_event(&egui::Event::Copy, modifiers)
            .expect("copy event should map to a key event");

        assert_eq!(
            event,
            egui::Event::Key {
                key: egui::Key::C,
                physical_key: Some(egui::Key::C),
                pressed: true,
                repeat: false,
                modifiers,
            }
        );
    }

    #[test]
    fn paste_event_becomes_ctrl_shift_v_key_event_when_restored() {
        let modifiers = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        let mut events = vec![egui::Event::Paste("ignored clipboard payload".to_owned())];

        normalize_terminal_shortcut_events(&mut events, modifiers, true, false, false);

        assert_eq!(
            events,
            vec![egui::Event::Key {
                key: egui::Key::V,
                physical_key: Some(egui::Key::V),
                pressed: true,
                repeat: false,
                modifiers,
            }]
        );
    }

    #[test]
    fn link_press_limits_plain_clicks_to_sandbox_intent() {
        let native_ctrl = egui::Modifiers::CTRL | egui::Modifiers::COMMAND;
        let origin = egui::pos2(10.0, 10.0);
        for (modifiers, expected) in [
            (native_ctrl, Some(LinkPressIntent::Control)),
            (egui::Modifiers::CTRL, Some(LinkPressIntent::Control)),
            (native_ctrl | egui::Modifiers::SHIFT, None),
            (native_ctrl | egui::Modifiers::ALT, None),
            (native_ctrl | egui::Modifiers::MAC_CMD, None),
            (egui::Modifiers::COMMAND | egui::Modifiers::MAC_CMD, None),
            (egui::Modifiers::NONE, Some(LinkPressIntent::Sandbox)),
        ] {
            let ctx = egui::Context::default();
            let mut press = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events: vec![
                        egui::Event::ModifiersChanged(modifiers),
                        egui::Event::PointerButton {
                            pos: origin,
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers,
                        },
                    ],
                    ..Default::default()
                },
                |ui| press = ui.input(link_activation_press),
            );
            output.textures_delta.clear();
            assert_eq!(press, Some((expected, false, origin)), "{modifiers:?}");
        }
    }

    #[test]
    fn ctrl_click_activation_and_hover_require_ctrl_only_modifiers() {
        use crate::link::LinkType::{FilePath, IpAddress, Url};

        assert!(super::ctrl_only_modifiers(egui::Modifiers::CTRL));
        assert!(super::ctrl_only_modifiers(
            egui::Modifiers::CTRL | egui::Modifiers::COMMAND
        ));
        assert!(!super::ctrl_only_modifiers(egui::Modifiers::NONE));
        assert!(!super::ctrl_only_modifiers(
            egui::Modifiers::CTRL | egui::Modifiers::SHIFT
        ));
        assert!(!super::ctrl_only_modifiers(
            egui::Modifiers::CTRL | egui::Modifiers::ALT
        ));
        assert!(LinkPressIntent::Control.accepts(FilePath, false));
        assert!(!LinkPressIntent::Control.accepts(FilePath, true));
        assert!(LinkPressIntent::Control.accepts(Url, true));
        assert!(LinkPressIntent::Control.accepts(IpAddress, false));
    }

    #[test]
    fn ctrl_link_press_keeps_event_modifiers_and_position_within_one_frame() {
        let ctx = egui::Context::default();
        let origin = egui::pos2(10.0, 10.0);
        let moved = origin + egui::vec2(1.0, 1.0);
        let mut press = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                events: vec![
                    egui::Event::ModifiersChanged(egui::Modifiers::CTRL | egui::Modifiers::COMMAND),
                    egui::Event::PointerButton {
                        pos: origin,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
                    },
                    egui::Event::ModifiersChanged(egui::Modifiers::NONE),
                    egui::Event::PointerMoved(moved),
                    egui::Event::PointerButton {
                        pos: moved,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                ui.input(|input| {
                    assert!(!input.modifiers.ctrl);
                    assert!(!input.pointer.any_down());
                    assert!(input.pointer.button_released(egui::PointerButton::Primary));
                    press = link_activation_press(input);
                });
            },
        );
        output.textures_delta.clear();
        assert_eq!(press, Some((Some(LinkPressIntent::Control), false, origin)));
    }

    #[test]
    fn ctrl_link_release_uses_press_target_and_drag_or_multiclick_cancels() {
        let origin = egui::pos2(10.0, 10.0);
        assert!(!link_activation_dragged(origin, egui::pos2(12.0, 11.0)));
        assert!(link_activation_dragged(origin, egui::pos2(40.0, 10.0)));
        // Modifier state is intentionally absent: Ctrl-only eligibility was
        // decided at press, so releasing Ctrl before mouse-up cannot retarget.
        assert!(link_activation_release_allowed(
            "session-a",
            "session-a",
            false,
            false,
        ));
        assert!(!link_activation_release_allowed(
            "session-a",
            "session-b",
            false,
            false,
        ));
        assert!(!link_activation_release_allowed(
            "session-a",
            "session-a",
            true,
            false,
        ));
        assert!(!link_activation_release_allowed(
            "session-a",
            "session-a",
            false,
            true,
        ));
        assert!(!link_activation_ready(None, 1.0, 0.3));
        assert!(!link_activation_ready(Some(1.0), 1.29, 0.3));
        assert!(
            link_activation_ready(Some(1.0), 1.3, 0.3),
            "single-click open waits until a second click can no longer promote the gesture"
        );
    }

    #[test]
    fn host_link_press_suppresses_app_mouse_and_second_button_fails_closed() {
        assert!(mouse_press_reports_to_app(true, false, true, false));
        assert!(!mouse_press_reports_to_app(true, false, true, true));
        assert_eq!(
            primary_copy_route(Some((false, true, 0)), true, true),
            PrimaryCopyRoute::SuppressCaptured,
            "a consumed host-link release must not copy a stale local selection to PRIMARY"
        );
        assert!(!mouse_press_reports_to_app(true, true, true, false));
        assert!(!mouse_press_reports_to_app(true, false, false, false));

        assert!(mouse_capture_accepts_new_press(false));
        assert!(
            !mouse_capture_accepts_new_press(true),
            "left-down capture rejects an interleaved right/middle press instead of overwriting its release route"
        );
    }

    #[test]
    fn semantic_clipboard_events_are_dropped_when_not_restored() {
        let modifiers = egui::Modifiers::default();
        let mut events = vec![
            egui::Event::Copy,
            egui::Event::Paste("ignored".to_owned()),
            egui::Event::Text("a".to_owned()),
        ];

        normalize_terminal_shortcut_events(&mut events, modifiers, false, false, false);

        assert_eq!(events, vec![egui::Event::Text("a".to_owned())]);
    }

    #[test]
    fn settings_text_edit_keeps_semantic_clipboard_events() {
        let modifiers = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut events = vec![
            egui::Event::Copy,
            egui::Event::Cut,
            egui::Event::Paste("pasted API key".to_owned()),
        ];
        let expected = events.clone();

        normalize_terminal_shortcut_events(&mut events, modifiers, true, false, true);

        assert_eq!(events, expected);
    }

    #[test]
    fn semantic_paste_event_is_preserved_when_requested() {
        let modifiers = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut events = vec![egui::Event::Paste("ignored".to_owned())];

        normalize_terminal_shortcut_events(&mut events, modifiers, true, true, false);

        assert_eq!(events, vec![egui::Event::Paste("ignored".to_owned())]);
    }

    #[test]
    fn ctrl_shift_v_remains_explicit_text_paste_with_osc_5522_enabled() {
        let modifiers = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        let mut events = vec![egui::Event::Paste("clipboard text".to_owned())];

        normalize_terminal_shortcut_events(&mut events, modifiers, true, true, false);

        assert_eq!(
            events,
            vec![egui::Event::Key {
                key: egui::Key::V,
                physical_key: Some(egui::Key::V),
                pressed: true,
                repeat: false,
                modifiers,
            }]
        );
    }

    #[test]
    fn released_ctrl_shift_v_recovers_shift_for_text_paste_routing() {
        let event_modifiers = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        let mut events = vec![
            egui::Event::Paste("clipboard text".to_owned()),
            egui::Event::Key {
                key: egui::Key::V,
                physical_key: Some(egui::Key::V),
                pressed: false,
                repeat: false,
                modifiers: event_modifiers,
            },
        ];

        let recovered = semantic_paste_modifiers(&events, egui::Modifiers::NONE);
        normalize_terminal_shortcut_events(&mut events, recovered, true, true, false);

        assert!(events.iter().any(|event| {
            matches!(event,
                egui::Event::Key {
                    key: egui::Key::V,
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.ctrl && modifiers.shift
            )
        }));
        assert!(!events
            .iter()
            .any(|event| matches!(event, egui::Event::Paste(_))));
    }

    /// The raw_input_hook pipeline, minus the parts that need app state.
    fn normalize_shortcut_batch(
        events: &mut Vec<egui::Event>,
        batch_start: egui::Modifiers,
        preserve_paste_event: bool,
    ) {
        let event_modifiers = semantic_shortcut_modifiers(events, batch_start);
        let modifiers = semantic_paste_modifiers(events, event_modifiers);
        let restore = should_restore_terminal_shortcut_event(&egui::Context::default(), modifiers);
        normalize_terminal_shortcut_events(events, modifiers, restore, preserve_paste_event, false);
    }

    fn restored_key(events: &[egui::Event], wanted: egui::Key) -> Option<egui::Modifiers> {
        events.iter().find_map(|event| match event {
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } if *key == wanted => Some(*modifiers),
            _ => None,
        })
    }

    #[test]
    fn clipboard_chords_held_since_an_earlier_frame_reach_the_keymap() {
        // A typed chord: Ctrl and Shift went down in earlier frames, so this
        // batch has the semantic event and no ModifiersChanged at all.
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let ctrl_shift = egui::Modifiers {
            shift: true,
            ..ctrl
        };

        for (event, key, held) in [
            (egui::Event::Copy, egui::Key::C, ctrl_shift),
            (
                egui::Event::Paste("text".to_owned()),
                egui::Key::V,
                ctrl_shift,
            ),
            // Plain Ctrl+C must still reach the PTY as an interrupt.
            (egui::Event::Copy, egui::Key::C, ctrl),
        ] {
            for preserve_paste_event in [false, true] {
                let mut events = vec![event.clone()];
                normalize_shortcut_batch(&mut events, held, preserve_paste_event);
                assert_eq!(
                    restored_key(&events, key),
                    Some(held),
                    "{event:?} held={held:?} preserve={preserve_paste_event}: {events:?}"
                );
            }
        }
    }

    #[test]
    fn fast_copy_chord_keeps_its_press_time_modifiers() {
        // xdotool-style chord: presses and releases land in one batch, so the
        // batch ends with modifiers already cleared.
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let ctrl_shift = egui::Modifiers {
            shift: true,
            ..ctrl
        };
        let mut events = vec![
            egui::Event::ModifiersChanged(ctrl),
            egui::Event::ModifiersChanged(ctrl_shift),
            egui::Event::Copy,
            egui::Event::Key {
                key: egui::Key::C,
                physical_key: Some(egui::Key::C),
                pressed: false,
                repeat: false,
                modifiers: ctrl_shift,
            },
            egui::Event::ModifiersChanged(ctrl),
            egui::Event::ModifiersChanged(egui::Modifiers::NONE),
        ];

        normalize_shortcut_batch(&mut events, egui::Modifiers::NONE, false);

        assert_eq!(restored_key(&events, egui::Key::C), Some(ctrl_shift));
    }

    #[test]
    fn modifiers_do_not_survive_focus_loss_before_a_clipboard_event() {
        let ctrl_shift = egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        };
        let events = [egui::Event::WindowFocused(false), egui::Event::Copy];
        assert_eq!(
            semantic_shortcut_modifiers(&events, ctrl_shift),
            egui::Modifiers::NONE
        );
    }

    #[test]
    fn released_plain_ctrl_v_stays_an_osc_5522_paste_event() {
        let event_modifiers = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut events = vec![
            egui::Event::Paste("clipboard text".to_owned()),
            egui::Event::Key {
                key: egui::Key::V,
                physical_key: Some(egui::Key::V),
                pressed: false,
                repeat: false,
                modifiers: event_modifiers,
            },
        ];

        let recovered = semantic_paste_modifiers(&events, egui::Modifiers::NONE);
        normalize_terminal_shortcut_events(&mut events, recovered, true, true, false);

        assert!(events
            .iter()
            .any(|event| matches!(event, egui::Event::Paste(_))));
        assert!(!recovered.shift);
    }

    #[test]
    fn image_only_clipboard_restores_ctrl_v_after_ctrl_is_released() {
        let mut state = PasteKeyState::default();
        let expected_modifiers = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut events = vec![egui::Event::Key {
            key: egui::Key::V,
            physical_key: Some(egui::Key::V),
            pressed: false,
            repeat: false,
            // This is what arrives when Ctrl is released before V.
            modifiers: egui::Modifiers::NONE,
        }];

        assert!(restore_missing_image_paste_key_event(
            &mut events,
            &mut state
        ));
        assert_eq!(
            events[0],
            egui::Event::Key {
                key: egui::Key::V,
                physical_key: Some(egui::Key::V),
                pressed: true,
                repeat: false,
                modifiers: expected_modifiers,
            }
        );
    }

    #[test]
    fn image_paste_restoration_does_not_duplicate_existing_paste_input() {
        let mut state = PasteKeyState::default();
        let modifiers = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let mut events = vec![
            egui::Event::Key {
                key: egui::Key::V,
                physical_key: Some(egui::Key::V),
                pressed: true,
                repeat: false,
                modifiers,
            },
            egui::Event::Key {
                key: egui::Key::V,
                physical_key: Some(egui::Key::V),
                pressed: false,
                repeat: false,
                modifiers,
            },
        ];

        assert!(!restore_missing_image_paste_key_event(
            &mut events,
            &mut state
        ));
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn semantic_text_paste_suppresses_v_release_in_a_later_frame() {
        let mut state = PasteKeyState::default();
        let mut paste_frame = vec![egui::Event::Paste("clipboard text".to_owned())];
        assert!(!restore_missing_image_paste_key_event(
            &mut paste_frame,
            &mut state
        ));

        let mut release_frame = vec![egui::Event::Key {
            key: egui::Key::V,
            physical_key: Some(egui::Key::V),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        assert!(!restore_missing_image_paste_key_event(
            &mut release_frame,
            &mut state
        ));
        assert_eq!(release_frame.len(), 1);
        assert!(matches!(
            release_frame[0],
            egui::Event::Key {
                key: egui::Key::V,
                pressed: false,
                ..
            }
        ));
    }

    #[test]
    fn ordinary_v_press_suppresses_release_restoration_across_frames() {
        let mut state = PasteKeyState::default();
        let mut press_frame = vec![egui::Event::Key {
            key: egui::Key::V,
            physical_key: Some(egui::Key::V),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        assert!(!restore_missing_image_paste_key_event(
            &mut press_frame,
            &mut state
        ));

        let mut release_frame = vec![egui::Event::Key {
            key: egui::Key::V,
            physical_key: Some(egui::Key::V),
            pressed: false,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        assert!(!restore_missing_image_paste_key_event(
            &mut release_frame,
            &mut state
        ));
        assert_eq!(release_frame.len(), 1);
    }

    #[test]
    fn reference_chrome_named_font_registration_creates_family_without_changing_body_or_terminal() {
        let mut fonts = egui::FontDefinitions::default();
        let proportional = fonts.families[&egui::FontFamily::Proportional].clone();
        let monospace = fonts.families[&egui::FontFamily::Monospace].clone();
        let family = egui::FontFamily::Name("reference-chrome-bold".into());
        assert!(!fonts.families.contains_key(&family));
        super::register_font_family(&mut fonts, family.clone(), "resolved-bold", true);
        super::register_font_family(&mut fonts, family.clone(), "fallback", false);
        super::register_font_family(&mut fonts, family.clone(), "resolved-bold", false);
        assert_eq!(fonts.families[&family], ["resolved-bold", "fallback"]);
        assert_eq!(
            fonts.families[&egui::FontFamily::Proportional],
            proportional
        );
        assert_eq!(fonts.families[&egui::FontFamily::Monospace], monospace);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "native font proof requires installed shared reference faces"]
    fn reference_chrome_real_bold_face_is_registered_and_wider_than_regular() {
        let sans = crate::glass_shell::FONT_SANS;
        let regular_path =
            super::fontconfig_match_family_file(sans).expect("installed shared sans");
        let bold_path = super::fontconfig_match_bold_file(sans).expect("installed shared bold");
        assert_ne!(regular_path, bold_path);
        let bold_bytes = std::fs::read(&bold_path).unwrap();
        let regular_bytes = std::fs::read(&regular_path).unwrap();
        let ctx = egui::Context::default();
        super::configure_fonts_and_gpu(&ctx, None, &crate::config::Config::default());
        let fixture = jterm_core::reference_conversation::acceptance_fixture();
        let headline = fixture
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .find_map(|part| {
                if let jterm_core::reference_conversation::Part::Heading(text) = part {
                    Some(text.clone())
                } else {
                    None
                }
            })
            .unwrap();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| ui.fonts_mut(|fonts| {
            let family = egui::FontFamily::Name("reference-chrome-bold".into());
            let names = fonts.definitions().families[&family].clone();
            let proportional = fonts.definitions().families[&egui::FontFamily::Proportional].clone();
            assert_eq!(names[0], "reference_chrome_bold");
            assert_eq!(fonts.definitions().font_data[&names[0]].font.as_ref(), bold_bytes.as_slice());
            assert_eq!(fonts.definitions().font_data[&proportional[0]].font.as_ref(), regular_bytes.as_slice());
            let regular = fonts.layout_no_wrap(headline.clone(), egui::FontId::proportional(20.0), egui::Color32::BLACK).size().x;
            let bold = fonts.layout_no_wrap(headline.clone(), egui::FontId::new(20.0, family), egui::Color32::BLACK).size().x;
            assert!(bold > regular * 1.08, "bold={bold} regular={regular}");
            assert!((550.0..565.0).contains(&bold), "shared 20px bold headline width={bold}");
            println!("REFERENCE_CHROME_FONT_PROOF faces={names:?} bold_file={bold_path} regular_file={regular_path} bold_width={bold} regular_width={regular}");
        }));
        output.textures_delta.clear();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Noto Sans Devanagari, Bengali and Thai"]
    fn picker_script_glyphs_are_available_in_both_font_families() {
        let ctx = egui::Context::default();
        super::configure_fonts_and_gpu(&ctx, None, &crate::config::Config::default());
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.fonts_mut(|fonts| {
                for font in [
                    egui::FontId::proportional(14.0),
                    egui::FontId::monospace(14.0),
                ] {
                    for ch in "परीक्षा.भारत हिन्दी বাংলা ไทย"
                        .chars()
                        .filter(|ch| !ch.is_ascii())
                    {
                        assert!(fonts.has_glyph(&font, ch), "{font:?} missing {ch}");
                    }
                }
            });
        });
        output.textures_delta.clear();
    }

    /// A fallback slot must stay empty when its font is missing.
    ///
    /// `fc-match` answers every query with *something*, so the unverified
    /// lookup hands back an unrelated fallback file for a font nobody
    /// installed. That substitute would then occupy the icon or CJK slot while
    /// carrying none of the glyphs the slot exists to supply.
    #[test]
    fn a_missing_family_resolves_to_nothing_rather_than_a_substitute() {
        assert_eq!(
            fontconfig_match_family_file("Definitely Not An Installed Family 4f2b"),
            None
        );
        assert_eq!(
            super::fontconfig_match_file("Definitely Not An Installed Family 4f2b"),
            None,
            "primary monospace lookup must not accept a proportional substitute"
        );
        assert_eq!(
            super::fontconfig_match_bold_file("Definitely Not An Installed Family 4f2b"),
            None,
            "bold must not silently select a different family"
        );
    }

    /// Bold cells take the SemiBold cut when one exists, fall back to Bold,
    /// and never take a regular or variable face that only looks like an answer.
    #[test]
    fn bold_lookup_accepts_only_a_heavier_single_weight_face() {
        assert_eq!(
            parse_bold_match("180\t/fonts/SauceCodeProNerdFont-SemiBold.ttf\n"),
            Some("/fonts/SauceCodeProNerdFont-SemiBold.ttf".to_owned())
        );
        assert_eq!(
            parse_bold_match("200\t/fonts/DejaVuSansMono-Bold.ttf\n"),
            Some("/fonts/DejaVuSansMono-Bold.ttf".to_owned())
        );
        assert_eq!(parse_bold_match("80\t/fonts/NotoMono-Regular.ttf\n"), None);
        assert_eq!(parse_bold_match("100\t/fonts/Mono-Medium.ttf\n"), None);
        assert_eq!(parse_bold_match("[0 210]\t/fonts/Mono[wght].ttf\n"), None);
        assert_eq!(parse_bold_match("200\t\n"), None);
        assert_eq!(parse_bold_match(""), None);
    }

    fn ember_main_source() -> String {
        std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/main.rs"),
        )
        .expect("ember's own source is readable from its manifest directory")
    }

    fn braced_block_after(source: &str, opener: &str) -> String {
        let rest = source
            .split_once(opener)
            .unwrap_or_else(|| panic!("{opener} appears in ember's source"))
            .1;
        let code = rest
            .lines()
            .map(|line| line.split("//").next().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n");
        let mut depth = 1usize;
        for (offset, character) in code.char_indices() {
            match character {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return code[..offset].to_string();
                    }
                }
                _ => {}
            }
        }
        panic!("the block {opener} opens is closed");
    }

    /// OSC 52 SET is PTY output asking to replace the host clipboard. Ember
    /// defaults the permission off, but a default only matters where it is
    /// consulted — both enqueue sites must stay inside the config gate.
    #[test]
    fn an_osc_52_clipboard_set_is_enqueued_only_behind_the_write_permission() {
        let full = ember_main_source();
        let source = full
            .split_once("#[cfg(test)]\nmod tests {")
            .map(|(production, _)| production)
            .unwrap_or(full.as_str());
        let enqueue = "enqueue_osc52_clipboard_write(";
        assert_eq!(
            source.matches(enqueue).count(),
            3,
            "one definition and two call sites, or the gate below is incomplete"
        );
        let gate = "if self.config.osc52_clipboard_write {";
        let mut enqueue_in_gates = 0usize;
        for (offset, _) in source.match_indices(gate) {
            let block = braced_block_after(&source[offset..], gate);
            enqueue_in_gates += block.matches(enqueue).count();
        }
        assert_eq!(
            enqueue_in_gates, 2,
            "both background and foreground OSC 52 SET paths must honor the write permission"
        );
    }

    #[test]
    fn an_osc_52_clipboard_get_is_served_only_behind_the_read_permission() {
        let full = ember_main_source();
        let source = full
            .split_once("#[cfg(test)]\nmod tests {")
            .map(|(production, _)| production)
            .unwrap_or(full.as_str());
        let service = "service_osc52_clipboard_query(";
        let gate = "if self.config.osc52_clipboard_read {";
        let mut service_in_gates = 0usize;
        for (offset, _) in source.match_indices(gate) {
            let block = braced_block_after(&source[offset..], gate);
            service_in_gates += block.matches(service).count();
        }
        assert_eq!(
            service_in_gates, 2,
            "background and foreground OSC 52 GET paths must honor the read permission"
        );
        let disabled = "OSC 52 read-disabled response";
        assert!(
            source.matches(disabled).count() >= 2,
            "read-disabled OSC 52 GET paths must answer without starting a host read"
        );
    }

    #[test]
    fn osc52_unavailable_clipboard_does_not_consume_read_rate_limit() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let responses = ProtocolResponseSender::new(egui::Context::default());
        let terminal = Arc::new(ParkingMutex::new(TerminalState::new(80, 24)));
        let busy = Arc::new(AtomicBool::new(false));
        let mut rate_limit = Osc52ReadRateLimit::default();
        for _ in 0..MAX_OSC52_READS_PER_WINDOW {
            crate::service_osc52_clipboard_query(
                false,
                &Arc::new(AtomicBool::new(true)),
                &busy,
                Arc::clone(&terminal),
                responses.clone(),
                b"\x1b\\",
                &mut rate_limit,
            );
        }
        assert_eq!(
            rate_limit.reads_in_window, 0,
            "clipboard-unavailable OSC 52 GET must not consume the read rate budget"
        );
    }

    #[test]
    fn osc52_busy_clipboard_does_not_consume_read_rate_limit() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let responses = ProtocolResponseSender::new(egui::Context::default());
        let terminal = Arc::new(ParkingMutex::new(TerminalState::new(80, 24)));
        let busy = Arc::new(AtomicBool::new(true));
        let mut rate_limit = Osc52ReadRateLimit::default();
        for _ in 0..MAX_OSC52_READS_PER_WINDOW {
            crate::service_osc52_clipboard_query(
                true,
                &Arc::new(AtomicBool::new(true)),
                &busy,
                Arc::clone(&terminal),
                responses.clone(),
                b"\x1b\\",
                &mut rate_limit,
            );
        }
        assert_eq!(
            rate_limit.reads_in_window, 0,
            "busy OSC 52 GET refusals must not consume the read rate budget"
        );
    }

    #[test]
    fn service_osc5522_without_clipboard_answers_enosys_before_host_access() {
        let full = ember_main_source();
        let source = full
            .split_once("#[cfg(test)]\nmod tests {")
            .map(|(production, _)| production)
            .unwrap_or(full.as_str());
        let service = "fn service_osc5522_clipboard_requests(";
        let service_body = source
            .split_once(service)
            .and_then(|(_, rest)| rest.split("\nfn ").next())
            .expect("service_osc5522_clipboard_requests must exist");
        let enosys = service_body
            .find("type=read:status=ENOSYS")
            .expect("OSC 5522 service must answer ENOSYS without a clipboard");
        let spawn = service_body
            .find("thread::spawn")
            .unwrap_or(service_body.len());
        assert!(
            enosys < spawn,
            "ENOSYS must be returned before any clipboard worker is spawned"
        );
    }

    #[test]
    fn an_osc_5522_clipboard_read_is_served_only_behind_the_read_permission() {
        let full = ember_main_source();
        let source = full
            .split_once("#[cfg(test)]\nmod tests {")
            .map(|(production, _)| production)
            .unwrap_or(full.as_str());
        let service = "service_osc5522_clipboard_requests(";
        let gate = "if self.config.osc52_clipboard_read {";
        let mut service_in_gates = 0usize;
        for (offset, _) in source.match_indices(gate) {
            let block = braced_block_after(&source[offset..], gate);
            service_in_gates += block.matches(service).count();
        }
        assert_eq!(
            service_in_gates, 2,
            "background and foreground OSC 5522 read paths must honor the read permission"
        );
        let disabled = "osc_5522_packet(\"type=read:status=EPERM\", None)";
        assert!(
            source.matches(disabled).count() >= 2,
            "read-disabled paths must answer EPERM instead of touching the host clipboard"
        );
    }
}
