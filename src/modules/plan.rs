//! Collects every file change in memory, so that a problem found halfway leaves the project
//! untouched.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Default)]
pub struct Plan {
    files: BTreeMap<PathBuf, Change>,
}

struct Change {
    before: Option<String>,
    /// `None` deletes the file.
    after: Option<String>,
}

impl Plan {
    /// The file as it will be once the plan is applied. `None` if it does not exist.
    pub fn read(&self, path: &Path) -> Result<Option<String>> {
        match self.files.get(path) {
            Some(change) => Ok(change.after.clone()),
            None => read_optional(path),
        }
    }

    pub fn write(&mut self, path: PathBuf, after: String) -> Result<()> {
        self.change(path, Some(after))
    }

    pub fn delete(&mut self, path: PathBuf) -> Result<()> {
        self.change(path, None)
    }

    fn change(&mut self, path: PathBuf, after: Option<String>) -> Result<()> {
        if let Some(change) = self.files.get_mut(&path) {
            change.after = after;
        } else {
            let before = read_optional(&path)?;
            self.files.insert(path, Change { before, after });
        }
        Ok(())
    }

    /// Every file that changes, with `create`, `edit` or `delete`.
    pub fn changes(&self) -> impl Iterator<Item = (&Path, &'static str)> {
        self.files
            .iter()
            .filter(|(_, change)| change.before != change.after)
            .map(|(path, change)| {
                let action = match (&change.before, &change.after) {
                    (None, _) => "create",
                    (_, None) => "delete",
                    _ => "edit",
                };
                (path.as_path(), action)
            })
    }

    /// Writes everything, or puts back what was there if a write fails.
    pub fn apply(&self) -> Result<()> {
        let mut done = Vec::new();
        for (path, _) in self.changes() {
            done.push(path);
            let result = match &self.files[path].after {
                Some(after) => write(path, after),
                None => fs::remove_file(path)
                    .with_context(|| format!("cannot delete {}", path.display())),
            };
            if let Err(error) = result {
                for path in done {
                    let _ = match &self.files[path].before {
                        Some(before) => fs::write(path, before),
                        None => fs::remove_file(path),
                    };
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, text).with_context(|| format!("cannot write {}", path.display()))
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}
