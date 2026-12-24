//! Runs the `salvo` binary in small projects in temporary directories.

#![allow(dead_code, reason = "each test file uses some of it")]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use sqlx::{AssertSqlSafe, Connection, PgConnection};
use tempfile::TempDir;

/// Shared by all tests that compile a project, because their dependencies are the same.
pub const TARGET: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/target/added-modules");

pub fn project(files: &[(&str, &str)]) -> TempDir {
    let directory = tempfile::tempdir().unwrap();
    for (path, text) in files {
        write(directory.path(), path, text);
    }
    directory
}

pub fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

pub fn read(root: &TempDir, path: &str) -> String {
    fs::read_to_string(root.path().join(path)).unwrap()
}

pub fn salvo(root: &TempDir, args: &[&str]) -> (i32, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_salvo"))
        .args(args)
        .arg("--json")
        .env_remove("DATABASE_URL")
        .env("SALVO_SKIP_UPDATE_CHECK", "1")
        .current_dir(root.path())
        .output()
        .unwrap();
    let json = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "stdout is not JSON: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    (output.status.code().unwrap(), json)
}

pub fn succeed(root: &TempDir, args: &[&str]) -> Value {
    let (code, json) = salvo(root, args);
    assert_eq!(code, 0, "{json:#}");
    json
}

/// Every file with its contents, except Git's own.
pub fn snapshot(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                files.insert(
                    path.display().to_string(),
                    fs::read_to_string(path).unwrap(),
                );
            } else if !path.ends_with(".git") {
                pending.push(path);
            }
        }
    }
    files
}

/// A database that is dropped at the end of the test.
pub struct Database {
    server: String,
    name: String,
}

impl Database {
    pub fn new(name: &str, schema: &str) -> Self {
        let server = std::env::var("SALVO_CLI_TEST_POSTGRES_URL").unwrap();
        let name = format!("salvo_cli_{name}_{}", std::process::id());
        execute(&server, &format!("create database {name}"));
        let database = Self { server, name };
        execute(&database.url(), schema);
        database
    }

    pub fn url(&self) -> String {
        let (server, _) = self.server.rsplit_once('/').unwrap();
        format!("{server}/{}", self.name)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        execute(
            &self.server,
            &format!("drop database {} with (force)", self.name),
        );
    }
}

pub fn execute(url: &str, sql: &str) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut connection = PgConnection::connect(url).await.unwrap();
            sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(&mut connection)
                .await
                .unwrap();
        });
}
