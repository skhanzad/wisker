//! Line diffs for comparing prompts and whole workflow transcripts.

use crate::model::{Decision, Event};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffOp<'a> {
    Same(&'a str),
    Del(&'a str),
    Add(&'a str),
}

/// LCS line diff. Common prefixes/suffixes are peeled off first (the usual case for
/// sibling workflows), so the quadratic core only runs on the divergent middle.
pub fn diff_lines<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<DiffOp<'a>> {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut out: Vec<DiffOp<'a>> = a[..pre].iter().map(|s| DiffOp::Same(s)).collect();
    let (n, m) = (am.len(), bm.len());
    if n == 0 || m == 0 || n.saturating_mul(m) > 16_000_000 {
        out.extend(am.iter().map(|s| DiffOp::Del(s)));
        out.extend(bm.iter().map(|s| DiffOp::Add(s)));
    } else {
        // lcs[i][j] = LCS length of am[i..], bm[j..]
        let w = m + 1;
        let mut lcs = vec![0u32; (n + 1) * w];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                lcs[i * w + j] = if am[i] == bm[j] { lcs[(i + 1) * w + j + 1] + 1 } else { lcs[(i + 1) * w + j].max(lcs[i * w + j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if am[i] == bm[j] {
                out.push(DiffOp::Same(am[i]));
                i += 1;
                j += 1;
            } else if lcs[(i + 1) * w + j] >= lcs[i * w + j + 1] {
                out.push(DiffOp::Del(am[i]));
                i += 1;
            } else {
                out.push(DiffOp::Add(bm[j]));
                j += 1;
            }
        }
        out.extend(am[i..].iter().map(|s| DiffOp::Del(s)));
        out.extend(bm[j..].iter().map(|s| DiffOp::Add(s)));
    }
    out.extend(a[a.len() - suf..].iter().map(|s| DiffOp::Same(s)));
    out
}

/// Timing-independent textual rendering of an event for transcript diffs: two runs that
/// did the same thing produce identical lines even if they took different time.
pub fn transcript_lines(ev: &Event) -> Vec<String> {
    let multi = |prefix: &str, text: &str| text.lines().map(|l| format!("{prefix}{l}")).collect::<Vec<_>>();
    match ev {
        Event::SessionStart { goal, mode, verify, .. } => {
            let mut v = vec![format!("start [{}]", mode.as_str())];
            v.extend(multi("goal: ", goal));
            if let Some(vf) = verify {
                v.push(format!("goal-verify: {vf}"));
            }
            v
        }
        Event::Refinement { text } => multi("refine: ", text),
        Event::Plan { steps } => steps.iter().enumerate().map(|(i, s)| format!("plan {}. {s}", i + 1)).collect(),
        Event::LlmExchange { backend, model, ok, .. } => vec![format!("llm {backend}/{model}{}", if *ok { "" } else { " (failed)" })],
        Event::Thought { text } => vec![format!("thought: {}", wisker_core::text::one_line(text, 200))],
        Event::Approval { command, decision, by, .. } => {
            let d = match decision {
                Decision::Approved => "approved",
                Decision::Denied => "denied",
                Decision::Edited => "edited",
            };
            vec![format!("{d} ({by}): {command}")]
        }
        Event::Command { command, exit_code, timed_out, .. } => {
            let status =
                if *timed_out { "timeout".to_string() } else { exit_code.map(|c| format!("exit {c}")).unwrap_or_else(|| "killed".into()) };
            vec![format!("$ {command}  [{status}]")]
        }
        Event::Verification { command, passed, .. } => vec![format!("verify {}: {command}", if *passed { "passed" } else { "FAILED" })],
        Event::Checkpoint { .. } => vec!["checkpoint".into()],
        Event::Note { text } => multi("note: ", text),
        Event::SessionEnd { status, summary } => vec![format!("end [{}]: {}", status.as_str(), wisker_core::text::one_line(summary, 200))],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_basic() {
        let a = ["a", "b", "c", "d"];
        let b = ["a", "x", "c", "d", "e"];
        let ops = diff_lines(&a, &b);
        assert_eq!(
            ops,
            vec![DiffOp::Same("a"), DiffOp::Del("b"), DiffOp::Add("x"), DiffOp::Same("c"), DiffOp::Same("d"), DiffOp::Add("e")]
        );
    }

    #[test]
    fn diff_disjoint_and_empty() {
        assert_eq!(diff_lines(&[], &["x"]), vec![DiffOp::Add("x")]);
        assert_eq!(diff_lines(&["x"], &[]), vec![DiffOp::Del("x")]);
        assert_eq!(diff_lines(&["q"], &["q"]), vec![DiffOp::Same("q")]);
    }
}
