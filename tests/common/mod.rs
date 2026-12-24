//! Runs the `salvo` binary in small projects in temporary directories.

#![allow(dead_code, reason = "each test file uses some of it")]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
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
