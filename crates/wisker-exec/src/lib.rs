//! wisker-exec: fast, observable, killable command execution plus the risk policy that
//! decides what may run without asking.

pub mod policy;
pub mod run;

pub use policy::{ApprovalMode, Assessment, Risk, assess};
pub use run::{ExecResult, ExecSpec, Io, Sink, kill_tree, run};
