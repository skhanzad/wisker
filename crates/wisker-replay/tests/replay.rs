use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::{Result, bail};
use wisker_agent::{AgentOptions, AgentUi, Answer, Backend, UiEvent};
use wisker_core::shell::Shell;
use wisker_exec::{ApprovalMode, Assessment, Io};
use wisker_replay::{ExtractOptions, Outcome, ReplayOptions, extract, replay};
use wisker_store::{Event, Origin, Recorder, SessionMode, SessionStatus, Store};

#[derive(Default)]
struct Ui {
    ran: Vec<String>,
}

impl AgentUi for Ui {
    fn on(&mut self, ev: UiEvent<'_>) {
        if let UiEvent::Running { command, .. } = ev {
            self.ran.push(command.to_string());
        }
    }
    fn approve(&mut self, _: &str, _: &Assessment) -> Answer {
        Answer::Approve
    }
    fn ask(&mut self, _: &str) -> Option<String> {
        None
    }
    fn io(&self) -> Io {
        Io::Quiet
    }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("wisker-replay-{name}-{}", wisker_core::ids::random_u64()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn cmd(c: &str, cwd: &str, code: i32) -> Event {
    Event::Command {
        command: c.into(),
        cwd: cwd.into(),
        origin: Origin::User,
        exit_code: Some(code),
        duration_ms: 1,
        output: None,
        output_bytes: 0,
        timed_out: false,
        interrupted: false,
        step: None,
    }
}

fn no_backend() -> Result<Box<dyn Backend>> {
    bail!("no backend in tests")
}

#[test]
fn extract_parameterize_replay_and_resume() {
    let store_dir = tmp("store");
    let work = tmp("work");
    let w = work.to_string_lossy().into_owned();
    let mut store = Store::open(&store_dir).unwrap();

    // A manual session with a dead end that should not survive extraction.
    let start = Event::SessionStart {
        mode: SessionMode::Manual,
        goal: "greet".into(),
        cwd: w.clone(),
        os: "test".into(),
        shell: "test".into(),
        backend: None,
        model: None,
        effort: None,
        verify: None,
        recipe: None,
        env: None,
        forked_from: None,
    };
    let mut rec = Recorder::begin(&mut store, &start, "user").unwrap();
    rec.record(&mut store, &cmd("echo hello-world", &w, 0), "user").unwrap();
    rec.record(&mut store, &cmd("exit 9", &w, 9), "user").unwrap();
    rec.record(&mut store, &cmd("echo hello-world", &w, 0), "user").unwrap();
    rec.record(&mut store, &cmd("echo bye-world", &w, 0), "user").unwrap();
    let tip = rec
        .record(
            &mut store,
            &Event::Verification { command: "echo verified".into(), passed: true, exit_code: Some(0), duration_ms: 1, output: None },
            "user",
        )
        .unwrap();

    let opts =
        ExtractOptions { name: "greeter".into(), description: None, params: vec![("who".into(), "world".into())], keep_readonly: true };
    let recipe = extract(&mut store, tip, &opts).unwrap();
    let runs: Vec<&str> = recipe.steps.iter().map(|s| s.run.as_str()).collect();
    assert_eq!(runs, vec!["echo hello-{{who}}", "echo bye-{{who}}"], "failed step and duplicate dropped, value lifted");
    assert_eq!(recipe.verify.as_ref().unwrap().run, "echo verified");
    assert_eq!(recipe.params["who"].default.as_deref(), Some("world"));

    // Replay with a different parameter value.
    let shell = Shell::detect(None, false);
    let ropts =
        ReplayOptions { agent: AgentOptions { approval: ApprovalMode::Safe, checkpoints: false, ..Default::default() }, adapt: false };
    let mut ui = Ui::default();
    let report = replay(
        &mut store,
        &recipe,
        &[("who".into(), "wisker".into())],
        &work,
        shell.clone(),
        &mut ui,
        &ropts,
        Arc::new(AtomicBool::new(false)),
        &mut no_backend,
    )
    .unwrap();
    assert_eq!(report.outcome, Outcome::Verified);
    assert_eq!(ui.ran, vec!["echo hello-wisker", "echo bye-wisker", "echo verified"]);
    assert_eq!(store.refs().unwrap().branches[&report.branch].status, Some(SessionStatus::Verified));

    // A recipe whose second step fails: replay stops there, resume restarts at it.
    let mut broken = recipe.clone();
    broken.steps[1].run = "exit 4".into();
    let mut ui = Ui::default();
    let report =
        replay(&mut store, &broken, &[], &work, shell.clone(), &mut ui, &ropts, Arc::new(AtomicBool::new(false)), &mut no_backend).unwrap();
    assert_eq!(report.outcome, Outcome::Failed { step: 1, exit_code: Some(4) });
    let mut ui = Ui::default();
    let again = wisker_replay::engine::resume(
        &mut store,
        &report.branch,
        &mut ui,
        shell,
        &ropts,
        Arc::new(AtomicBool::new(false)),
        &mut no_backend,
    )
    .unwrap();
    assert_eq!(ui.ran.first().map(String::as_str), Some("exit 4"), "resume skips completed steps");
    assert_eq!(again.outcome, Outcome::Failed { step: 1, exit_code: Some(4) });
    assert!(store.verify().unwrap().errors.is_empty());

    std::fs::remove_dir_all(&store_dir).ok();
    std::fs::remove_dir_all(&work).ok();
}
