//! Command "heads": the program plus its subcommand (`git commit`, `cargo test`,
//! `docker compose`). Transitions between heads generalize far better than transitions
//! between exact command lines (`git add x` -> `git commit -m y`).

const SUBCOMMAND_TOOLS: &[&str] = &[
    "apt",
    "apt-get",
    "aws",
    "az",
    "brew",
    "bun",
    "cargo",
    "choco",
    "composer",
    "conda",
    "deno",
    "docker",
    "dotnet",
    "flutter",
    "gcloud",
    "gh",
    "git",
    "go",
    "gradle",
    "helm",
    "just",
    "kubectl",
    "make",
    "mvn",
    "npm",
    "npx",
    "pip",
    "pip3",
    "pipx",
    "pnpm",
    "podman",
    "poetry",
    "rustup",
    "scoop",
    "systemctl",
    "terraform",
    "uv",
    "winget",
    "wisker",
    "yarn",
];

const NO_SUBCOMMAND: &[&str] = &[
    "cat", "cd", "code", "cp", "echo", "find", "grep", "head", "less", "ls", "mkdir", "mv", "nano", "node", "open", "python", "python3",
    "rg", "rm", "rmdir", "start", "tail", "touch", "vim",
];

fn subcommand_like(w: &str) -> bool {
    !w.is_empty()
        && w.len() <= 24
        && w.as_bytes()[0].is_ascii_lowercase()
        && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b':' || b == b'_')
}

/// Head of a command line, e.g. `git commit -m "x"` -> `git commit`.
pub fn head_of(cmd: &str) -> String {
    let mut words = cmd.split_whitespace();
    let Some(first) = words.next() else { return String::new() };
    let prog = wisker_core::shell::program_stem(first);
    let second = words.next().unwrap_or("");
    let multi = SUBCOMMAND_TOOLS.contains(&prog.as_str());
    let never = NO_SUBCOMMAND.contains(&prog.as_str());
    if subcommand_like(second) && (multi || !never) && (multi || second.len() <= 12) {
        format!("{first} {second}")
    } else {
        first.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::head_of;

    #[test]
    fn heads() {
        assert_eq!(head_of("git commit -m 'x'"), "git commit");
        assert_eq!(head_of("cargo test --release"), "cargo test");
        assert_eq!(head_of("ls -la"), "ls");
        assert_eq!(head_of("cd src"), "cd");
        assert_eq!(head_of("docker compose up -d"), "docker compose");
        assert_eq!(head_of("python script.py"), "python");
        assert_eq!(head_of("kubectl get pods"), "kubectl get");
        assert_eq!(head_of("  "), "");
    }
}
