use std::ffi::OsString;
use std::fmt::{self, Display};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use super::config::{original_manifest_path, original_path};
use super::registry::Module;
use super::{Failure, Outcome, env_file};

const HELP: &str = "\
Examples:
  salvo new my-api
  salvo new .                  In the current directory, with its name
  salvo new . --name my-api    With a name of its own

Creates the directory my-api with an API that runs: sign-up and login, migrations, API docs, tests, a compose
file for Postgres, and .env with a login secret of its own. It is set up for `salvo generate` and `salvo add`,
so skip `salvo init`. AGENTS.md in the project says how to work on it.

Works without a network and a Rust toolchain. Building the project needs both.

When it fails, nothing was created:
  FILE_EXISTS    There is something with that name already. For `.`, the message says what is in the way. In a
                 project that uses Salvo already, run `salvo init` instead
  INVALID_NAME   The message says why Cargo or Rust would not take the name";

#[derive(clap::Args, Debug)]
#[command(after_long_help = HELP)]
pub struct Args {
    /// Name of the project and of its new directory, or `.` for the current directory
    #[arg(value_name = "NAME")]
    directory: String,
    /// Name of the project, if it is not that of the directory
    #[arg(long)]
    name: Option<String>,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub struct Report {
    name: String,
    path: String,
    files: Vec<String>,
    next: Vec<String>,
}

/// Files that end in `.template` lose that ending and get their `{{…}}` filled in. It also keeps
/// Cargo and Git from taking them for files of this repository.
#[derive(rust_embed::RustEmbed)]
#[folder = "templates/app"]
struct Template;

/// The modules in the project come from the registry, so that there is only one version of them.
const MODULES: [(&str, &str); 2] = [
    ("jwt-auth", "src/hoops/jwt_auth.rs"),
    ("query-error", "src/query_error.rs"),
];

pub fn run(args: &Args) -> Result<Report> {
    let current = std::env::current_dir()?;
    let is_here = args.directory == ".";
    let (directory, destination) = if is_here {
        let name = current.file_name().unwrap_or_default();
        (name.to_string_lossy().into_owned(), current)
    } else {
        (args.directory.clone(), current.join(&args.directory))
    };
    let name = args.name.as_ref().unwrap_or(&directory);
    let hint = if is_here && args.name.is_none() {
        ". Choose another one with `--name`"
    } else {
        ""
    };
    let names = [name, &directory];
    for name in &names[..if is_here { 1 } else { 2 }] {
        if let Some(problem) = problem(name) {
            return Err(Failure::error(
                "INVALID_NAME",
                format!("`{name}` cannot be the name of a project: {problem}{hint}"),
            ));
        }
    }

    let files = files(name)?;
    let render = |directory: &Path| {
        for (path, text) in &files {
            write(&directory.join(path), text)?;
        }
        Ok(())
    };
    if is_here {
        publish_into(&destination, render)?;
    } else {
        publish(&destination, render)?;
    }
    // The project is fine without.
    let _ = init_repository(&destination);

    Ok(Report {
        name: name.to_owned(),
        path: destination.display().to_string(),
        files: files.into_iter().map(|(path, _)| path).collect(),
        next: [
            (!is_here).then(|| format!("Run `cd {directory}`.")),
            Some("Start Postgres with `docker compose up -d --wait`, or set DATABASE_URL in .env to a database of yours."
                .into()),
            Some("Run `cargo run`, and open http://127.0.0.1:8008/docs.".into()),
            Some("To add endpoints, write SQL in queries/ and run `salvo generate`. AGENTS.md has the steps.".into()),
        ]
        .into_iter()
        .flatten()
        .collect(),
    })
}

/// Why Cargo or rustc would not take the name, now or on another system.
fn problem(name: &str) -> Option<&'static str> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        Some("it has to start with a letter")
    } else if !name.chars().all(is_word) {
        Some("use only letters, digits, `-` and `_`")
    } else if name == "_" || syn::parse_str::<syn::Ident>(&name.replace('-', "_")).is_err() {
        Some("Rust uses this word itself")
    } else if ["test", "core", "std", "alloc", "proc_macro", "proc-macro"].contains(&name) {
        Some("Rust has a crate with this name")
    } else if ["deps", "examples", "build", "incremental"].contains(&name) {
        Some("Cargo has a directory with this name")
    } else if is_reserved_on_windows(name) {
        Some("Windows does not allow a file with this name")
    } else {
        None
    }
}

fn is_reserved_on_windows(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let numbered = |prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.len() == 1 && ("1"..="9").contains(&rest))
    };
    ["con", "prn", "aux", "nul"].contains(&name.as_str()) || numbered("com") || numbered("lpt")
}

/// Every file of the project, with its path.
fn files(name: &str) -> Result<Vec<(String, String)>> {
    let mut database = name.replace('-', "_").to_ascii_lowercase();
    // The longest name that Postgres takes.
    database.truncate(63);
    let mut files = Vec::new();
    for path in Template::iter() {
        let file = Template::get(&path).context("a template file is missing")?;
        let text = String::from_utf8(file.data.into_owned())
            .with_context(|| format!("{path} is not text"))?;
        files.push(match path.strip_suffix(".template") {
            Some(path) => {
                let text = text
                    .replace("{{name}}", name)
                    .replace("{{database}}", &database);
                (path.to_owned(), text)
            }
            None => (path.into_owned(), text),
        });
    }

    let example = files.iter().find(|(path, _)| path == ".env.example");
    let (_, example) = example.context("the template has no .env.example")?;
    let secret = format!("JWT_SECRET={}\n", env_file::random_hex()?);
    files.push((".env".into(), example.replace("JWT_SECRET=\n", &secret)));

    for (module, path) in MODULES {
        let Module {
            manifest_source,
            source,
            ..
        } = Module::load(module, None)?;
        let root = Path::new("");
        files.push((path.to_owned(), source.clone()));
        files.push((shown(&original_path(root, module)), source));
        files.push((
            shown(&original_manifest_path(root, module)),
            manifest_source,
        ));
    }
    files.sort();
    Ok(files)
}

fn shown(path: &Path) -> String {
    super::init::slashes(path)
}

fn write(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    // It has a secret.
    #[cfg(unix)]
    if path.ends_with(".env") {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .with_context(|| format!("cannot write {}", path.display()))
}

/// Like `cargo new`: a project inside a repository belongs to that one.
fn init_repository(directory: &Path) -> Result<()> {
    if directory.join(".git").exists() {
        return Ok(());
    }
    let parent = directory.parent().unwrap_or(directory);
    let belongs_to_another = git2::Repository::discover(parent)
        .is_ok_and(|repository| !repository.is_path_ignored(directory).unwrap_or(false));
    if !belongs_to_another {
        git2::Repository::init(directory)?;
    }
    Ok(())
}

// Keep the staging directory on the destination filesystem. If rendering or
// publication fails, TempDir removes only files written by this invocation.
fn publish(destination: &Path, render: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = tempfile::Builder::new()
        .prefix(".salvo-")
        .tempdir_in(parent)?;
    render(staging.path())?;
    rename_new(staging.path(), destination).map_err(|error| {
        if error.kind() == ErrorKind::AlreadyExists {
            let shown = destination.display();
            return Failure::error("FILE_EXISTS", format!("{shown} already exists"));
        }
        anyhow::Error::new(error).context(format!("cannot create {}", destination.display()))
    })?;
    // The directory moved. Do not let cleanup act on a reused staging name.
    let _ = staging.keep();
    Ok(())
}

/// The same for a directory that is there already. All of the project appears in it, or nothing.
fn publish_into(directory: &Path, render: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let staging = tempfile::Builder::new()
        .prefix(".salvo-")
        .tempdir_in(directory)?;
    render(staging.path())?;
    let mut names: Vec<_> = fs::read_dir(staging.path())?
        .map(|entry| Ok(entry?.file_name()))
        .collect::<std::io::Result<_>>()?;
    names.sort();
    let in_the_way = |names: &[OsString]| {
        let names: Vec<_> = names.iter().map(|name| name.to_string_lossy()).collect();
        Failure::error(
            "FILE_EXISTS",
            format!(
                "{} already has {}. Move that away, or create the project in a new directory with `salvo new <name>`",
                directory.display(),
                names.join(", ")
            ),
        )
    };
    let is_there = |name: &OsString| directory.join(name).symlink_metadata().is_ok();
    let there: Vec<_> = names
        .iter()
        .filter(|name| is_there(name))
        .cloned()
        .collect();
    if !there.is_empty() {
        return Err(in_the_way(&there));
    }
    for (index, name) in names.iter().enumerate() {
        let Err(error) = rename_new(&staging.path().join(name), &directory.join(name)) else {
            continue;
        };
        for name in &names[..index] {
            let _ = rename_new(&directory.join(name), &staging.path().join(name));
        }
        if error.kind() == ErrorKind::AlreadyExists {
            return Err(in_the_way(std::slice::from_ref(name)));
        }
        return Err(anyhow::Error::new(error)
            .context(format!("cannot create {}", directory.join(name).display())));
    }
    Ok(())
}

/// Moves a file or directory, and fails if there is something in its place.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?;
    Ok(())
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple"
)))]
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    // A plain POSIX rename can replace a file, or an empty directory created by somebody else.
    // Reserve our own empty destination before replacing it in one move.
    if from.is_dir() {
        fs::create_dir(to)?;
    } else {
        fs::File::create_new(to)?;
    }
    if let Err(error) = fs::rename(from, to) {
        let _ = if from.is_dir() {
            fs::remove_dir(to)
        } else {
            fs::remove_file(to)
        };
        return Err(error);
    }
    Ok(())
}

#[cfg(windows)]
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::MoveFileW;

    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both buffers are NUL-terminated and alive for the call.
    // MoveFileW refuses an existing destination, including an empty directory.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

impl Outcome for Report {}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Created {} in {}\n\nNext:", self.name, self.path)?;
        for (index, step) in self.next.iter().enumerate() {
            write!(f, "\n  {}. {step}", index + 1)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_render_leaves_no_partial_destination_and_can_be_retried() {
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("demo");
        let result = publish(&dest, |stage| {
            fs::write(stage.join("partial"), "partial")?;
            anyhow::bail!("simulated failure")
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 0);
        publish(&dest, |stage| {
            fs::write(stage.join("complete"), "ready")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read_to_string(dest.join("complete")).unwrap(), "ready");
    }

    #[test]
    fn a_project_appears_in_a_directory_as_a_whole_or_not_at_all() {
        let directory = tempfile::tempdir().unwrap();
        let names = || {
            let entries = fs::read_dir(directory.path()).unwrap();
            let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
            let mut names: Vec<_> = names.collect();
            names.sort();
            names
        };
        fs::write(directory.path().join("mine"), "mine").unwrap();
        let render = |stage: &Path| {
            fs::create_dir(stage.join("a"))?;
            fs::write(stage.join("a/file"), "ours")?;
            fs::write(stage.join("z"), "ours")?;
            Ok(())
        };
        let result = publish_into(directory.path(), |stage| {
            render(stage)?;
            fs::create_dir(stage.join("mine"))?;
            Ok(())
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("already has mine.")
        );
        assert_eq!(names(), ["mine"]);
        let result = publish_into(directory.path(), |stage| {
            render(stage)?;
            anyhow::bail!("simulated failure")
        });
        assert!(result.is_err());
        assert_eq!(names(), ["mine"]);
        publish_into(directory.path(), render).unwrap();
        assert_eq!(names(), ["a", "mine", "z"]);
        assert_eq!(
            fs::read_to_string(directory.path().join("mine")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn publication_never_replaces_a_concurrent_destination() {
        for empty in [true, false] {
            let parent = tempfile::tempdir().unwrap();
            let dest = parent.path().join("demo");
            let result = publish(&dest, |stage| {
                fs::write(stage.join("ours"), "ours")?;
                fs::create_dir(&dest)?;
                if !empty {
                    fs::write(dest.join("theirs"), "theirs")?;
                }
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(fs::read_dir(parent.path()).unwrap().count(), 1);
            assert!(!dest.join("ours").exists());
            if !empty {
                assert_eq!(fs::read_to_string(dest.join("theirs")).unwrap(), "theirs");
            }
        }
    }
}
