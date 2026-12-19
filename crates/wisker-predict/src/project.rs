//! Cold-start suggestions from the project in the working directory, so prediction is
//! useful on the very first command in a fresh repo.

use wisker_core::context::{ProjectInfo, ProjectKind};

pub fn suggestions(p: &ProjectInfo) -> Vec<(String, f32)> {
    let mut v: Vec<(String, f32)> = Vec::new();
    let mut add = |s: String, c: f32| {
        if !v.iter().any(|(x, _)| *x == s) {
            v.push((s, c));
        }
    };
    for kind in &p.kinds {
        match kind {
            ProjectKind::Rust => {
                for (c, w) in [
                    ("cargo build", 0.6),
                    ("cargo test", 0.6),
                    ("cargo run", 0.5),
                    ("cargo check", 0.5),
                    ("cargo clippy", 0.4),
                    ("cargo fmt", 0.3),
                ] {
                    add(c.into(), w);
                }
            }
            ProjectKind::Node => {
                let pm = p.node_pm.as_deref().unwrap_or("npm");
                if !p.has_node_modules {
                    add(format!("{pm} install"), 0.9);
                }
                for s in &p.npm_scripts {
                    let w = match s.as_str() {
                        "dev" | "test" | "build" | "start" => 0.6,
                        _ => 0.45,
                    };
                    let cmd = match (pm, s.as_str()) {
                        ("npm", "test") => "npm test".to_string(),
                        ("npm", "start") => "npm start".to_string(),
                        ("npm", _) => format!("npm run {s}"),
                        (pm, _) => format!("{pm} {s}"),
                    };
                    add(cmd, w);
                }
            }
            ProjectKind::Python => match p.python_tool.as_deref() {
                Some("uv") => {
                    add("uv sync".into(), 0.5);
                    add("uv run pytest".into(), 0.55);
                }
                Some("poetry") => {
                    add("poetry install".into(), 0.5);
                    add("poetry run pytest".into(), 0.55);
                }
                _ => {
                    if !p.has_venv {
                        add("python -m venv .venv".into(), 0.4);
                    }
                    add("pip install -r requirements.txt".into(), 0.45);
                    add("pytest".into(), 0.5);
                }
            },
            ProjectKind::Go => {
                for (c, w) in [("go build ./...", 0.6), ("go test ./...", 0.6), ("go run .", 0.45), ("go mod tidy", 0.4)] {
                    add(c.into(), w);
                }
            }
            ProjectKind::Make => {
                add("make".into(), 0.5);
                for t in p.make_targets.iter().take(12) {
                    add(format!("make {t}"), 0.45);
                }
            }
            ProjectKind::Just => {
                for r in p.just_recipes.iter().take(12) {
                    add(format!("just {r}"), 0.45);
                }
            }
            ProjectKind::Docker => {
                add("docker compose up -d".into(), 0.4);
                add("docker compose logs -f".into(), 0.3);
            }
            ProjectKind::Maven => {
                add("mvn test".into(), 0.5);
                add("mvn package".into(), 0.45);
            }
            ProjectKind::Gradle => {
                let gw = if cfg!(windows) { ".\\gradlew" } else { "./gradlew" };
                add(format!("{gw} build"), 0.5);
                add(format!("{gw} test"), 0.5);
            }
            ProjectKind::DotNet => {
                for (c, w) in [("dotnet build", 0.55), ("dotnet test", 0.55), ("dotnet run", 0.45)] {
                    add(c.into(), w);
                }
            }
            ProjectKind::Cmake => {
                add("cmake -B build".into(), 0.5);
                add("cmake --build build".into(), 0.5);
            }
        }
    }
    v
}
