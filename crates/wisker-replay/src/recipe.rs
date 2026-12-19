//! Recipes: shareable, parameterized, human-editable TOML workflows.
//!
//! ```toml
//! [recipe]
//! name = "rust-release"
//! description = "Test, tag and push a release"
//!
//! [params.version]
//! default = "0.2.0"
//! description = "Version to release"
//!
//! [[steps]]
//! run = "cargo test --workspace"
//!
//! [[steps]]
//! run = "git tag v{{version}}"
//!
//! [verify]
//! run = "git rev-parse v{{version}}"
//! ```
//!
//! `{{name}}` placeholders refer to params or built-ins (`cwd`, `home`, `os`, `shell`,
//! `date`). Anything else in braces (e.g. Go templates `{{.State}}`) is left untouched.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Recipe {
    pub recipe: Meta,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Param>,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<Verify>,
}

fn one() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "one")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
    /// Commit the recipe was extracted from (provenance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Shell the commands were written for (`powershell`, `bash`...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Param {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Step {
    pub run: String,
    /// Working directory relative to the replay directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_failure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Verify {
    pub run: String,
}

pub const BUILTINS: &[&str] = &["cwd", "home", "os", "shell", "date"];

fn is_ident(s: &str) -> bool {
    let mut c = s.chars();
    c.next().is_some_and(|f| f.is_ascii_alphabetic() || f == '_') && c.all(|x| x.is_ascii_alphanumeric() || x == '_' || x == '-')
}

/// Visit `{{ ident }}` placeholders: (start, end, name).
fn placeholders(s: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(open) = s[i..].find("{{") {
        let start = i + open;
        let Some(close) = s[start + 2..].find("}}") else { break };
        let end = start + 2 + close + 2;
        let inner = s[start + 2..end - 2].trim();
        if is_ident(inner) {
            out.push((start, end, inner.to_string()));
        }
        i = end;
    }
    out
}

impl Recipe {
    pub fn parse(text: &str) -> Result<Self> {
        let r: Recipe = toml::from_str(text).context("invalid recipe TOML")?;
        if r.recipe.name.trim().is_empty() {
            bail!("recipe has no name");
        }
        Ok(r)
    }

    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Placeholder names used anywhere in the recipe.
    pub fn referenced(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let texts = self
            .steps
            .iter()
            .flat_map(|s| std::iter::once(s.run.as_str()).chain(s.cwd.as_deref()))
            .chain(self.verify.as_ref().map(|v| v.run.as_str()));
        for t in texts {
            for (_, _, n) in placeholders(t) {
                if !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        names
    }

    /// Placeholders that are neither params nor built-ins (probably typos).
    pub fn undeclared(&self) -> Vec<String> {
        self.referenced().into_iter().filter(|n| !self.params.contains_key(n) && !BUILTINS.contains(&n.as_str())).collect()
    }

    /// Final values: explicit > default; error listing every missing param.
    pub fn resolve_params(&self, given: &[(String, String)], builtins: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>> {
        let mut vals = builtins.clone();
        let mut missing = Vec::new();
        for (name, p) in &self.params {
            match given.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.clone()).or_else(|| p.default.clone()) {
                Some(v) => {
                    vals.insert(name.clone(), v);
                }
                None => missing.push(name.clone()),
            }
        }
        for (k, _) in given {
            if !self.params.contains_key(k) && !BUILTINS.contains(&k.as_str()) {
                bail!("unknown param {k:?} (declared: {})", self.params.keys().cloned().collect::<Vec<_>>().join(", "));
            }
        }
        if !missing.is_empty() {
            bail!("missing value for param(s): {} (pass --param name=value)", missing.join(", "));
        }
        Ok(vals)
    }

    pub fn render_str(s: &str, vals: &BTreeMap<String, String>) -> String {
        let mut out = String::with_capacity(s.len());
        let mut last = 0;
        for (start, end, name) in placeholders(s) {
            if let Some(v) = vals.get(&name) {
                out.push_str(&s[last..start]);
                out.push_str(v);
                last = end;
            }
        }
        out.push_str(&s[last..]);
        out
    }

    /// A concrete copy with every known placeholder substituted and params pinned to the
    /// values used. This is what a replay session stores, so resume needs no params.
    pub fn rendered(&self, vals: &BTreeMap<String, String>) -> Recipe {
        let mut r = self.clone();
        for s in &mut r.steps {
            s.run = Self::render_str(&s.run, vals);
            s.cwd = s.cwd.as_ref().map(|c| Self::render_str(c, vals));
        }
        if let Some(v) = &mut r.verify {
            v.run = Self::render_str(&v.run, vals);
        }
        for (name, p) in &mut r.params {
            if let Some(v) = vals.get(name) {
                p.default = Some(v.clone());
            }
        }
        r
    }
}

pub fn builtins(cwd: &std::path::Path, shell: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("cwd".into(), cwd.to_string_lossy().into_owned());
    m.insert("home".into(), std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default());
    m.insert("os".into(), std::env::consts::OS.into());
    m.insert("shell".into(), shell.into());
    m.insert("date".into(), wisker_core::time::format_date(wisker_core::time::now_ms()));
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[recipe]
name = "release"
description = "tag a release"

[params.version]
default = "0.1.0"

[params.remote]

[[steps]]
run = "cargo test"

[[steps]]
run = "git tag v{{version}} && git push {{ remote }} v{{version}}"
cwd = "{{cwd}}"

[[steps]]
run = "docker inspect -f '{{.State.Running}}' web"
allow_failure = true

[verify]
run = "git rev-parse v{{version}}"
"#;

    #[test]
    fn parse_resolve_render() {
        let r = Recipe::parse(SAMPLE).unwrap();
        assert_eq!(r.steps.len(), 3);
        assert_eq!(r.referenced(), vec!["version", "remote", "cwd"]);
        assert!(r.undeclared().is_empty());
        let b = builtins(std::path::Path::new("/w"), "bash");
        assert!(r.resolve_params(&[], &b).unwrap_err().to_string().contains("remote"));
        let vals = r.resolve_params(&[("remote".into(), "origin".into()), ("version".into(), "1.2.3".into())], &b).unwrap();
        let out = r.rendered(&vals);
        assert_eq!(out.steps[1].run, "git tag v1.2.3 && git push origin v1.2.3");
        assert_eq!(out.steps[1].cwd.as_deref(), Some("/w"));
        assert_eq!(out.steps[2].run, "docker inspect -f '{{.State.Running}}' web", "non-identifier braces untouched");
        assert_eq!(out.verify.unwrap().run, "git rev-parse v1.2.3");
        assert!(r.resolve_params(&[("nope".into(), "x".into())], &b).is_err());
        // Roundtrip through TOML.
        let again = Recipe::parse(&r.to_toml().unwrap()).unwrap();
        assert_eq!(again, r);
    }
}
