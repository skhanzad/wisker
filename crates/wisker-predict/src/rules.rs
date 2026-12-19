//! Output-aware fix rules: read a failed command's output and propose the command that
//! fixes it (`git push --set-upstream ...`, `cargo add serde`, `pip install requests`).
//! These power both inline "self-healing" suggestions and agent diagnosis hints.

use regex::{Captures, Regex};
use wisker_core::config::RuleConfig;

pub struct Rule {
    pub name: String,
    command: Option<Regex>,
    output: Regex,
    suggest: String,
    pub confidence: f32,
    on_success: bool,
    post: Option<fn(&str) -> String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fix {
    pub command: String,
    pub confidence: f32,
    pub rule: String,
}

fn python_package(module: &str) -> String {
    let m = module.split('.').next().unwrap_or(module);
    match m {
        "cv2" => "opencv-python",
        "yaml" => "pyyaml",
        "PIL" => "pillow",
        "sklearn" => "scikit-learn",
        "bs4" => "beautifulsoup4",
        "dotenv" => "python-dotenv",
        "dateutil" => "python-dateutil",
        "jwt" => "pyjwt",
        "magic" => "python-magic",
        "serial" => "pyserial",
        "Crypto" => "pycryptodome",
        "OpenSSL" => "pyopenssl",
        "google" => "google-api-python-client",
        other => other,
    }
    .to_string()
}

fn rust_crate(name: &str) -> String {
    match name {
        "crate" | "self" | "super" | "std" | "core" | "alloc" | "proc_macro" | "test" => String::new(),
        n => n.to_string(),
    }
}

fn node_package(spec: &str) -> String {
    let mut parts = spec.split('/');
    match (parts.next(), parts.next()) {
        (Some(scope), Some(name)) if scope.starts_with('@') => format!("{scope}/{name}"),
        (Some(name), _) => name.to_string(),
        _ => spec.to_string(),
    }
}

type BuiltinRule = (&'static str, Option<&'static str>, &'static str, &'static str, f32, Option<fn(&str) -> String>);

const BUILTIN: &[BuiltinRule] = &[
    ("git-set-upstream", Some(r"^git\s+push"), r"(git push --set-upstream \S+ \S+)", "$1", 0.95, None),
    ("git-similar-command", Some(r"^git\s"), r"The most similar commands? (?:is|are)\s*\n\s+(\S+)", "git $1{args2}", 0.85, None),
    (
        "git-pull-rebase",
        Some(r"^git\s+push"),
        r"Updates were rejected because the (?:tip of your current branch is behind|remote contains work)",
        "git pull --rebase",
        0.8,
        None,
    ),
    (
        "git-stash",
        Some(r"^git\s"),
        r"(?:Please commit your changes or stash them|Your local changes to the following files would be overwritten)",
        "git stash",
        0.75,
        None,
    ),
    (
        "git-unrelated",
        Some(r"^git\s+(?:pull|merge)"),
        r"refusing to merge unrelated histories",
        "{cmd} --allow-unrelated-histories",
        0.6,
        None,
    ),
    ("git-init", Some(r"^git\s"), r"fatal: not a git repository", "git init", 0.5, None),
    (
        "git-new-branch",
        Some(r"^git\s+(?:checkout|switch)\s+\S+\s*$"),
        r"pathspec '([^']+)' did not match any file|invalid reference: (\S+)",
        "git switch -c $1$2",
        0.6,
        None,
    ),
    (
        "cargo-add",
        Some(r"^cargo\s"),
        r"(?:unresolved import|use of undeclared crate or module|use of unresolved module or unlinked crate) `([a-z_][a-z0-9_]*)",
        "cargo add $1",
        0.75,
        Some(rust_crate),
    ),
    ("cargo-similar", Some(r"^cargo\s"), r"no such command: `\S+`[\s\S]*?(?:Did you mean|similar) `(\S+)`", "cargo $1{args2}", 0.8, None),
    ("cargo-init", Some(r"^cargo\s"), r"could not find `Cargo.toml`", "cargo init", 0.5, None),
    ("rustup-toolchain", None, r"toolchain '([^']+)' is not installed", "rustup toolchain install $1", 0.85, None),
    ("rustc-too-old", None, r"requires rustc \d+\.\d+(?:\.\d+)? or newer", "rustup update stable", 0.7, None),
    ("pip-module", None, r"ModuleNotFoundError: No module named '([A-Za-z0-9_.]+)'", "pip install $1", 0.75, Some(python_package)),
    ("pip-externally-managed", Some(r"^pip3?\s"), r"externally-managed-environment", "python3 -m venv .venv", 0.6, None),
    ("node-module", None, r"Cannot find module '([^'./][^']*)'", "npm install $1", 0.7, Some(node_package)),
    ("npm-missing-script", Some(r"^(?:npm|pnpm|yarn)\s"), r#"[Mm]issing script:? "?([\w:.-]+)"#, "npm run", 0.6, None),
    (
        "npm-eresolve",
        Some(r"^npm\s+(?:i|install|ci)\b"),
        r"ERESOLVE (?:unable to resolve|could not resolve)",
        "{cmd} --legacy-peer-deps",
        0.7,
        None,
    ),
    ("go-get", Some(r"^go\s"), r"no required module provides package (\S+?);", "go get $1", 0.75, None),
    ("go-mod-tidy", Some(r"^go\s"), r"go: updates to go\.mod needed|missing go\.sum entry", "go mod tidy", 0.8, None),
    ("apt-install", None, r"Command '\S+' not found, but can be installed with:\s*\n\s*(sudo (?:apt|snap) install \S+)", "$1", 0.85, None),
    ("docker-compose-v2", Some(r"^docker-compose\s"), r"(?:command not found|is not recognized)", "docker compose{args1}", 0.7, None),
    ("python3-alias", Some(r"^python\s"), r"(?:command not found|Python was not found)", "python3{args1}", 0.6, None),
];

fn compile(
    name: &str,
    command: Option<&str>,
    output: &str,
    suggest: &str,
    confidence: f32,
    on_success: bool,
    post: Option<fn(&str) -> String>,
) -> Option<Rule> {
    let command = match command {
        Some(c) => Some(Regex::new(c).ok()?),
        None => None,
    };
    Some(Rule {
        name: name.to_string(),
        command,
        output: Regex::new(output).ok()?,
        suggest: suggest.to_string(),
        confidence,
        on_success,
        post,
    })
}

pub struct Rules {
    rules: Vec<Rule>,
}

impl Default for Rules {
    fn default() -> Self {
        Self::builtin()
    }
}

impl Rules {
    pub fn builtin() -> Self {
        let mut rules: Vec<Rule> =
            BUILTIN.iter().filter_map(|(n, c, o, s, conf, post)| compile(n, *c, o, s, *conf, false, *post)).collect();
        if cfg!(unix) {
            rules.extend(compile(
                "sudo",
                Some(r"^(?:[^s]|s[^u]|su[^d])"),
                r"(?i)permission denied|EACCES|Operation not permitted",
                "sudo {cmd}",
                0.4,
                false,
                None,
            ));
        }
        Self { rules }
    }

    /// Built-ins plus user rules from config; invalid user regexes are reported, not fatal.
    pub fn with_user(user: &[RuleConfig]) -> (Self, Vec<String>) {
        let mut r = Self::builtin();
        let mut errors = Vec::new();
        for u in user {
            match compile(&u.name, u.command.as_deref(), &u.output, &u.suggest, 0.8, u.on_success, None) {
                Some(rule) => r.rules.push(rule),
                None => errors.push(format!("rule {:?} has an invalid regex", u.name)),
            }
        }
        (r, errors)
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Fixes for `cmd` given its exit code and (cleaned) output, best first.
    pub fn fixes(&self, cmd: &str, exit: Option<i32>, output: &str) -> Vec<Fix> {
        let failed = exit.is_some_and(|c| c != 0);
        let cmd = cmd.trim();
        // Only the tail matters and regexes over megabytes would be wasteful.
        let output = wisker_core::text::tail_utf8(output, 16 * 1024);
        let mut out: Vec<Fix> = Vec::new();
        for r in &self.rules {
            if !failed && !r.on_success {
                continue;
            }
            if let Some(c) = &r.command
                && !c.is_match(cmd)
            {
                continue;
            }
            let Some(caps) = r.output.captures(output) else { continue };
            let Some(fix) = expand(&r.suggest, &caps, cmd, r.post) else { continue };
            if fix != cmd && !out.iter().any(|f| f.command == fix) {
                out.push(Fix { command: fix, confidence: r.confidence, rule: r.name.clone() });
            }
        }
        out.sort_by(|a, b| b.confidence.partial_cmp(&a.confidence).unwrap_or(std::cmp::Ordering::Equal));
        out
    }
}

fn expand(template: &str, caps: &Captures<'_>, cmd: &str, post: Option<fn(&str) -> String>) -> Option<String> {
    // Captures first (so `$` inside the user's command is never interpreted)...
    let mut s = String::new();
    if let Some(post) = post {
        // Apply post-processing to capture 1 only; an empty result vetoes the rule.
        let mapped = post(caps.get(1)?.as_str());
        if mapped.is_empty() {
            return None;
        }
        s = template.replace("$1", &mapped);
    } else {
        caps.expand(template, &mut s);
    }
    // ...then the command placeholders.
    let w0 = cmd.split_whitespace().next().unwrap_or("");
    let args1 = &cmd[w0.len()..];
    let rest = args1.trim_start();
    let w1_len = rest.split_whitespace().next().map_or(0, str::len);
    let args2 = &rest[w1_len..];
    let s = s.replace("{cmd}", cmd).replace("{args1}", args1).replace("{args2}", args2).replace("{word0}", w0);
    let s = s.trim().to_string();
    (!s.is_empty()).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(cmd: &str, out: &str) -> Option<String> {
        Rules::builtin().fixes(cmd, Some(1), out).first().map(|f| f.command.clone())
    }

    #[test]
    fn git_rules() {
        let out = "fatal: The current branch feat/x has no upstream branch.\nTo push the current branch and set the remote as upstream, use\n\n    git push --set-upstream origin feat/x\n";
        assert_eq!(fix("git push", out).as_deref(), Some("git push --set-upstream origin feat/x"));
        let out = "git: 'stauts' is not a git command. See 'git --help'.\n\nThe most similar command is\n\tstatus\n";
        assert_eq!(fix("git stauts -s", out).as_deref(), Some("git status -s"));
        assert_eq!(fix("git switch feature", "fatal: invalid reference: feature").as_deref(), Some("git switch -c feature"));
    }

    #[test]
    fn dependency_rules() {
        assert_eq!(fix("python app.py", "ModuleNotFoundError: No module named 'yaml'").as_deref(), Some("pip install pyyaml"));
        assert_eq!(
            fix("python app.py", "ModuleNotFoundError: No module named 'requests.adapters'").as_deref(),
            Some("pip install requests")
        );
        assert_eq!(fix("node x.js", "Error: Cannot find module '@scope/pkg/lib/x'").as_deref(), Some("npm install @scope/pkg"));
        assert_eq!(fix("cargo build", "error[E0432]: unresolved import `serde_json`").as_deref(), Some("cargo add serde_json"));
        assert_eq!(
            fix("go build", "main.go:3:8: no required module provides package github.com/x/y; to add it:").as_deref(),
            Some("go get github.com/x/y")
        );
        assert_eq!(
            fix("npm install", "npm ERR! ERESOLVE unable to resolve dependency tree").as_deref(),
            Some("npm install --legacy-peer-deps")
        );
    }

    #[test]
    fn success_does_not_trigger() {
        assert!(Rules::builtin().fixes("python app.py", Some(0), "No module named 'yaml'").is_empty());
    }

    #[test]
    fn user_rules() {
        let (r, errs) = Rules::with_user(&[RuleConfig {
            name: "make-me".into(),
            output: r"run `(\w+) setup`".into(),
            command: None,
            on_success: false,
            suggest: "$1 setup".into(),
        }]);
        assert!(errs.is_empty());
        assert_eq!(r.fixes("x", Some(2), "please run `tool setup` first")[0].command, "tool setup");
    }
}
