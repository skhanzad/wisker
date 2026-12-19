//! Process execution with live output and bounded capture.
//!
//! * **Direct spawn fast path**: plain `program args` lines skip the shell entirely
//!   (saves 150-400ms per command under PowerShell).
//! * **Tee**: output streams to the terminal as it arrives while the last N bytes are
//!   captured for the predictor, the agent and the audit log.
//! * **Inherit**: full TTY passthrough for interactive programs (no capture).
//! * Timeouts and interruption kill the whole process tree.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wisker_core::shell::Shell;
use wisker_core::text::{TailBuffer, Utf8Chunker, clean_terminal_output};

/// Receives live output (stdout and stderr interleaved, whole UTF-8 characters, terminal
/// escapes intact) instead of the terminal, e.g. to draw it inside a pane.
pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Io {
    /// Stream to the terminal (or the spec's sink) and capture the tail.
    Tee,
    /// Hand the terminal to the child (interactive programs). Nothing is captured.
    Inherit,
    /// Capture only.
    Quiet,
}

pub struct ExecSpec<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    pub shell: &'a Shell,
    /// Environment overrides: `Some(v)` sets, `None` removes.
    pub env: &'a [(String, Option<String>)],
    pub io: Io,
    /// Give the child no stdin (agent mode: never block on a prompt).
    pub stdin_null: bool,
    pub timeout: Option<Duration>,
    pub tail_bytes: usize,
    /// When this flag becomes true the child tree is killed.
    pub interrupt: Option<&'a AtomicBool>,
    /// Run in its own process group so the whole tree can be killed and terminal
    /// Ctrl-C does not reach it (wisker decides).
    pub isolate: bool,
    /// With [`Io::Tee`]: deliver output here instead of writing it to the terminal.
    pub sink: Option<Sink>,
    /// Windows: give the child a hidden console of its own, so nothing it does can draw
    /// over a full-screen UI. No effect elsewhere.
    pub no_console: bool,
    /// Run this program with these arguments directly; `command` is then only a label.
    pub program: Option<(&'a Path, &'a [String])>,
}

impl<'a> ExecSpec<'a> {
    pub fn new(command: &'a str, cwd: &'a Path, shell: &'a Shell) -> Self {
        Self {
            command,
            cwd,
            shell,
            env: &[],
            io: Io::Tee,
            stdin_null: false,
            timeout: None,
            tail_bytes: 64 * 1024,
            interrupt: None,
            isolate: false,
            sink: None,
            no_console: false,
            program: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    pub exit_code: Option<i32>,
    pub duration: Duration,
    /// Cleaned (ANSI-stripped, CR-collapsed) output tail, stdout and stderr interleaved.
    pub output: String,
    pub output_bytes: u64,
    pub truncated: bool,
    pub timed_out: bool,
    pub interrupted: bool,
    pub spawn_error: Option<String>,
    /// Whether the direct-spawn fast path was used.
    pub direct: bool,
}

impl ExecResult {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out && !self.interrupted
    }
}

fn build(spec: &ExecSpec<'_>, allow_direct: bool) -> (Command, bool) {
    let direct_argv = match spec.program {
        Some((prog, args)) => Some((prog.to_path_buf(), args.to_vec())),
        None => allow_direct.then(|| spec.shell.direct_argv(spec.command)).flatten(),
    };
    let (mut cmd, direct) = match direct_argv {
        Some((prog, args)) => {
            let mut c = Command::new(prog);
            c.args(args);
            (c, true)
        }
        None => (spec.shell.command(spec.command), false),
    };
    cmd.current_dir(spec.cwd);
    for (k, v) in spec.env {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
    if spec.io == Io::Tee {
        // Output is piped but ends up on a terminal: ask tools to keep their colors and
        // to stream instead of block-buffering.
        for (k, v) in [("CLICOLOR_FORCE", "1"), ("FORCE_COLOR", "1"), ("CARGO_TERM_COLOR", "always"), ("PYTHONUNBUFFERED", "1")] {
            if std::env::var_os(k).is_none() {
                cmd.env(k, v);
            }
        }
    }
    cmd.env("WISKER", "1");
    match spec.io {
        Io::Inherit => {
            cmd.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
        }
        Io::Tee | Io::Quiet => {
            cmd.stdin(if spec.stdin_null { Stdio::null() } else { Stdio::inherit() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        }
    }
    #[cfg(unix)]
    if spec.isolate {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut flags = 0;
        if spec.isolate {
            flags |= CREATE_NEW_PROCESS_GROUP;
        }
        if spec.no_console && spec.io != Io::Inherit {
            flags |= CREATE_NO_WINDOW;
        }
        if flags != 0 {
            cmd.creation_flags(flags);
        }
    }
    (cmd, direct)
}

/// Kill a child and all of its descendants.
pub fn kill_tree(child: &mut Child, isolated: bool) {
    let pid = child.id();
    #[cfg(windows)]
    {
        let _ = isolated;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        if isolated {
            let _ = Command::new("kill").args(["-KILL", "--", &format!("-{pid}")]).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }
    let _ = child.kill();
}

fn exit_code(status: ExitStatus) -> Option<i32> {
    if let Some(c) = status.code() {
        return Some(c);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return Some(128 + sig);
        }
    }
    None
}

fn spawn_reader(
    mut src: impl Read + Send + 'static,
    tail: Arc<Mutex<TailBuffer>>,
    tee: bool,
    sink: Option<Sink>,
    is_err: bool,
    done: mpsc::Sender<()>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 16 * 1024];
        let mut chunker = Utf8Chunker::default();
        let mut scratch = Vec::new();
        loop {
            let n = match src.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            if let Some(sink) = &sink {
                let text = chunker.push(&buf[..n], &mut scratch);
                if !text.is_empty() {
                    sink(&text);
                }
            } else if tee {
                if cfg!(windows) {
                    // Windows consoles reject invalid/split UTF-8: re-chunk on boundaries.
                    let text = chunker.push(&buf[..n], &mut scratch);
                    if !text.is_empty() {
                        if is_err {
                            let _ = std::io::stderr().write_all(text.as_bytes());
                        } else {
                            let mut out = std::io::stdout().lock();
                            let _ = out.write_all(text.as_bytes());
                            let _ = out.flush();
                        }
                    }
                } else if is_err {
                    let _ = std::io::stderr().write_all(&buf[..n]);
                } else {
                    let mut out = std::io::stdout().lock();
                    let _ = out.write_all(&buf[..n]);
                    let _ = out.flush();
                }
            }
            if let Ok(mut t) = tail.lock() {
                t.push(&buf[..n]);
            }
        }
        let _ = done.send(());
    })
}

pub fn run(spec: &ExecSpec<'_>) -> ExecResult {
    let start = Instant::now();
    let (mut cmd, mut direct) = build(spec, true);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if direct => {
            // Resolution raced with the filesystem; let the shell handle it.
            let (mut cmd2, _) = build(spec, false);
            direct = false;
            match cmd2.spawn() {
                Ok(c) => c,
                Err(e2) => {
                    return ExecResult {
                        spawn_error: Some(format!("{e}; via shell: {e2}")),
                        duration: start.elapsed(),
                        ..Default::default()
                    };
                }
            }
        }
        Err(e) => return ExecResult { spawn_error: Some(e.to_string()), duration: start.elapsed(), ..Default::default() },
    };

    let tail = Arc::new(Mutex::new(TailBuffer::new(spec.tail_bytes.max(1024))));
    let (done_tx, done_rx) = mpsc::channel();
    let mut readers = 0;
    let tee = spec.io == Io::Tee;
    let sink = spec.sink.clone().filter(|_| tee);
    if let Some(out) = child.stdout.take() {
        spawn_reader(out, tail.clone(), tee, sink.clone(), false, done_tx.clone());
        readers += 1;
    }
    if let Some(err) = child.stderr.take() {
        spawn_reader(err, tail.clone(), tee, sink, true, done_tx.clone());
        readers += 1;
    }
    drop(done_tx);

    let mut timed_out = false;
    let mut interrupted = false;
    let status = if spec.timeout.is_none() && spec.interrupt.is_none() {
        child.wait().ok()
    } else {
        let mut nap = Duration::from_millis(1);
        loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) => {}
                Err(_) => break None,
            }
            if spec.timeout.is_some_and(|t| start.elapsed() >= t) {
                timed_out = true;
                kill_tree(&mut child, spec.isolate);
                break child.wait().ok();
            }
            if spec.interrupt.is_some_and(|f| f.load(Ordering::Relaxed)) {
                interrupted = true;
                kill_tree(&mut child, spec.isolate);
                break child.wait().ok();
            }
            std::thread::sleep(nap);
            nap = (nap * 2).min(Duration::from_millis(10));
        }
    };
    // Drain readers; grandchildren that inherited the pipes may keep them open, so do not
    // wait forever for EOF.
    let drain_deadline = Instant::now() + Duration::from_millis(1500);
    for _ in 0..readers {
        let left = drain_deadline.saturating_duration_since(Instant::now());
        if done_rx.recv_timeout(left).is_err() {
            break;
        }
    }
    let (output, total, truncated) = match tail.lock() {
        Ok(t) => (clean_terminal_output(t.contents()), t.total(), t.truncated()),
        Err(_) => (String::new(), 0, false),
    };
    ExecResult {
        exit_code: status.and_then(exit_code),
        duration: start.elapsed(),
        output,
        output_bytes: total,
        truncated,
        timed_out,
        interrupted,
        spawn_error: None,
        direct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell() -> Shell {
        Shell::detect(None, false)
    }

    #[test]
    fn captures_output_and_exit_codes() {
        let sh = shell();
        let cwd = std::env::temp_dir();
        let mut spec = ExecSpec::new("echo hello-wisker", &cwd, &sh);
        spec.io = Io::Quiet;
        spec.stdin_null = true;
        let r = run(&spec);
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(r.output.contains("hello-wisker"), "{r:?}");

        let mut spec = ExecSpec::new("exit 7", &cwd, &sh);
        spec.io = Io::Quiet;
        spec.stdin_null = true;
        let r = run(&spec);
        assert_eq!(r.exit_code, Some(7), "{r:?}");
        assert!(!r.success());
    }

    #[test]
    fn direct_fast_path_is_used_for_plain_commands() {
        let sh = shell();
        let cwd = std::env::temp_dir();
        let mut spec = ExecSpec::new("git --version", &cwd, &sh);
        spec.io = Io::Quiet;
        spec.stdin_null = true;
        let r = run(&spec);
        if wisker_core::shell::resolve_program("git").is_some() {
            assert!(r.direct, "{r:?}");
            assert!(r.output.contains("git version"));
        }
    }

    #[test]
    fn sink_receives_live_output_and_program_skips_the_shell() {
        let sh = shell();
        let cwd = std::env::temp_dir();
        let seen = Arc::new(Mutex::new(String::new()));
        let s2 = seen.clone();
        let mut spec = ExecSpec::new("echo sink-check", &cwd, &sh);
        spec.stdin_null = true;
        spec.no_console = true;
        spec.sink = Some(Arc::new(move |t: &str| s2.lock().unwrap().push_str(t)));
        let r = run(&spec);
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(seen.lock().unwrap().contains("sink-check"));
        assert!(r.output.contains("sink-check"), "the tail is still captured");

        if let Some(git) = wisker_core::shell::resolve_program("git") {
            let args = vec!["--version".to_string()];
            let mut spec = ExecSpec::new("git (label only)", &cwd, &sh);
            spec.io = Io::Quiet;
            spec.stdin_null = true;
            spec.program = Some((&git, &args));
            let r = run(&spec);
            assert!(r.direct && r.output.contains("git version"), "{r:?}");
        }
    }

    #[test]
    fn timeout_kills() {
        let sh = shell();
        let cwd = std::env::temp_dir();
        let cmd = if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" };
        let mut spec = ExecSpec::new(cmd, &cwd, &sh);
        spec.io = Io::Quiet;
        spec.stdin_null = true;
        spec.isolate = true;
        spec.timeout = Some(Duration::from_millis(1500));
        let t = Instant::now();
        let r = run(&spec);
        assert!(r.timed_out, "{r:?}");
        assert!(t.elapsed() < Duration::from_secs(10));
    }
}
