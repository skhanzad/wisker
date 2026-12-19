//! Shell detection, word splitting and program resolution.
//!
//! Performance note: spawning a shell costs 20ms (cmd), 150–400ms (PowerShell) or ~2ms
//! (sh). Most commands people type are plain `program args...`, so wisker resolves the
//! program itself and spawns it directly, falling back to the shell only when the
//! command line needs shell semantics (pipes, redirects, variables, aliases, builtins).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use crate::fxhash::FxHashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    PowerShell,
    Cmd,
    Posix,
}

#[derive(Debug, Clone)]
pub struct Shell {
    pub flavor: Flavor,
    pub program: PathBuf,
    pub load_profile: bool,
}

impl Shell {
    pub fn detect(program: Option<&str>, load_profile: bool) -> Shell {
        if let Some(p) = program.filter(|p| !p.trim().is_empty()) {
            let path = resolve_program(p).unwrap_or_else(|| PathBuf::from(p));
            return Shell { flavor: flavor_of(&path), program: path, load_profile };
        }
        if cfg!(windows) {
            for cand in ["pwsh", "powershell"] {
                if let Some(path) = resolve_program(cand) {
                    return Shell { flavor: Flavor::PowerShell, program: path, load_profile };
                }
            }
            return Shell { flavor: Flavor::Cmd, program: PathBuf::from("cmd.exe"), load_profile };
        }
        let sh = std::env::var_os("SHELL").map(PathBuf::from).filter(|p| p.is_file());
        let path = sh.unwrap_or_else(|| PathBuf::from("/bin/sh"));
        Shell { flavor: flavor_of(&path), program: path, load_profile }
    }

    pub fn name(&self) -> String {
        self.program.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_else(|| "sh".into())
    }

    /// Build a `Command` that runs `script` through this shell, preserving the exit code.
    pub fn command(&self, script: &str) -> Command {
        let mut cmd = Command::new(&self.program);
        match self.flavor {
            Flavor::PowerShell => {
                cmd.arg("-NoLogo");
                if !self.load_profile {
                    cmd.arg("-NoProfile");
                }
                // -EncodedCommand sidesteps every layer of Windows argument quoting.
                // The epilogue propagates native exit codes (PowerShell otherwise maps
                // any failure to 1).
                let wrapped = format!(
                    "$ProgressPreference='SilentlyContinue'\n{script}\n$__wsk_ok=$?\nif ($LASTEXITCODE -is [int] -and $LASTEXITCODE -ne 0) {{ exit $LASTEXITCODE }}\nif (-not $__wsk_ok) {{ exit 1 }}"
                );
                cmd.arg("-EncodedCommand").arg(crate::base64::encode_utf16le(&wrapped));
            }
            Flavor::Cmd => {
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    cmd.raw_arg(format!("/D /S /C \"{script}\""));
                }
                #[cfg(not(windows))]
                {
                    cmd.arg("/C").arg(script);
                }
            }
            Flavor::Posix => {
                cmd.arg("-c").arg(script);
            }
        }
        cmd
    }

    /// Is `word` an alias or builtin of this shell (so it must not be run directly)?
    pub fn is_builtin(&self, word: &str) -> bool {
        let w = word.to_ascii_lowercase();
        let list: &[&str] = match self.flavor {
            Flavor::PowerShell => POWERSHELL_ALIASES,
            Flavor::Cmd => CMD_BUILTINS,
            Flavor::Posix => POSIX_BUILTINS,
        };
        list.binary_search(&w.as_str()).is_ok() || w.contains('-') && self.flavor == Flavor::PowerShell && looks_like_cmdlet(word)
    }

    /// If `line` can run without a shell, return the resolved program and its argv.
    pub fn direct_argv(&self, line: &str) -> Option<(PathBuf, Vec<String>)> {
        let line = line.trim();
        if line.is_empty() || needs_shell(line, self.flavor) {
            return None;
        }
        let mut words = split_words(line, self.flavor == Flavor::Posix)?;
        if words.is_empty() {
            return None;
        }
        let program = words.remove(0);
        if program.contains('=') || self.is_builtin(&program) {
            return None;
        }
        let path = resolve_program(&program)?;
        if cfg!(windows) {
            // PowerShell scripts need the shell.
            let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
            if ext.as_deref() == Some("ps1") {
                return None;
            }
        }
        Some((path, words))
    }
}

fn looks_like_cmdlet(word: &str) -> bool {
    // Verb-Noun, e.g. Get-ChildItem, Set-Location.
    let mut parts = word.splitn(2, '-');
    let verb = parts.next().unwrap_or("");
    let noun = parts.next().unwrap_or("");
    !verb.is_empty()
        && !noun.is_empty()
        && verb.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && verb.chars().all(|c| c.is_ascii_alphabetic())
}

fn flavor_of(path: &Path) -> Flavor {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    match stem.as_str() {
        "pwsh" | "powershell" => Flavor::PowerShell,
        "cmd" => Flavor::Cmd,
        _ => Flavor::Posix,
    }
}

// Sorted (binary searched). Default aliases of Windows PowerShell 5.1 / pwsh that shadow
// real executables or have no executable at all.
const POWERSHELL_ALIASES: &[&str] = &[
    "%", "?", "ac", "asnp", "cat", "cd", "cfs", "chdir", "clc", "clear", "clhy", "cli", "clp", "cls", "clv", "cnsn", "compare", "copy",
    "cp", "cpi", "cpp", "curl", "cvpa", "dbp", "del", "diff", "dir", "dnsn", "ebp", "echo", "epal", "epcsv", "epsn", "erase", "etsn",
    "exit", "exsn", "fc", "fhx", "fl", "foreach", "ft", "fw", "gal", "gbp", "gc", "gcb", "gci", "gcm", "gcs", "gdr", "ghy", "gi", "gin",
    "gjb", "gl", "gm", "gmo", "gp", "gps", "gpv", "group", "gsn", "gsnp", "gsv", "gtz", "gu", "gv", "gwmi", "h", "history", "icm", "iex",
    "ihy", "ii", "ipal", "ipcsv", "ipmo", "ipsn", "irm", "ise", "iwmi", "iwr", "kill", "lp", "ls", "man", "md", "measure", "mi", "mount",
    "move", "mp", "mv", "nal", "ndr", "ni", "nmo", "npssc", "nsn", "nv", "ogv", "oh", "popd", "ps", "pushd", "pwd", "r", "rbp", "rcjb",
    "rcsn", "rd", "rdr", "ren", "ri", "rjb", "rm", "rmdir", "rmo", "rni", "rnp", "rp", "rsn", "rsnp", "rujb", "rv", "rvpa", "rwmi", "sajb",
    "sal", "saps", "sasv", "sbp", "sc", "scb", "select", "set", "shcm", "si", "sl", "sleep", "sls", "sort", "sp", "spjb", "spps", "spsv",
    "start", "stz", "sujb", "sv", "swmi", "tee", "trcm", "type", "wget", "where", "wjb", "write",
];

const CMD_BUILTINS: &[&str] = &[
    "assoc", "break", "call", "cd", "chdir", "cls", "color", "copy", "date", "del", "dir", "echo", "endlocal", "erase", "exit", "for",
    "ftype", "goto", "if", "md", "mkdir", "mklink", "move", "path", "pause", "popd", "prompt", "pushd", "rd", "rem", "ren", "rename",
    "rmdir", "set", "setlocal", "shift", "start", "time", "title", "type", "ver", "verify", "vol",
];

const POSIX_BUILTINS: &[&str] = &[
    ".", ":", "alias", "bg", "bind", "builtin", "cd", "command", "declare", "dirs", "disown", "eval", "exec", "exit", "export", "fc", "fg",
    "hash", "history", "jobs", "let", "local", "popd", "pushd", "read", "readonly", "return", "set", "shift", "shopt", "source", "trap",
    "type", "typeset", "ulimit", "umask", "unalias", "unset", "wait",
];

/// Does the line rely on shell syntax (pipes, redirects, expansion, chaining...)?
pub fn needs_shell(line: &str, flavor: Flavor) -> bool {
    let special: &[u8] = match flavor {
        Flavor::Posix => b"|&;<>()$`*?[]{}~!#\n\r\\",
        Flavor::PowerShell => b"|&;<>()$`*?[]{}@#\n\r",
        Flavor::Cmd => b"|&<>()%^!\n\r",
    };
    let mut in_single = false;
    for &b in line.as_bytes() {
        if b == b'\'' {
            in_single = !in_single;
            continue;
        }
        // Inside single quotes POSIX/PowerShell take everything literally; we still split
        // those ourselves correctly, so only unquoted specials matter. `$` inside double
        // quotes expands, so it is checked regardless of double quotes.
        if !in_single && special.contains(&b) {
            return true;
        }
    }
    in_single // unbalanced quote: let the shell report it
}

/// Split a command line into words. Single quotes are literal; double quotes group;
/// with `posix_escapes`, a backslash escapes the next char (outside single quotes).
/// Returns `None` on unbalanced quotes.
pub fn split_words(line: &str, posix_escapes: bool) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut has_word = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                has_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => cur.push(c),
                    }
                }
            }
            '"' => {
                has_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' if posix_escapes => match chars.peek() {
                            Some('"') | Some('\\') | Some('$') | Some('`') => cur.push(chars.next().unwrap()),
                            _ => cur.push('\\'),
                        },
                        c => cur.push(c),
                    }
                }
            }
            '\\' if posix_escapes => {
                has_word = true;
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() => {
                if has_word {
                    words.push(std::mem::take(&mut cur));
                    has_word = false;
                }
            }
            c => {
                has_word = true;
                cur.push(c);
            }
        }
    }
    if has_word {
        words.push(cur);
    }
    Some(words)
}

/// Quote a word for a POSIX shell if needed.
pub fn quote_posix(word: &str) -> String {
    if !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:=@%+,".contains(&b)) {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// The first word of a command line (program name), lowercased, without path or extension.
pub fn program_stem(line: &str) -> String {
    let first = line.split_whitespace().next().unwrap_or("");
    let first = first.trim_matches(|c| c == '"' || c == '\'');
    let base = first.rsplit(['/', '\\']).next().unwrap_or(first);
    let base = base.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        if let Some(s) = base.strip_suffix(ext) {
            return s.to_string();
        }
    }
    base
}

/// (PATH value the cache was built for, program name -> resolved path).
type ResolveCache = (OsString, FxHashMap<String, Option<PathBuf>>);
static RESOLVE_CACHE: OnceLock<Mutex<ResolveCache>> = OnceLock::new();

/// Locate an executable like `which`/`where`, honoring PATHEXT semantics on Windows.
/// Results are cached per PATH value.
pub fn resolve_program(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    if name.contains(['/', '\\']) {
        return probe(Path::new(name));
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let cache = RESOLVE_CACHE.get_or_init(|| Mutex::new((OsString::new(), FxHashMap::default())));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if guard.0 != path_var {
        guard.0 = path_var.clone();
        guard.1.clear();
    }
    if let Some(hit) = guard.1.get(name) {
        return hit.clone();
    }
    let found = std::env::split_paths(&path_var).find_map(|dir| probe(&dir.join(name)));
    guard.1.insert(name.to_string(), found.clone());
    found
}

fn probe(candidate: &Path) -> Option<PathBuf> {
    if cfg!(windows) {
        let has_ext = candidate
            .extension()
            .map(|e| {
                let e = e.to_string_lossy().to_ascii_lowercase();
                matches!(e.as_str(), "exe" | "cmd" | "bat" | "com" | "ps1")
            })
            .unwrap_or(false);
        if has_ext {
            return candidate.is_file().then(|| candidate.to_path_buf());
        }
        for ext in ["exe", "cmd", "bat", "com"] {
            let mut os = candidate.as_os_str().to_owned();
            os.push(".");
            os.push(ext);
            let p = PathBuf::from(os);
            if p.is_file() {
                return Some(p);
            }
        }
        None
    } else {
        let meta = std::fs::metadata(candidate).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.is_file() && meta.permissions().mode() & 0o111 != 0 {
                return Some(candidate.to_path_buf());
            }
            None
        }
        #[cfg(not(unix))]
        {
            meta.is_file().then(|| candidate.to_path_buf())
        }
    }
}

/// Programs that need a real terminal (full-screen UIs, REPLs, editors, remote shells).
pub fn is_interactive(line: &str, extra: &[String]) -> bool {
    const ALWAYS: &[&str] = &[
        "btop", "claude", "codex", "emacs", "fzf", "ftp", "gdb", "htop", "k9s", "lazygit", "less", "lldb", "man", "mc", "more", "mosh",
        "nano", "nnn", "nvim", "ranger", "screen", "sftp", "ssh", "telnet", "tig", "tmux", "top", "vi", "vim", "watch", "wisker",
    ];
    const REPL_WITHOUT_ARGS: &[&str] = &[
        "bash",
        "cmd",
        "deno",
        "ghci",
        "irb",
        "mysql",
        "node",
        "powershell",
        "psql",
        "pwsh",
        "py",
        "python",
        "python3",
        "redis-cli",
        "sh",
        "sqlite3",
        "zsh",
    ];
    let stem = program_stem(line);
    if ALWAYS.contains(&stem.as_str()) || extra.iter().any(|e| e.eq_ignore_ascii_case(&stem)) {
        return true;
    }
    let mut words = line.split_whitespace();
    words.next();
    let rest: Vec<&str> = words.collect();
    if REPL_WITHOUT_ARGS.contains(&stem.as_str()) && (rest.is_empty() || rest.contains(&"-i")) {
        return true;
    }
    let has = |f: &str| rest.contains(&f);
    match stem.as_str() {
        "docker" | "podman" | "kubectl" => has("-it") || has("-ti") || has("--interactive") || has("-i"),
        "git" => {
            let sub = rest.first().copied().unwrap_or("");
            (sub == "commit" && !rest.iter().any(|a| a.starts_with("-m") || *a == "--message" || a.starts_with("-F") || *a == "--no-edit"))
                || (sub == "rebase" && (has("-i") || has("--interactive")))
                || (sub == "add" && (has("-p") || has("-i") || has("--patch")))
                || sub == "mergetool"
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_posix() {
        assert_eq!(
            split_words(r#"git commit -m "fix: a \"b\"" 'c d' e\ f"#, true).unwrap(),
            vec!["git", "commit", "-m", r#"fix: a "b""#, "c d", "e f"]
        );
        assert!(split_words("echo 'oops", true).is_none());
        assert_eq!(split_words(r"cd C:\Users\me", false).unwrap(), vec!["cd", r"C:\Users\me"]);
        assert_eq!(split_words(r#"x """#, true).unwrap(), vec!["x", ""]);
    }

    #[test]
    fn shell_detection_of_specials() {
        assert!(needs_shell("ls | wc -l", Flavor::Posix));
        assert!(needs_shell("echo $HOME", Flavor::Posix));
        assert!(!needs_shell("git status", Flavor::Posix));
        assert!(!needs_shell("echo '$HOME | x'", Flavor::Posix));
        assert!(needs_shell("Get-Process | Select -First 1", Flavor::PowerShell));
        assert!(!needs_shell(r"cargo build --manifest-path C:\x\Cargo.toml", Flavor::PowerShell));
    }

    #[test]
    fn alias_tables_are_sorted() {
        for list in [POWERSHELL_ALIASES, CMD_BUILTINS, POSIX_BUILTINS] {
            assert!(list.windows(2).all(|w| w[0] < w[1]), "unsorted near {:?}", list.windows(2).find(|w| w[0] >= w[1]));
        }
    }

    #[test]
    fn stems_and_interactive() {
        assert_eq!(program_stem(r"C:\tools\Git.EXE status"), "git");
        assert!(is_interactive("vim Cargo.toml", &[]));
        assert!(is_interactive("python", &[]));
        assert!(!is_interactive("python script.py", &[]));
        assert!(is_interactive("git commit", &[]));
        assert!(!is_interactive("git commit -m x", &[]));
    }

    #[test]
    fn quoting() {
        assert_eq!(quote_posix("abc"), "abc");
        assert_eq!(quote_posix("a b"), "'a b'");
        assert_eq!(quote_posix("it's"), r"'it'\''s'");
    }
}
