//! The odla agent: everything except the user interface.
//!
//! A front end talks to an [`agent::Agent`] only through [`agent::Command`]
//! and [`agent::Event`], so it can live in this process or, later, in another.

pub mod agent;
pub mod approval;
pub mod cache;
mod compaction;
pub mod config;
pub mod context;
pub mod decision;
pub mod dialog;
pub mod duration;
pub mod extension;
mod images;
mod init;
pub mod mcp;
pub mod model;
pub mod paths;
pub mod provider;
mod secrets;
pub mod session;
pub mod settings;
pub mod skills;
pub mod sleep;
pub mod sys;
pub mod tools;
pub mod trust;
pub mod view;

/// The conversation types. They are rig's, because each message also carries
/// the provider's own items (Codex's encrypted reasoning, for one), which have
/// to be sent back unchanged on later turns.
pub mod message {
    pub use rig_core::message::{
        AssistantContent, AssistantMessage, Message, ToolCall, ToolFunction, ToolResult, ToolResultContent,
        UserContent,
    };
}
