use std::fmt::{self, Display};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use super::config::{Config, Installed, original_manifest_path, original_path, record};
use super::detect::{Package, Workspace};
use super::init::slashes;
use super::plan::Plan;
use super::registry::{EnvVar, Kind, Manifest, Module};
use super::{Failure, Outcome, declare, dependencies, env_file};

const HELP: &str = "\
Examples:
  salvo list                       # which modules there are
  salvo add jwt-auth --dry-run     # every file that would change
  salvo add jwt-auth               # adds it and prints the steps that are left to you

Adds the source, the crates and features it needs, `mod` declarations, and environment variables to
.env.example. If there is a .env that Git ignores, a new secret goes there, and otherwise the steps at the
end say what to set. The source is yours to edit from then on. How to use it is explained at the top of the file.

When it fails, nothing was changed:
  FILE_EXISTS           The project has a file with that name. Add the module with --as <other_name>
  UNSUPPORTED_VERSION   The message names the crates and versions it needs. Upgrade those first
  INLINE_MODULE         The code of `mod hoops` is in the crate root. Move it to a file of its own
  UNKNOWN_MODULE        The message lists the modules there are";

#[derive(clap::Args, Debug)]
#[command(after_long_help = HELP)]
pub struct Args {
    /// Module to add, e.g. `jwt-auth`
    name: String,
    /// Install under another Rust module name, e.g. when the file already exists
    #[arg(long = "as", value_name = "RUST_NAME")]
    rename: Option<String>,
    /// Take the module from this directory instead of the built-in registry
    #[arg(long, value_name = "DIR")]
    from: Option<PathBuf>,
    /// Report what would change without writing anything
    #[arg(long)]
    dry_run: bool,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub struct Report {
    name: String,
    status: Status,
    /// Where the source is, relative to `salvo.toml`.
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    module: Option<String>,
    files: Vec<FileChange>,
    dependencies: Vec<String>,
    next: Vec<String>,
}

#[derive(Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Added,
    DryRun,
    AlreadyInstalled,
}

#[derive(Serialize)]
pub struct FileChange {
    pub path: String,
    pub action: &'static str,
}

pub fn run(args: &Args) -> Result<Report> {
    let (root, config) = Config::find()?;
    if let Some(installed) = config.modules.get(&args.name) {
        return Ok(Report {
            name: args.name.clone(),
            status: Status::AlreadyInstalled,
            path: installed.path.clone(),
            module: None,
            files: Vec::new(),
            dependencies: Vec::new(),
            next: vec![format!(
                "See what changed since with `salvo diff {}`.",
                args.name
            )],
        });
    }

    let workspace = Workspace::load(&root)?;
    let mut plan = Plan::default();
    let installation = install(
        &mut plan,
        &root,
        &config,
        &workspace,
        &args.name,
        args.rename.as_deref(),
        args.from.as_deref(),
    )?;
    if !args.dry_run {
        plan.apply()?;
    }
    Ok(Report {
        name: args.name.clone(),
        status: if args.dry_run {
            Status::DryRun
        } else {
            Status::Added
        },
        path: installation.path,
        module: Some(installation.module),
        files: file_changes(&plan, &root),
        dependencies: installation.dependencies,
        next: installation.next,
    })
}

pub struct Installation {
    /// Relative to `salvo.toml`.
    pub path: String,
    /// E.g. `crate::hoops::jwt_auth`.
    pub module: String,
    pub dependencies: Vec<String>,
    pub next: Vec<String>,
}

/// Plans everything that adding a module involves.
pub fn install(
    plan: &mut Plan,
    root: &Path,
    config: &Config,
    workspace: &Workspace,
    name: &str,
    rename: Option<&str>,
    from: Option<&Path>,
) -> Result<Installation> {
    let Module {
        manifest,
        manifest_source,
        source,
    } = Module::load(name, from)?;
    let package = workspace.package(&config.package)?;
    let rust_name = rename.unwrap_or(&manifest.module);
    // The file for `mod r#type;` is `type.rs`, which is more trouble than another name.
    if rust_name.starts_with("r#") || syn::parse_str::<syn::Ident>(rust_name).is_err() {
        return Err(Failure::error(
            "INVALID_NAME",
            format!("`{rust_name}` is not a valid Rust module name"),
        ));
    }
    let directory = match manifest.kind {
        Kind::Hoop => package.directory().join(&config.hoops),
        Kind::Library => package.source_directory()?.to_owned(),
    };
    let target = directory.join(format!("{rust_name}.rs"));
    if target.exists() || directory.join(rust_name).exists() {
        return Err(Failure::error(
            "FILE_EXISTS",
            format!(
                "{} already exists and was not added by salvo. Nothing was changed. \
                 Pick another name with `salvo add {name} --as <rust_name>`",
                relative(root, &target)
            ),
        ));
    }

    let requirements = require(plan, root, workspace, package, &manifest)?;
    plan.write(target.clone(), source.clone())?;
    plan.write(original_path(root, name), source)?;
    plan.write(original_manifest_path(root, name), manifest_source)?;
    declare_module(plan, package, &directory, rust_name)?;
    let path = relative(root, &target);
    record(
        plan,
        root,
        name,
        &Installed {
            path: path.clone(),
            from: from.map(|from| registry_path(root, from)).transpose()?,
        },
    )?;

    let module = rust_path(package, &directory, rust_name)?;
    let mut next = setup_steps(
        package,
        manifest.env.iter().any(|variable| !variable.optional),
        manifest.dependencies.contains_key("tracing"),
    );
    next.extend(requirements.unset.iter().map(|variable| variable.step()));
    next.extend(manifest.next.iter().filter_map(|step| {
        let step = match &config.error {
            Some(error) => step.replace("{error}", error),
            None if step.contains("{error}") => return None,
            None => step.clone(),
        };
        Some(
            step.replace("{module}", &module)
                .replace("{crate}", &package.name)
                .replace("{name}", rust_name),
        )
    }));
    Ok(Installation {
        path,
        module,
        dependencies: requirements.dependencies,
        next,
    })
}

/// What `main` has to do before the code can work, unless the project seems to do it already.
pub fn setup_steps(package: &Package, reads_env: bool, logs: bool) -> Vec<String> {
    let lacks = |name: &str| package.dependency(name).is_none();
    let mut steps = Vec::new();
    if reads_env && lacks("dotenvy") && lacks("dotenv") {
        steps.push(
            "Nothing loads `.env` by itself. For local development, run `cargo add dotenvy` and start `main` with \
             `dotenvy::dotenv().ok();`."
                .to_owned(),
        );
    }
    if logs && lacks("tracing-subscriber") {
        steps.push(
            "Errors on the server are only logged, through `tracing`. To see them, run `cargo add tracing-subscriber` \
             and call `tracing_subscriber::fmt::init();` in `main`."
                .to_owned(),
        );
    }
    steps
}

pub struct Requirements<'a> {
    /// Crates and features that were missing.
    pub dependencies: Vec<String>,
    /// Variables the user has to set.
    pub unset: Vec<&'a EnvVar>,
}

/// Plans the crates and environment variables a module needs, apart from those the project has.
pub fn require<'a>(
    plan: &mut Plan,
    root: &Path,
    workspace: &Workspace,
    package: &Package,
    manifest: &'a Manifest,
) -> Result<Requirements<'a>> {
    let tables = [
        (&manifest.dependencies, false),
        (&manifest.dev_dependencies, true),
    ];
    let all = tables.iter().flat_map(|(wanted, dev)| {
        let wanted = wanted.iter();
        wanted.map(|(name, wanted)| (name, wanted, *dev))
    });
    dependencies::check(package, all)?;
    let mut dependencies = Vec::new();
    for (wanted, dev) in tables {
        for (name, wanted) in wanted {
            dependencies.extend(dependencies::require(
                plan, workspace, package, name, wanted, dev,
            )?);
        }
    }
    let mut unset = Vec::new();
    for variable in &manifest.env {
        if !env_file::add(plan, root, variable)? {
            unset.push(variable);
        }
    }
    Ok(Requirements {
        dependencies,
        unset,
    })
}

pub fn file_changes(plan: &Plan, root: &Path) -> Vec<FileChange> {
    plan.changes()
        .map(|(path, action)| FileChange {
            path: relative(root, path),
            action,
        })
        .collect()
}

/// Declares the module in its directory, and that directory in the crate root if it is new.
pub fn declare_module(
    plan: &mut Plan,
    package: &Package,
    directory: &Path,
    name: &str,
) -> Result<()> {
    let root_file = package.root_file()?;
    let visibility = if package.is_library() { "pub " } else { "" };
    let candidates = if directory == package.source_directory()? {
        vec![root_file.to_owned()]
    } else {
        vec![directory.join("mod.rs"), directory.with_extension("rs")]
    };
    let existing = candidates.iter().find(|path| path.is_file());
    let file = existing.unwrap_or(&candidates[0]);
    let source = plan.read(file)?.unwrap_or_default();
    if declare::declares(&source, name)? {
        return Err(Failure::error(
            "FILE_EXISTS",
            format!("{} already declares `mod {name}`", file.display()),
        ));
    }
    let declaration = if file == root_file {
        format!("{visibility}mod {name};")
    } else {
        format!("pub mod {name};")
    };
    plan.write(file.clone(), declare::insert(&source, &declaration)?)?;
    if file == root_file {
        return Ok(());
    }

    // The directory only counts if the crate root says `mod hoops;`.
    let source = plan.read(root_file)?.unwrap_or_default();
    let name = directory.file_name().unwrap_or_default().to_string_lossy();
    if directory.parent() == root_file.parent() && declare::is_inline(&source, &name)? {
        return Err(Failure::error(
            "INLINE_MODULE",
            format!(
                "{} has the code of `mod {name}` inline. Nothing was changed. Move it to {} and leave `mod {name};`",
                root_file.display(),
                directory.join("mod.rs").display()
            ),
        ));
    }
    if existing.is_some() {
        return Ok(());
    }
    let parent = directory
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|_| directory.parent() == root_file.parent())
        .with_context(|| {
            format!(
                "{} does not exist and is not directly inside the crate's source directory. \
                 Create it with a mod.rs first",
                directory.display()
            )
        })?;
    if !declare::declares(&source, parent)? {
        let declaration = format!("{visibility}mod {parent};");
        plan.write(
            root_file.to_owned(),
            declare::insert(&source, &declaration)?,
        )?;
    }
    Ok(())
}

pub fn rust_path(package: &Package, directory: &Path, name: &str) -> Result<String> {
    let mut path = String::from("crate");
    let inner = directory
        .strip_prefix(package.source_directory()?)
        .with_context(|| {
            format!(
                "{} is not inside the crate's source directory, check salvo.toml",
                directory.display()
            )
        })?;
    for part in inner {
        path.push_str("::");
        path.push_str(&part.to_string_lossy());
    }
    Ok(format!("{path}::{name}"))
}

/// Relative to `salvo.toml` when the registry is inside the project, so that it works for everyone.
fn registry_path(root: &Path, from: &Path) -> Result<String> {
    let absolute = from
        .canonicalize()
        .with_context(|| format!("cannot open {}", from.display()))?;
    let root = root.canonicalize()?;
    Ok(slashes(absolute.strip_prefix(&root).unwrap_or(&absolute)))
}

pub fn relative(root: &Path, path: &Path) -> String {
    slashes(path.strip_prefix(root).unwrap_or(path))
}

impl Outcome for Report {}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headline = match self.status {
            Status::Added => "Added",
            Status::DryRun => "Would add",
            Status::AlreadyInstalled => "Already installed:",
        };
        write!(f, "{headline} {} at {}", self.name, self.path)?;
        for file in &self.files {
            write!(f, "\n  {:<6}  {}", file.action, file.path)?;
        }
        if !self.dependencies.is_empty() {
            write!(f, "\n  crates  {}", self.dependencies.join(", "))?;
        }
        write!(f, "\n\nNext:")?;
        for (index, step) in self.next.iter().enumerate() {
            write!(f, "\n  {}. {step}", index + 1)?;
        }
        Ok(())
    }
}
