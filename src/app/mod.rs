// Application core module - main app state and coordination

pub(crate) mod agent_sessions;
pub(crate) mod block_review;
pub(crate) mod hosted_repair;
mod repair_consent;
pub mod commands;
pub mod events;
pub mod input;
pub(crate) mod mouse;
pub mod rendering;
pub mod state;
pub mod tabs;
pub mod tasks;
pub mod window;

#[cfg(test)]
mod visual_test_support;
