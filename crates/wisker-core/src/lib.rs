//! Shared foundations for wisker.
//!
//! Everything here is deliberately dependency-light and allocation-conscious:
//! these utilities sit on the hot path of every keystroke and every command.

pub mod base64;
pub mod config;
pub mod context;
pub mod fxhash;
pub mod http;
pub mod ids;
pub mod paths;
pub mod privacy;
pub mod shell;
pub mod text;
pub mod time;

pub use config::{Config, Effort};
pub use paths::Paths;
