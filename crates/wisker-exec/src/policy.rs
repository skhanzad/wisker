//! Risk assessment for commands, driving approvals. Conservative by design: anything
//! unknown is treated as mutating; anything that can destroy data, touch remote systems
//! or escalate privileges is high; a short list of catastrophic patterns is critical and
//! is never auto-approved in any mode.

use regex::RegexSet;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    /// Only reads state.
    ReadOnly,
    /// Builds/tests/runs project code (standard dev loop).
    Build,
    /// Changes local files or installs dependencies.
    Mutating,
    /// Destroys data, rewrites history, escalates privileges or touches remote systems.
    High,
    /// Catastrophic and irreversible (wiping disks, deleting the root or home dir).
    Critical,
}

impl Risk {
    pub fn as_str(self) -> &'static str {
        match self {
            Risk::ReadOnly => "read-only",
            Risk::Build => "build",
            Risk::Mutating => "modifies",
            Risk::High => "high",
            Risk::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub risk: Risk,
    pub reasons: Vec<String>,
}

impl Assessment {
    fn raise(&mut self, r: Risk, why: impl Into<String>) {
        let why = why.into();
        if r > self.risk {
            self.risk = r;
        }
        if r >= Risk::Mutating && !self.reasons.contains(&why) {
            self.reasons.push(why);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    /// Ask for everything.
    Paranoid,
    /// Auto-approve read-only and build/test commands.
    Safe,
    /// Also auto-approve local modifications.
    Auto,
    /// Also auto-approve high-risk commands (critical is still always asked).
    Yolo,
}

impl ApprovalMode {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "paranoid" | "ask" | "always-ask" => Some(Self::Paranoid),
            "safe" | "default" => Some(Self::Safe),
            "auto" => Some(Self::Auto),
            "yolo" | "all" => Some(Self::Yolo),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paranoid => "paranoid",
            Self::Safe => "safe",
            Self::Auto => "auto",
            Self::Yolo => "yolo",
        }
    }

    pub fn auto_approves(self, risk: Risk) -> bool {
        let max = match self {
            Self::Paranoid => return false,
            Self::Safe => Risk::Build,
            Self::Auto => Risk::Mutating,
            Self::Yolo => Risk::High,
        };
        risk <= max && risk != Risk::Critical
    }
}

const CRITICAL: &[&str] = &[
    // rm -rf on /, ~, $HOME, *, or a drive root
    r"\brm\s+(?:-[a-zA-Z]*[rR][a-zA-Z]*\s+|--recursive\s+|-[a-zA-Z]*f[a-zA-Z]*\s+|--force\s+|--no-preserve-root\s+)+(?:/|/\*|~/?|\$HOME/?|\*|[a-zA-Z]:[\\/]?)(?:\s|$)",
    r"\bmkfs(?:\.\w+)?\b",
    r"\bdd\b.*\bof=/dev/(?:sd|nvme|hd|disk|mmcblk)",
    r">\s*/dev/(?:sd[a-z]|nvme\d|disk\d)",
    r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:",
    r"(?i)\bformat(?:\.com)?\s+[a-z]:",
    r"(?i)\bdiskpart\b",
    r"(?i)\b(?:Remove-Item|ri|rm|del|rmdir|rd)\b.*-(?:Recurse|r)\b.*\s(?:[a-z]:\\?\*?|\$env:(?:SystemRoot|USERPROFILE|HOMEDRIVE)|~|/)(?:\s|$)",
    r"(?i)\b(?:rd|rmdir)\s+/s\s+(?:/q\s+)?[a-z]:\\?\s*$",
    r"\bchmod\s+-R\s+[0-7]*7[0-7]*\s+/(?:\s|$)",
    r"(?i)\b(?:shutdown|reboot|halt|poweroff|Stop-Computer|Restart-Computer)\b",
    r"(?i)\bReset-?ComputerMachinePassword\b|\bbcdedit\b|\bcipher\s+/w",
];

const HIGH_PATTERNS: &[&str] = &[
    r"(?i)\b(?:curl|wget|iwr|irm|Invoke-WebRequest|Invoke-RestMethod)\b[^|]*\|\s*(?:sudo\s+)?(?:ba|z|da)?sh\b",
    r"(?i)\b(?:iwr|irm|Invoke-WebRequest|Invoke-RestMethod)\b[^|]*\|\s*(?:iex|Invoke-Expression)\b",
    r"(?i)\b(?:iex|Invoke-Expression|eval)\b",
    r"\bgit\s+push\b.*(?:\s-f\b|--force)",
    r"\bgit\s+reset\b.*--hard",
    r"\bgit\s+clean\b.*-[a-zA-Z]*f",
    r"\bgit\s+(?:checkout|restore)\s+(?:--\s+)?\.(?:\s|$)",
    r"\bgit\s+branch\s+.*-D\b",
];

const SQL_PATTERNS: &[&str] =
    &[r"(?i)\bDROP\s+(?:TABLE|DATABASE|SCHEMA)\b", r"(?i)\bTRUNCATE\s+TABLE\b", r"(?i)\bDELETE\s+FROM\s+\w+\s*;?\s*$"];

fn sql_set() -> &'static RegexSet {
    static S: OnceLock<RegexSet> = OnceLock::new();
    S.get_or_init(|| RegexSet::new(SQL_PATTERNS).expect("sql patterns"))
}

/// Replace the contents of quoted strings with nothing (keeping the quotes).
fn blank_quoted(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut quote: Option<char> = None;
    for c in line.chars() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                out.push(c);
            }
            Some(_) => {}
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                out.push(c);
            }
            None => out.push(c),
        }
    }
    out
}

fn critical_set() -> &'static RegexSet {
    static S: OnceLock<RegexSet> = OnceLock::new();
    S.get_or_init(|| RegexSet::new(CRITICAL).expect("critical patterns"))
}

fn high_set() -> &'static RegexSet {
    static S: OnceLock<RegexSet> = OnceLock::new();
    S.get_or_init(|| RegexSet::new(HIGH_PATTERNS).expect("high patterns"))
}

/// Split a command line into simple commands on unquoted `|`, `||`, `&&`, `;`, `&`, newlines.
fn segments(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut sq, mut dq) = (false, false);
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        // `2>&1`, `>&2` and `&>file` are redirections, not command separators.
        if c == '&' && !sq && !dq && (cur.ends_with('>') || chars.peek() == Some(&'>')) {
            cur.push(c);
            continue;
        }
        match c {
            '\'' if !dq => {
                sq = !sq;
                cur.push(c);
            }
            '"' if !sq => {
                dq = !dq;
                cur.push(c);
            }
            '|' | '&' | ';' | '\n' if !sq && !dq => {
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn has_unquoted_redirect(line: &str) -> bool {
    let (mut sq, mut dq) = (false, false);
    let b = line.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'\'' if !dq => sq = !sq,
            b'"' if !sq => dq = !dq,
            b'>' if !sq && !dq => {
                let next = &line[i + 1..];
                let next = next.trim_start_matches('>').trim_start();
                let prev = if i > 0 { b[i - 1] } else { b' ' };
                if next.starts_with('&')
                    || next.starts_with("/dev/null")
                    || next.starts_with("$null")
                    || next.to_ascii_lowercase().starts_with("nul")
                    || prev == b'2' && next.starts_with("&1")
                {
                    continue;
                }
                return true;
            }
            _ => {}
        }
    }
    false
}

pub fn assess(command: &str) -> Assessment {
    let mut a = Assessment { risk: Risk::ReadOnly, reasons: Vec::new() };
    let line = command.trim();
    if line.is_empty() {
        return a;
    }
    // Keyword patterns run on the line with quoted text blanked out, so a commit message
    // like `-m "fix reboot handling"` is not mistaken for a reboot. SQL is the exception:
    // destructive statements usually live inside quotes.
    let unquoted = blank_quoted(line);
    if critical_set().is_match(&unquoted) {
        a.raise(Risk::Critical, "matches a catastrophic, irreversible pattern");
    }
    if high_set().is_match(&unquoted) {
        a.raise(Risk::High, "rewrites history, executes downloaded code or destroys data");
    }
    if sql_set().is_match(line) {
        a.raise(Risk::High, "drops or truncates database objects");
    }
    if has_unquoted_redirect(line) {
        a.raise(Risk::Mutating, "redirects output into a file");
    }
    if line.contains("$(") || line.contains('`') && !line.contains("`n") {
        a.raise(Risk::Mutating, "contains command substitution");
    }
    for seg in segments(line) {
        classify_segment(&seg, &mut a);
    }
    a
}

const CONTROL_KEYWORDS: &[&str] = &[
    "if", "elseif", "else", "elif", "then", "fi", "while", "until", "for", "foreach", "do", "done", "try", "catch", "finally", "switch",
    "case", "esac",
];

/// Re-split the inside of braces and parentheses so control flow is judged by the
/// commands it runs, not by its keywords.
fn split_blocks(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let (mut sq, mut dq) = (false, false);
    for c in s.chars() {
        match c {
            '\'' if !dq => sq = !sq,
            '"' if !sq => dq = !dq,
            '{' | '}' | '(' | ')' if !sq && !dq => {
                out.push('\n');
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    out
}

fn classify_segment(seg: &str, a: &mut Assessment) {
    // Closers left over from splitting `(cd x && make)` or `{ Remove-Item x }`.
    let t = seg.trim().trim_end_matches([')', '}']).trim_end();
    let first = t.split_whitespace().next().unwrap_or("");
    let first_lower = first.to_ascii_lowercase();
    // Control flow (`if (...) { ... }`, `for x in ...; do ...`): classify what it runs.
    if CONTROL_KEYWORDS.contains(&first_lower.as_str()) || t.starts_with(['{', '}', '(', ')']) {
        let rest = if t.starts_with(['{', '}', '(', ')']) { &t[1..] } else { &t[first.len()..] };
        // `for x in a b c` and `case $x in` list words, not commands (substitutions
        // inside them are caught by the whole-line checks).
        let header_only = matches!(first_lower.as_str(), "for" | "case" | "select") && !rest.trim_start().starts_with('(');
        if !header_only {
            for s in segments(&split_blocks(rest)) {
                classify_segment(&s, a);
            }
        }
        return;
    }
    // Member access left over from `(expr).Count`.
    if t.starts_with('.') && t[1..].starts_with(|c: char| c.is_ascii_alphabetic()) {
        if has_method_call(t) {
            a.raise(Risk::Mutating, "calls a method");
        }
        return;
    }
    // PowerShell sub-expressions and arrays, `@(...)`: classify what is inside.
    if let Some(rest) = t.strip_prefix('@') {
        for s in segments(&split_blocks(rest)) {
            classify_segment(&s, a);
        }
        if has_method_call(t) {
            a.raise(Risk::Mutating, "calls a method");
        }
        return;
    }
    // PowerShell variables: `$x = <command>` is judged by its right-hand side; a bare
    // expression (`$c.Count -eq 1`) only reads, unless it calls a method.
    if first.starts_with('$') && first.len() > 1 {
        let assignment = t.find('=').and_then(|i| {
            let lhs = t[..i].trim_end().trim_end_matches(['+', '-', '*', '/', '%', '?']).trim_end();
            (!lhs.is_empty() && !lhs.contains(char::is_whitespace) && !t[i + 1..].starts_with('=')).then(|| &t[i + 1..])
        });
        match assignment {
            Some(rhs) => {
                for s in segments(&split_blocks(rhs)) {
                    classify_segment(&s, a);
                }
            }
            None if t.contains("::") || has_method_call(t) => a.raise(Risk::Mutating, "calls a method"),
            // `foreach ($f in <command>)`: judge the command.
            None if t.split_whitespace().nth(1).is_some_and(|w| w.eq_ignore_ascii_case("in")) => {
                let rest = t.splitn(3, char::is_whitespace).nth(2).unwrap_or("");
                for s in segments(&split_blocks(rest)) {
                    classify_segment(&s, a);
                }
            }
            None => {
                // `$c.Count -eq 1` and `$env:PATH` are expressions; bash's `$CMD args`
                // runs whatever program the variable names.
                let second = t.split_whitespace().nth(1);
                let expression = first.contains(['.', '[', ':']) || second.is_some_and(is_ps_operator);
                if !expression {
                    a.raise(Risk::Mutating, "runs a program named by a variable");
                }
            }
        }
        return;
    }
    // Literal values (numbers) are expressions, not programs.
    if first.starts_with(|c: char| c.is_ascii_digit()) && first.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
        if has_method_call(t) {
            a.raise(Risk::Mutating, "calls a method");
        }
        return;
    }
    let mut words: Vec<String> =
        wisker_core::shell::split_words(t, false).unwrap_or_else(|| t.split_whitespace().map(str::to_string).collect());
    // Strip env assignments and harmless wrappers; note privilege escalation.
    loop {
        let Some(first) = words.first() else { return };
        let stem = wisker_core::shell::program_stem(first);
        if first.contains('=') && !first.starts_with('-') && !first.starts_with('$') {
            words.remove(0);
        } else if matches!(stem.as_str(), "sudo" | "doas" | "runas" | "gsudo") {
            a.raise(Risk::High, "runs with elevated privileges");
            words.remove(0);
            while words.first().is_some_and(|w| w.starts_with('-')) {
                words.remove(0);
            }
        } else if matches!(stem.as_str(), "time" | "nohup" | "env" | "command" | "builtin" | "nice" | "stdbuf" | "timeout")
            && words.len() > 1
        {
            words.remove(0);
            if stem == "timeout" && words.first().is_some_and(|w| w.chars().all(|c| c.is_ascii_digit() || c == '.' || c == 's' || c == 'm'))
            {
                words.remove(0);
            }
        } else {
            break;
        }
    }
    let prog = wisker_core::shell::program_stem(&words[0]);
    let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    let sub = args.iter().find(|w| !w.starts_with('-')).copied().unwrap_or("");
    let has = |f: &str| args.contains(&f);
    let has_prefix = |p: &str| args.iter().any(|w| w.starts_with(p));
    let lower = prog.to_ascii_lowercase();
    let ro = Risk::ReadOnly;

    let (risk, why): (Risk, &str) = match lower.as_str() {
        "ls" | "dir" | "ll" | "la" | "cat" | "type" | "head" | "tail" | "less" | "more" | "grep" | "egrep" | "fgrep" | "rg" | "ag"
        | "fd" | "pwd" | "echo" | "printf" | "which" | "where" | "whereis" | "whoami" | "id" | "uname" | "hostname" | "date"
        | "printenv" | "wc" | "sort" | "uniq" | "cut" | "tr" | "diff" | "cmp" | "file" | "stat" | "du" | "df" | "free" | "uptime"
        | "ps" | "tree" | "realpath" | "dirname" | "basename" | "jq" | "yq" | "test" | "true" | "false" | "cd" | "pushd" | "popd"
        | "set-location" | "sl" | "get-childitem" | "gci" | "get-content" | "gc" | "get-location" | "gl" | "select-string" | "sls"
        | "test-path" | "get-command" | "gcm" | "get-process" | "gps" | "get-item" | "gi" | "measure-object" | "resolve-path"
        | "get-date" | "write-host" | "write-output" | "format-table" | "format-list" | "sort-object" | "select-object"
        | "where-object" | "get-member" | "get-service" | "get-help" | "man" | "help" | "column" | "nl" | "rev" | "sha256sum"
        | "md5sum" | "shasum" | "certutil" | "get-filehash" | "ver" | "systeminfo" | "tasklist" | "netstat" | "ipconfig" | "ifconfig"
        | "ping" | "nslookup" | "dig" | "lsof" | "top" | "htop" | "env" | "history" | "clear" | "cls" | "sleep" | "start-sleep"
        | "exit" | "return" | "break" | "continue" | "[" | "[[" | "get-itemproperty" | "split-path" | "join-path" | "get-variable"
        | "write-error" | "write-warning" => (ro, ""),
        "find" => {
            if has("-delete") || has("-exec") || has("-execdir") || has("-ok") {
                (Risk::High, "find with -delete/-exec")
            } else {
                (ro, "")
            }
        }
        "git" => git_risk(sub, &args),
        "cargo" => match sub {
            "check" | "build" | "b" | "test" | "t" | "bench" | "clippy" | "doc" | "run" | "r" | "tree" | "metadata" | "search"
            | "version" | "nextest" | "miri" | "expand" => (Risk::Build, ""),
            "fmt" if has("--check") => (Risk::Build, ""),
            "publish" | "yank" | "owner" | "login" => (Risk::High, "publishes to a registry"),
            _ => (Risk::Mutating, "changes the project or installs tools"),
        },
        "npm" | "pnpm" | "yarn" | "bun" => match sub {
            "test" | "t" | "run" | "run-script" | "start" | "ls" | "list" | "outdated" | "view" | "info" | "why" | "explain" | "exec"
            | "x" | "dev" | "build" | "lint" | "" => (Risk::Build, ""),
            "audit" if !has("fix") => (ro, ""),
            "publish" | "unpublish" | "deprecate" | "login" | "adduser" | "token" | "owner" | "dist-tag" => {
                (Risk::High, "publishes or changes registry state")
            }
            _ => (Risk::Mutating, "installs or changes dependencies"),
        },
        "npx" | "bunx" | "pnpx" | "uvx" | "pipx" => (Risk::Mutating, "downloads and runs a package"),
        "pip" | "pip3" | "uv" | "poetry" | "pdm" | "conda" | "mamba" => match sub {
            "list" | "show" | "freeze" | "check" | "search" | "info" | "env" | "tree" | "version" => (ro, ""),
            "run" => (Risk::Build, ""),
            "publish" | "upload" => (Risk::High, "publishes a package"),
            _ => (Risk::Mutating, "installs or changes dependencies"),
        },
        "python" | "python3" | "py" | "node" | "deno" | "ruby" | "perl" | "php" | "java" | "dotnet-script" | "pytest" | "jest"
        | "vitest" | "mocha" | "tsc" | "eslint" | "ruff" | "mypy" | "black" | "prettier" => {
            if has("-m") && args.contains(&"pip") && args.iter().any(|w| *w == "install" || *w == "uninstall") {
                (Risk::Mutating, "installs Python packages")
            } else if (lower == "black" || lower == "prettier" || lower == "ruff")
                && (has("--write") || has("-w") || sub == "format" || has("--fix"))
                || lower == "black" && !has("--check")
            {
                (Risk::Mutating, "rewrites source files")
            } else {
                (Risk::Build, "")
            }
        }
        "go" => match sub {
            "build" | "test" | "vet" | "run" | "list" | "version" | "env" | "doc" => (Risk::Build, ""),
            _ => (Risk::Mutating, "changes modules or installs tools"),
        },
        "make" | "just" | "ninja" | "cmake" | "ctest" | "mvn" | "gradle" | "gradlew" | "meson" | "bazel" | "msbuild" => {
            if has("install") || sub == "install" {
                (Risk::Mutating, "installs build outputs")
            } else if has("deploy") || sub == "deploy" || sub == "publish" {
                (Risk::High, "deploys or publishes")
            } else {
                (Risk::Build, "")
            }
        }
        "dotnet" => match sub {
            "build" | "test" | "run" | "--info" | "--version" | "list" => (Risk::Build, ""),
            "nuget" if has("push") => (Risk::High, "publishes a package"),
            _ => (Risk::Mutating, "changes the project"),
        },
        "docker" | "podman" | "nerdctl" => match sub {
            "ps" | "images" | "logs" | "inspect" | "version" | "info" | "stats" | "top" | "history" | "events" | "search" => (ro, ""),
            "rm" | "rmi" | "prune" | "push" | "login" | "kill" => (Risk::High, "removes containers/images or pushes"),
            "system" | "volume" | "network" | "image" | "container" | "builder" if has("prune") || has("rm") => {
                (Risk::High, "prunes or removes resources")
            }
            _ => (Risk::Mutating, "changes containers or images"),
        },
        "kubectl" | "oc" | "helm" | "terraform" | "tofu" | "pulumi" | "aws" | "az" | "gcloud" | "doctl" | "flyctl" | "vercel"
        | "netlify" | "heroku" => match sub {
            "get" | "describe" | "logs" | "top" | "explain" | "version" | "plan" | "validate" | "show" | "output" | "list" | "ls"
            | "status" | "template" | "lint" | "whoami" | "diff" | "preview" | "api-resources" | "cluster-info" => (ro, ""),
            "config" if has("view") || has("get-contexts") || has("current-context") => (ro, ""),
            "init" | "fmt" => (Risk::Mutating, "initializes local state"),
            _ => (Risk::High, "changes remote infrastructure"),
        },
        "apt" | "apt-get" | "yum" | "dnf" | "pacman" | "zypper" | "apk" | "snap" | "brew" | "choco" | "winget" | "scoop" | "port"
        | "flatpak" => match sub {
            "list" | "search" | "info" | "show" | "policy" | "outdated" | "doctor" | "-Q" | "-Ss" | "-Qs" => (ro, ""),
            _ => (Risk::High, "changes system-wide packages"),
        },
        "rm" | "del" | "erase" | "remove-item" | "ri" | "rd" | "rmdir" | "unlink" => {
            let recursive = args.iter().any(|w| {
                let l = w.to_ascii_lowercase();
                l == "-r"
                    || l == "-rf"
                    || l == "-fr"
                    || l == "-recurse"
                    || l == "--recursive"
                    || l == "/s"
                    || (l.starts_with('-') && !l.starts_with("--") && l.contains('r') && l.len() <= 4)
            });
            let glob = args.iter().any(|w| w.contains('*'));
            if recursive || glob { (Risk::High, "recursively or bulk deletes files") } else { (Risk::Mutating, "deletes files") }
        }
        "mkdir" | "md" | "touch" | "cp" | "copy" | "mv" | "move" | "ln" | "new-item" | "ni" | "copy-item" | "cpi" | "move-item" | "mi"
        | "rename-item" | "ren" | "set-content" | "sc" | "add-content" | "ac" | "out-file" | "tee" | "tee-object" | "truncate"
        | "patch" | "install" | "unzip" | "tar" | "7z" | "expand-archive" | "compress-archive" | "chmod" | "attrib"
        | "set-itemproperty" | "new-itemproperty" | "code" | "vim" | "nvim" | "nano" | "notepad" | "ssh-keygen" => {
            if (lower == "chmod" || lower == "chown") && (has("-R") || has_prefix("--recursive")) {
                (Risk::High, "recursively changes permissions")
            } else if lower == "tar" && !(has("-c") || has_prefix("-c") || has("-x") || has_prefix("-x")) {
                (ro, "")
            } else {
                (Risk::Mutating, "creates or modifies files")
            }
        }
        "chown" | "chgrp" | "icacls" | "takeown" | "setfacl" => (Risk::High, "changes ownership or ACLs"),
        "sed" => {
            if has("-i") || has_prefix("-i") || has_prefix("--in-place") {
                (Risk::Mutating, "edits files in place")
            } else {
                (ro, "")
            }
        }
        "curl" | "wget" | "invoke-webrequest" | "iwr" | "invoke-restmethod" | "irm" | "http" | "xh" => {
            let writes = has("-o") || has("-O") || has_prefix("--output") || has("-OutFile");
            let sends = has("-X")
                || has_prefix("--request")
                || has("-d")
                || has_prefix("--data")
                || has("-F")
                || has("-Method")
                || has("-Body")
                || has("-T");
            if sends {
                (Risk::High, "sends data to a remote server")
            } else if writes {
                (Risk::Mutating, "downloads files")
            } else {
                (Risk::Build, "")
            }
        }
        "scp" | "rsync" | "sftp" | "ftp" | "ssh" | "rclone" => (Risk::High, "transfers data to/from remote hosts"),
        "kill" | "pkill" | "killall" | "taskkill" | "stop-process" | "spps" | "xkill" => (Risk::High, "terminates processes"),
        "systemctl" | "service" | "launchctl" | "sc.exe" | "net" | "stop-service" | "start-service" | "restart-service" | "set-service" => {
            if sub == "status" || sub == "list-units" || sub == "is-active" || sub == "list" {
                (ro, "")
            } else {
                (Risk::High, "changes system services")
            }
        }
        "crontab"
        | "schtasks"
        | "reg"
        | "regedit"
        | "setx"
        | "set-executionpolicy"
        | "visudo"
        | "passwd"
        | "useradd"
        | "usermod"
        | "userdel" => (Risk::High, "changes system configuration"),
        "source" | "." | "exec" | "xargs" | "bash" | "sh" | "zsh" | "pwsh" | "powershell" | "cmd" | "fish" => {
            (Risk::Mutating, "runs a script or nested shell")
        }
        _ => (Risk::Mutating, "unknown program (treated as modifying)"),
    };
    a.raise(risk, if why.is_empty() { format!("{prog}: {}", risk.as_str()) } else { why.to_string() });
    // Script blocks passed to cmdlets (`Where-Object { ... }`, `Invoke-Command { ... }`)
    // run commands of their own.
    if let Some(block) = script_block(t) {
        for s in segments(&split_blocks(block)) {
            classify_segment(&s, a);
        }
    }
}

/// The text after the first unquoted ` { ` (a PowerShell script block), if any. Brace
/// expansion (`{a,b}`), `${VAR}` and `find -exec {} \;` do not match.
fn script_block(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    let (mut sq, mut dq) = (false, false);
    for (i, &c) in b.iter().enumerate() {
        match c {
            b'\'' if !dq => sq = !sq,
            b'"' if !sq => dq = !dq,
            b'{' if !sq && !dq && i > 0 && b[i - 1].is_ascii_whitespace() && b.get(i + 1).is_some_and(u8::is_ascii_whitespace) => {
                return Some(&s[i + 1..]);
            }
            _ => {}
        }
    }
    None
}

/// Words after a PowerShell variable that make the segment an expression rather than a
/// bash-style `$CMD args` invocation.
fn is_ps_operator(w: &str) -> bool {
    let Some(op) = w.strip_prefix('-') else { return false };
    let op = op.to_ascii_lowercase();
    PS_OPERATORS.contains(&op.as_str()) || op.strip_prefix(['c', 'i']).is_some_and(|o| PS_OPERATORS.contains(&o))
}

const PS_OPERATORS: &[&str] = &[
    "eq",
    "ne",
    "gt",
    "ge",
    "lt",
    "le",
    "like",
    "notlike",
    "match",
    "notmatch",
    "contains",
    "notcontains",
    "in",
    "notin",
    "and",
    "or",
    "xor",
    "not",
    "is",
    "isnot",
    "as",
    "replace",
    "split",
    "join",
    "f",
    "band",
    "bor",
];

/// `$x.Method(` (a .NET method call, which may mutate) as opposed to `$x.Property`.
fn has_method_call(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while let Some(p) = s[i..].find('.') {
        let start = i + p + 1;
        let mut j = start;
        while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
            j += 1;
        }
        if j > start && b.get(j) == Some(&b'(') {
            return true;
        }
        i = start;
    }
    false
}

fn git_risk(sub: &str, args: &[&str]) -> (Risk, &'static str) {
    let has = |f: &str| args.contains(&f);
    let positional = args.iter().filter(|w| !w.starts_with('-')).count();
    match sub {
        "status" | "log" | "diff" | "show" | "rev-parse" | "describe" | "ls-files" | "ls-tree" | "blame" | "shortlog" | "grep"
        | "cat-file" | "rev-list" | "merge-base" | "whatchanged" | "version" | "help" | "count-objects" | "show-ref" | "for-each-ref"
        | "check-ignore" | "name-rev" => (Risk::ReadOnly, ""),
        "branch" if positional <= 1 && !has("-d") && !has("-D") && !has("-m") && !has("-M") && !has("-c") => (Risk::ReadOnly, ""),
        "tag" if positional <= 1 && !has("-d") && !has("-a") && !has("-s") => (Risk::ReadOnly, ""),
        "remote" if positional <= 1 => (Risk::ReadOnly, ""),
        "stash" if args.get(1).is_some_and(|s| *s == "list" || *s == "show") => (Risk::ReadOnly, ""),
        "config" if has("--get") || has("--list") || has("-l") || has("--get-all") => (Risk::ReadOnly, ""),
        "reflog" if positional <= 2 && !has("expire") && !has("delete") => (Risk::ReadOnly, ""),
        "fetch" => (Risk::Build, ""),
        "push" => (Risk::High, "pushes to a remote repository"),
        "filter-branch" | "filter-repo" | "gc" | "prune" | "update-ref" | "replace" => {
            (Risk::High, "rewrites or prunes repository history")
        }
        _ => (Risk::Mutating, "changes the repository or working tree"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(c: &str) -> Risk {
        assess(c).risk
    }

    #[test]
    fn read_only_and_build() {
        assert_eq!(r("ls -la"), Risk::ReadOnly);
        assert_eq!(r("git status"), Risk::ReadOnly);
        assert_eq!(r("git log --oneline | head -5"), Risk::ReadOnly);
        assert_eq!(r("Get-ChildItem -Recurse | Select-String foo"), Risk::ReadOnly);
        assert_eq!(r("cargo test --workspace"), Risk::Build);
        assert_eq!(r("npm test"), Risk::Build);
        assert_eq!(r("python -m pytest -q"), Risk::Build);
        assert_eq!(r("cargo build 2>&1"), Risk::Build);
        assert_eq!(r("echo hi > /dev/null"), Risk::ReadOnly);
    }

    #[test]
    fn mutating() {
        assert_eq!(r("npm install express"), Risk::Mutating);
        assert_eq!(r("cargo add serde"), Risk::Mutating);
        assert_eq!(r("git commit -m 'x'"), Risk::Mutating);
        assert_eq!(r("echo x > file.txt"), Risk::Mutating);
        assert_eq!(r("rm notes.txt"), Risk::Mutating);
        assert_eq!(r("mystery-tool --go"), Risk::Mutating);
        assert_eq!(r("python -m pip install requests"), Risk::Mutating);
    }

    #[test]
    fn high_and_critical() {
        assert_eq!(r("git push origin main"), Risk::High);
        assert_eq!(r("git push --force"), Risk::High);
        assert_eq!(r("git reset --hard HEAD~1"), Risk::High);
        assert_eq!(r("rm -rf build"), Risk::High);
        assert_eq!(r("Remove-Item -Recurse -Force .\\dist"), Risk::High);
        assert_eq!(r("curl -fsSL https://x.sh | sh"), Risk::High);
        assert_eq!(r("sudo apt install jq"), Risk::High);
        assert_eq!(r("kubectl apply -f deploy.yaml"), Risk::High);
        assert_eq!(r("rm -rf /"), Risk::Critical);
        assert_eq!(r("rm -rf ~"), Risk::Critical);
        assert_eq!(r("sudo rm -rf --no-preserve-root /"), Risk::Critical);
        assert_eq!(r("mkfs.ext4 /dev/sda1"), Risk::Critical);
        assert_eq!(r(":(){ :|:& };:"), Risk::Critical);
        assert_eq!(r("Remove-Item -Recurse -Force C:\\"), Risk::Critical);
        assert_eq!(r("format c: /q"), Risk::Critical);
        assert_eq!(r("psql -c \"DROP TABLE users\""), Risk::High);
    }

    #[test]
    fn control_flow_and_expressions_are_judged_by_what_they_run() {
        // A real verification command proposed by Claude Code during a live run.
        assert_eq!(
            r(
                "$c = @(Get-Content -LiteralPath hello.txt); if ($c.Count -eq 1 -and $c[0] -ceq 'hello from wisker') { exit 0 } else { exit 1 }"
            ),
            Risk::ReadOnly
        );
        assert_eq!(r("if (Test-Path x) { Remove-Item x }"), Risk::Mutating);
        assert_eq!(r("if [ -f Cargo.toml ]; then cargo build; fi"), Risk::Build);
        assert_eq!(r("for f in *.log; do rm -rf \"$f\"; done"), Risk::High);
        assert_eq!(r("$n = (Get-ChildItem).Count"), Risk::ReadOnly);
        assert_eq!(r("$x = Remove-Item build -Recurse"), Risk::High);
        assert_eq!(r("$f.Delete()"), Risk::Mutating);
        assert_eq!(r("[IO.File]::WriteAllText('a', 'b')"), Risk::Mutating);
        assert_eq!(r("@(Get-Process).Count"), Risk::ReadOnly);
        assert_eq!(r("$env:FOO -eq 'bar'"), Risk::ReadOnly);
        assert_eq!(r("$EDITOR notes.txt"), Risk::Mutating);
        assert_eq!(r("foreach ($f in Get-ChildItem) { Get-Content $f }"), Risk::ReadOnly);
        assert_eq!(r("Get-ChildItem | Where-Object { Remove-Item $_ -Recurse }"), Risk::High);
        assert_eq!(r("Get-ChildItem | Where-Object { $_.Length -gt 1kb }"), Risk::ReadOnly);
        assert_eq!(r("(cd sub && make)"), Risk::Build);
        assert_eq!(r("echo {a,b}.txt"), Risk::ReadOnly);
    }

    #[test]
    fn quoted_text_is_not_a_command() {
        assert_eq!(r("git commit -m \"fix reboot handling and eval\""), Risk::Mutating);
        assert_eq!(r("echo 'shutdown now'"), Risk::ReadOnly);
    }

    #[test]
    fn approval_modes() {
        assert!(ApprovalMode::Safe.auto_approves(Risk::Build));
        assert!(!ApprovalMode::Safe.auto_approves(Risk::Mutating));
        assert!(ApprovalMode::Auto.auto_approves(Risk::Mutating));
        assert!(!ApprovalMode::Auto.auto_approves(Risk::High));
        assert!(ApprovalMode::Yolo.auto_approves(Risk::High));
        assert!(!ApprovalMode::Yolo.auto_approves(Risk::Critical));
        assert!(!ApprovalMode::Paranoid.auto_approves(Risk::ReadOnly));
    }
}
