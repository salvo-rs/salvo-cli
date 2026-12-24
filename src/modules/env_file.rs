//! Adds variables to `.env.example`, and to `.env` when Git ignores it.

use std::fmt::Write;
use std::path::Path;

use anyhow::Result;

use super::plan::Plan;
use super::registry::EnvVar;

/// Returns `true` when nothing is left to do: the variable is optional, already in `.env`, or was
/// generated.
pub fn add(plan: &mut Plan, root: &Path, variable: &EnvVar) -> Result<bool> {
    let example = root.join(".env.example");
    let text = plan.read(&example)?.unwrap_or_default();
    if !has(&text, &variable.name) {
        plan.write(example, append(text, variable, ""))?;
    }
    if variable.optional {
        return Ok(true);
    }

    let env = root.join(".env");
    let Some(text) = plan.read(&env)? else {
        return Ok(false);
    };
    if has(&text, &variable.name) {
        return Ok(true);
    }
    if !variable.generate || !is_private(root) {
        return Ok(false);
    }
    let text = append(text, variable, &random_hex()?);
    plan.write(env, text)?;
    Ok(true)
}

fn has(text: &str, name: &str) -> bool {
    get(text, name).is_some()
}

/// The value as written, without surrounding quotes.
pub fn get<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let line = line.trim_start();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, value) = line.split_once('=')?;
        let value = value.trim();
        let unquoted = ['"', '\'']
            .into_iter()
            .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote));
        (key.trim() == name).then_some(unquoted.unwrap_or(value))
    })
}

fn append(mut text: String, variable: &EnvVar, value: &str) -> String {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(&format!("# {}\n{}={value}\n", variable.help, variable.name));
    text
}

/// Whether a secret in `.env` stays out of Git.
fn is_private(root: &Path) -> bool {
    let Ok(repository) = git2::Repository::discover(root) else {
        return true;
    };
    let file = root.join(".env");
    let tracked = repository.workdir().is_none_or(|directory| {
        let (Ok(directory), Ok(file)) = (directory.canonicalize(), file.canonicalize()) else {
            return true;
        };
        let Ok(relative) = file.strip_prefix(directory) else {
            return true;
        };
        repository
            .index()
            .map_or(true, |index| index.get_path(relative, 0).is_some())
    });
    !tracked && repository.is_path_ignored(&file).unwrap_or(false)
}

fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    }))
}
