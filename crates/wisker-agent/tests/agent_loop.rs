use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use wisker_agent::{Agent, AgentOptions, AgentUi, Answer, Backend, LlmReply, LlmRequest, UiEvent};
use wisker_core::shell::Shell;
use wisker_exec::{ApprovalMode, Assessment, Io, Risk};
use wisker_store::{Decision, Event, SessionStatus, Store};

/// Scripted backend that also exposes the prompts it received.
struct Probe {
    replies: Vec<&'static str>,
    prompts: Arc<Mutex<Vec<String>>>,
}

impl Backend for Probe {
    fn id(&self) -> String {
        "probe".into()
    }
    fn model(&self) -> String {
        "probe-1".into()
    }
    fn complete(&mut self, req: &LlmRequest<'_>, _: &AtomicBool) -> Result<LlmReply> {
        self.prompts.lock().unwrap().push(req.prompt.to_string());
        let text = if self.replies.is_empty() { r#"{"action":"fail","summary":"out of replies"}"# } else { self.replies.remove(0) };
        Ok(LlmReply { text: text.into(), model: "probe-1".into(), cost_usd: Some(0.0) })
    }
    fn check(&self) -> Result<String> {
        Ok("ok".into())
    }
}

#[derive(Default)]
struct TestUi {
    asked: Vec<(String, Risk)>,
    finished: Vec<(String, Option<i32>)>,
    ended: Option<SessionStatus>,
}

impl AgentUi for TestUi {
    fn on(&mut self, ev: UiEvent<'_>) {
        match ev {
            UiEvent::Finished { command, result, .. } => self.finished.push((command.to_string(), result.exit_code)),
            UiEvent::Ended { status, .. } => self.ended = Some(status),
            _ => {}
        }
    }
    fn approve(&mut self, command: &str, a: &Assessment) -> Answer {
        self.asked.push((command.to_string(), a.risk));
        Answer::Deny(Some("not in a test".into()))
    }
    fn ask(&mut self, _: &str) -> Option<String> {
        None
    }
    fn io(&self) -> Io {
        Io::Quiet
    }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("wisker-agent-{name}-{}", wisker_core::ids::random_u64()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn plan_act_observe_verify_and_resume() {
    let store_dir = tmp("store");
    let work = tmp("work");
    let mut store = Store::open(&store_dir).unwrap();
    let prompts = Arc::new(Mutex::new(Vec::new()));
    let backend = Probe {
        replies: vec![
            r#"{"thought":"look around","plan":["build","test"],"action":"run","command":"echo building","verify":null,"summary":null,"question":null}"#,
            r#"{"thought":"try the failing step","plan":[],"action":"run","command":"exit 3"}"#,
            r#"{"thought":"nuke it","plan":[],"action":"run","command":"rm -rf important"}"#,
            "```json\n{\"thought\":\"all good\",\"plan\":[],\"action\":\"done\",\"verify\":\"echo verified\",\"summary\":\"built it\"}\n```",
        ],
        prompts: prompts.clone(),
    };
    let mut ui = TestUi::default();
    let opts = AgentOptions { approval: ApprovalMode::Safe, checkpoints: false, ..Default::default() };
    let interrupt = Arc::new(AtomicBool::new(false));
    let shell = Shell::detect(None, false);

    let (branch, status) = {
        let mut agent = Agent::start(
            &mut store,
            Box::new(backend),
            &mut ui,
            opts.clone(),
            shell.clone(),
            interrupt.clone(),
            "build the thing",
            &work,
            None,
        )
        .unwrap();
        let status = agent.run().unwrap();
        (agent.branch().to_string(), status)
    };
    assert_eq!(status, SessionStatus::Verified);
    assert_eq!(ui.ended, Some(SessionStatus::Verified));
    // The high-risk command reached the user and was denied; the others auto-ran.
    assert_eq!(ui.asked, vec![("rm -rf important".to_string(), Risk::High)]);
    assert_eq!(ui.finished.iter().map(|f| f.1).collect::<Vec<_>>(), vec![Some(0), Some(3), Some(0)]);

    // The model saw the failure and the denial on the following turns.
    let p = prompts.lock().unwrap().clone();
    assert!(p[2].contains("FAILED exit 3"), "{}", p[2]);
    assert!(p[3].contains("NOT RUN `rm -rf important`"), "{}", p[3]);
    assert!(p[3].contains("not in a test"));

    // Everything is versioned, in order.
    let tip = store.resolve(&branch).unwrap();
    let chain = store.session_chain(tip).unwrap();
    let kinds: Vec<&str> = chain.iter().map(|e| e.event.kind()).collect();
    assert_eq!(kinds.first(), Some(&"start"));
    assert_eq!(kinds.last(), Some(&"end"));
    assert!(
        chain
            .iter()
            .any(|e| matches!(&e.event, Event::Approval { decision: Decision::Denied, command, .. } if command == "rm -rf important"))
    );
    assert!(chain.iter().any(|e| matches!(&e.event, Event::Verification { passed: true, .. })));
    assert_eq!(chain.iter().filter(|e| e.event.kind() == "llm").count(), 4);
    assert!(store.verify().unwrap().errors.is_empty());

    // Resume the finished workflow with a refinement: the model sees prior history.
    let prompts2 = Arc::new(Mutex::new(Vec::new()));
    let backend2 = Probe {
        replies: vec![
            r#"{"thought":"stricter check","plan":[],"action":"done","verify":"exit 1","summary":"x"}"#,
            r#"{"action":"fail","summary":"cannot satisfy"}"#,
        ],
        prompts: prompts2.clone(),
    };
    let mut ui2 = TestUi::default();
    let status2 = {
        let mut agent = Agent::resume(
            &mut store,
            Box::new(backend2),
            &mut ui2,
            opts,
            shell,
            interrupt,
            &branch,
            Some("also make it strict".into()),
            None,
        )
        .unwrap();
        assert_eq!(agent.branch(), branch, "resuming a branch tip continues that branch");
        agent.run().unwrap()
    };
    assert_eq!(status2, SessionStatus::Failed);
    let p2 = prompts2.lock().unwrap().clone();
    assert!(p2[0].contains("also make it strict"));
    assert!(p2[0].contains("echo building"), "history carried over");
    assert!(p2[1].contains("verify exit 1  (FAILED exit 1"), "{}", p2[1]);

    std::fs::remove_dir_all(&store_dir).ok();
    std::fs::remove_dir_all(&work).ok();
}
