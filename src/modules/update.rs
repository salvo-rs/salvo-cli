use std::fmt::{self, Display};

use anyhow::{Context, Result};
use serde::Serialize;

use super::add::{FileChange, file_changes, require};
use super::config::{Config, Installed, original_manifest_path, original_path};
use super::detect::Workspace;
use super::plan::Plan;
use super::registry::Module;
use super::{Failure, Outcome};

const HELP: &str = "\
Examples:
  salvo update --dry-run      # what would change
  salvo update jwt-auth       # one module, or all without a name

Keeps your changes. Where you and the registry changed the same lines, the file gets conflict markers as from
`git merge` and the exit code is 5. Edit those places, then run the project's tests. UNRESOLVED_CONFLICT means
that markers from last time are still there.

The built-in registry is part of salvo-cli, so new module versions come with a new salvo-cli. This command says when there
is one to install.";

#[derive(clap::Args, Debug)]
#[command(after_long_help = HELP)]
pub struct Args {
    /// Module to update. All installed modules when omitted
    name: Option<String>,
    /// Report what would change without writing anything
    #[arg(long)]
    dry_run: bool,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub struct Report {
    dry_run: bool,
    modules: Vec<ModuleUpdate>,
    files: Vec<FileChange>,
    dependencies: Vec<String>,
    next: Vec<String>,
}

#[derive(Serialize)]
struct ModuleUpdate {
    name: String,
    path: String,
    status: Status,
}

#[derive(Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    UpToDate,
    /// The file has nothing new, but the module needs other crates, features or variables now.
    Requirements,
    /// There were no local changes, so the file is now the registry's version.
    Updated,
    /// The file has both the local and the new changes.
    Merged,
    /// Both sides changed the same lines. The file has conflict markers.
    Conflict,
}

pub fn run(args: &Args) -> Result<Report> {
    let (root, config) = Config::find()?;
    let workspace = Workspace::load(&root)?;
    let package = workspace.package(&config.package)?;
    let mut plan = Plan::default();
    let mut report = Report {
        dry_run: args.dry_run,
        modules: Vec::new(),
        files: Vec::new(),
        dependencies: Vec::new(),
        next: Vec::new(),
    };

    for (name, installed) in config.selected(args.name.as_deref())? {
        let from = installed.from.as_ref().map(|from| root.join(from));
        let latest = Module::load(name, from.as_deref())?;
        let original = plan.read(&original_path(&root, name))?.unwrap_or_default();
        let mut status = update(&mut plan, &root, name, installed, &latest.source)?;
        let manifest_path = original_manifest_path(&root, name);
        let manifest = plan.read(&manifest_path)?.unwrap_or_default();
        if manifest.replace("\r\n", "\n") != latest.manifest_source.replace("\r\n", "\n") {
            plan.write(manifest_path, latest.manifest_source)?;
            if status == Status::UpToDate {
                status = Status::Requirements;
            }
        }
        // Only then, because the project may have moved on from what the module once needed.
        if status != Status::UpToDate {
            let requirements = require(&mut plan, &root, &workspace, package, &latest.manifest)?;
            report.dependencies.extend(requirements.dependencies);
            // The installed version already asked for the variables that it reads.
            let new = requirements
                .unset
                .iter()
                .filter(|variable| !original.contains(&variable.name));
            report.next.extend(new.map(|variable| variable.step()));
        }
        if status == Status::Conflict {
            report.next.push(format!(
                "Resolve the conflicts between `<<<<<<<` and `>>>>>>>` in {}. \
                 `ours` is this project, `theirs` is the registry.",
                installed.path
            ));
        }
        report.modules.push(ModuleUpdate {
            name: name.clone(),
            path: installed.path.clone(),
            status,
        });
    }

    report.files = file_changes(&plan, &root);
    if !report.files.is_empty() {
        report
            .next
            .push(format!("Run `cargo test -p {}`.", package.name));
    }
    if !args.dry_run {
        plan.apply()?;
    }
    Ok(report)
}

fn update(
    plan: &mut Plan,
    root: &std::path::Path,
    name: &str,
    installed: &Installed,
    latest: &str,
) -> Result<Status> {
    let path = root.join(&installed.path);
    let base = original_path(root, name);
    let read = |path: &std::path::Path| {
        plan.read(path)?
            .with_context(|| format!("{} is missing", path.display()))
    };
    let (current, original) = (read(&path)?, read(&base)?);
    if current.lines().any(|line| line.starts_with("<<<<<<< ")) {
        return Err(Failure::error(
            "UNRESOLVED_CONFLICT",
            format!(
                "{} still has conflict markers from an earlier update",
                installed.path
            ),
        ));
    }

    // Merge with LF everywhere, then give the file back the line endings it had.
    let crlf = current.contains("\r\n");
    let lf = |text: &str| text.replace("\r\n", "\n");
    let (current, original, latest) = (lf(&current), lf(&original), lf(latest));
    if original == latest {
        return Ok(Status::UpToDate);
    }
    let (merged, status) = if current == original {
        (latest.clone(), Status::Updated)
    } else {
        match diffy::merge(&original, &current, &latest) {
            Ok(merged) => (merged, Status::Merged),
            Err(conflicted) => (conflicted, Status::Conflict),
        }
    };
    plan.write(
        path,
        if crlf {
            merged.replace('\n', "\r\n")
        } else {
            merged
        },
    )?;
    plan.write(base, latest)?;
    Ok(status)
}

impl Outcome for Report {
    fn exit_code(&self) -> u8 {
        if self
            .modules
            .iter()
            .any(|module| module.status == Status::Conflict)
        {
            5
        } else {
            0
        }
    }
}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modules.is_empty() {
            return write!(f, "No modules installed");
        }
        if self.dry_run {
            writeln!(f, "Dry run, nothing was written")?;
        }
        for (index, module) in self.modules.iter().enumerate() {
            let status = match module.status {
                Status::UpToDate => "up to date",
                Status::Requirements => "requirements updated",
                Status::Updated => "updated",
                Status::Merged => "merged with your changes",
                Status::Conflict => "CONFLICT",
            };
            let separator = if index > 0 { "\n" } else { "" };
            write!(f, "{separator}{} ({}): {status}", module.name, module.path)?;
        }
        for file in &self.files {
            write!(f, "\n  {:<6}  {}", file.action, file.path)?;
        }
        if !self.dependencies.is_empty() {
            write!(f, "\n  crates  {}", self.dependencies.join(", "))?;
        }
        if !self.next.is_empty() {
            write!(f, "\n\nNext:")?;
        }
        for (index, step) in self.next.iter().enumerate() {
            write!(f, "\n  {}. {step}", index + 1)?;
        }
        Ok(())
    }
}
