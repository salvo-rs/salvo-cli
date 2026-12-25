//! The commands: `salvo new` for a whole project, `init`, `add`, `diff` and `update` for modules
//! whose source lives in the user's project, and `generate` for code that comes from SQL.
//!
//! Every command prints one result to stdout, as text or with `--json` as a single JSON document.

use std::fmt::Display;
use std::process::{Command, ExitCode};

use serde::Serialize;
use serde_json::json;

use self::release::LookUp;

pub mod add;
mod config;
mod declare;
mod dependencies;
mod detect;
pub mod diff;
mod env_file;
pub mod generate;
pub mod init;
pub mod list;
pub mod new;
mod plan;
mod registry;
pub mod release;
pub mod update;

/// An expected failure with a stable code that scripts and agents can branch on.
#[derive(Debug)]
pub struct Failure {
    exit: u8,
    code: &'static str,
    message: String,
}

impl Failure {
    fn error(code: &'static str, message: impl Into<String>) -> anyhow::Error {
        let exit = match code {
            "NOT_INITIALIZED" => 3,
            "FILE_EXISTS" => 4,
            _ => 1,
        };
        let message = message.into();
        Self {
            exit,
            code,
            message,
        }
        .into()
    }
}

impl Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// Shown below the list of commands. Each command explains the rest in its own `--help`.
pub const OVERVIEW: &str = "\
A new project:
  salvo new <name>      Creates an API with Salvo 2.0, sqlx and Postgres: logins, migrations, API docs, tests.
                        `salvo new .` does it in the current directory

In that project, or in any other with Salvo 2.0:
  salvo init            Once, unless `salvo new` made the project. Finds out how it is laid out
  salvo list            Which modules there are, e.g. logins, rate limits, file storage
  salvo add <module>    Copies a module's source into the project and wires it up
  salvo generate        Turns SQL into an API: structs, queries, handlers, routes and API docs. With --table
                        it starts with list, get, create, update and delete for a table, with --examples it
                        prints queries to copy: pages, joins, nested lists, many rows at once
  salvo diff, update    Shows and merges what changed in the registry since a module was added

`salvo <command> --help` has examples, what the command changes, and what to do when it fails.

For scripts and AI agents:
  --json prints one JSON document, for errors too: {\"error\": {\"code\": \"…\", \"message\": \"…\"}}.
  Nothing asks questions. `new`, `add` and `generate` end with the steps that are left to you.
  `salvo add --dry-run` and `salvo generate --check` write nothing.
  `new` and `update` say when there is a newer salvo-cli, because it brings the templates and modules. They ask
  the source that Cargo is configured to use, e.g. a mirror. SALVO_SKIP_UPDATE_CHECK=1 turns that off.
  Exit codes: 0 done, 1 failed, 2 wrong arguments, 3 run `salvo init` first, 4 a file is in the way,
  5 updated, with conflicts to resolve.";

/// What a command prints when it did its job.
pub trait Outcome: Serialize + Display {
    fn exit_code(&self) -> u8 {
        0
    }
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

pub fn report<T: Outcome>(json: bool, result: anyhow::Result<T>) -> ExitCode {
    report_with(json, result, None)
}

/// Also tells about a newer salvo-cli.
pub fn report_with<T: Outcome>(
    json: bool,
    result: anyhow::Result<T>,
    look_up: Option<LookUp>,
) -> ExitCode {
    let error = match result {
        Ok(value) => {
            if json {
                let mut document = json!(value);
                if let Some(newer) = look_up.and_then(LookUp::finish) {
                    document["newer_cli"] = json!(newer);
                }
                println!("{document:#}");
            } else {
                println!("{value}");
                if let Some(newer) = look_up.and_then(LookUp::finish) {
                    eprintln!("\n{newer}");
                }
            }
            return ExitCode::from(value.exit_code());
        }
        Err(error) => error,
    };
    let (exit, code) = error
        .downcast_ref::<Failure>()
        .map_or((1, "FAILED"), |failure| (failure.exit, failure.code));
    if json {
        println!(
            "{:#}",
            json!({"error": {"code": code, "message": format!("{error:#}")}})
        );
    } else {
        eprintln!("error: {error:#}");
    }
    ExitCode::from(exit)
}
