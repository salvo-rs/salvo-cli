use std::fmt::{self, Display};

use anyhow::Result;
use serde::Serialize;

use super::config::FILE;
use super::detect::{Package, Workspace};
use super::{Failure, Outcome};

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Crate to add modules to. Needed only when several crates use Salvo
    #[arg(long = "crate", value_name = "NAME")]
    package: Option<String>,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub struct Report {
    file: &'static str,
    #[serde(rename = "crate")]
    package: String,
    hoops: String,
    error: Option<String>,
    database: Option<&'static str>,
}

pub fn run(args: &Args) -> Result<Report> {
    let workspace = Workspace::load(&std::env::current_dir()?)?;
    let file = workspace.workspace_root.join(FILE);
    if file.exists() {
        return Err(Failure::error(
            "ALREADY_INITIALIZED",
            format!(
                "{} already exists, edit it to change a setting",
                file.display()
            ),
        ));
    }
    let package = match &args.package {
        Some(name) => workspace.package(name)?,
        None => choose(&workspace)?,
    };
    if package.dependency("salvo").is_none() {
        return Err(Failure::error(
            "NOT_A_SALVO_PROJECT",
            format!("crate `{}` does not depend on salvo", package.name),
        ));
    }

    let hoops = package.hoops_directory()?;
    let report = Report {
        file: FILE,
        package: package.name.clone(),
        hoops: slashes(hoops.strip_prefix(package.directory())?),
        error: package.error_type()?,
        database: package.database(),
    };
    std::fs::write(file, report.to_toml())?;
    Ok(report)
}

/// The only crate that uses Salvo, or among several the only one that already has hoops.
fn choose(workspace: &Workspace) -> Result<&Package> {
    let candidates: Vec<_> = workspace
        .packages
        .iter()
        .filter(|package| package.dependency("salvo").is_some())
        .collect();
    let with_hoops: Vec<_> = candidates
        .iter()
        .copied()
        .filter(|package| package.has_hoops_directory())
        .collect();
    match (candidates.as_slice(), with_hoops.as_slice()) {
        ([], _) => Err(Failure::error(
            "NOT_A_SALVO_PROJECT",
            "no crate here depends on salvo",
        )),
        ([only], _) | (_, [only]) => Ok(only),
        _ => {
            let names: Vec<_> = candidates
                .iter()
                .map(|package| package.name.as_str())
                .collect();
            Err(Failure::error(
                "AMBIGUOUS_CRATE",
                format!(
                    "several crates use salvo, pick one with --crate: {}",
                    names.join(", ")
                ),
            ))
        }
    }
}

pub fn slashes(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

impl Report {
    fn to_toml(&self) -> String {
        let mut document = toml_edit::DocumentMut::new();
        document["crate"] = toml_edit::value(&self.package);
        document["hoops"] = toml_edit::value(&self.hoops);
        if let Some(error) = &self.error {
            document["error"] = toml_edit::value(error);
        }
        if let Some(database) = self.database {
            document["database"] = toml_edit::value(database);
        }
        format!("# Settings for the `salvo` CLI. Commit this file and `.salvo/`.\n{document}")
    }
}

impl Outcome for Report {}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Wrote {}", self.file)?;
        writeln!(f, "  crate     {}", self.package)?;
        writeln!(f, "  hoops     {}", self.hoops)?;
        writeln!(
            f,
            "  error     {}",
            self.error.as_deref().unwrap_or("not found")
        )?;
        write!(
            f,
            "  database  {}",
            self.database.unwrap_or("no sqlx found")
        )
    }
}
