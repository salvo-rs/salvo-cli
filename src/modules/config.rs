//! `salvo.toml`: where modules go and which ones are installed.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;
use toml_edit::{DocumentMut, Item, Table, value};

use super::Failure;
use super::generate::Limits;
use super::plan::Plan;

pub const FILE: &str = "salvo.toml";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Package that modules are added to.
    #[serde(rename = "crate")]
    pub package: String,
    /// Directory for hoops, relative to that package.
    pub hoops: String,
    /// The error type handlers return, e.g. `crate::error::AppError`.
    pub error: Option<String>,
    /// The sqlx database: `postgres`, `mysql` or `sqlite`.
    pub database: Option<String>,
    #[serde(default)]
    pub generate: Generate,
    #[serde(default)]
    pub modules: BTreeMap<String, Installed>,
}

/// Settings for `salvo generate`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Generate {
    /// Directory with the query files, relative to `salvo.toml`.
    pub queries: String,
    /// Directory for the generated code, relative to the crate.
    pub output: String,
    /// Function that returns the id of the user who is logged in: `fn(&Depot) -> Option<T>`.
    pub login: Option<String>,
    /// Columns that never leave the server, as `column` or `table.column`.
    pub private: Vec<String>,
    /// Where parameters come from in every query, like `params` of a single one.
    pub params: BTreeMap<String, String>,
    /// What may be in the body of every request, like `check` of a single query.
    pub check: BTreeMap<String, Limits>,
}

impl Default for Generate {
    fn default() -> Self {
        Self {
            queries: "queries".into(),
            output: "src/queries".into(),
            login: None,
            private: Vec::new(),
            params: BTreeMap::new(),
            check: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Installed {
    /// Relative to `salvo.toml`.
    pub path: String,
    /// Registry directory, when the module did not come from this CLI.
    pub from: Option<String>,
}

impl Config {
    /// Finds `salvo.toml` in the current directory or above. Returns its directory too.
    pub fn find() -> Result<(PathBuf, Self)> {
        let start = std::env::current_dir()?;
        let Some(root) = start.ancestors().find(|dir| dir.join(FILE).is_file()) else {
            return Err(Failure::error(
                "NOT_INITIALIZED",
                "no salvo.toml here or in a parent directory, run `salvo init` first",
            ));
        };
        let text = std::fs::read_to_string(root.join(FILE))?;
        let config = toml_edit::de::from_str(&text)
            .with_context(|| format!("cannot read {}", root.join(FILE).display()))?;
        Ok((root.to_owned(), config))
    }
}

impl Config {
    /// The named module, or all of them.
    pub fn selected<'a>(
        &'a self,
        name: Option<&'a str>,
    ) -> Result<impl Iterator<Item = (&'a String, &'a Installed)>> {
        if let Some(name) = name
            && !self.modules.contains_key(name)
        {
            return Err(Failure::error(
                "NOT_INSTALLED",
                format!("`{name}` is not installed, add it with `salvo add {name}`"),
            ));
        }
        Ok(self
            .modules
            .iter()
            .filter(move |(installed, _)| name.is_none_or(|name| name == *installed)))
    }
}

/// Records an installed module, leaving the rest of the file as the user wrote it.
pub fn record(plan: &mut Plan, root: &Path, name: &str, installed: &Installed) -> Result<()> {
    let path = root.join(FILE);
    let mut document: DocumentMut = plan.read(&path)?.unwrap_or_default().parse()?;
    let modules = document.entry("modules").or_insert_with(|| {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    });
    let mut entry = Table::new();
    entry["path"] = value(&installed.path);
    if let Some(from) = &installed.from {
        entry["from"] = value(from);
    }
    modules
        .as_table_mut()
        .context("`modules` in salvo.toml must be a table")?
        .insert(name, Item::Table(entry));
    plan.write(path, document.to_string())
}

/// The module exactly as it was installed. `salvo diff` compares against it.
pub fn original_path(root: &Path, name: &str) -> PathBuf {
    root.join(".salvo").join(format!("{name}.rs"))
}

/// The module's `module.toml` as it was installed.
pub fn original_manifest_path(root: &Path, name: &str) -> PathBuf {
    root.join(".salvo").join(format!("{name}.toml"))
}
