//! Command-line interface definition.

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "wisker",
    version,
    about = "A local-first, predictive, self-healing, auditable agentic terminal",
    long_about = "Run without a subcommand for the interactive terminal: inline command prediction, \
`@ <goal>` to hand a goal to the agent, Ctrl+G to let the agent fix the last failure.\n\n\
Every agent, replay and manual session is versioned like Git: see `sessions`, `log`, `show`, `diff`, \
`branch`, `resume` and `recipe`."
)]
pub struct Cli {
    /// Data directory (default: $WISKER_HOME, else the platform data directory)
    #[arg(long, global = true, value_name = "DIR")]
    pub home: Option<PathBuf>,
    /// Disable colors
    #[arg(long, global = true)]
    pub no_color: bool,
    /// Use the single-column terminal instead of the split (shell | agent) layout
    #[arg(long)]
    pub inline: bool,
    #[command(subcommand)]
    pub command: Option<Command>,
}

fn parse_effort(s: &str) -> Result<wisker_core::Effort, String> {
    wisker_core::Effort::parse(s).ok_or_else(|| format!("unknown effort {s:?} (expected auto, low, medium, high, xhigh or max)"))
}

#[derive(Args, Debug, Clone, Default)]
pub struct AgentFlags {
    /// Planning backend: claude, codex, ollama[:model], openai[:model] or script:<file>
    #[arg(short, long, value_name = "BACKEND")]
    pub backend: Option<String>,
    /// Model override for the backend
    #[arg(short, long)]
    pub model: Option<String>,
    /// Reasoning effort: auto, low, medium, high, xhigh or max
    #[arg(long, value_name = "LEVEL", value_parser = parse_effort)]
    pub effort: Option<wisker_core::Effort>,
    /// Approval mode: paranoid, safe, auto or yolo (critical commands always ask)
    #[arg(long, value_name = "MODE")]
    pub approve: Option<String>,
    /// Auto-approve local modifications too (same as --approve auto)
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Maximum number of commands in this run
    #[arg(long, value_name = "N")]
    pub max_steps: Option<u32>,
    /// Do not take git checkpoints before modifying commands
    #[arg(long)]
    pub no_checkpoints: bool,
    /// Never prompt: anything that needs approval is denied
    #[arg(long)]
    pub non_interactive: bool,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Give the agent a goal: it plans, runs, diagnoses, repairs and verifies until done
    #[command(visible_alias = "agent")]
    Do {
        /// What to achieve, in plain words
        #[arg(required = true, num_args = 1..)]
        goal: Vec<String>,
        /// Command whose success defines "done" (e.g. "cargo test")
        #[arg(long, value_name = "CMD")]
        verify: Option<String>,
        /// Working directory
        #[arg(short = 'C', long, value_name = "DIR")]
        dir: Option<PathBuf>,
        #[command(flatten)]
        agent: AgentFlags,
    },
    /// Resume an interrupted workflow, optionally refining the goal or forking
    Resume {
        /// Branch, session id or commit (default: HEAD)
        rev: Option<String>,
        /// Additional instructions for the agent
        #[arg(short, long, value_name = "TEXT")]
        refine: Option<String>,
        /// Continue on a new branch with this name instead of the original one
        #[arg(long, value_name = "NAME")]
        fork: Option<String>,
        #[command(flatten)]
        agent: AgentFlags,
    },
    /// List workflow sessions (agent s/, manual m/, replay r/)
    #[command(visible_alias = "ls")]
    Sessions {
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: usize,
        /// Only sessions of this mode: agent, manual or replay
        #[arg(long)]
        mode: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show the history of a workflow, newest first
    Log {
        /// Branch, session id or commit (default: HEAD)
        rev: Option<String>,
        #[arg(short = 'n', long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Show one recorded step (commit, event or blob) in full
    Show {
        rev: String,
        #[arg(long)]
        json: bool,
        /// Do not truncate prompts and outputs
        #[arg(long)]
        full: bool,
    },
    /// Compare two workflows (or two points of one) from their common ancestor
    Diff { a: String, b: String },
    /// List branches, create one at a revision, or delete one
    Branch {
        name: Option<String>,
        /// Where to create the branch (default: HEAD)
        rev: Option<String>,
        #[arg(short, long)]
        delete: bool,
    },
    /// Point HEAD at a branch or session
    Checkout { rev: String },
    /// Restore the git working tree to the checkpoint recorded at or before a step
    Restore {
        /// Branch, session id or commit (default: HEAD)
        rev: Option<String>,
        #[arg(short, long)]
        yes: bool,
    },
    /// Replay a recipe (or reproduce a recorded session) as a new versioned session
    Replay {
        /// Recipe name, recipe file, or a session/branch/commit to reproduce
        target: String,
        /// Parameter value, NAME=VALUE (repeatable)
        #[arg(short = 'p', long = "param", value_name = "NAME=VALUE")]
        params: Vec<String>,
        /// When a step fails, let the agent adapt the workflow to this environment
        #[arg(long)]
        adapt: bool,
        /// Only print the rendered steps and their risk
        #[arg(long)]
        dry_run: bool,
        /// Working directory
        #[arg(short = 'C', long, value_name = "DIR")]
        dir: Option<PathBuf>,
        #[command(flatten)]
        agent: AgentFlags,
    },
    /// Manage reusable, shareable workflow recipes
    Recipe {
        #[command(subcommand)]
        action: RecipeCmd,
    },
    /// Predict commands for a partial command line
    Predict {
        /// Partial command line (empty: predict the next command)
        #[arg(allow_hyphen_values = true)]
        prefix: Option<String>,
        #[arg(short = 'n', long, default_value_t = 5)]
        limit: usize,
        #[arg(long)]
        json: bool,
        /// Print only the suggested command lines
        #[arg(long)]
        plain: bool,
        /// Directory context (default: current directory)
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Read the partial line from $WISKER_BUFFER (shell integrations)
        #[arg(long, hide = true)]
        buffer_env: bool,
    },
    /// Record a command that ran in another shell (used by `wisker init` hooks)
    Record {
        /// The command line (default: $WISKER_CMD)
        #[arg(long, allow_hyphen_values = true)]
        cmd: Option<String>,
        #[arg(long, allow_negative_numbers = true)]
        exit: Option<i32>,
        /// Working directory (default: $WISKER_CWD, else the current directory)
        #[arg(long)]
        cwd: Option<String>,
        /// Duration in milliseconds
        #[arg(long)]
        duration: Option<u64>,
        #[arg(long)]
        shell: Option<String>,
    },
    /// Learn from existing shell history (bash, zsh, fish, pwsh, or all)
    ImportHistory {
        #[arg(long)]
        shell: Option<String>,
        /// History file (default: the shell's standard location)
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Print shell integration for bash, zsh, fish or pwsh
    Init { shell: String },
    /// Check backends, local models, shell and stores
    Doctor,
    /// Verify the integrity of the workflow store
    Verify,
    /// Prediction model and store statistics
    Stats,
    /// Remove a command from the prediction history and model
    Forget {
        #[arg(allow_hyphen_values = true)]
        cmd: String,
    },
    /// Rebuild the prediction model from the history log
    Relearn,
    /// Measure prediction, store and execution performance on this machine
    Bench {
        /// Number of synthetic history entries
        #[arg(long, default_value_t = 20_000)]
        n: usize,
    },
    /// Show the effective configuration
    Config {
        /// Print the config file path
        #[arg(long)]
        path: bool,
        /// Write a default config file if none exists
        #[arg(long)]
        init: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum RecipeCmd {
    /// List recipes in the library
    #[command(visible_alias = "ls")]
    List,
    /// Print a recipe
    Show { name: String },
    /// Turn a recorded session into a parameterized recipe
    Save {
        /// Session, branch or commit to extract
        rev: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        description: Option<String>,
        /// Lift a literal value into a parameter: NAME=VALUE (repeatable)
        #[arg(short = 'p', long = "param", value_name = "NAME=VALUE")]
        params: Vec<String>,
        /// Keep read-only commands (ls, git status...) as steps
        #[arg(long)]
        keep_readonly: bool,
        #[arg(long)]
        force: bool,
    },
    /// Delete a recipe from the library
    Rm { name: String },
    /// Add a recipe file to the library
    Import {
        file: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Write a recipe to a file (or stdout)
    Export {
        name: String,
        #[arg(short, long)]
        out: Option<PathBuf>,
    },
}
