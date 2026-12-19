//! Turn any recorded workflow (agent, manual or replay) into a reusable recipe: keep the
//! commands that succeeded, drop dead ends and read-only exploration, preserve the
//! verification, and lift user-chosen values into parameters.

use anyhow::{Result, bail};
use std::path::Path;

use wisker_exec::{Risk, assess};
use wisker_store::{Event, ObjectId, Store};

use crate::recipe::{Meta, Param, Recipe, Step, Verify};

#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    pub name: String,
    pub description: Option<String>,
    /// (param name, literal value to replace with `{{name}}`).
    pub params: Vec<(String, String)>,
    /// Keep read-only commands (ls, git status...).
    pub keep_readonly: bool,
}

fn relative(base: &str, dir: &str) -> Option<String> {
    let rel = Path::new(dir).strip_prefix(Path::new(base)).ok()?;
    let s = rel.to_string_lossy().replace('\\', "/");
    Some(if s.is_empty() { ".".into() } else { s })
}

pub fn extract(store: &mut Store, tip: ObjectId, opts: &ExtractOptions) -> Result<Recipe> {
    let chain = store.session_chain(tip)?;
    let Some(Event::SessionStart { goal, cwd: start_cwd, os, shell, verify: goal_verify, .. }) = chain.first().map(|e| e.event.clone()) else {
        bail!("{} is not inside a recorded workflow", tip.short());
    };
    let mut steps: Vec<Step> = Vec::new();
    let mut verify: Option<String> = goal_verify;
    for e in &chain {
        match &e.event {
            Event::Command { command, cwd, exit_code: Some(0), interrupted: false, timed_out: false, .. } => {
                if wisker_agent::state::parse_cd(command).is_some() {
                    continue; // directory changes are carried by each step's cwd
                }
                if !opts.keep_readonly && assess(command).risk == Risk::ReadOnly {
                    continue;
                }
                let step_cwd = if cwd == &start_cwd {
                    None
                } else {
                    Some(relative(&start_cwd, cwd).unwrap_or_else(|| cwd.clone()))
                };
                if steps.last().is_some_and(|s| s.run == *command && s.cwd == step_cwd) {
                    continue;
                }
                steps.push(Step { run: command.clone(), cwd: step_cwd, allow_failure: false, timeout_secs: None, note: None });
            }
            Event::Verification { command, passed: true, .. } => verify = Some(command.clone()),
            _ => {}
        }
    }
    if steps.is_empty() && verify.is_none() {
        bail!("the workflow has no successful state-changing commands to turn into a recipe");
    }
    // A verification that is also the last step need not run twice.
    if let (Some(v), Some(last)) = (&verify, steps.last())
        && last.run == *v
        && last.cwd.is_none()
    {
        steps.pop();
    }
    let mut recipe = Recipe {
        recipe: Meta {
            name: opts.name.clone(),
            description: opts.description.clone().unwrap_or(goal),
            version: 1,
            created: Some(wisker_core::time::format_date(wisker_core::time::now_ms())),
            source: Some(tip.short()),
            shell: Some(shell),
            os: Some(os),
        },
        params: Default::default(),
        steps,
        verify: verify.map(|run| Verify { run }),
    };
    // Parameterize: longest values first so overlapping literals behave.
    let mut params = opts.params.clone();
    params.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    let start_cwd_fwd = start_cwd.replace('\\', "/");
    let subst = |s: &str| -> String {
        let mut out = s.replace(&start_cwd, "{{cwd}}");
        if start_cwd_fwd != start_cwd {
            out = out.replace(&start_cwd_fwd, "{{cwd}}");
        }
        for (name, value) in &params {
            if !value.is_empty() {
                out = out.replace(value.as_str(), &format!("{{{{{name}}}}}"));
            }
        }
        out
    };
    for s in &mut recipe.steps {
        s.run = subst(&s.run);
        s.cwd = s.cwd.as_ref().map(|c| subst(c));
    }
    if let Some(v) = &mut recipe.verify {
        v.run = subst(&v.run);
    }
    for (name, value) in &opts.params {
        recipe.params.insert(name.clone(), Param { default: Some(value.clone()), description: None });
    }
    Ok(recipe)
}
