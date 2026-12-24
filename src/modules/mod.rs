//! The commands for existing projects: `salvo init`, `add`, `diff` and `update` for modules whose
//! source lives in the user's project, and `generate` for code that comes from SQL.
//!
//! Every command prints one result to stdout, as text or with `--json` as a single JSON document.

use std::fmt::Display;
use std::process::ExitCode;

use serde::Serialize;
use serde_json::json;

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
mod plan;
mod registry;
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
In an existing Salvo 2.0 project:
  salvo init            First, once. Finds out how the project is laid out
  salvo list            Which modules there are, e.g. logins, rate limits, file storage
  salvo add <module>    Copies a module's source into the project and wires it up
  salvo generate        Turns SQL into an API: structs, queries, handlers, routes and API docs
  salvo diff, update    Shows and merges what changed in the registry since a module was added

`salvo <command> --help` has examples, what the command changes, and what to do when it fails.

For scripts and AI agents:
  --json prints one JSON document, for errors too: {\"error\": {\"code\": \"…\", \"message\": \"…\"}}.
  Only `salvo new` asks questions. `add` and `generate` end with the steps that are left to you.
  `salvo add --dry-run` and `salvo generate --check` write nothing.
  Exit codes: 0 done, 1 failed, 2 wrong arguments, 3 run `salvo init` first, 4 a file is in the way,
  5 updated, with conflicts to resolve.

`salvo new` starts from a template for Salvo 1.3. For Salvo 2.0, use `cargo new` and
`cargo add salvo@2.0.0-rc.3`, then the commands above.";

/// What a command prints when it did its job.
pub trait Outcome: Serialize + Display {
    fn exit_code(&self) -> u8 {
        0
    }
}

pub fn report<T: Outcome>(json: bool, result: anyhow::Result<T>) -> ExitCode {
    let error = match result {
        Ok(value) => {
            if json {
                println!("{:#}", json!(value));
            } else {
                println!("{value}");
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
