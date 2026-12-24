//! `salvo init`, `add`, `diff` and `update` against small projects in temporary directories.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use tempfile::TempDir;

mod common;

use common::*;

const SALVO: &str = "2.0.0-rc.3";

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
fn a_disabled_dependency_does_not_count() {
    let root = single_crate(SALVO);
    let manifest = read(&root, "Cargo.toml")
        + "jsonwebtoken = { version = \"12\", features = [\"aws_lc_rs\"], optional = true }\n";
    write(root.path(), "Cargo.toml", &manifest);
    succeed(&root, &["init"]);
    let before = snapshot(root.path());
    let (code, error) = salvo(&root, &["add", "jwt-auth"]);
    assert_eq!(code, 1);
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("jsonwebtoken is optional here"),
        "{message}"
    );
    assert_eq!(snapshot(root.path()), before);
}

/// The root manifest is also that of the crate, so both changes go into one file.
#[test]
fn a_crate_at_the_root_of_its_workspace_gets_both_entries() {
    let root = single_crate(SALVO);
    let manifest =
        read(&root, "Cargo.toml") + "\n[workspace]\n\n[workspace.dependencies]\nserde = \"1\"\n";
    write(root.path(), "Cargo.toml", &manifest);
    succeed(&root, &["init"]);
    succeed(&root, &["add", "jwt-auth"]);
    let manifest = read(&root, "Cargo.toml");
    let (own, shared) = manifest.split_once("[workspace.dependencies]").unwrap();
    assert!(own.contains("jsonwebtoken = { workspace = true, features = [\"aws_lc_rs\"] }"));
    assert!(shared.contains("\njsonwebtoken = \"12\"\n"), "{manifest}");
    // Cargo agrees.
    succeed(&root, &["diff"]);
    succeed(&root, &["update"]);
}

#[test]
fn a_module_written_inline_is_no_place_for_a_file() {
    let root = single_crate(SALVO);
    write(
        root.path(),
        "src/main.rs",
        "mod error;\nmod hoops {\n    pub mod existing {}\n}\n\nfn main() {}\n",
    );
    succeed(&root, &["init"]);
    let before = snapshot(root.path());
    let (code, error) = salvo(&root, &["add", "jwt-auth"]);
    assert_eq!(
        (code, &error["error"]["code"]),
        (1, &"INLINE_MODULE".into())
    );
    assert_eq!(snapshot(root.path()), before);
}

#[test]
fn list_works_before_and_after_init() {
    let root = project(&[]);
    let find = |report: &Value, name: &str| {
        let modules = report["modules"].as_array().unwrap();
        let module = modules.iter().find(|module| module["name"] == name);
        module.unwrap().clone()
    };
    let before = succeed(&root, &["list"]);
    assert_eq!(find(&before, "s3")["installed"], Value::Null);
    assert!(before["modules"].as_array().unwrap().iter().all(|module| {
        // Fits in a terminal.
        module["summary"].as_str().unwrap().len() < 100
    }));

    let root = single_crate(SALVO);
    succeed(&root, &["init"]);
    succeed(&root, &["add", "jwt-auth"]);
    let after = succeed(&root, &["list"]);
    assert_eq!(
        find(&after, "jwt-auth")["installed"],
        "src/hoops/jwt_auth.rs"
    );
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
    for name in ["r#type", "type", "a-b"] {
        assert_eq!(
            code(&["add", "jwt-auth", "--as", name]),
            (1, "INVALID_NAME".into())
        );
    }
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
fn a_secret_that_is_not_there_yet_is_asked_for() {
    // Without a repository nobody knows whether `.env` will be ignored. In the second project the
    // variable was copied from `.env.example`.
    for (repository, env) in [(false, "PORT=1\n"), (true, "PORT=1\nJWT_SECRET=\n")] {
        let root = single_crate(SALVO);
        if repository {
            git2::Repository::init(root.path()).unwrap();
            write(root.path(), ".gitignore", ".env\n");
        }
        write(root.path(), ".env", env);
        succeed(&root, &["init"]);
        let added = succeed(&root, &["add", "jwt-auth"]);
        assert!(added["next"].to_string().contains("Set JWT_SECRET"));
        assert_eq!(read(&root, ".env"), env);
    }
}

/// A project with `jwt-auth` from a registry inside it, so that tests can publish new versions.
fn with_own_registry() -> TempDir {
    let root = single_crate(SALVO);
    let registry = Path::new(env!("CARGO_MANIFEST_DIR")).join("registry/jwt-auth");
    for file in ["module.toml", "module.rs"] {
        let text = fs::read_to_string(registry.join(file)).unwrap();
        write(root.path(), &format!("shared/jwt-auth/{file}"), &text);
    }
    succeed(&root, &["init"]);
    succeed(&root, &["add", "jwt-auth", "--from", "shared"]);
    assert!(read(&root, "salvo.toml").contains("from = \"shared\""));
    root
}

fn edit(root: &TempDir, path: &str, from: &str, to: &str) {
    let text = read(root, path);
    assert!(text.contains(from), "{path} has no {from}");
    write(root.path(), path, &text.replace(from, to));
}

const INSTALLED: &str = "src/hoops/jwt_auth.rs";
const PUBLISHED: &str = "shared/jwt-auth/module.rs";

#[test]
fn diff_separates_local_changes_from_new_upstream_ones() {
    let root = with_own_registry();
    let clean = succeed(&root, &["diff"]);
    assert_eq!(clean["modules"][0]["local"], Value::Null);
    assert_eq!(clean["modules"][0]["upstream"], Value::Null);

    edit(&root, INSTALLED, "log in first", "please log in");
    edit(&root, PUBLISHED, "\"Bearer \"", "\"bearer \"");
    let changed = &succeed(&root, &["diff", "jwt-auth"])["modules"][0];
    let local = changed["local"].as_str().unwrap();
    let upstream = changed["upstream"].as_str().unwrap();
    assert!(local.contains("please log in") && !local.contains("bearer "));
    assert!(upstream.contains("\"bearer \"") && !upstream.contains("please log in"));
}

#[test]
fn update_replaces_an_unchanged_module_and_adds_new_requirements() {
    let root = with_own_registry();
    let status = |report: &Value| report["modules"][0]["status"].as_str().unwrap().to_owned();
    let before = snapshot(root.path());
    assert_eq!(status(&succeed(&root, &["update"])), "up_to_date");
    assert_eq!(snapshot(root.path()), before);

    edit(&root, PUBLISHED, "\"Bearer \"", "\"bearer \"");
    edit(
        &root,
        "shared/jwt-auth/module.toml",
        "[dev-dependencies]",
        "hex = { version = \"0.4\", supports = \"^0.4\" }\n\n[dev-dependencies]",
    );
    let manifest = read(&root, "shared/jwt-auth/module.toml")
        + "\n[[env]]\nname = \"JWT_ISSUER\"\nhelp = \"Who signs.\"\n";
    write(root.path(), "shared/jwt-auth/module.toml", &manifest);
    let before = snapshot(root.path());
    assert_eq!(status(&succeed(&root, &["update", "--dry-run"])), "updated");
    assert_eq!(snapshot(root.path()), before);

    let report = succeed(&root, &["update", "jwt-auth"]);
    assert_eq!(status(&report), "updated");
    assert_eq!(report["dependencies"], serde_json::json!(["hex"]));
    let next = report["next"].to_string();
    assert!(next.contains("Set JWT_ISSUER") && !next.contains("Set JWT_SECRET"));
    assert_eq!(read(&root, INSTALLED), read(&root, PUBLISHED));
    assert!(read(&root, "Cargo.toml").contains("hex = \"0.4\""));
    assert_eq!(status(&succeed(&root, &["update"])), "up_to_date");
}

#[test]
fn update_brings_new_requirements_without_new_code() {
    let root = with_own_registry();
    edit(&root, INSTALLED, "log in first", "please log in");
    edit(
        &root,
        "shared/jwt-auth/module.toml",
        "[dev-dependencies]",
        "hex = { version = \"0.4\", supports = \"^0.4\" }\n\n[dev-dependencies]",
    );
    let diff = &succeed(&root, &["diff"])["modules"][0];
    assert_eq!(diff["upstream"], Value::Null);
    let requirements = diff["upstream_requirements"].as_str().unwrap();
    assert!(requirements.contains("+hex = "), "{requirements}");

    let report = succeed(&root, &["update"]);
    assert_eq!(report["modules"][0]["status"], "requirements");
    assert_eq!(report["dependencies"], serde_json::json!(["hex"]));
    assert!(read(&root, INSTALLED).contains("please log in"));

    // Someone who then does without the crate is left alone.
    edit(&root, "Cargo.toml", "hex = \"0.4\"\n", "");
    let report = succeed(&root, &["update"]);
    assert_eq!(report["modules"][0]["status"], "up_to_date");
    assert!(!read(&root, "Cargo.toml").contains("hex"));
}

#[test]
fn update_keeps_local_changes_and_line_endings() {
    let root = with_own_registry();
    edit(&root, INSTALLED, "log in first", "please log in");
    edit(&root, INSTALLED, "\n", "\r\n");
    edit(&root, PUBLISHED, "\"Bearer \"", "\"bearer \"");
    let report = succeed(&root, &["update"]);
    assert_eq!(report["modules"][0]["status"], "merged");

    let expected = read(&root, PUBLISHED)
        .replace("log in first", "please log in")
        .replace('\n', "\r\n");
    assert_eq!(read(&root, INSTALLED), expected);
    let diff = &succeed(&root, &["diff"])["modules"][0];
    assert!(diff["local"].as_str().unwrap().contains("please log in"));
    assert_eq!(diff["upstream"], Value::Null);
}

#[test]
fn update_marks_conflicts_and_waits_until_they_are_resolved() {
    let root = with_own_registry();
    edit(&root, INSTALLED, "log in first", "please log in");
    edit(&root, PUBLISHED, "log in first", "sign in first");
    let (code, report) = salvo(&root, &["update"]);
    assert_eq!(
        (code, &report["modules"][0]["status"]),
        (5, &"conflict".into())
    );
    assert!(report["next"][0].as_str().unwrap().contains(INSTALLED));
    let text = read(&root, INSTALLED);
    for part in ["<<<<<<< ", "please log in", "sign in first", ">>>>>>> "] {
        assert!(text.contains(part), "no {part}");
    }

    edit(&root, PUBLISHED, "\"Bearer \"", "\"bearer \"");
    let (code, error) = salvo(&root, &["update"]);
    assert_eq!(
        (code, &error["error"]["code"]),
        (1, &"UNRESOLVED_CONFLICT".into())
    );
    assert_eq!(read(&root, INSTALLED), text);
}

#[test]
fn a_library_module_goes_next_to_the_crate_root() {
    let root = single_crate(SALVO);
    write(root.path(), ".env", "PORT=1\n");
    write(root.path(), ".env.example", "PORT=\n");
    succeed(&root, &["init"]);
    let added = succeed(&root, &["add", "s3"]);
    assert_eq!(added["path"], "src/s3.rs");
    assert_eq!(added["module"], "crate::s3");
    assert_eq!(
        read(&root, "src/main.rs"),
        "mod error;\nmod s3;\n\nfn main() {}\n"
    );
    // Credentials come from the provider, so the user is asked for them.
    let next = added["next"].to_string();
    assert!(next.contains("Set S3_SECRET_ACCESS_KEY"));
    assert!(!next.contains("Set S3_ENDPOINT"));
    assert!(read(&root, ".env.example").contains("\nS3_ENDPOINT=\n"));
    assert_eq!(read(&root, ".env"), "PORT=1\n");
}

/// Slow, like the next one: compiles Salvo.
#[test]
fn every_module_passes_its_own_tests() {
    let root = single_crate(SALVO);
    succeed(&root, &["init"]);
    let registry = Path::new(env!("CARGO_MANIFEST_DIR")).join("registry");
    for entry in fs::read_dir(registry).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        succeed(&root, &["add", &name]);
    }
    run_module_tests(&root, "tests::");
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
        .env("CARGO_TARGET_DIR", TARGET)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.matches("tests::").count() >= 3, "{stdout}");
}
