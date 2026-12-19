//! The action protocol between wisker and any model backend.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionKind {
    Run,
    Done,
    Ask,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    #[serde(default)]
    pub thought: String,
    #[serde(default, deserialize_with = "plan_list")]
    pub plan: Vec<String>,
    #[serde(alias = "type", alias = "next")]
    pub action: ActionKind,
    #[serde(default, alias = "cmd")]
    pub command: Option<String>,
    #[serde(default, alias = "verification")]
    pub verify: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
}

/// Accept `plan` as a list, a single string, or null.
fn plan_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum P {
        List(Vec<String>),
        One(String),
        Null(()),
    }
    Ok(match Option::<P>::deserialize(d)? {
        Some(P::List(v)) => v,
        Some(P::One(s)) => s
            .lines()
            .map(|l| l.trim().trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '-' || c == ' ').to_string())
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    })
}

/// JSON schema for structured output. Strict-mode compatible (every property required,
/// optional values nullable) so it works with both Claude Code and Codex.
pub const ACTION_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"properties":{"thought":{"type":"string"},"plan":{"type":"array","items":{"type":"string"}},"action":{"type":"string","enum":["run","done","ask","fail"]},"command":{"type":["string","null"]},"verify":{"type":["string","null"]},"summary":{"type":["string","null"]},"question":{"type":["string","null"]}},"required":["thought","plan","action","command","verify","summary","question"]}"#;

pub const SYSTEM_PROMPT: &str = r#"You are the autonomous planning engine of wisker, an agentic terminal. You achieve the user's goal by proposing ONE shell command at a time. wisker runs it (subject to its safety policy and the user's approval) and shows you the exit code and output on the next turn. You never execute anything yourself and have no other tools.

Protocol - reply with exactly one JSON object and nothing else:
{"thought": string, "plan": [string], "action": "run" | "done" | "ask" | "fail", "command": string|null, "verify": string|null, "summary": string|null, "question": string|null}

- "run": `command` is ONE non-interactive command line for the shell named in the environment. It runs in the session working directory with no stdin: it must never prompt (pass -y/--yes/--no-input style flags), open an editor or pager, or block forever (start servers in the background only if the goal needs them). Prefer small, observable steps. Create or edit files with shell commands (e.g. heredocs, Set-Content, or a short python -c script).
- To change directory for later commands, use "run" with exactly `cd <dir>`; wisker tracks the session directory.
- Diagnose every failure from its output before acting. Never repeat a failing command unchanged. Missing dependencies: install them with the project's own package manager. If an approach keeps failing, change strategy.
- "plan": the remaining steps; update it as you learn ([] keeps the current plan).
- "done": only when the goal is achieved. `verify` must be a command whose exit code 0 proves success (a test suite, a build, a health check); `summary` explains what was done. If a definition of done is given, it is run for you.
- "ask": only for information only the user can provide; put it in `question`.
- "fail": the goal is impossible or unsafe; explain in `summary`.
- Never run destructive commands (recursive deletes, history rewrites, force pushes, publishing) unless the goal explicitly requires them.
- Keep `thought` to one or two sentences."#;

/// Find the first balanced JSON object in `text` that parses as an `Action`.
fn candidates(text: &str) -> impl Iterator<Item = &str> {
    let bytes = text.as_bytes();
    (0..bytes.len()).filter(move |&i| bytes[i] == b'{').filter_map(move |start| {
        let mut depth = 0i32;
        let mut in_str = false;
        let mut esc = false;
        for (j, &b) in bytes[start..].iter().enumerate() {
            if in_str {
                match b {
                    _ if esc => esc = false,
                    b'\\' => esc = true,
                    b'"' => in_str = false,
                    _ => {}
                }
                continue;
            }
            match b {
                b'"' => in_str = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&text[start..start + j + 1]);
                    }
                }
                _ => {}
            }
        }
        None
    })
}

pub fn parse_action(text: &str) -> Result<Action, String> {
    let t = text.trim();
    if let Ok(a) = serde_json::from_str::<Action>(t) {
        return Ok(a);
    }
    // The CLI may wrap the object as a JSON string.
    if let Ok(inner) = serde_json::from_str::<String>(t)
        && let Ok(a) = serde_json::from_str::<Action>(&inner)
    {
        return Ok(a);
    }
    let mut last_err = String::from("no JSON object found");
    for c in candidates(t).take(16) {
        match serde_json::from_str::<Action>(c) {
            Ok(a) => return Ok(a),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("could not parse an action from the reply ({last_err}): {}", wisker_core::text::one_line(t, 200)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_clean_fenced_and_sloppy_replies() {
        let a =
            parse_action(r#"{"thought":"t","plan":["a","b"],"action":"run","command":"ls","verify":null,"summary":null,"question":null}"#)
                .unwrap();
        assert_eq!(a.action, ActionKind::Run);
        assert_eq!(a.command.as_deref(), Some("ls"));
        assert_eq!(a.plan, vec!["a", "b"]);

        let fenced = "Sure!\n```json\n{\"action\": \"done\", \"verify\": \"cargo test\", \"summary\": \"ok {braces} inside\"}\n```";
        let a = parse_action(fenced).unwrap();
        assert_eq!(a.action, ActionKind::Done);
        assert_eq!(a.summary.as_deref(), Some("ok {braces} inside"));

        let sloppy = r#"{"action":"run","cmd":"npm test","plan":"1. install\n2. test"}"#;
        let a = parse_action(sloppy).unwrap();
        assert_eq!(a.command.as_deref(), Some("npm test"));
        assert_eq!(a.plan, vec!["install", "test"]);

        let wrapped = serde_json::to_string(r#"{"action":"fail","summary":"nope"}"#).unwrap();
        assert_eq!(parse_action(&wrapped).unwrap().action, ActionKind::Fail);

        assert!(parse_action("I think we should run ls").is_err());
    }

    #[test]
    fn schema_is_valid_json() {
        let v: serde_json::Value = serde_json::from_str(ACTION_SCHEMA).unwrap();
        assert_eq!(v["required"].as_array().unwrap().len(), 7);
    }
}
