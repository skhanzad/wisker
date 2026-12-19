//! The interactive terminal: a shell front-end with inline prediction, seamless
//! hand-off to the agent (`@ goal`, Ctrl+G), wisker commands (`:log`), and versioned
//! manual sessions.

use anyhow::Result;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use wisker_agent::state::{parse_cd, resolve_dir};
use wisker_core::context::{EnvSnapshot, ProjectInfo, detect_project, git_info};
use wisker_core::shell::{Flavor, is_interactive, split_words};
use wisker_core::text::tail_utf8;
use wisker_core::time::{format_duration_ms, now_ms};
use wisker_exec::{ExecResult, ExecSpec, Io};
use wisker_predict::slm::{SlmContext, SlmWorker, build_prompt};
use wisker_predict::{HistoryRecord, Predictor, Query};
use wisker_store::{Event, Origin, Recorder, SessionMode, SessionStatus};

use crate::app::App;
use crate::cli::{AgentFlags, Cli};
use crate::commands;
use crate::editor::{Assist, Candidate, Editor, NoAssist, ReadResult};
use crate::style::{self, bold, gray, red, yellow};

struct Last {
    cmd: String,
    exit: Option<i32>,
    output: String,
    interrupted: bool,
}

struct State {
    cwd: PathBuf,
    prev_dir: Option<PathBuf>,
    last: Option<Last>,
    recent: Vec<(String, Option<i32>)>,
    project: ProjectInfo,
    manual: Option<Recorder>,
    manual_commands: u32,
    manual_broken: bool,
    last_exit: i32,
}

#[derive(PartialEq, Eq)]
enum Flow {
    Continue,
    Exit,
}

struct ReplAssist<'a> {
    predictor: &'a mut Predictor,
    cwd: &'a str,
    last: Option<&'a Last>,
    project: &'a ProjectInfo,
    slm: Option<&'a mut SlmWorker>,
    slm_ctx: Option<&'a SlmContext>,
    debounce: Duration,
    slm_score: f32,
    pending: Option<u64>,
    top: f32,
}

impl Assist for ReplAssist<'_> {
    fn suggest(&mut self, line: &str) -> Vec<Candidate> {
        let q = Query {
            buffer: line,
            cwd: Some(self.cwd),
            last_cmd: self.last.map(|l| l.cmd.as_str()),
            last_exit: self.last.and_then(|l| l.exit),
            last_output: self.last.map(|l| l.output.as_str()),
            project: Some(self.project),
            now: now_ms(),
            limit: 6,
        };
        let out: Vec<Candidate> =
            self.predictor.predict(&q).into_iter().map(|s| Candidate { text: s.text, source: s.source.name(), score: s.score }).collect();
        self.top = out.first().map_or(0.0, |c| c.score);
        out
    }

    fn debounce(&self) -> Option<Duration> {
        self.slm.is_some().then_some(self.debounce)
    }

    fn idle(&mut self, line: &str) {
        // A confident statistical prediction needs no second opinion.
        if self.top >= 0.85 {
            return;
        }
        if let (Some(w), Some(ctx)) = (self.slm.as_deref_mut(), self.slm_ctx) {
            self.pending = Some(w.request(build_prompt(ctx, line), line.to_string()));
        }
    }

    fn pending(&self) -> bool {
        self.pending.is_some()
    }

    fn poll(&mut self, line: &str) -> Option<Candidate> {
        let generation = self.pending?;
        let done = self.slm.as_deref_mut()?.poll()?;
        if done.generation < generation {
            return None;
        }
        self.pending = None;
        let text = done.line?;
        (text.len() > line.len() && text.starts_with(line)).then_some(Candidate { text, source: "slm", score: self.slm_score })
    }

    fn reject(&mut self, text: &str) {
        self.predictor.model.reject(text);
    }
}

fn short_dir(p: &Path) -> String {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let (base, rest) = match home.as_deref().and_then(|h| p.strip_prefix(h).ok()) {
        Some(rest) => ("~".to_string(), rest.to_path_buf()),
        None => (String::new(), p.to_path_buf()),
    };
    let parts: Vec<String> = rest.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let sep = std::path::MAIN_SEPARATOR;
    if base.is_empty() {
        if parts.len() <= 4 {
            return p.display().to_string();
        }
        let ell = if style::fancy() { "…" } else { "..." };
        return format!("{}{sep}{ell}{sep}{}", parts[0].trim_end_matches(['\\', '/']), parts[parts.len() - 2..].join(&sep.to_string()));
    }
    match parts.len() {
        0 => base,
        n if n <= 3 => format!("{base}{sep}{}", parts.join(&sep.to_string())),
        n => {
            let ell = if style::fancy() { "…" } else { "..." };
            format!("{base}{sep}{ell}{sep}{}", parts[n - 2..].join(&sep.to_string()))
        }
    }
}

fn prompt(st: &State) -> (String, usize) {
    let dir = short_dir(&st.cwd);
    let branch = git_info(&st.cwd).and_then(|g| g.branch.or(g.detached.map(|d| format!("@{d}"))));
    let ok = st.last.as_ref().is_none_or(|l| l.exit == Some(0) || l.interrupted);
    let arrow = style::sym_arrow();
    let mut plain = dir.clone();
    let mut styled = style::paint("1;36", &dir);
    if let Some(b) = branch {
        plain.push_str(&format!(" {b}"));
        styled.push_str(&format!(" {}", style::magenta(&b)));
    }
    plain.push_str(&format!(" {arrow} "));
    styled.push_str(&format!(" {} ", if ok { style::green(arrow) } else { style::red(arrow) }));
    (styled, style::width(&plain))
}

fn slm_context(app: &App, st: &State) -> SlmContext {
    SlmContext {
        os: std::env::consts::OS.into(),
        shell: app.shell.name(),
        cwd: st.cwd.display().to_string(),
        git_branch: git_info(&st.cwd).and_then(|g| g.branch),
        project: st.project.kinds.iter().map(|k| k.name().to_string()).collect(),
        recent: st.recent.iter().rev().take(8).rev().cloned().collect(),
        last_output: st.last.as_ref().map(|l| tail_utf8(&l.output, 1500).to_string()),
    }
}

const HELP: &str = "\
  @ <goal>           hand a goal to the agent: it plans, runs, repairs and verifies
  @@ [refinement]    resume the current workflow (HEAD), optionally refining the goal
  Ctrl+G             agent: run the typed goal, or fix the last failed command
  !<command>         run with the terminal attached (no output capture)
  :<subcommand>      any wisker subcommand, e.g. :sessions, :log, :replay <recipe>, :doctor
  cd, export, unset, $env:X=..   handled by wisker, so they persist across commands
   <command>         (leading space) not recorded and not learned
  history            recent commands

  Tab / Right / End  accept the suggestion       Alt+F / Ctrl+Right  accept one word
  Shift+Tab          next suggestion             Esc / Ctrl+K        dismiss (wisker learns)
  Up / Down          history matching the typed prefix
  Ctrl+R             search history              Ctrl+L clear  Ctrl+C cancel  Ctrl+D exit";

fn banner(app: &mut App) {
    let learned = if app.cfg.predict.enabled { app.predictor().map(|p| p.model.stats().commands).unwrap_or(0) } else { 0 };
    let slm =
        if app.cfg.predict.slm != "off" { format!(" + {} {}", app.cfg.predict.slm, app.cfg.predict.slm_model) } else { String::new() };
    let d = style::sym_dot();
    println!(
        "{} {}  {}",
        bold("wisker"),
        gray(env!("CARGO_PKG_VERSION")),
        gray(format!("{d} {} {d} agent: {} {d} predictions: {learned} commands learned{slm}", app.shell.name(), app.cfg.agent.backend))
    );
    println!("{}", gray(format!("Tab accept {d} Shift+Tab next {d} Esc dismiss {d} @ goal: agent {d} Ctrl+G: fix last failure {d} :help")));
}

pub fn run(app: &mut App) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let mut st = State {
        project: detect_project(&cwd),
        cwd,
        prev_dir: None,
        last: None,
        recent: Vec::new(),
        manual: None,
        manual_commands: 0,
        manual_broken: false,
        last_exit: 0,
    };
    let mut editor = Editor::new(wisker_predict::history::recent_commands(&app.paths.history_file(), 2000));
    if !std::io::stdin().is_terminal() {
        let code = run_piped(app, &mut st, &mut editor);
        finish(app, &mut st);
        return code;
    }
    banner(app);
    let mut slm = if app.cfg.predict.enabled { wisker_predict::slm::from_config(&app.cfg.predict).map(SlmWorker::spawn) } else { None };
    let debounce = Duration::from_millis(app.cfg.predict.debounce_ms.max(10));
    loop {
        let (prompt, width) = prompt(&st);
        let res = if app.cfg.predict.enabled {
            let slm_ctx = slm.as_ref().map(|_| slm_context(app, &st));
            let cwd = st.cwd.to_string_lossy().into_owned();
            let slm_score = app.cfg.predict.slm_override_below;
            let predictor = app.predictor()?;
            let mut assist = ReplAssist {
                predictor,
                cwd: &cwd,
                last: st.last.as_ref(),
                project: &st.project,
                slm: slm.as_mut(),
                slm_ctx: slm_ctx.as_ref(),
                debounce,
                slm_score,
                pending: None,
                top: 0.0,
            };
            editor.read_line(&prompt, width, "", &mut assist)?
        } else {
            editor.read_line(&prompt, width, "", &mut NoAssist)?
        };
        match res {
            ReadResult::Eof => break,
            ReadResult::Interrupted => {}
            ReadResult::Agent(buf) => agent_key(app, &mut st, buf.trim()),
            ReadResult::Line(line) => {
                editor.add_history(&line);
                if handle_line(app, &mut st, &editor, &line)? == Flow::Exit {
                    break;
                }
            }
        }
    }
    finish(app, &mut st);
    Ok(0)
}

fn run_piped(app: &mut App, st: &mut State, editor: &mut Editor) -> Result<i32> {
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        let line = line.trim_end_matches('\r');
        editor.add_history(line);
        if handle_line(app, st, editor, line)? == Flow::Exit {
            break;
        }
    }
    Ok(st.last_exit)
}

fn finish(app: &mut App, st: &mut State) {
    if let Some(mut rec) = st.manual.take()
        && let Ok(store) = app.store()
    {
        let ev =
            Event::SessionEnd { status: SessionStatus::Completed, summary: format!("{} command(s) run interactively", st.manual_commands) };
        let _ = rec.record(store, &ev, "user");
        let _ = store.sync();
    }
}

fn agent_key(app: &mut App, st: &mut State, buf: &str) {
    let goal = buf.trim_start_matches('@').trim();
    if !goal.is_empty() {
        run_agent(app, st, goal, None);
        return;
    }
    let failed = st.last.as_ref().filter(|l| l.exit.is_some_and(|c| c != 0) && !l.interrupted);
    match failed {
        Some(l) => {
            let goal = format!(
                "The command `{}` failed with exit code {}. Diagnose the root cause and fix it, so that the command succeeds.\n\nIts output ended with:\n{}",
                l.cmd,
                l.exit.unwrap_or(-1),
                tail_utf8(&l.output, 3000)
            );
            let verify = Some(l.cmd.clone());
            run_agent(app, st, &goal, verify);
        }
        None => eprintln!("{}", gray("Ctrl+G hands a goal to the agent: type the goal first, or press it right after a failed command")),
    }
}

fn run_agent(app: &mut App, st: &mut State, goal: &str, verify: Option<String>) {
    if let Err(e) = commands::run_agent(app, goal, &st.cwd, verify, &AgentFlags::default()) {
        eprintln!("{} {e:#}", red("agent:"));
    }
    st.last = None;
    st.project = detect_project(&st.cwd);
}

fn handle_line(app: &mut App, st: &mut State, editor: &Editor, line: &str) -> Result<Flow> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(Flow::Continue);
    }
    let private = line.starts_with(' ') && app.cfg.record.ignore_space_prefixed;
    if let Some(rest) = trimmed.strip_prefix("@@") {
        let refine = Some(rest.trim().to_string()).filter(|r| !r.is_empty());
        match commands::resume(app, "HEAD", refine, None, &AgentFlags::default()) {
            Ok(_) => {}
            Err(e) => eprintln!("{} {e:#}", red("resume:")),
        }
        st.last = None;
        return Ok(Flow::Continue);
    }
    if let Some(goal) = trimmed.strip_prefix('@') {
        if goal.trim().is_empty() {
            eprintln!("{}", gray("usage: @ <goal>   e.g. @ make the tests pass"));
        } else {
            run_agent(app, st, goal.trim(), None);
        }
        return Ok(Flow::Continue);
    }
    if let Some(rest) = trimmed.strip_prefix(':') {
        wisker_command(app, st, rest.trim());
        return Ok(Flow::Continue);
    }
    match trimmed {
        "exit" | "quit" | "logout" => return Ok(Flow::Exit),
        "clear" | "cls" | "Clear-Host" => {
            print!("\x1b[2J\x1b[3J\x1b[H");
            let _ = std::io::stdout().flush();
            return Ok(Flow::Continue);
        }
        "history" | "h" => {
            let n = editor.history.len();
            for (i, h) in editor.history.iter().enumerate().skip(n.saturating_sub(30)) {
                println!("{} {h}", gray(format!("{:>5}", i + 1)));
            }
            return Ok(Flow::Continue);
        }
        _ => {}
    }
    if env_builtin(app, trimmed) {
        return Ok(Flow::Continue);
    }
    let cd_line = match trimmed.get(..6) {
        Some(p) if p.eq_ignore_ascii_case("cd /d ") => format!("cd {}", &trimmed[6..]),
        _ => trimmed.to_string(),
    };
    if let Some(target) = parse_cd(&cd_line) {
        change_dir(app, st, &target, trimmed, private);
        return Ok(Flow::Continue);
    }
    let (cmd, force_inherit) = match trimmed.strip_prefix('!') {
        Some(rest) if !rest.trim().is_empty() => (rest.trim(), true),
        _ => (trimmed, false),
    };
    execute(app, st, cmd, force_inherit, private);
    Ok(Flow::Continue)
}

fn wisker_command(app: &mut App, st: &mut State, rest: &str) {
    if rest.is_empty() || rest == "help" || rest == "?" {
        println!("{HELP}");
        return;
    }
    let Some(words) = split_words(rest, app.shell.flavor == Flavor::Posix) else {
        eprintln!("{}", red("unbalanced quotes"));
        return;
    };
    match Cli::try_parse_from(std::iter::once("wisker".to_string()).chain(words)) {
        Ok(cli) => match cli.command {
            None => eprintln!("{}", gray("already in the interactive terminal")),
            Some(c) => match commands::run(app, c) {
                Ok(0) => {}
                Ok(code) => eprintln!("{}", gray(format!("exit {code}"))),
                Err(e) => eprintln!("{} {e:#}", red("error:")),
            },
        },
        Err(e) => {
            let _ = e.print();
        }
    }
    st.project = detect_project(&st.cwd);
}

fn var_value(app: &App, name: &str) -> String {
    let hit = app.env.iter().rev().find(|(k, _)| if cfg!(windows) { k.eq_ignore_ascii_case(name) } else { k == name });
    match hit {
        Some((_, v)) => v.clone().unwrap_or_default(),
        None => std::env::var(name).unwrap_or_default(),
    }
}

/// Expand `$NAME`, `${NAME}`, `$env:NAME` and `%NAME%` against the overlay and process env.
fn expand_vars(app: &App, s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    let ident = |j: usize| {
        let mut k = j;
        while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_') {
            k += 1;
        }
        k
    };
    while i < b.len() {
        match b[i] {
            b'$' if s[i + 1..].starts_with('{') => {
                if let Some(end) = s[i + 2..].find('}') {
                    out.push_str(&var_value(app, &s[i + 2..i + 2 + end]));
                    i += end + 3;
                    continue;
                }
            }
            b'$' => {
                let start = if s.get(i + 1..i + 5).is_some_and(|p| p.eq_ignore_ascii_case("env:")) { i + 5 } else { i + 1 };
                let end = ident(start);
                if end > start {
                    out.push_str(&var_value(app, &s[start..end]));
                    i = end;
                    continue;
                }
            }
            b'%' => {
                let end = ident(i + 1);
                if end > i + 1 && b.get(end) == Some(&b'%') {
                    out.push_str(&var_value(app, &s[i + 1..end]));
                    i = end + 1;
                    continue;
                }
            }
            _ => {}
        }
        let ch = s[i..].chars().next().expect("in bounds");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn unquote(v: &str) -> &str {
    let v = v.trim();
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            return &v[1..v.len() - 1];
        }
    }
    v
}

fn set_env(app: &mut App, name: &str, value: Option<String>) {
    app.env.retain(|(k, _)| if cfg!(windows) { !k.eq_ignore_ascii_case(name) } else { k != name });
    app.env.push((name.to_string(), value));
}

fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') && !n.as_bytes()[0].is_ascii_digit()
}

/// Environment changes must outlive a single command, so wisker handles them itself.
fn env_builtin(app: &mut App, line: &str) -> bool {
    if let Some(rest) = line.strip_prefix("export ") {
        for assignment in split_words(rest, true).unwrap_or_default() {
            if let Some((k, v)) = assignment.split_once('=')
                && valid_name(k)
            {
                let v = expand_vars(app, v);
                set_env(app, k, Some(v));
            }
        }
        return true;
    }
    if let Some(rest) = line.strip_prefix("unset ") {
        for name in rest.split_whitespace() {
            set_env(app, name, None);
        }
        return true;
    }
    if line.len() > 5
        && line[..5].eq_ignore_ascii_case("$env:")
        && let Some((k, v)) = line[5..].split_once('=')
    {
        let k = k.trim();
        if valid_name(k) {
            let v = expand_vars(app, unquote(v));
            set_env(app, k, Some(v));
            return true;
        }
        return false;
    }
    if app.shell.flavor == Flavor::Cmd
        && line.len() > 4
        && line[..4].eq_ignore_ascii_case("set ")
        && let Some((k, v)) = line[4..].split_once('=')
        && valid_name(k.trim())
    {
        let v = expand_vars(app, v);
        set_env(app, k.trim(), Some(v));
        return true;
    }
    false
}

fn change_dir(app: &mut App, st: &mut State, target: &str, original: &str, private: bool) {
    let target = unquote(target);
    let new = if target == "-" {
        match st.prev_dir.clone() {
            Some(p) => p,
            None => {
                eprintln!("{}", red("cd: no previous directory"));
                return;
            }
        }
    } else {
        resolve_dir(&st.cwd.to_string_lossy(), &expand_vars(app, target))
    };
    let ok = new.is_dir() && std::env::set_current_dir(&new).is_ok();
    if ok {
        st.prev_dir = Some(std::mem::replace(&mut st.cwd, new));
        st.project = detect_project(&st.cwd);
        if target == "-" {
            println!("{}", st.cwd.display());
        }
    } else {
        eprintln!("{} {}", red("cd: no such directory:"), new.display());
    }
    let exit = Some(if ok { 0 } else { 1 });
    if !private {
        let cwd = st.prev_dir.clone().filter(|_| ok).unwrap_or_else(|| st.cwd.clone());
        learn(app, original, &cwd, exit, 0);
        record_manual(app, st, original, &cwd, exit, 0, "", 0, false);
    }
    st.last_exit = if ok { 0 } else { 1 };
}

fn learn(app: &mut App, cmd: &str, cwd: &Path, exit: Option<i32>, ms: u64) {
    if let Ok(p) = app.predictor() {
        let rec = HistoryRecord {
            ts: now_ms(),
            cmd: cmd.to_string(),
            cwd: Some(cwd.to_string_lossy().into_owned()),
            exit,
            dur: Some(ms),
            src: Some("repl".into()),
        };
        let _ = p.record(rec);
    }
}

fn interrupted_exit(code: Option<i32>) -> bool {
    // 130 = SIGINT; 0xC000013A = STATUS_CONTROL_C_EXIT on Windows.
    matches!(code, Some(130) | Some(-1073741510))
}

fn execute(app: &mut App, st: &mut State, cmd: &str, force_inherit: bool, private: bool) {
    let interactive = force_inherit || is_interactive(cmd, &app.cfg.shell.interactive);
    let env = app.env.clone();
    let spec = ExecSpec {
        command: cmd,
        cwd: &st.cwd,
        shell: &app.shell,
        env: &env,
        io: if interactive { Io::Inherit } else { Io::Tee },
        stdin_null: false,
        timeout: None,
        tail_bytes: app.cfg.record.output_tail_bytes,
        interrupt: None,
        isolate: false,
    };
    app.reset_interrupt();
    let r: ExecResult = wisker_exec::run(&spec);
    let interrupted = r.interrupted || app.interrupted() || interrupted_exit(r.exit_code);
    app.reset_interrupt();
    if let Some(e) = &r.spawn_error {
        eprintln!("{} {e}", red("wisker:"));
    }
    let ms = r.duration.as_millis() as u64;
    let failed = !r.success() && !interrupted;
    if failed || ms >= 5_000 {
        let code = r.exit_code.map_or("?".into(), |c| c.to_string());
        let msg = format!("exit {code} {} {}", style::sym_dot(), format_duration_ms(ms));
        eprintln!("{}", if failed { red(msg) } else { gray(msg) });
    }
    let cwd = st.cwd.clone();
    if !private {
        learn(app, cmd, &cwd, r.exit_code, ms);
        record_manual(app, st, cmd, &cwd, r.exit_code, ms, &r.output, r.output_bytes, interrupted);
    }
    if failed {
        let fixes = app.predictor().map(|p| p.rules.fixes(cmd, r.exit_code, &r.output)).unwrap_or_default();
        let hint = style::sym_hint();
        match fixes.first() {
            Some(f) => eprintln!(
                "  {} {} {}",
                yellow(hint),
                bold(&f.command),
                gray(format!("({}) {} Tab accepts {} Ctrl+G lets the agent fix it", f.rule, style::sym_dot(), style::sym_dot()))
            ),
            None => eprintln!("  {} {}", yellow(hint), gray("Ctrl+G lets the agent diagnose and fix this")),
        }
    }
    st.last_exit = r.exit_code.unwrap_or(1);
    st.recent.push((cmd.to_string(), r.exit_code));
    if st.recent.len() > 16 {
        st.recent.remove(0);
    }
    st.last = Some(Last { cmd: cmd.to_string(), exit: r.exit_code, output: r.output, interrupted });
    st.project = detect_project(&st.cwd);
}

/// Version manual commands as an `m/<id>` session (output tails included, redacted).
#[allow(clippy::too_many_arguments)]
fn record_manual(
    app: &mut App,
    st: &mut State,
    cmd: &str,
    cwd: &Path,
    exit: Option<i32>,
    ms: u64,
    output: &str,
    output_bytes: u64,
    interrupted: bool,
) {
    if !app.cfg.record.manual_sessions || st.manual_broken {
        return;
    }
    if app.cfg.record.redact_secrets && wisker_core::privacy::looks_sensitive(cmd) {
        return;
    }
    let redact = app.cfg.record.redact_secrets;
    let shell_name = app.shell.name();
    let Ok(store) = app.store() else { return };
    let mut go = || -> Result<()> {
        let cwd_s = cwd.to_string_lossy().into_owned();
        if st.manual.is_none() {
            let env = store.put_blob(EnvSnapshot::capture(cwd, &shell_name).describe().as_bytes())?;
            let start = Event::SessionStart {
                mode: SessionMode::Manual,
                goal: format!("interactive session in {cwd_s}"),
                cwd: cwd_s.clone(),
                os: std::env::consts::OS.into(),
                shell: shell_name.clone(),
                backend: None,
                model: None,
                effort: None,
                verify: None,
                recipe: None,
                env: Some(env),
                forked_from: None,
            };
            st.manual = Some(Recorder::begin(store, &start, "user")?);
        }
        let out = if output.is_empty() {
            None
        } else if redact {
            Some(store.put_blob(wisker_core::privacy::redact(output).as_bytes())?)
        } else {
            Some(store.put_blob(output.as_bytes())?)
        };
        let ev = Event::Command {
            command: cmd.to_string(),
            cwd: cwd_s,
            origin: Origin::User,
            exit_code: exit,
            duration_ms: ms,
            output: out,
            output_bytes,
            timed_out: false,
            interrupted,
            step: None,
        };
        st.manual.as_mut().expect("manual session started").record(store, &ev, "user")?;
        st.manual_commands += 1;
        Ok(())
    };
    if let Err(e) = go() {
        st.manual_broken = true;
        eprintln!("{} {e:#} (manual session recording disabled for this run)", yellow("wisker:"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_dirs() {
        let home = PathBuf::from(std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap());
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(short_dir(&home), "~");
        assert_eq!(short_dir(&home.join("a").join("b")), format!("~{sep}a{sep}b"));
        assert!(short_dir(&home.join("a").join("b").join("c").join("d")).ends_with(&format!("{sep}c{sep}d")));
    }

    #[test]
    fn quoting_helpers() {
        assert_eq!(unquote("\"a b\""), "a b");
        assert_eq!(unquote("'x'"), "x");
        assert_eq!(unquote("plain"), "plain");
        assert!(valid_name("PATH") && valid_name("_X1") && !valid_name("1X") && !valid_name("A-B"));
    }
}
