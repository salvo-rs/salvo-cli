//! Where modules come from: the ones built into this CLI, or a directory with the same layout.
//!
//! A module is `<name>/module.toml` plus `<name>/module.rs`.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use semver::VersionReq;
use serde::Deserialize;

use super::Failure;

#[derive(rust_embed::RustEmbed)]
#[folder = "registry"]
struct Builtin;

pub struct Module {
    pub manifest: Manifest,
    pub source: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Manifest {
    pub kind: Kind,
    /// Rust module name, unless the user picks another with `--as`.
    pub module: String,
    #[serde(default)]
    pub dependencies: BTreeMap<String, Dependency>,
    #[serde(default)]
    pub dev_dependencies: BTreeMap<String, Dependency>,
    #[serde(default)]
    pub env: Vec<EnvVar>,
    /// What is left for the user. `{module}`, `{error}`, `{crate}` and `{name}` are filled in, and
    /// a step that mentions `{error}` is dropped when the project has no error type.
    #[serde(default)]
    pub next: Vec<String>,
}

/// Decides which directory the module goes into.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    /// The `hoops` directory from `salvo.toml`.
    Hoop,
    /// Next to the crate root.
    Library,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    /// Added when the project does not have the crate yet.
    pub version: String,
    /// Versions the source compiles with, when the project already has the crate.
    pub supports: VersionReq,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvVar {
    pub name: String,
    pub help: String,
    /// Write a random value to `.env`.
    #[serde(default)]
    pub generate: bool,
    /// The module works without it, so it only appears in `.env.example`.
    #[serde(default)]
    pub optional: bool,
}

impl EnvVar {
    pub fn step(&self) -> String {
        format!("Set {}. {}", self.name, self.help)
    }
}

impl Module {
    pub fn load(name: &str, from: Option<&Path>) -> Result<Self> {
        let read = |file: &str| match from {
            Some(directory) => std::fs::read_to_string(directory.join(name).join(file)).ok(),
            None => Builtin::get(&format!("{name}/{file}"))
                .and_then(|file| String::from_utf8(file.data.into_owned()).ok()),
        };
        // The name becomes part of a path.
        let is_name = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        let (true, Some(manifest), Some(source)) =
            (is_name, read("module.toml"), read("module.rs"))
        else {
            return Err(unknown(name, from));
        };
        Ok(Self {
            manifest: toml_edit::de::from_str(&manifest)
                .with_context(|| format!("{name}/module.toml is invalid"))?,
            source,
        })
    }
}

fn unknown(name: &str, from: Option<&Path>) -> anyhow::Error {
    let message = match from {
        Some(directory) => format!(
            "no module `{name}` in {}: expected {name}/module.toml and {name}/module.rs",
            directory.display()
        ),
        None => {
            let names: Vec<_> = Builtin::iter()
                .filter_map(|path| path.strip_suffix("/module.toml").map(str::to_owned))
                .collect();
            format!("no module `{name}`, available: {}", names.join(", "))
        }
    };
    Failure::error("UNKNOWN_MODULE", message)
}
