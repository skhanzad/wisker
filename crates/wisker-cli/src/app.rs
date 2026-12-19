//! Process-wide context shared by every command and the interactive terminal: paths,
//! configuration, shell, the Ctrl-C flag, and lazily opened store and predictor.

use anyhow::{Result, anyhow};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use wisker_agent::{AgentOptions, Backend, create_backend};
use wisker_core::shell::Shell;
use wisker_core::{Config, Effort, Paths};
use wisker_exec::ApprovalMode;
use wisker_predict::{HistoryRecord, Predictor};
use wisker_store::Store;

use crate::cli::AgentFlags;
use crate::style;

static PRESSES: AtomicU32 = AtomicU32::new(0);

pub struct App {
    pub paths: Paths,
    pub cfg: Config,
    pub cfg_error: Option<String>,
    pub shell: Shell,
    /// Environment overlay (REPL `export`s) applied to every command wisker runs.
    pub env: Vec<(String, Option<String>)>,
    interrupt: Arc<AtomicBool>,
    store: Option<Store>,
    predictor: Option<Predictor>,
}

impl App {
    pub fn new(home: Option<PathBuf>) -> Result<Self> {
        let paths = match home {
            Some(h) => Paths::at(h),
            None => Paths::resolve(),
        };
        paths.ensure().map_err(|e| anyhow!("cannot create {}: {e}", paths.home().display()))?;
        let (cfg, cfg_error) = match Config::load(&paths.config_file()) {
            Ok(c) => (c, None),
            Err(e) => (Config::default(), Some(format!("{e:#}"))),
        };
        if let Some(e) = &cfg_error {
            eprintln!("{} {e}; using defaults", style::yellow("warning:"));
        }
        let shell = Shell::detect(cfg.shell.program.as_deref(), cfg.shell.load_profile);
        let interrupt = Arc::new(AtomicBool::new(false));
        let flag = interrupt.clone();
        // Ctrl-C never kills wisker itself: it interrupts the running step. Three presses
        // in a row are an emergency exit.
        let _ = ctrlc::set_handler(move || {
            flag.store(true, Ordering::SeqCst);
            if PRESSES.fetch_add(1, Ordering::SeqCst) >= 2 {
                std::process::exit(130);
            }
        });
        Ok(Self { paths, cfg, cfg_error, shell, env: Vec::new(), interrupt, store: None, predictor: None })
    }

    /// Clear the Ctrl-C flag and hand it out for a new operation.
    pub fn arm_interrupt(&self) -> Arc<AtomicBool> {
        self.reset_interrupt();
        self.interrupt.clone()
    }

    pub fn interrupted(&self) -> bool {
        self.interrupt.load(Ordering::SeqCst)
    }

    pub fn reset_interrupt(&self) {
        self.interrupt.store(false, Ordering::SeqCst);
        PRESSES.store(0, Ordering::SeqCst);
    }

    pub fn store(&mut self) -> Result<&mut Store> {
        if self.store.is_none() {
            self.store = Some(Store::open(&self.paths.store_dir())?);
        }
        Ok(self.store.as_mut().expect("store just opened"))
    }

    pub fn predictor(&mut self) -> Result<&mut Predictor> {
        if self.predictor.is_none() {
            self.predictor = Some(Predictor::open(&self.paths, &self.cfg)?);
        }
        Ok(self.predictor.as_mut().expect("predictor just opened"))
    }

    /// Relearn the model from the history log. The loaded model is dropped (and saved)
    /// first so it cannot overwrite the rebuilt snapshot later.
    pub fn rebuild_predictor(&mut self) -> Result<&mut Predictor> {
        self.predictor = None;
        self.predictor = Some(Predictor::rebuild(&self.paths, &self.cfg)?);
        Ok(self.predictor.as_mut().expect("predictor just rebuilt"))
    }

    pub fn backend(&self, f: &AgentFlags) -> Result<Box<dyn Backend>> {
        let spec = f.backend.as_deref().unwrap_or(&self.cfg.agent.backend);
        create_backend(spec, &self.cfg, &self.paths, f.model.as_deref(), self.effort(f))
    }

    pub fn effort(&self, f: &AgentFlags) -> Effort {
        f.effort.unwrap_or(self.cfg.agent.effort)
    }

    pub fn agent_options(&self, f: &AgentFlags) -> Result<AgentOptions> {
        let mode = match (&f.approve, f.yes) {
            (Some(m), _) => m.as_str(),
            (None, true) => "auto",
            (None, false) => self.cfg.agent.approval.as_str(),
        };
        let approval =
            ApprovalMode::parse(mode).ok_or_else(|| anyhow!("unknown approval mode {mode:?} (expected paranoid, safe, auto or yolo)"))?;
        Ok(AgentOptions {
            max_steps: f.max_steps.unwrap_or(self.cfg.agent.max_steps).max(1),
            approval,
            command_timeout: Duration::from_secs(self.cfg.agent.command_timeout_secs.max(1)),
            checkpoints: self.cfg.agent.checkpoints && !f.no_checkpoints,
            output_context_bytes: self.cfg.agent.output_context_bytes,
            tail_bytes: self.cfg.record.output_tail_bytes,
            interactive: !f.non_interactive && crate::ui::can_prompt(),
            redact: self.cfg.record.redact_secrets,
            env: self.env.clone(),
        })
    }

    /// Feed commands into the prediction model (privacy filters apply).
    pub fn learn(&mut self, cmds: &[(String, Option<i32>, u64)], cwd: &Path, src: &str) {
        if cmds.is_empty() {
            return;
        }
        let cwd = cwd.to_string_lossy().into_owned();
        if let Ok(p) = self.predictor() {
            for (cmd, exit, dur) in cmds {
                let rec = HistoryRecord {
                    ts: wisker_core::time::now_ms(),
                    cmd: cmd.clone(),
                    cwd: Some(cwd.clone()),
                    exit: *exit,
                    dur: Some(*dur),
                    src: Some(src.to_string()),
                };
                let _ = p.record(rec);
            }
        }
    }
}
