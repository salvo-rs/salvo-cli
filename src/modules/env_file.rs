//! Adds variables to `.env.example`, and to `.env` when Git ignores it.

use std::fmt::Write;
use std::path::Path;

use anyhow::Result;

use super::plan::Plan;
use super::registry::EnvVar;

/// Returns `true` when nothing is left to do: the variable is optional, has a value in `.env`, or
/// was generated.
pub fn add(plan: &mut Plan, root: &Path, variable: &EnvVar) -> Result<bool> {
    let example = root.join(".env.example");
    let text = plan.read(&example)?.unwrap_or_default();
    if !declares(&text, &variable.name) {
        plan.write(example, append(text, variable, ""))?;
    }
    if variable.optional {
        return Ok(true);
    }

    let env = root.join(".env");
    let Some(text) = plan.read(&env)? else {
        return Ok(false);
    };
    if declares(&text, &variable.name) {
        // Copied from `.env.example`, but not filled in.
        return Ok(get(&text, &variable.name).is_none_or(|value| !value.is_empty()));
    }
    if !variable.generate || !is_private(root) {
        return Ok(false);
    }
    let text = append(text, variable, &random_hex()?);
    plan.write(env, text)?;
    Ok(true)
}

/// Also when the value is a placeholder that is not valid, like `<your key>`.
fn declares(text: &str, name: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        let line = line.strip_prefix("export ").unwrap_or(line);
        line.split_once('=')
            .is_some_and(|(key, _)| key.trim() == name)
    })
}

/// The value as the project will see it, without quotes and comments.
pub fn get(text: &str, name: &str) -> Option<String> {
    dotenvy::from_read_iter(text.as_bytes())
        .flatten()
        .find_map(|(key, value)| (key == name).then_some(value))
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

/// Whether a secret in `.env` stays out of Git. Without a repository nobody knows yet.
fn is_private(root: &Path) -> bool {
    let Ok(repository) = git2::Repository::discover(root) else {
        return false;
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

/// 256 bits.
pub fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_values_like_the_project_does() {
        let text = "# A=comment\nA=\"x # y\" # local\nexport B='q'\nC=\nD=1 # one\nE=<your key>\nA=second\n";
        let value = |name| get(text, name);
        assert_eq!(value("A").as_deref(), Some("x # y"));
        assert_eq!(value("B").as_deref(), Some("q"));
        assert_eq!(value("C").as_deref(), Some(""));
        assert_eq!(value("D").as_deref(), Some("1"));
        assert_eq!(value("E"), None);
        assert!(declares(text, "E") && !declares(text, "F") && !declares("#G=1", "G"));
    }
}
