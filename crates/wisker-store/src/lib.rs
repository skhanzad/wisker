//! wisker-store: a Git-like, content-addressed, tamper-evident store for AI workflows.
//!
//! Every prompt, refinement, model exchange, command, approval and verification is an
//! immutable event wrapped in a commit that names its parent by hash. Branches are
//! cheap refs, so workflows can be branched, compared, restored and audited like code.

pub mod diff;
pub mod id;
pub mod model;
pub mod pack;
pub mod recorder;
pub mod refs;
pub mod store;

pub use id::{ObjectId, ObjectKind};
pub use model::{Commit, Decision, Event, Origin, SessionMode, SessionStatus};
pub use recorder::Recorder;
pub use refs::{Branch, Refs};
pub use store::{Entry, Store, VerifyReport};

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("wisker-store-{}", wisker_core::ids::random_u64()))
    }

    fn start(goal: &str) -> Event {
        Event::SessionStart {
            mode: SessionMode::Agent,
            goal: goal.into(),
            cwd: "/w".into(),
            os: "test".into(),
            shell: "sh".into(),
            backend: Some("script".into()),
            model: None,
            effort: None,
            verify: None,
            recipe: None,
            env: None,
            forked_from: None,
        }
    }

    fn cmd(c: &str, code: i32) -> Event {
        Event::Command {
            command: c.into(),
            cwd: "/w".into(),
            origin: Origin::Agent,
            exit_code: Some(code),
            duration_ms: 5,
            output: None,
            output_bytes: 0,
            timed_out: false,
            interrupted: false,
            step: None,
        }
    }

    #[test]
    fn sessions_branch_resolve_diff_verify() {
        let dir = tmp();
        let mut s = Store::open(&dir).unwrap();
        let mut rec = Recorder::begin(&mut s, &start("make tests pass"), "user").unwrap();
        rec.record(&mut s, &cmd("cargo build", 0), "agent:script").unwrap();
        let fork_point = rec.record(&mut s, &cmd("cargo test", 101), "agent:script").unwrap();
        let tip_a = rec.record(&mut s, &cmd("cargo test --lib", 0), "agent:script").unwrap();

        // HEAD follows the agent session; revisions resolve.
        assert_eq!(s.resolve("HEAD").unwrap(), tip_a);
        assert_eq!(s.resolve("HEAD~1").unwrap(), fork_point);
        assert_eq!(s.resolve("HEAD^^").unwrap(), s.resolve("HEAD~2").unwrap());
        assert_eq!(s.resolve(&rec.session).unwrap(), tip_a);
        assert_eq!(s.resolve(&tip_a.short()).unwrap(), tip_a);

        // Fork at the failing step and take a different path.
        let mut alt = Recorder::fork(&mut s, fork_point, "try-nightly").unwrap();
        alt.record(&mut s, &Event::Refinement { text: "use nightly".into() }, "user").unwrap();
        let tip_b = alt.record(&mut s, &cmd("cargo +nightly test", 0), "agent:script").unwrap();
        assert_eq!(s.refs().unwrap().head.as_deref(), Some("try-nightly"));
        assert_eq!(s.merge_base(tip_a, tip_b).unwrap(), Some(fork_point));

        let chain = s.session_chain(tip_b).unwrap();
        assert!(matches!(chain[0].event, Event::SessionStart { .. }));
        assert_eq!(chain.len(), 5);

        let left = s.range(Some(fork_point), tip_a).unwrap();
        let right = s.range(Some(fork_point), tip_b).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(right.len(), 2);

        // A stale recorder cannot clobber a branch that moved.
        let mut stale = rec.clone();
        stale.tip = Some(fork_point);
        assert!(stale.record(&mut s, &cmd("x", 0), "agent").is_err());

        let report = s.verify().unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.branches, 2);
        std::fs::remove_dir_all(&dir).ok();
    }
}
