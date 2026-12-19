//! Cheap environment context: git state (read straight from `.git`, no subprocess),
//! project kind detection from marker files, and a compact description for prompts.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GitInfo {
    pub root: PathBuf,
    /// Branch name, or `None` when HEAD is detached.
    pub branch: Option<String>,
    /// Abbreviated detached HEAD commit, when known.
    pub detached: Option<String>,
}

/// Locate the enclosing git repository and read HEAD without spawning git (~20µs).
pub fn git_info(start: &Path) -> Option<GitInfo> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let dotgit = d.join(".git");
        if let Ok(meta) = std::fs::metadata(&dotgit) {
            let gitdir = if meta.is_dir() {
                dotgit
            } else {
                // Worktrees/submodules: `.git` is a file containing `gitdir: <path>`.
                let text = std::fs::read_to_string(&dotgit).ok()?;
                let p = text.trim().strip_prefix("gitdir:")?.trim();
                let p = PathBuf::from(p);
                if p.is_absolute() { p } else { d.join(p) }
            };
            let head = std::fs::read_to_string(gitdir.join("HEAD")).unwrap_or_default();
            let head = head.trim();
            let (branch, detached) = match head.strip_prefix("ref:") {
                Some(r) => (Some(r.trim().trim_start_matches("refs/heads/").to_string()), None),
                None if head.len() >= 7 => (None, Some(head[..7].to_string())),
                None => (None, None),
            };
            return Some(GitInfo { root: d.to_path_buf(), branch, detached });
        }
        dir = d.parent();
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectKind {
    Rust,
    Node,
    Python,
    Go,
    Make,
    Just,
    Docker,
    Maven,
    Gradle,
    DotNet,
    Cmake,
}

impl ProjectKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Node => "node",
            Self::Python => "python",
            Self::Go => "go",
            Self::Make => "make",
            Self::Just => "just",
            Self::Docker => "docker",
            Self::Maven => "maven",
            Self::Gradle => "gradle",
            Self::DotNet => "dotnet",
            Self::Cmake => "cmake",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub dir: PathBuf,
    pub kinds: Vec<ProjectKind>,
    /// `npm`, `pnpm`, `yarn` or `bun` for node projects.
    pub node_pm: Option<String>,
    pub npm_scripts: Vec<String>,
    pub make_targets: Vec<String>,
    pub just_recipes: Vec<String>,
    /// Python tooling hint: `uv`, `poetry`, `pip`.
    pub python_tool: Option<String>,
    pub has_venv: bool,
    pub has_node_modules: bool,
}

/// Detect project kinds in `dir` (marker files only; never walks the tree).
pub fn detect_project(dir: &Path) -> ProjectInfo {
    let mut info = ProjectInfo { dir: dir.to_path_buf(), ..Default::default() };
    let Ok(rd) = std::fs::read_dir(dir) else { return info };
    let mut names: Vec<String> = rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort_unstable();
    let has = |n: &str| names.binary_search_by(|x| x.as_str().cmp(n)).is_ok();
    let has_ext = |ext: &str| names.iter().any(|n| n.ends_with(ext));

    if has("Cargo.toml") {
        info.kinds.push(ProjectKind::Rust);
    }
    if has("package.json") {
        info.kinds.push(ProjectKind::Node);
        info.node_pm = Some(
            if has("pnpm-lock.yaml") {
                "pnpm"
            } else if has("yarn.lock") {
                "yarn"
            } else if has("bun.lockb") || has("bun.lock") {
                "bun"
            } else {
                "npm"
            }
            .into(),
        );
        info.has_node_modules = has("node_modules");
        if let Ok(text) = std::fs::read_to_string(dir.join("package.json"))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(scripts) = v.get("scripts").and_then(|s| s.as_object())
        {
            info.npm_scripts = scripts.keys().cloned().collect();
        }
    }
    if has("pyproject.toml") || has("requirements.txt") || has("setup.py") || has("Pipfile") {
        info.kinds.push(ProjectKind::Python);
        info.python_tool = Some(
            if has("uv.lock") {
                "uv"
            } else if has("poetry.lock") {
                "poetry"
            } else {
                "pip"
            }
            .into(),
        );
        info.has_venv = has(".venv") || has("venv");
    }
    if has("go.mod") {
        info.kinds.push(ProjectKind::Go);
    }
    if has("Makefile") || has("makefile") || has("GNUmakefile") {
        info.kinds.push(ProjectKind::Make);
        let file = ["Makefile", "makefile", "GNUmakefile"].into_iter().find(|f| has(f)).unwrap();
        if let Ok(text) = std::fs::read_to_string(dir.join(file)) {
            info.make_targets = parse_make_targets(&text);
        }
    }
    if has("justfile") || has("Justfile") || has(".justfile") {
        info.kinds.push(ProjectKind::Just);
        let file = ["justfile", "Justfile", ".justfile"].into_iter().find(|f| has(f)).unwrap();
        if let Ok(text) = std::fs::read_to_string(dir.join(file)) {
            info.just_recipes = parse_just_recipes(&text);
        }
    }
    if has("Dockerfile") || has("docker-compose.yml") || has("docker-compose.yaml") || has("compose.yaml") || has("compose.yml") {
        info.kinds.push(ProjectKind::Docker);
    }
    if has("pom.xml") {
        info.kinds.push(ProjectKind::Maven);
    }
    if has("build.gradle") || has("build.gradle.kts") {
        info.kinds.push(ProjectKind::Gradle);
    }
    if has_ext(".csproj") || has_ext(".sln") || has_ext(".fsproj") {
        info.kinds.push(ProjectKind::DotNet);
    }
    if has("CMakeLists.txt") {
        info.kinds.push(ProjectKind::Cmake);
    }
    info
}

fn parse_make_targets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.starts_with(['\t', ' ', '#', '.']) {
            continue;
        }
        if let Some((target, rest)) = line.split_once(':') {
            if rest.starts_with('=') {
                continue; // `X := value`
            }
            for t in target.split_whitespace() {
                if !t.is_empty()
                    && t.chars().all(|c| c.is_ascii_alphanumeric() || "_-./".contains(c))
                    && !t.contains('%')
                    && !out.iter().any(|x| x == t)
                {
                    out.push(t.to_string());
                }
            }
        }
        if out.len() >= 40 {
            break;
        }
    }
    out
}

fn parse_just_recipes(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.starts_with([' ', '\t', '#', '[', '@']) || line.contains(":=") {
            continue;
        }
        if let Some((head, _)) = line.split_once(':')
            && let Some(name) = head.split_whitespace().next()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            && !name.is_empty()
        {
            out.push(name.to_string());
        }
    }
    out
}

/// A snapshot of the environment, rendered into agent prompts and stored with sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvSnapshot {
    pub os: String,
    pub arch: String,
    pub shell: String,
    pub cwd: PathBuf,
    pub git: Option<GitInfo>,
    pub project: ProjectInfo,
    pub tools: Vec<(String, bool)>,
}

const PROBED_TOOLS: &[&str] = &["git", "cargo", "node", "npm", "python", "python3", "uv", "go", "docker", "make", "java", "dotnet"];

impl EnvSnapshot {
    pub fn capture(cwd: &Path, shell_name: &str) -> Self {
        Self {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            shell: shell_name.to_string(),
            cwd: cwd.to_path_buf(),
            git: git_info(cwd),
            project: detect_project(cwd),
            tools: PROBED_TOOLS.iter().map(|t| (t.to_string(), crate::shell::resolve_program(t).is_some())).collect(),
        }
    }

    pub fn describe(&self) -> String {
        let mut s = format!("os: {} ({}), shell: {}\ncwd: {}\n", self.os, self.arch, self.shell, self.cwd.display());
        if let Some(g) = &self.git {
            let at = g.branch.clone().or_else(|| g.detached.clone().map(|d| format!("detached@{d}"))).unwrap_or_default();
            s.push_str(&format!("git: repo at {} on {}\n", g.root.display(), at));
        } else {
            s.push_str("git: not a repository\n");
        }
        let p = &self.project;
        if !p.kinds.is_empty() {
            let kinds: Vec<&str> = p.kinds.iter().map(|k| k.name()).collect();
            s.push_str(&format!("project: {}", kinds.join(", ")));
            if let Some(pm) = &p.node_pm {
                s.push_str(&format!(" (node package manager: {pm}{})", if p.has_node_modules { "" } else { ", node_modules missing" }));
            }
            s.push('\n');
            if !p.npm_scripts.is_empty() {
                s.push_str(&format!("npm scripts: {}\n", p.npm_scripts.join(", ")));
            }
            if !p.make_targets.is_empty() {
                s.push_str(&format!("make targets: {}\n", p.make_targets.join(", ")));
            }
            if !p.just_recipes.is_empty() {
                s.push_str(&format!("just recipes: {}\n", p.just_recipes.join(", ")));
            }
        }
        let have: Vec<&str> = self.tools.iter().filter(|t| t.1).map(|t| t.0.as_str()).collect();
        let missing: Vec<&str> = self.tools.iter().filter(|t| !t.1).map(|t| t.0.as_str()).collect();
        s.push_str(&format!("tools on PATH: {}\n", have.join(" ")));
        if !missing.is_empty() {
            s.push_str(&format!("not installed: {}\n", missing.join(" ")));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_targets() {
        let mk = "VAR := 1\n.PHONY: all\nall: build test\nbuild:\n\tcargo build\ntest lint: build\n%.o: %.c\n";
        assert_eq!(parse_make_targets(mk), vec!["all", "build", "test", "lint"]);
    }

    #[test]
    fn just_recipes() {
        let j = "set shell := [\"bash\"]\ndefault:\n  just --list\nbuild target='x':\n  cargo build\n";
        assert_eq!(parse_just_recipes(j), vec!["default", "build"]);
    }

    #[test]
    fn detects_this_repo() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let info = detect_project(here);
        assert!(info.kinds.contains(&ProjectKind::Rust));
    }
}
