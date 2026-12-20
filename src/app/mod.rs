// Application core module - main app state and coordination

pub(crate) mod agent_sessions;
pub(crate) mod block_review;
pub(crate) mod codex_file;
pub mod commands;
pub mod events;
pub(crate) mod hosted_repair;
pub mod input;
pub(crate) mod mouse;
pub(crate) mod output_redraw;
pub mod rendering;
mod repair_consent;
pub mod state;
pub mod tabs;
pub mod tasks;
pub mod window;

#[cfg(test)]
mod visual_test_support;
