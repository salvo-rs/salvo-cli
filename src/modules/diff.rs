use std::fmt::{self, Display};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use super::Failure;
use super::config::{Config, original_path};
use super::registry::Module;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Module to compare. All installed modules when omitted
    name: Option<String>,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub struct Report {
    modules: Vec<ModuleDiff>,
}

#[derive(Serialize)]
struct ModuleDiff {
    name: String,
    path: String,
    /// What this project changed since it was installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    local: Option<String>,
    /// What the registry changed since it was installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    upstream: Option<String>,
}

pub fn run(args: &Args) -> Result<Report> {
    let (root, config) = Config::find()?;
    if let Some(name) = &args.name
        && !config.modules.contains_key(name)
    {
        return Err(Failure::error(
            "NOT_INSTALLED",
            format!("`{name}` is not installed, add it with `salvo add {name}`"),
        ));
    }
    let modules = config
        .modules
        .iter()
        .filter(|(name, _)| args.name.as_ref().is_none_or(|wanted| wanted == *name))
        .map(|(name, installed)| {
            let original = read(&original_path(&root, name))?;
            let current = read(&root.join(&installed.path))?;
            let from = installed.from.as_ref().map(|from| root.join(from));
            let latest = Module::load(name, from.as_deref())?.source;
            Ok(ModuleDiff {
                name: name.clone(),
                path: installed.path.clone(),
                local: patch(&original, &current),
                upstream: patch(&original, &latest),
            })
        })
        .collect::<Result<_>>()?;
    Ok(Report { modules })
}

fn read(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))
}

fn patch(before: &str, after: &str) -> Option<String> {
    // A checkout with CRLF line endings is not a change.
    let (before, after) = (before.replace("\r\n", "\n"), after.replace("\r\n", "\n"));
    (before != after).then(|| diffy::create_patch(&before, &after).to_string())
}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modules.is_empty() {
            return write!(f, "No modules installed");
        }
        for (index, module) in self.modules.iter().enumerate() {
            if index > 0 {
                writeln!(f)?;
            }
            write!(f, "{} ({})", module.name, module.path)?;
            match &module.local {
                Some(patch) => write!(f, "\n\nChanged in this project:\n{}", patch.trim_end())?,
                None => write!(f, "\n  no changes in this project")?,
            }
            match &module.upstream {
                Some(patch) => write!(f, "\n\nNew in the registry:\n{}", patch.trim_end())?,
                None => write!(f, "\n  nothing new in the registry")?,
            }
        }
        Ok(())
    }
}
