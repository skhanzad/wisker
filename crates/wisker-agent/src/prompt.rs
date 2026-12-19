//! Prompt construction with a byte budget: recent steps get full output (head + tail),
//! older steps shrink to their tail, ancient steps to one line. Secrets are redacted.

use std::fmt::Write;

use crate::state::{SessionState, StepKind};
use wisker_core::text::{head_tail, one_line, tail_utf8};

pub struct PromptOptions {
    pub output_context_bytes: usize,
    pub max_steps: u32,
    pub steps_used: u32,
}

pub fn build(st: &SessionState, opts: &PromptOptions, hints: &[String]) -> String {
    let mut p = String::with_capacity(8 * 1024);
    let _ = writeln!(p, "## Environment\n{}", st.env_desc.trim());
    let _ = writeln!(p, "session working directory: {}\n", st.cwd);
    let _ = writeln!(p, "## Goal\n{}\n", st.goal.trim());
    if !st.refinements.is_empty() {
        let _ = writeln!(p, "## Refinements from the user (newest last; they override the goal where they conflict)");
        for r in &st.refinements {
            let _ = writeln!(p, "- {}", r.trim());
        }
        p.push('\n');
    }
    if let Some(v) = &st.verify {
        let _ = writeln!(p, "## Definition of done\nThe goal is achieved when this command exits 0: `{v}`\n");
    }
    if !st.plan.is_empty() {
        let _ = writeln!(p, "## Current plan");
        for (i, s) in st.plan.iter().enumerate() {
            let _ = writeln!(p, "{}. {}", i + 1, s);
        }
        p.push('\n');
    }
    let n = st.steps.len();
    if n == 0 {
        let _ = writeln!(p, "## History\n(no commands run yet)\n");
    } else {
        let _ = writeln!(p, "## History ({n} entries, oldest first)");
        let budget = opts.output_context_bytes.max(512);
        for (i, s) in st.steps.iter().enumerate() {
            let age = n - 1 - i; // 0 = most recent
            let idx = i + 1;
            match s.kind {
                StepKind::Note => {
                    let _ = writeln!(p, "[{idx}] note: {}", s.note.as_deref().unwrap_or(""));
                    continue;
                }
                StepKind::Denied => {
                    let _ = writeln!(p, "[{idx}] NOT RUN `{}` ({})", s.command, s.note.as_deref().unwrap_or("denied"));
                    continue;
                }
                StepKind::Command | StepKind::Verification => {}
            }
            let status = if s.timed_out {
                "TIMED OUT".to_string()
            } else {
                match s.exit_code {
                    Some(0) => "exit 0".to_string(),
                    Some(c) => format!("FAILED exit {c}"),
                    None => "killed".to_string(),
                }
            };
            let label = if s.kind == StepKind::Verification { "verify" } else { "$" };
            let _ = writeln!(p, "[{idx}] {label} {}  ({status}, {})", s.command, wisker_core::time::format_duration_ms(s.duration_ms));
            let out = wisker_core::privacy::redact(s.output.trim_end());
            if out.trim().is_empty() {
                continue;
            }
            let shown = if age < 3 {
                head_tail(&out, budget / 4, budget * 3 / 4)
            } else if age < 12 {
                let t = tail_utf8(&out, 400);
                if t.len() < out.len() { format!("…{t}") } else { t.to_string() }
            } else {
                one_line(out.lines().last().unwrap_or(""), 120)
            };
            for line in shown.lines() {
                let _ = writeln!(p, "    {line}");
            }
        }
        p.push('\n');
    }
    if !hints.is_empty() {
        let _ = writeln!(p, "## Hints from wisker");
        for h in hints {
            let _ = writeln!(p, "- {h}");
        }
        p.push('\n');
    }
    let left = opts.max_steps.saturating_sub(opts.steps_used);
    let _ = writeln!(p, "## Budget\n{left} command(s) left in this run.\n");
    p.push_str("Respond with the JSON object for the next action.");
    p
}
