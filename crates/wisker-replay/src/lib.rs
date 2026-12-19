//! wisker-replay: reproducible, shareable workflows.
//!
//! * `extract` turns any recorded session into a parameterized TOML recipe.
//! * `engine::replay` re-runs a recipe as a new versioned session, through the approval
//!   gate, optionally letting the agent adapt it when the environment differs.
//! * `engine::resume` continues an interrupted replay where it stopped.

pub mod engine;
pub mod extract;
pub mod recipe;

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

pub use engine::{Outcome, ReplayOptions, Report, plan, replay};
pub use extract::{ExtractOptions, extract};
pub use recipe::Recipe;

/// Recipes saved in the library directory, sorted by name: (name, path, description).
pub fn list(dir: &Path) -> Vec<(String, PathBuf, String)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "toml")
                && let Ok(text) = std::fs::read_to_string(&p)
                && let Ok(r) = Recipe::parse(&text)
            {
                out.push((r.recipe.name, p, r.recipe.description));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn slug(name: &str) -> String {
    let s: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c.to_ascii_lowercase() } else { '-' }).collect();
    s.trim_matches('-').to_string()
}

/// Load by library name or by file path. Returns the recipe and its source text.
pub fn load(dir: &Path, name_or_path: &str) -> Result<(Recipe, String)> {
    let p = Path::new(name_or_path);
    let path = if p.is_file() {
        p.to_path_buf()
    } else {
        let candidate = dir.join(format!("{}.toml", slug(name_or_path)));
        if candidate.is_file() {
            candidate
        } else if let Some((_, path, _)) = list(dir).into_iter().find(|(n, _, _)| n == name_or_path) {
            path
        } else {
            bail!("no recipe named {name_or_path:?} in {} (and no such file)", dir.display());
        }
    };
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok((Recipe::parse(&text).with_context(|| format!("in {}", path.display()))?, text))
}

/// Save into the library; refuses to overwrite unless `force`.
pub fn save(dir: &Path, recipe: &Recipe, force: bool) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let s = slug(&recipe.recipe.name);
    if s.is_empty() {
        bail!("recipe name {:?} has no usable characters", recipe.recipe.name);
    }
    let path = dir.join(format!("{s}.toml"));
    if path.exists() && !force {
        bail!("{} already exists (use --force to overwrite)", path.display());
    }
    std::fs::write(&path, recipe.to_toml()?)?;
    Ok(path)
}
