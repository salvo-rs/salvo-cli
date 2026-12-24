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
