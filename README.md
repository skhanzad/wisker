# wisker

A local-first agentic terminal. It predicts your next command as you type, hands goals to
an agent that plans, runs, repairs and verifies its own work, and records every step in a
Git-like store so any session can be inspected, compared, branched, restored and replayed.

- **Predictive.** Inline ghost-text completion and next-command prediction from your own
  history, the last command's output, the project you are in and, optionally, a small
  local language model. Typical latency is a few microseconds per suggestion.
- **Autonomous.** `@ make the tests pass` starts an agent that proposes one command at a
  time, reads the result, diagnoses failures, installs what is missing, and keeps going
  until a verification command proves the goal is met.
- **Uses the subscriptions you already have.** The agent plans through the official
  Claude Code (`claude`) and Codex (`codex`) CLIs, so no API keys or extra billing. It can
  also run fully offline against Ollama or any OpenAI-compatible local server.
- **Auditable.** Every prompt, model reply, approval, command, output and verification is
  a content-addressed, hash-verified object. Sessions are branches with a log, diffs,
  forks and restores.
- **Reproducible.** Turn any session into a parameterized TOML recipe, replay it
  elsewhere, resume an interrupted workflow, or let the agent adapt a recipe to a new
  environment.

Single static binary, pure Rust, no C toolchain needed. Windows, Linux and macOS.

## Quick start

```sh
cargo install --path crates/wisker-cli      # or: cargo build --release
wisker doctor                               # checks shell, git, backends, store
wisker                                      # start the interactive terminal
```

`wisker` splits the terminal vertically: your shell on the left, the agent on the right,
side by side. The agent's prompt section has selectors for the provider, the reasoning
effort and the approval mode.

```
╭ shell powershell ──────────────────────────────╮╭ agent s/261219-swh9e1 ─────────────────────────╮
│~\src\app main ❯ cargo test                     ││❯ make the tests pass                           │
│   Compiling app v0.3.0                         ││  session s/261219-swh9e1 · claude (default)    │
│error[E0599]: no method named `parse_args`      ││  $ cargo test [build] (policy:safe)            │
│✗ exit 101 · 4.2s                               ││  ✓ exit 0 · 3.9s                               │
│  ↳ Ctrl+G lets the agent diagnose and fix this ││❯ verified All 48 tests pass.                   │
│                                                ││────────────────────────────────────────────────│
│                                                ││provider claude ●   effort high   approvals safe│
│~\src\app main ❯ cargo test --workspace         ││❯ follow up, or Ctrl+N for a new task           │
╰────────────────────────────────────────────────╯╰────────────────────────────────────────────────╯
 Ctrl+O agent · F2 provider · F3 effort · F4 approvals · F5 split · PgUp/PgDn scroll · F1 help · Ctrl+D quit
```

- **Shell pane.** Commands run in the background with their output streamed into the
  pane, so you can talk to the agent while a build runs (`Ctrl+C` stops the command).
  Programs that need the real terminal (editors, pagers, `ssh`, password prompts, or any
  line starting with `!`) get the whole screen until they exit.
- **Agent pane.** Type a goal and press `Enter`; the agent works on its own thread and
  streams its plan, commands and results into the transcript. Follow-ups continue the same
  session; `Ctrl+N` starts a new task. When it needs approval, the question appears in
  this prompt section (`y`es, `n`o with a reason, `e`dit, `a`lways, `q`uit) and the pane
  border turns yellow if you are typing in the shell.
- **Selectors.** `F2` cycles the provider (`claude`, `codex`, `ollama`, `openai`, or the
  configured spec; a green dot means it was found), `F3` the effort (`auto`, `low`,
  `medium`, `high`, `xhigh`, `max`), `F4` the approval mode. Click a selector to cycle it,
  or type `/provider ollama:qwen2.5-coder:7b`, `/model`, `/effort`, `/approve`, `/verify`,
  `/new`, `/stop` in the agent prompt.

| Key | Split layout |
| --- | --- |
| `Ctrl+O`, `F6`, click | switch pane |
| `F2` / `F3` / `F4` | provider / effort / approvals |
| `F5` | resize the split (35 / 45 / 55 / 65 %) |
| `PgUp` / `PgDn`, `Shift+Up/Down`, wheel | scroll a pane |
| `F1` | help |
| `Ctrl+D` | quit (asks again while something is running) |

`wisker --inline` (or `[ui] layout = "inline"`, or `WISKER_INLINE=1`) keeps the classic
single-column terminal; it is also used when input or output is not a terminal. Mouse
capture can be turned off with `[ui] mouse = false` if you prefer your terminal's native
text selection (most terminals also select with `Shift`+drag while it is on).

In either layout, type commands as usual. Suggestions appear in gray:

```
~/src/app main ❯ cargo t│est --workspace
```

| Key | Action |
| --- | --- |
| `Tab`, `Right`, `End` | accept the suggestion (`Tab` completes paths when there is none) |
| `Alt+F`, `Ctrl+Right` | accept one word |
| `Shift+Tab` | cycle through other suggestions |
| `Esc`, `Ctrl+K` | dismiss; wisker learns from rejections |
| `Up` / `Down` | history entries that start with what you typed |
| `Ctrl+R` | incremental history search |
| `Ctrl+G` | agent: run the typed goal, or fix the last failed command |

When a command fails, wisker often already knows the fix (from built-in and your own
output-matching rules) and offers it as the next suggestion. `Ctrl+G` hands the failure to
the agent instead.

Lines that start with special characters are handled by wisker itself:

| Input | Meaning |
| --- | --- |
| `@ <goal>` | start an agent on a goal |
| `@@ [refinement]` | resume the current workflow, optionally refining the goal |
| `!<command>` | run with the terminal attached (editors, pagers, TUIs) |
| `:<subcommand>` | any wisker subcommand, e.g. `:sessions`, `:log`, `:replay rust-ci` |
| ` <command>` | leading space: not recorded and not learned |

`cd`, `export`, `unset`, `$env:X = ...` and `set X=...` are handled by wisker so they
persist between commands.

## The agent

```sh
wisker do "add a --json flag to the stats command and make the tests pass"
wisker do --verify "cargo test" -C ../service "fix the failing integration test"
wisker do -b codex "upgrade the lockfile and fix what breaks"
wisker do -b ollama:qwen2.5-coder:7b "find what is using port 8080"    # offline
wisker do --effort high "find out why the release build is slower than debug"
```

The model only plans. It answers with one JSON action per turn (`run`, `done`, `ask` or
`fail`); wisker runs the command through its own executor, applies the approval policy,
captures the output and sends the result back. A goal is reported as **verified** only
when a verification command (yours via `--verify`, or the agent's) exits 0.

| Backend | How it runs |
| --- | --- |
| `claude` (default) | `claude -p` with tools disabled and a JSON schema for replies |
| `codex` | `codex exec --ephemeral -s read-only` with an output schema |
| `ollama[:model]` | local Ollama chat API |
| `openai[:model]` | any OpenAI-compatible server (llama.cpp, LM Studio, vLLM) |
| `script:<file>` | canned replies, for tests, demos and CI |

`--effort` (or the agent pane's selector, or `[agent] effort`) sets how hard the model
thinks. `auto` sends nothing and leaves it to the provider.

| Backend | How effort is passed |
| --- | --- |
| `claude` | `--effort low\|medium\|high\|xhigh\|max` |
| `codex` | `-c model_reasoning_effort=low\|medium\|high\|xhigh` (`max` becomes `xhigh`) |
| `ollama` | `think: low\|medium\|high` (`xhigh` and `max` become `high`) |
| `openai` | `reasoning_effort: low\|medium\|high` (same mapping) |

Local servers that reject the field are retried once without it, and it is not sent to
them again. The effort is recorded with the session (`wisker show`).

Try the whole loop with no model at all:

```sh
mkdir demo && wisker do -C demo -y -b script:examples/offline-demo.jsonl "make this a git repo"
```

### Approvals

Every command is classified before it runs: read-only, build/test, modifying, high risk
(deletes, pushes, privilege escalation, remote infrastructure) or critical (catastrophic,
irreversible patterns). Control flow, PowerShell expressions and script blocks are judged
by the commands they contain.

| `--approve` | Runs without asking |
| --- | --- |
| `paranoid` | nothing |
| `safe` (default) | read-only and build/test |
| `auto` (`-y`) | also commands that modify files |
| `yolo` | also high-risk commands |

Critical commands always ask, and require typing `yes`. At a prompt you can approve, deny
with a reason (the agent sees it), edit the command, or always allow that program for the
rest of the session. Before each agent command that modifies files in a git repository,
wisker snapshots the working tree so `wisker restore` can undo the agent's changes.

## Versioning

Each agent run is a session branch `s/<id>`; each interactive terminal run is a manual
session `m/<id>`. Their commits form a history you can query like Git:

```sh
wisker sessions                    # every session, newest first, with status
wisker log s/261219-07tx65         # the steps of one session
wisker show <rev> --full           # a commit, an LLM request/response, a command and its output
wisker diff s/a s/b                # compare two runs from their common ancestor
wisker branch try-npm <rev>        # name a point in history
wisker resume <rev> -r "use pnpm instead"          # continue, refining the goal
wisker resume <rev> --fork                         # continue on a new branch
wisker restore <rev>               # put the working tree back to that step's checkpoint
wisker verify                      # re-hash every object in the store
```

Revisions accept session ids, branch names, commit hash prefixes, `HEAD`, and `~N` or`
`^` for ancestors. Interrupted sessions (Ctrl+C, crash, closed terminal) stay resumable.

## Recipes and replay

```sh
wisker recipe save <rev> --name deploy-docs -p bucket=staging   # value becomes {{bucket}}
wisker replay deploy-docs -p bucket=staging --dry-run   # show steps and their risk
wisker replay deploy-docs -p bucket=staging             # run it, verifying at the end
wisker replay deploy-docs --adapt                       # let the agent adapt it to this machine
wisker recipe export deploy-docs -o deploy-docs.toml    # share it
wisker recipe import examples/recipes/rust-ci.toml
```

Recipes are plain TOML: steps, `{{params}}` with defaults, and a final verification.
Replays are recorded sessions too, so a failed replay can be resumed or handed to the
agent.

## Shell integration

Keep your own shell and still feed wisker's predictions:

```sh
eval "$(wisker init bash)"                           # ~/.bashrc
eval "$(wisker init zsh)"                            # ~/.zshrc
wisker init fish | source                            # config.fish
Invoke-Expression (& wisker init pwsh | Out-String)  # $PROFILE
```

The hook records each command with its exit code, directory and duration in the
background, and binds `Ctrl+Space` to insert wisker's prediction for the current line.
Existing history can be imported with `wisker import-history`.

## Local language model

Statistical prediction needs no model. To add a small local model for inline completion
(consulted only after a pause in typing, and only when the statistical suggestion is
weak), point wisker at Ollama or an OpenAI-compatible completions server:

```toml
[predict]
slm = "ollama"                    # or "openai"
slm_url = "http://127.0.0.1:11434"
slm_model = "qwen2.5-coder:0.5b"
```

## Configuration

`wisker config --init` writes the default `config.toml`; `wisker config --path`
shows where. The data directory is `$WISKER_HOME`, or `%LOCALAPPDATA%\wisker`,
`~/.local/share/wisker`, `~/Library/Application Support/wisker`.

```toml
[agent]
backend = "claude"        # claude | codex | ollama[:model] | openai[:model] | script:<file>
approval = "safe"         # paranoid | safe | auto | yolo
effort = "auto"           # auto | low | medium | high | xhigh | max
max_steps = 30
checkpoints = true

[ui]
layout = "split"          # split (shell | agent, side by side) | inline
split_percent = 55        # width of the shell pane
mouse = true              # wheel scrolling, click to focus and to cycle selectors

[record]
manual_sessions = true    # version interactive commands too
redact_secrets = true

[[rules]]                 # your own output-aware fixes
name = "missing-make-target"
output = "No rule to make target '([^']+)'"
suggest = "make help"
```

## Privacy

Everything stays on your machine: history, the prediction model, the store and recipes.
There is no telemetry. The only data that leaves is the prompt sent to the agent backend
you choose, under that tool's own terms; local backends keep even that offline. Commands
that look like they carry secrets are not learned, secrets in stored output are redacted,
and commands typed with a leading space are neither stored nor learned.
`wisker forget <cmd>` removes a command from what wisker has learned.

## Performance

Measured with `wisker bench` (release build, Windows 11, 20,000 synthetic history
entries):

| Operation | Result |
| --- | --- |
| learning | 1.4–1.6 M observations/s |
| suggestion latency | p50 2.3 µs, p99 ~20 µs |
| prediction model snapshot (156 KiB) | load ~2.4 ms |
| recording to the store | 9,200–10,700 events/s |
| loading a 2,000-step workflow | 17.8 ms |
| integrity check | 45–48 MiB/s |
| spawning a simple command | 34 ms direct vs 286 ms through PowerShell |

Simple commands are spawned directly instead of through a shell, which is where the last
row comes from. With 100,000 entries, p99 suggestion latency stays under 40 µs.

## How it is built

```
wisker-cli      terminal, line editor, agent UI, subcommands
 ├─ wisker-agent    plan/act/verify loop, backends, checkpoints
 ├─ wisker-replay   recipes: extract, plan, replay, resume, adapt
 ├─ wisker-predict  trie + frecency + learned signal weights, fix rules, SLM worker
 ├─ wisker-exec     process spawning, output capture, tree kill, risk policy
 ├─ wisker-store    BLAKE3 objects, append-only pack, log-structured refs
 └─ wisker-core     config, paths, shell detection, context, redaction
```

- **Store.** Objects (blobs, events, commits) are BLAKE3-addressed, LZ4-compressed and
  appended to a pack with an index; reads verify hashes. Refs are an append-only reflog
  with periodic snapshots, so updating a branch is one small append.
- **Prediction.** Candidates come from a radix trie over learned commands, ranked by
  frecency, directory and project affinity, the previous command and the last exit code.
  Signal weights are learned online from accepted and rejected suggestions.
- **Execution.** Programs that do not need shell features are spawned directly; output is
  streamed to the terminal and captured at the same time; commands run in their own
  process group so Ctrl+C and timeouts kill the whole tree.

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo run --release -- bench --n 100000
```

The end-to-end tests in `crates/wisker-cli/tests` drive the real binary with the scripted
backend, so they need neither a model nor network access.

## License

MIT
