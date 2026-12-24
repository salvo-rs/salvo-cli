//! Reads what a project looks like, through `cargo metadata` and its source files.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use semver::VersionReq;
use serde::Deserialize;

use super::Failure;

#[derive(Debug, Deserialize)]
pub struct Workspace {
    pub packages: Vec<Package>,
    pub workspace_root: PathBuf,
}

#[derive(Debug, Deserialize)]
pub struct Package {
    pub name: String,
    pub manifest_path: PathBuf,
    pub edition: String,
    dependencies: Vec<Dependency>,
    targets: Vec<Target>,
}

/// A declared dependency, with anything inherited from the workspace already filled in.
#[derive(Debug, Deserialize)]
pub struct Dependency {
    name: String,
    pub req: VersionReq,
    pub features: Vec<String>,
    pub uses_default_features: bool,
    /// Only there when a feature of the project turns it on.
    pub optional: bool,
    /// `None` for `[dependencies]`.
    pub kind: Option<String>,
    rename: Option<String>,
    target: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Target {
    kind: Vec<String>,
    src_path: PathBuf,
}

impl Workspace {
    pub fn load(directory: &Path) -> Result<Self> {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = Command::new(cargo)
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(directory)
            .output()
            .context("cannot run cargo")?;
        if !output.status.success() {
            bail!(
                "cargo cannot read this project: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    pub fn package(&self, name: &str) -> Result<&Package> {
        self.packages
            .iter()
            .find(|package| package.name == name)
            .ok_or_else(|| {
                Failure::error(
                    "UNKNOWN_CRATE",
                    format!("this workspace has no crate `{name}`"),
                )
            })
    }
}

impl Package {
    pub fn directory(&self) -> &Path {
        self.manifest_path.parent().unwrap_or(Path::new("."))
    }

    /// `src/lib.rs`, or `src/main.rs` when there is no library.
    pub fn root_file(&self) -> Result<&Path> {
        let find = |kind: &str| {
            self.targets
                .iter()
                .find(|target| target.kind.iter().any(|item| item == kind))
        };
        let target = find("lib")
            .or_else(|| find("bin"))
            .with_context(|| format!("crate `{}` has no library or binary", self.name))?;
        Ok(&target.src_path)
    }

    pub fn is_library(&self) -> bool {
        self.targets
            .iter()
            .any(|target| target.kind.iter().any(|kind| kind == "lib"))
    }

    pub fn source_directory(&self) -> Result<&Path> {
        self.root_file()?
            .parent()
            .context("the crate root has no parent directory")
    }

    /// Entries that apply on every platform under the crate's own name.
    pub fn dependencies(&self, name: &str) -> impl Iterator<Item = &Dependency> {
        self.dependencies.iter().filter(move |dependency| {
            dependency.name == name && dependency.rename.is_none() && dependency.target.is_none()
        })
    }

    pub fn dependency(&self, name: &str) -> Option<&Dependency> {
        self.dependencies(name)
            .find(|dependency| dependency.kind.is_none())
    }

    /// An existing directory for hoops, or the name Salvo itself uses.
    pub fn hoops_directory(&self) -> Result<PathBuf> {
        let source = self.source_directory()?;
        let name = ["hoops", "middleware", "middlewares"]
            .into_iter()
            .find(|name| source.join(name).is_dir())
            .unwrap_or("hoops");
        Ok(source.join(name))
    }

    pub fn has_hoops_directory(&self) -> bool {
        self.hoops_directory()
            .is_ok_and(|directory| directory.is_dir())
    }

    pub fn database(&self) -> Option<&'static str> {
        let sqlx = self.dependency("sqlx")?;
        ["postgres", "mysql", "sqlite"]
            .into_iter()
            .find(|name| sqlx.features.iter().any(|feature| feature == name))
    }

    /// The type that implements `Writer` or `Scribe` and is named like an error.
    pub fn error_type(&self) -> Result<Option<String>> {
        let source = self.source_directory()?;
        let mut found = Vec::new();
        find_error_types(source, "crate", &mut found)?;
        let preferred = found.iter().position(|path| path.ends_with("::AppError"));
        Ok(match (preferred, found.len()) {
            (Some(index), _) => Some(found.swap_remove(index)),
            (None, 1) => found.pop(),
            _ => None,
        })
    }
}

fn find_error_types(directory: &Path, module: &str, found: &mut Vec<String>) -> Result<()> {
    let mut entries = std::fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort();
    for path in entries {
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let nested = format!("{module}::{stem}");
        if path.is_dir() {
            if stem != "bin" {
                find_error_types(&path, &nested, found)?;
            }
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let module = if ["lib", "main", "mod"].contains(&stem) {
                module
            } else {
                &nested
            };
            // A file that does not parse is the user's work in progress, not a reason to stop.
            let Ok(file) = syn::parse_file(&std::fs::read_to_string(&path)?) else {
                continue;
            };
            found.extend(
                file.items
                    .iter()
                    .filter_map(writer_implementor)
                    .filter(|name| name.ends_with("Error"))
                    .map(|name| format!("{module}::{name}")),
            );
        }
    }
    Ok(())
}

fn writer_implementor(item: &syn::Item) -> Option<String> {
    let syn::Item::Impl(item) = item else {
        return None;
    };
    let (_, path, _) = item.trait_.as_ref()?;
    let name = &path.segments.last()?.ident;
    if name != "Writer" && name != "Scribe" {
        return None;
    }
    let syn::Type::Path(implementor) = item.self_ty.as_ref() else {
        return None;
    };
    Some(implementor.path.segments.last()?.ident.to_string())
}
