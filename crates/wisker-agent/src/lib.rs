//! wisker-agent: autonomous, verifiable task execution.
//!
//! The model (Claude Code, Codex CLI, or a local model) only plans. wisker executes,
//! gates every command through the risk policy and the user, checkpoints the working
//! tree, feeds output and fix hints back, and accepts "done" only when a verification
//! command passes. The whole run is an event-sourced commit chain in the store.

pub mod agent;
pub mod backend;
pub mod checkpoint;
pub mod prompt;
pub mod protocol;
pub mod state;

pub use agent::{Agent, AgentOptions, AgentUi, Answer, UiEvent, Verdict, decide, restore_checkpoint};
pub use backend::{Backend, LlmReply, LlmRequest, create as create_backend};
pub use state::SessionState;
