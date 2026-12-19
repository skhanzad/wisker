//! End-to-end tests of the `wisker` binary: agent runs (scripted backend), versioning,
//! recipes and replay, resume/fork, the piped REPL, and prediction.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("wisker-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home")).unwrap();
        Self { root }
    }
    fn home(&self) -> PathBuf {
        self.root.join("home")
    }
    fn dir(&self, name: &str) -> PathBuf {
        let d = self.root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn run_in(&self, cwd: &Path, args: &[&str], stdin: Option<&str>) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wisker"))
            .arg("--home")
            .arg(self.home())
            .args(args)
            .current_dir(cwd)
            .env("NO_COLOR", "1")
            .env_remove("WISKER_HOME")
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wisker");
        if let Some(input) = stdin {
            child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        }
        child.wait_with_output().unwrap()
    }
    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.root, args, None)
    }
    fn script(&self, name: &str, replies: &[serde_json::Value]) -> String {
        let p = self.root.join(name);
        let text: Vec<String> = replies.iter().map(|r| r.to_string()).collect();
        std::fs::write(&p, text.join("\n")).unwrap();
        format!("script:{}", p.display())
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn ok(o: &Output) -> String {
    let t = text(o);
    assert!(o.status.success(), "wisker failed ({:?}):\n{t}", o.status.code());
    t
}

fn action(action: &str, command: Option<&str>, verify: Option<&str>) -> serde_json::Value {
    serde_json::json!({"thought": format!("next: {action}"), "plan": ["make it a repo", "verify"], "action": action,
                       "command": command, "verify": verify, "summary": if action == "done" { Some("repository ready") } else { None }, "question": null})
}

fn json(o: &Output) -> serde_json::Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("bad json ({e}):\n{}", text(o)))
}

#[test]
fn agent_versioning_recipes_and_replay() {
    let sb = Sandbox::new("e2e");
    let w1 = sb.dir("w1");
    let backend = sb.script(
        "plan.jsonl",
        &[action("run", Some("git init -q"), None), action("done", None, Some("git rev-parse --is-inside-work-tree"))],
    );

    // 1. The agent runs a goal to verified completion.
    let out = sb.run_in(&w1, &["do", "turn this folder into a git repository", "-b", &backend, "-y", "--no-checkpoints"], None);
    let t = ok(&out);
    assert!(t.contains("verified"), "{t}");
    assert!(w1.join(".git").is_dir(), "the agent's command really ran");

    // 2. The session is versioned and inspectable.
    let sessions = json(&sb.run(&["sessions", "--json"]));
    let s = &sessions[0];
    assert_eq!(s["status"], "verified");
    assert_eq!(s["mode"], "agent");
    assert_eq!(s["head"], true);
    let branch = s["branch"].as_str().unwrap().to_string();
    let log = ok(&sb.run(&["log", &branch]));
    for needle in ["$ git init -q", "verify PASSED", "llm script", "approved by policy:auto"] {
        assert!(log.contains(needle), "log lacks {needle:?}:\n{log}");
    }
    let shown = ok(&sb.run(&["show", "HEAD~1"]));
    assert!(shown.contains("commit") && shown.contains("verify"), "{shown}");
    let entries = json(&sb.run(&["log", "--json", "-n", "100"]));
    let llm = entries.as_array().unwrap().iter().find(|e| e["event"]["type"] == "llm_exchange").expect("llm exchange recorded");
    let prompt = ok(&sb.run(&["show", llm["event"]["request"].as_str().unwrap()]));
    assert!(prompt.contains("turn this folder into a git repository"), "the exact prompt is stored");
    ok(&sb.run(&["verify"]));

    // 3. Save it as a recipe and replay it somewhere else.
    let saved = ok(&sb.run(&["recipe", "save", &branch, "--name", "init-repo"]));
    assert!(saved.contains("git init -q"), "{saved}");
    let listed = ok(&sb.run(&["recipe", "list"]));
    assert!(listed.contains("init-repo"), "{listed}");
    let w2 = sb.dir("w2");
    let dry = ok(&sb.run_in(&w2, &["replay", "init-repo", "--dry-run"], None));
    assert!(dry.contains("git init -q") && dry.contains("verify"), "{dry}");
    let rep = sb.run_in(&w2, &["replay", "init-repo", "-y"], None);
    ok(&rep);
    assert!(w2.join(".git").is_dir(), "replay reproduced the workflow");
    let replays = json(&sb.run(&["sessions", "--mode", "replay", "--json"]));
    assert_eq!(replays[0]["status"], "verified");

    // 4. Compare the agent session and its replay.
    let rbranch = replays[0]["branch"].as_str().unwrap().to_string();
    let d = ok(&sb.run(&["diff", &branch, &rbranch]));
    assert!(d.contains("+ ") || d.contains("- "), "{d}");

    // 5. Resume with a refinement (continues the same branch), and fork from an earlier step.
    let more = sb.script("more.jsonl", &[action("done", None, Some("git rev-parse --git-dir"))]);
    ok(&sb.run_in(&w1, &["resume", &branch, "--refine", "also confirm the git dir", "-b", &more, "-y"], None));
    let log = ok(&sb.run(&["log", &branch]));
    assert!(log.contains("refine: also confirm the git dir"), "{log}");
    let more2 = sb.script("more2.jsonl", &[action("done", None, Some("git rev-parse --git-dir"))]);
    ok(&sb.run_in(&w1, &["resume", &format!("{branch}~3"), "--fork", "alt", "-b", &more2, "-y"], None));
    let branches = ok(&sb.run(&["branch"]));
    assert!(branches.contains("alt") && branches.contains(&branch), "{branches}");
    ok(&sb.run(&["checkout", &branch]));
    ok(&sb.run(&["verify"]));
}

#[test]
fn failing_agent_and_denied_commands_are_recorded() {
    let sb = Sandbox::new("deny");
    let w = sb.dir("w");
    // `git init` modifies state: in safe mode without a user it must be denied, and the
    // agent then gives up.
    let backend = sb.script(
        "plan.jsonl",
        &[action("run", Some("git init -q"), None), serde_json::json!({"thought": "cannot", "plan": [], "action": "fail", "command": null, "verify": null, "summary": "not allowed to init", "question": null})],
    );
    let out = sb.run_in(&w, &["do", "init a repo", "-b", &backend, "--approve", "safe"], None);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(!w.join(".git").exists(), "denied command must not run");
    let log = ok(&sb.run(&["log"]));
    assert!(log.contains("denied by policy:safe"), "{log}");
    assert!(log.contains("end [failed]"), "{log}");
}

#[test]
fn piped_repl_records_manual_sessions_and_learns() {
    let sb = Sandbox::new("repl");
    let w = sb.dir("w");
    std::fs::create_dir_all(w.join("sub")).unwrap();
    let out = sb.run_in(&w, &[], Some("git --version\ncd sub\ngit --version\n git --version --build-options\nexit\n"));
    let t = ok(&out);
    assert!(t.contains("git version"), "{t}");
    let manual = json(&sb.run(&["sessions", "--mode", "manual", "--json"]));
    assert_eq!(manual.as_array().unwrap().len(), 1, "one manual session");
    assert_eq!(manual[0]["status"], "completed");
    let branch = manual[0]["branch"].as_str().unwrap().to_string();
    let log = ok(&sb.run(&["log", &branch]));
    assert!(log.contains("$ cd sub") && log.contains("$ git --version"), "{log}");
    assert!(!log.contains("build-options"), "space-prefixed commands stay private: {log}");
    // Learned for prediction, with the directory change applied.
    let p = ok(&sb.run_in(&w.join("sub"), &["predict", "git -", "--plain"], None));
    assert!(p.lines().next() == Some("git --version"), "{p}");
}

#[test]
fn record_predict_forget_and_hooks() {
    let sb = Sandbox::new("predict");
    let w = sb.dir("proj");
    let cwd = w.to_string_lossy().into_owned();
    for (cmd, exit) in
        [("cargo build", 0), ("cargo test", 0), ("cargo build", 0), ("cargo test", 0), ("cargo build", 101), ("cargo clippy", 0)]
    {
        ok(&sb.run(&["record", "--cmd", cmd, "--exit", &exit.to_string(), "--cwd", &cwd, "--shell", "test"]));
    }
    // Secrets are never learned.
    ok(&sb.run(&["record", "--cmd", "export GITHUB_TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789", "--cwd", &cwd]));
    let p = json(&sb.run_in(&w, &["predict", "cargo t", "--json"], None));
    assert_eq!(p[0]["text"], "cargo test", "{p}");
    let all = ok(&sb.run_in(&w, &["predict", "", "--plain", "-n", "10"], None));
    assert!(!all.contains("GITHUB_TOKEN"), "{all}");
    ok(&sb.run(&["forget", "cargo clippy"]));
    let after = ok(&sb.run_in(&w, &["predict", "cargo c", "--plain"], None));
    assert!(!after.contains("cargo clippy"), "{after}");
    let stats = ok(&sb.run(&["stats"]));
    assert!(stats.contains("commands"), "{stats}");
    for shell in ["bash", "zsh", "fish", "pwsh"] {
        let s = ok(&sb.run(&["init", shell]));
        assert!(s.contains("wisker") && s.contains("record"), "{shell}: {s}");
    }
    assert!(!sb.run(&["init", "tcsh"]).status.success());
}

#[test]
fn shipped_examples_work() {
    let sb = Sandbox::new("examples");
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let demo = sb.dir("demo");
    let backend = format!("script:{}", examples.join("offline-demo.jsonl").display());
    let t = ok(&sb.run(&["do", "-C", demo.to_str().unwrap(), "-y", "--non-interactive", "-b", &backend, "make this a git repo"]));
    assert!(t.contains("verified"), "{t}");
    assert!(demo.join(".git").is_dir());

    ok(&sb.run(&["recipe", "import", examples.join("recipes/rust-ci.toml").to_str().unwrap()]));
    let t = ok(&sb.run(&["replay", "rust-ci", "-p", "profile=release", "--dry-run"]));
    assert!(t.contains("cargo build --workspace --profile release"), "{t}");
}
