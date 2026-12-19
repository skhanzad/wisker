//! The inline (single-column) terminal: a shell front-end with inline prediction,
//! hand-off to the agent (`@ goal`, Ctrl+G), wisker commands (`:log`), and versioned
//! manual sessions. Also serves piped input. The split layout lives in [`crate::tui`].

use anyhow::Result;
use std::io::{BufRead, IsTerminal, Write};
use std::time::Duration;

use clap::Parser;
use wisker_agent::state::parse_cd;
use wisker_core::shell::{Flavor, is_interactive, split_words};
use wisker_core::time::format_duration_ms;
use wisker_exec::{ExecSpec, Io};
use wisker_predict::slm::SlmWorker;

use crate::app::App;
use crate::cli::{AgentFlags, Cli};
use crate::commands;
use crate::editor::{Editor, NoAssist, ReadResult};
use crate::session::{self, ShellAssist, State};
use crate::style::{self, bold, gray, red, yellow};

#[derive(PartialEq, Eq)]
enum Flow {
    Continue,
    Exit,
}

fn prompt(st: &State) -> (String, usize) {
    let dir = session::short_dir(&st.cwd);
    let branch = session::git_branch(&st.cwd);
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

pub const HELP: &str = "\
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
    let mut st = State::new(std::env::current_dir()?);
    let mut editor = Editor::new(wisker_predict::history::recent_commands(&app.paths.history_file(), 2000));
    if !std::io::stdin().is_terminal() {
        let code = run_piped(app, &mut st, &mut editor);
        session::finish(app, &mut st);
        return code;
    }
    banner(app);
    let mut slm = if app.cfg.predict.enabled { wisker_predict::slm::from_config(&app.cfg.predict).map(SlmWorker::spawn) } else { None };
    let debounce = Duration::from_millis(app.cfg.predict.debounce_ms.max(10));
    loop {
        let (prompt, width) = prompt(&st);
        let res = if app.cfg.predict.enabled {
            let slm_ctx = slm.as_ref().map(|_| session::slm_context(app, &st));
            let cwd = st.cwd.to_string_lossy().into_owned();
            let slm_score = app.cfg.predict.slm_override_below;
            let predictor = app.predictor()?;
            let mut assist = ShellAssist {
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
    session::finish(app, &mut st);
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

fn agent_key(app: &mut App, st: &mut State, buf: &str) {
    let goal = buf.trim_start_matches('@').trim();
    if !goal.is_empty() {
        run_agent(app, st, goal, None);
        return;
    }
    match st.fix_last_failure_goal() {
        Some((goal, verify)) => run_agent(app, st, &goal, Some(verify)),
        None => eprintln!("{}", gray("Ctrl+G hands a goal to the agent: type the goal first, or press it right after a failed command")),
    }
}

fn run_agent(app: &mut App, st: &mut State, goal: &str, verify: Option<String>) {
    if let Err(e) = commands::run_agent(app, goal, &st.cwd, verify, &AgentFlags::default()) {
        eprintln!("{} {e:#}", red("agent:"));
    }
    st.last = None;
    st.project = wisker_core::context::detect_project(&st.cwd);
}

fn handle_line(app: &mut App, st: &mut State, editor: &Editor, line: &str) -> Result<Flow> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(Flow::Continue);
    }
    let private = line.starts_with(' ') && app.cfg.record.ignore_space_prefixed;
    if let Some(rest) = trimmed.strip_prefix("@@") {
        let refine = Some(rest.trim().to_string()).filter(|r| !r.is_empty());
        if let Err(e) = commands::resume(app, "HEAD", refine, None, &AgentFlags::default()) {
            eprintln!("{} {e:#}", red("resume:"));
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
    if session::env_builtin(app, trimmed) {
        return Ok(Flow::Continue);
    }
    let cd_line = match trimmed.get(..6) {
        Some(p) if p.eq_ignore_ascii_case("cd /d ") => format!("cd {}", &trimmed[6..]),
        _ => trimmed.to_string(),
    };
    if let Some(target) = parse_cd(&cd_line) {
        match session::change_dir(app, st, &target, trimmed, private) {
            Ok(Some(dir)) => println!("{dir}"),
            Ok(None) => {}
            Err(msg) => eprintln!("{}", red(msg)),
        }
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
    st.project = wisker_core::context::detect_project(&st.cwd);
}

fn execute(app: &mut App, st: &mut State, cmd: &str, force_inherit: bool, private: bool) {
    let interactive = force_inherit || is_interactive(cmd, &app.cfg.shell.interactive);
    let env = app.env.clone();
    let mut spec = ExecSpec::new(cmd, &st.cwd, &app.shell);
    spec.env = &env;
    spec.io = if interactive { Io::Inherit } else { Io::Tee };
    spec.tail_bytes = app.cfg.record.output_tail_bytes;
    app.reset_interrupt();
    let r = wisker_exec::run(&spec);
    let ctrl_c = app.interrupted();
    app.reset_interrupt();
    if let Some(e) = &r.spawn_error {
        eprintln!("{} {e}", red("wisker:"));
    }
    let out = session::after_command(app, st, cmd, &r, ctrl_c, private);
    let ms = r.duration.as_millis() as u64;
    if out.failed || ms >= 5_000 {
        let code = r.exit_code.map_or("?".into(), |c| c.to_string());
        let msg = format!("exit {code} {} {}", style::sym_dot(), format_duration_ms(ms));
        eprintln!("{}", if out.failed { red(msg) } else { gray(msg) });
    }
    if let Some(w) = out.warning {
        eprintln!("{} {w}", yellow("wisker:"));
    }
    if out.failed {
        let hint = style::sym_hint();
        match out.fix {
            Some((fix, rule)) => eprintln!(
                "  {} {} {}",
                yellow(hint),
                bold(&fix),
                gray(format!("({rule}) {} Tab accepts {} Ctrl+G lets the agent fix it", style::sym_dot(), style::sym_dot()))
            ),
            None => eprintln!("  {} {}", yellow(hint), gray("Ctrl+G lets the agent diagnose and fix this")),
        }
    }
}
