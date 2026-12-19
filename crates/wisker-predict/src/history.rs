//! The append-only command history log (`history.jsonl`) and importers for existing
//! shell histories (bash, zsh, fish, PowerShell/PSReadLine).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryRecord {
    pub ts: u64,
    pub cmd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dur: Option<u64>,
    /// `repl`, `agent`, `hook:<shell>`, `import:<shell>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src: Option<String>,
}

/// Append records with a single write (atomic for small appends on all major OSes).
pub fn append(path: &Path, recs: &[HistoryRecord]) -> Result<()> {
    if recs.is_empty() {
        return Ok(());
    }
    let mut buf = Vec::with_capacity(recs.len() * 96);
    for r in recs {
        serde_json::to_writer(&mut buf, r)?;
        buf.push(b'\n');
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path).with_context(|| format!("opening {}", path.display()))?;
    f.write_all(&buf)?;
    Ok(())
}

/// Read complete records starting at byte `offset`; returns them and the new offset.
/// A partially written trailing line is left for the next call.
pub fn read_from(path: &Path, offset: u64) -> Result<(Vec<HistoryRecord>, u64)> {
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), 0)),
        Err(e) => return Err(e.into()),
    };
    let len = f.metadata()?.len();
    if len < offset {
        // Log was truncated/rotated: start over.
        return read_from(path, 0);
    }
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity((len - offset) as usize);
    f.read_to_end(&mut buf)?;
    let complete = buf.iter().rposition(|&b| b == b'\n').map_or(0, |p| p + 1);
    let mut out = Vec::new();
    for line in buf[..complete].split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(r) = serde_json::from_slice::<HistoryRecord>(line) {
            out.push(r);
        }
    }
    Ok((out, offset + complete as u64))
}

/// The most recent distinct commands, newest last (for up-arrow history in the REPL).
pub fn recent_commands(path: &Path, max: usize) -> Vec<String> {
    let Ok(mut f) = std::fs::File::open(path) else { return Vec::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    // Read only the tail: ~200 bytes per record is generous.
    let start = len.saturating_sub((max as u64) * 400);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for line in buf.split(|&b| b == b'\n').rev() {
        if let Ok(r) = serde_json::from_slice::<HistoryRecord>(line) {
            if !out.contains(&r.cmd) {
                out.push(r.cmd);
            }
            if out.len() >= max {
                break;
            }
        }
    }
    out.reverse();
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellHistory {
    Bash,
    Zsh,
    Fish,
    PowerShell,
}

impl ShellHistory {
    pub fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::PowerShell => "pwsh",
        }
    }

    pub fn parse_name(s: &str) -> Option<Self> {
        match s {
            "bash" => Some(Self::Bash),
            "zsh" => Some(Self::Zsh),
            "fish" => Some(Self::Fish),
            "pwsh" | "powershell" | "ps" => Some(Self::PowerShell),
            _ => None,
        }
    }

    pub fn default_path(self) -> Option<PathBuf> {
        let home = dirs::home_dir()?;
        Some(match self {
            Self::Bash => home.join(".bash_history"),
            Self::Zsh => std::env::var_os("HISTFILE").map(PathBuf::from).unwrap_or_else(|| home.join(".zsh_history")),
            Self::Fish => home.join(".local/share/fish/fish_history"),
            Self::PowerShell => {
                if cfg!(windows) {
                    dirs::config_dir()?.join(r"Microsoft\Windows\PowerShell\PSReadLine\ConsoleHost_history.txt")
                } else {
                    home.join(".local/share/powershell/PSReadLine/ConsoleHost_history.txt")
                }
            }
        })
    }

    pub const ALL: [ShellHistory; 4] = [Self::Bash, Self::Zsh, Self::Fish, Self::PowerShell];
}

/// (command, optional unix-seconds timestamp), oldest first.
pub fn parse_shell_history(kind: ShellHistory, text: &str) -> Vec<(String, Option<u64>)> {
    let mut out = Vec::new();
    match kind {
        ShellHistory::Bash => {
            let mut ts = None;
            for line in text.lines() {
                if let Some(t) = line.strip_prefix('#').and_then(|t| t.trim().parse::<u64>().ok()) {
                    ts = Some(t);
                    continue;
                }
                if !line.trim().is_empty() {
                    out.push((line.to_string(), ts.take()));
                }
            }
        }
        ShellHistory::Zsh => {
            let mut pending: Option<(String, Option<u64>)> = None;
            for line in text.lines() {
                if let Some((cmd, ts)) = pending.as_mut() {
                    cmd.push('\n');
                    cmd.push_str(line);
                    let _ = ts;
                } else if let Some(rest) = line.strip_prefix(": ") {
                    // ": <start>:<elapsed>;<command>"
                    if let Some((meta, cmd)) = rest.split_once(';') {
                        let ts = meta.split(':').next().and_then(|t| t.trim().parse::<u64>().ok());
                        pending = Some((cmd.to_string(), ts));
                    }
                } else {
                    pending = Some((line.to_string(), None));
                }
                let continues = pending.as_ref().is_some_and(|(c, _)| c.ends_with('\\'));
                if !continues && let Some((c, t)) = pending.take() {
                    if !c.trim().is_empty() {
                        out.push((c, t));
                    }
                } else if continues && let Some((c, _)) = pending.as_mut() {
                    c.pop();
                }
            }
        }
        ShellHistory::Fish => {
            let mut cur: Option<(String, Option<u64>)> = None;
            for line in text.lines() {
                if let Some(cmd) = line.strip_prefix("- cmd: ") {
                    if let Some(c) = cur.take() {
                        out.push(c);
                    }
                    cur = Some((cmd.replace("\\n", "\n").replace("\\\\", "\\"), None));
                } else if let Some(when) = line.trim_start().strip_prefix("when: ")
                    && let Some(c) = cur.as_mut()
                {
                    c.1 = when.trim().parse().ok();
                }
            }
            out.extend(cur);
        }
        ShellHistory::PowerShell => {
            let mut acc = String::new();
            for line in text.lines() {
                if let Some(stripped) = line.strip_suffix('`') {
                    acc.push_str(stripped);
                    acc.push('\n');
                    continue;
                }
                acc.push_str(line);
                if !acc.trim().is_empty() {
                    out.push((std::mem::take(&mut acc), None));
                } else {
                    acc.clear();
                }
            }
        }
    }
    out
}

/// Turn imported commands into history records with plausible timestamps: real ones
/// when the shell recorded them, otherwise spread evenly over the preceding 30 days.
pub fn import_records(kind: ShellHistory, cmds: Vec<(String, Option<u64>)>, now_ms: u64) -> Vec<HistoryRecord> {
    let n = cmds.len().max(1) as u64;
    let span = 30 * 86_400_000u64;
    cmds.into_iter()
        .enumerate()
        .map(|(i, (cmd, ts))| HistoryRecord {
            ts: ts.map(|s| s * 1000).unwrap_or_else(|| now_ms.saturating_sub(span) + span * i as u64 / n),
            cmd: cmd.trim().to_string(),
            cwd: None,
            exit: None,
            dur: None,
            src: Some(format!("import:{}", kind.name())),
        })
        .filter(|r| !r.cmd.is_empty() && r.cmd.len() < 4096)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_histories() {
        let bash = "#1700000000\nls -la\ngit status\n";
        assert_eq!(
            parse_shell_history(ShellHistory::Bash, bash),
            vec![("ls -la".into(), Some(1_700_000_000)), ("git status".into(), None)]
        );
        let zsh = ": 1700000000:0;echo a\n: 1700000001:0;echo b \\\nc\nplain\n";
        assert_eq!(
            parse_shell_history(ShellHistory::Zsh, zsh),
            vec![("echo a".into(), Some(1_700_000_000)), ("echo b \nc".into(), Some(1_700_000_001)), ("plain".into(), None)]
        );
        let fish = "- cmd: cargo build\n  when: 1700000000\n- cmd: echo hi\\nthere\n  when: 1700000005\n";
        assert_eq!(
            parse_shell_history(ShellHistory::Fish, fish),
            vec![("cargo build".into(), Some(1_700_000_000)), ("echo hi\nthere".into(), Some(1_700_000_005))]
        );
        let ps = "Get-ChildItem\nWrite-Host `\n  'x'\n";
        assert_eq!(
            parse_shell_history(ShellHistory::PowerShell, ps),
            vec![("Get-ChildItem".into(), None), ("Write-Host \n  'x'".into(), None)]
        );
    }

    #[test]
    fn log_roundtrip_with_partial_tail() {
        let p = std::env::temp_dir().join(format!("wisker-hist-{}.jsonl", wisker_core::ids::random_u64()));
        let r = HistoryRecord { ts: 1, cmd: "ls".into(), cwd: Some("/".into()), exit: Some(0), dur: Some(3), src: None };
        append(&p, &[r.clone(), r.clone()]).unwrap();
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"ts\":2,\"cmd\":\"par").unwrap();
        let (recs, off) = read_from(&p, 0).unwrap();
        assert_eq!(recs.len(), 2);
        f.write_all(b"tial\"}\n").unwrap();
        let (more, _) = read_from(&p, off).unwrap();
        assert_eq!(more[0].cmd, "partial");
        assert_eq!(recent_commands(&p, 10), vec!["ls".to_string(), "partial".to_string()]);
        std::fs::remove_file(&p).ok();
    }
}
