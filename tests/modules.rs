//! `salvo init`, `add` and `diff` against small projects in temporary directories.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

const SALVO: &str = "2.0.0-rc.3";

fn project(files: &[(&str, &str)]) -> TempDir {
    let directory = tempfile::tempdir().unwrap();
    for (path, text) in files {
        write(directory.path(), path, text);
    }
    directory
}

fn single_crate(salvo: &str) -> TempDir {
    let manifest = format!(
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\n# The web framework.\nsalvo = \"{salvo}\"\n"
    );
    project(&[
        ("Cargo.toml", &manifest),
        ("src/main.rs", "mod error;\n\nfn main() {}\n"),
        (
            "src/error.rs",
            "pub struct AppError;\n\nimpl salvo::Scribe for AppError {\n    \
             fn render(self, _res: &mut salvo::Response) {}\n}\n",
        ),
    ])
}

/// Two crates that use Salvo. Only `api` has hoops, and one of them is already called `jwt_auth`.
fn workspace() -> TempDir {
    project(&[
        (
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"crates/*\"]\n\n[workspace.dependencies]\n\
             salvo = { version = \"=2.0.0-rc.3\", features = [\"cors\"] }\n\
             sqlx = { version = \"0.9\", features = [\"postgres\"] }\n\
             tokio = { version = \"1\", features = [\"full\"] }\n",
        ),
        (
            "crates/api/Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nsalvo.workspace = true\nsqlx.workspace = true\ntokio.workspace = true\n",
        ),
        ("crates/api/src/lib.rs", "pub mod middleware;\n"),
        (
            "crates/api/src/middleware/mod.rs",
            "//! Hoops.\n\npub mod jwt_auth;\n\npub use jwt_auth::check;\n",
        ),
        (
            "crates/api/src/middleware/jwt_auth.rs",
            "pub fn check() {}\n",
        ),
        (
            "crates/tools/Cargo.toml",
            "[package]\nname = \"tools\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nsalvo.workspace = true\n",
        ),
        ("crates/tools/src/lib.rs", ""),
    ])
}

fn write(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(root: &TempDir, path: &str) -> String {
    fs::read_to_string(root.path().join(path)).unwrap()
}

fn salvo(root: &TempDir, args: &[&str]) -> (i32, Value) {
    let output = Command::new(env!("CARGO_BIN_EXE_salvo"))
        .args(args)
        .arg("--json")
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

fn succeed(root: &TempDir, args: &[&str]) -> Value {
    let (code, json) = salvo(root, args);
    assert_eq!(code, 0, "{json:#}");
    json
}

/// Every file with its contents, except Git's own.
fn snapshot(root: &Path) -> BTreeMap<String, String> {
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

#[test]
fn add_wires_a_module_into_a_single_crate() {
    let root = single_crate(SALVO);
    let init = succeed(&root, &["init"]);
    assert_eq!(init["hoops"], "src/hoops");
    assert_eq!(init["error"], "crate::error::AppError");

    let added = succeed(&root, &["add", "jwt-auth"]);
    assert_eq!(added["status"], "added");
    assert_eq!(added["path"], "src/hoops/jwt_auth.rs");
    assert_eq!(added["module"], "crate::hoops::jwt_auth");
    let next = added["next"].to_string();
    assert!(next.contains("Set JWT_SECRET"));
    assert!(next.contains("for crate::error::AppError"));
    assert!(!next.contains('{'), "unfilled placeholder in {next}");

    assert_eq!(
        read(&root, "src/main.rs"),
        "mod error;\nmod hoops;\n\nfn main() {}\n"
    );
    assert_eq!(read(&root, "src/hoops/mod.rs"), "pub mod jwt_auth;\n");
    assert_eq!(
        read(&root, "src/hoops/jwt_auth.rs"),
        read(&root, ".salvo/jwt-auth.rs")
    );
    let manifest = read(&root, "Cargo.toml");
    assert!(
        manifest.contains("# The web framework.\nsalvo = \"2.0.0-rc.3\"\n"),
        "{manifest}"
    );
    assert!(manifest.contains("jsonwebtoken = { version = \"12\", features = [\"aws_lc_rs\"] }"));
    assert!(manifest.contains(
        "[dev-dependencies]\nsalvo = { version = \"2.0.0-rc.3\", features = [\"test\"] }"
    ));

    let before = snapshot(root.path());
    let again = succeed(&root, &["add", "jwt-auth"]);
    assert_eq!(again["status"], "already_installed");
    assert_eq!(snapshot(root.path()), before);
}

#[test]
fn add_follows_workspace_conventions_and_never_overwrites() {
    let root = workspace();
    let init = succeed(&root, &["init"]);
    assert_eq!(init["crate"], "api");
    assert_eq!(init["hoops"], "src/middleware");
    assert_eq!(init["database"], "postgres");

    let before = snapshot(root.path());
    let (code, error) = salvo(&root, &["add", "jwt-auth"]);
    assert_eq!((code, &error["error"]["code"]), (4, &"FILE_EXISTS".into()));
    succeed(&root, &["add", "jwt-auth", "--as", "bearer", "--dry-run"]);
    assert_eq!(snapshot(root.path()), before);

    let added = succeed(&root, &["add", "jwt-auth", "--as", "bearer"]);
    assert_eq!(added["module"], "crate::middleware::bearer");
    assert_eq!(
        read(&root, "crates/api/src/middleware/mod.rs"),
        "//! Hoops.\n\npub mod jwt_auth;\npub mod bearer;\n\npub use jwt_auth::check;\n"
    );
    assert_eq!(
        read(&root, "crates/api/src/middleware/jwt_auth.rs"),
        "pub fn check() {}\n"
    );
    assert!(read(&root, "Cargo.toml").contains("\njsonwebtoken = \"12\"\n"));
    let manifest = read(&root, "crates/api/Cargo.toml");
    assert!(manifest.contains("jsonwebtoken = { workspace = true, features = [\"aws_lc_rs\"] }"));
    assert!(manifest.contains("salvo = { workspace = true, features = [\"test\"] }"));
    assert!(
        manifest.contains("\nsalvo.workspace = true\n"),
        "{manifest}"
    );
    // `full` already covers what the module's tests need.
    assert_eq!(manifest.matches("tokio").count(), 1, "{manifest}");
}

#[test]
fn unsupported_versions_leave_the_project_untouched() {
    let root = single_crate("1.3");
    let manifest = read(&root, "Cargo.toml") + "jsonwebtoken = \"9\"\n";
    write(root.path(), "Cargo.toml", &manifest);
    succeed(&root, &["init"]);
    let before = snapshot(root.path());
    let (code, error) = salvo(&root, &["add", "jwt-auth"]);
    assert_eq!(
        (code, &error["error"]["code"]),
        (1, &"UNSUPPORTED_VERSION".into())
    );
    let message = error["error"]["message"].as_str().unwrap();
    assert_eq!(message.matches("salvo is").count(), 1, "{message}");
    assert!(message.contains("jsonwebtoken is ^9 here"), "{message}");
    assert_eq!(snapshot(root.path()), before);
}

#[test]
fn errors_have_stable_codes() {
    let root = single_crate(SALVO);
    let code = |args: &[&str]| {
        let (exit, json) = salvo(&root, args);
        (exit, json["error"]["code"].as_str().unwrap().to_owned())
    };
    assert_eq!(code(&["add", "jwt-auth"]), (3, "NOT_INITIALIZED".into()));
    succeed(&root, &["init"]);
    assert_eq!(code(&["init"]), (1, "ALREADY_INITIALIZED".into()));
    assert_eq!(code(&["add", "nope"]), (1, "UNKNOWN_MODULE".into()));
    assert_eq!(code(&["add", "../jwt-auth"]), (1, "UNKNOWN_MODULE".into()));
    assert_eq!(
        code(&["add", "jwt-auth", "--as", "a-b"]),
        (1, "INVALID_NAME".into())
    );
    assert_eq!(code(&["diff", "jwt-auth"]), (1, "NOT_INSTALLED".into()));
}

#[test]
fn a_generated_secret_goes_only_into_an_ignored_env_file() {
    for (ignored, written) in [(true, true), (false, false)] {
        let root = single_crate(SALVO);
        git2::Repository::init(root.path()).unwrap();
        write(root.path(), ".env", "PORT=1");
        write(root.path(), ".env.example", "PORT=\n");
        if ignored {
            write(root.path(), ".gitignore", ".env\n");
        }
        succeed(&root, &["init"]);
        let output = succeed(&root, &["add", "jwt-auth"]).to_string();

        assert!(read(&root, ".env.example").ends_with("\nJWT_SECRET=\n"));
        let env = read(&root, ".env");
        let secret = env
            .lines()
            .find_map(|line| line.strip_prefix("JWT_SECRET="));
        assert_eq!(secret.is_some(), written);
        assert_eq!(output.contains("Set JWT_SECRET"), !written);
        if let Some(secret) = secret {
            assert_eq!(secret.len(), 64);
            assert!(env.starts_with("PORT=1\n"));
            assert!(!output.contains(secret));
        }
    }
}

#[test]
fn diff_separates_local_changes_from_new_upstream_ones() {
    let root = single_crate(SALVO);
    let registry = Path::new(env!("CARGO_MANIFEST_DIR")).join("registry/jwt-auth");
    for file in ["module.toml", "module.rs"] {
        let text = fs::read_to_string(registry.join(file)).unwrap();
        write(root.path(), &format!("shared/jwt-auth/{file}"), &text);
    }
    succeed(&root, &["init"]);
    succeed(&root, &["add", "jwt-auth", "--from", "shared"]);
    assert!(read(&root, "salvo.toml").contains("from = \"shared\""));

    let clean = succeed(&root, &["diff"]);
    assert_eq!(clean["modules"][0]["local"], Value::Null);
    assert_eq!(clean["modules"][0]["upstream"], Value::Null);

    let edit = |path: &str, from: &str, to: &str| {
        let text = read(&root, path);
        assert!(text.contains(from));
        write(root.path(), path, &text.replace(from, to));
    };
    edit("src/hoops/jwt_auth.rs", "log in first", "please log in");
    edit("shared/jwt-auth/module.rs", "\"Bearer \"", "\"bearer \"");
    let changed = &succeed(&root, &["diff", "jwt-auth"])["modules"][0];
    let (local, upstream) = (
        changed["local"].as_str().unwrap(),
        changed["upstream"].as_str().unwrap(),
    );
    assert!(local.contains("please log in") && !local.contains("bearer "));
    assert!(upstream.contains("\"bearer \"") && !upstream.contains("please log in"));
}

/// Slow, like the next one: compiles Salvo.
#[test]
fn an_added_module_passes_its_own_tests() {
    let root = single_crate(SALVO);
    succeed(&root, &["init"]);
    succeed(&root, &["add", "jwt-auth"]);
    run_module_tests(&root, "jwt_auth");
}

#[test]
fn a_renamed_module_in_a_workspace_passes_its_own_tests() {
    let root = workspace();
    succeed(&root, &["init"]);
    succeed(&root, &["add", "jwt-auth", "--as", "bearer"]);
    run_module_tests(&root, "bearer");
}

fn run_module_tests(root: &TempDir, name: &str) {
    let output = Command::new("cargo")
        .args(["test", name])
        .current_dir(root.path())
        .env(
            "CARGO_TARGET_DIR",
            concat!(env!("CARGO_MANIFEST_DIR"), "/target/added-modules"),
        )
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("3 passed"), "{stdout}");
}
