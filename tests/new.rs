//! `salvo new`, and whether the other commands know their way around the project.

mod common;

use std::path::Path;
use std::process::Command;

use common::*;
use serde_json::Value;
use tempfile::TempDir;

/// Creates `my-api` and returns its report. The project is in a directory of that name.
fn create() -> (TempDir, Value) {
    let root = tempfile::tempdir().unwrap();
    let report = succeed(&root, &["new", "my-api"]);
    (root, report)
}

fn salvo_in(root: &TempDir, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_salvo"))
        .args(args)
        .arg("--json")
        .env_remove("DATABASE_URL")
        .env("SALVO_SKIP_UPDATE_CHECK", "1")
        .current_dir(root.path().join("my-api"))
        .output()
        .unwrap();
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{json:#}");
    json
}

fn cargo(root: &TempDir, args: &[&str], url: &str) -> String {
    let output = Command::new("cargo")
        .args(args)
        .current_dir(root.path().join("my-api"))
        .env("CARGO_TARGET_DIR", TARGET)
        .env("DATABASE_URL", url)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}\n{log}");
    assert!(!log.contains("warning: "), "{log}");
    stdout.into_owned()
}

#[test]
fn a_long_name_fits_into_postgres() {
    let root = tempfile::tempdir().unwrap();
    let name = "a".repeat(70);
    succeed(&root, &["new", &name]);
    let database = "a".repeat(63);
    let compose = read(&root, &format!("{name}/compose.yaml"));
    assert!(compose.contains(&format!("POSTGRES_DB: \"{database}\"\n")));
    let env = read(&root, &format!("{name}/.env"));
    assert!(env.contains(&format!("5433/{database}\n")));
}

#[test]
fn a_new_project_is_complete() {
    let (root, report) = create();
    let files = snapshot(&root.path().join("my-api"));
    assert_eq!(files.len(), report["files"].as_array().unwrap().len());
    for (path, text) in &files {
        assert!(
            !path.ends_with(".template") && !text.contains("{{"),
            "{path}"
        );
    }
    assert!(read(&root, "my-api/Cargo.toml").starts_with("[package]\nname = \"my-api\"\n"));
    assert!(read(&root, "my-api/compose.yaml").contains("POSTGRES_DB: \"my_api\"\n"));

    // The secret is new every time and stays out of Git.
    let secret = |root| {
        let env = read(root, "my-api/.env");
        assert!(env.contains("/my_api\n"));
        let line = env
            .lines()
            .find_map(|line| line.strip_prefix("JWT_SECRET="));
        line.unwrap().to_owned()
    };
    let (other, _) = create();
    assert_eq!(secret(&root).len(), 64);
    assert_ne!(secret(&root), secret(&other));
    assert!(read(&root, "my-api/.env.example").contains("\nJWT_SECRET=\n"));
    let repository = git2::Repository::open(root.path().join("my-api")).unwrap();
    assert!(repository.is_path_ignored(".env").unwrap());
    assert!(!repository.is_path_ignored(".env.example").unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = std::fs::metadata(root.path().join("my-api/.env")).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, 0o600);
    }
}

#[test]
fn a_new_project_has_what_its_modules_need() {
    let (root, _) = create();
    for module in salvo_in(&root, &["diff"])["modules"].as_array().unwrap() {
        assert_eq!(module.as_object().unwrap().len(), 2, "{module:#}");
    }
    assert_eq!(salvo_in(&root, &["update"])["files"], serde_json::json!([]));

    // As if the registry now asked for all of it for the first time.
    for name in ["jwt-auth", "query-error"] {
        write(root.path(), &format!("my-api/.salvo/{name}.toml"), "");
    }
    let report = salvo_in(&root, &["update"]);
    assert_eq!(report["modules"][0]["status"], "requirements");
    assert_eq!(report["dependencies"], serde_json::json!([]));

    let added = salvo_in(&root, &["add", "rate-limit"]);
    assert_eq!(added["module"], "crate::hoops::rate_limit");
}

#[test]
fn the_current_directory_can_become_the_project() {
    let root = tempfile::tempdir().unwrap();
    let here = |directory: &str, args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_salvo"))
            .args([&["new", ".", "--json"], args].concat())
            .env("SALVO_SKIP_UPDATE_CHECK", "1")
            .current_dir(root.path().join(directory))
            .output()
            .unwrap();
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code().unwrap(), json)
    };
    let named = succeed(&root, &["new", "my-api"]);

    // What is there already stays, a repository as well.
    write(root.path(), "board/notes.txt", "mine");
    git2::Repository::init(root.path().join("board")).unwrap();
    let (exit, report) = here("board", &[]);
    assert_eq!(
        (exit, &report["name"]),
        (0, &Value::from("board")),
        "{report:#}"
    );
    assert_eq!(report["files"], named["files"]);
    assert!(!report["next"].to_string().contains("cd "));
    assert!(read(&root, "board/Cargo.toml").contains("name = \"board\""));
    assert_eq!(read(&root, "board/notes.txt"), "mine");
    let entries = std::fs::read_dir(root.path().join("board")).unwrap();
    let named = std::fs::read_dir(root.path().join("my-api")).unwrap();
    assert_eq!(entries.count(), named.count() + 1);

    // A second time, everything is in the way.
    let before = snapshot(&root.path().join("board"));
    let (exit, report) = here("board", &[]);
    assert_eq!(exit, 4);
    let message = report["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("Cargo.toml") && message.contains("src"),
        "{message}"
    );
    assert_eq!(snapshot(&root.path().join("board")), before);

    write(root.path(), "My files/notes.txt", "mine");
    let (exit, report) = here("My files", &[]);
    assert_eq!(
        (exit, &report["error"]["code"]),
        (1, &"INVALID_NAME".into())
    );
    assert!(
        report["error"]["message"]
            .as_str()
            .unwrap()
            .contains("`--name`")
    );
    let (exit, _) = here("My files", &["--name", "files"]);
    assert_eq!(exit, 0);
    assert!(read(&root, "My files/Cargo.toml").contains("name = \"files\""));
    assert!(root.path().join("My files/.git").exists());
}

#[test]
fn a_project_in_a_repository_belongs_to_it() {
    let root = tempfile::tempdir().unwrap();
    git2::Repository::init(root.path()).unwrap();
    succeed(&root, &["new", "my-api"]);
    assert!(!root.path().join("my-api/.git").exists());
}

#[test]
fn what_is_there_already_stays_as_it_is() {
    let root = project(&[("my-api/mine.txt", "mine"), ("file", "")]);
    let before = snapshot(root.path());
    for (name, expected) in [
        ("my-api", (4, "FILE_EXISTS")),
        ("file", (4, "FILE_EXISTS")),
        ("", (1, "INVALID_NAME")),
        ("1st", (1, "INVALID_NAME")),
        ("a/b", (1, "INVALID_NAME")),
        ("a b", (1, "INVALID_NAME")),
        ("数据", (1, "INVALID_NAME")),
        ("async", (1, "INVALID_NAME")),
        ("_", (1, "INVALID_NAME")),
        ("test", (1, "INVALID_NAME")),
        ("build", (1, "INVALID_NAME")),
        ("COM1", (1, "INVALID_NAME")),
    ] {
        let (exit, json) = salvo(&root, &["new", name]);
        let code = json["error"]["code"].as_str().unwrap();
        assert_eq!((exit, code), expected, "{name}");
    }
    assert_eq!(snapshot(root.path()), before);
    let names = std::fs::read_dir(root.path()).unwrap().count();
    assert_eq!(names, 2, "something was left behind");
}

/// Slow: compiles Salvo and sqlx.
#[test]
fn a_new_project_compiles_without_a_database() {
    let (root, _) = create();
    cargo(&root, &["check", "--tests"], "");

    // The API description is there without a server and without settings.
    std::fs::remove_file(root.path().join("my-api/.env")).unwrap();
    let docs = cargo(&root, &["run", "--", "openapi"], "");
    let docs: Value = serde_json::from_str(&docs).unwrap();
    assert_eq!(
        docs["paths"]["/api/me"]["get"]["security"][0],
        serde_json::json!({"bearer": []})
    );
    assert_eq!(
        docs["components"]["schemas"]["UpdateMeBody"]["properties"]["name"]["maxLength"],
        100
    );
}

#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn a_new_project_works() {
    let (root, _) = create();
    let database = Database::new("new", "");
    let url = database.url();
    cargo(&root, &["run", "--", "migrate"], &url);
    // The code in the template is what this version generates.
    let check = ["generate", "--check", "--database-url", &url];
    assert_eq!(salvo_in(&root, &check)["status"], "up_to_date");
    cargo(&root, &["test"], &url);

    // The steps in AGENTS.md.
    write(
        root.path(),
        "my-api/migrations/0002_notes.sql",
        "create table notes (id uuid primary key, user_id uuid not null references users, title text not null);\n\
         create table books (id uuid primary key, user_id uuid not null references users, name text not null);\n",
    );
    cargo(&root, &["run", "--", "migrate"], &url);
    write(
        root.path(),
        "my-api/queries/notes.toml",
        "[list_notes]\nroute = 'GET /notes'\nreturns = 'many'\n\
         sql = 'select id, title from notes where user_id = :user_id'\n\n\
         [clear_notes]\nroute = 'DELETE /notes'\nlogin = true\nsql = 'delete from notes'\n\
         hoops = ['crate::hoops::rate_limit::per_minute(2)']\n",
    );
    salvo_in(&root, &["add", "rate-limit"]);
    let args = ["generate", "--table", "books", "--database-url", &url];
    let next = salvo_in(&root, &args)["next"].to_string();
    assert!(next.contains("Read the new files in queries/"), "{next}");
    let report = salvo_in(&root, &["generate", "--database-url", &url]);
    assert_eq!(report["dependencies"], serde_json::json!([]));
    assert_eq!(report["next"], serde_json::json!([]));
    let tests = read(&root, "my-api/src/tests.rs")
        + "\n#[sqlx::test]\nasync fn notes_need_a_login(pool: PgPool) {\n    \
           let service = crate::service(pool);\n    \
           let res = TestClient::get(\"http://localhost/api/notes\").send(&service).await;\n    \
           assert_eq!(res.status_code, Some(StatusCode::UNAUTHORIZED));\n    \
           for status in [StatusCode::UNAUTHORIZED, StatusCode::UNAUTHORIZED, StatusCode::TOO_MANY_REQUESTS] {\n        \
           let res = TestClient::delete(\"http://localhost/api/notes\").send(&service).await;\n        \
           assert_eq!(res.status_code, Some(status));\n    }\n    \
           let res = TestClient::get(\"http://localhost/api/books\").send(&service).await;\n    \
           assert_eq!(res.status_code, Some(StatusCode::UNAUTHORIZED));\n}\n";
    write(root.path(), "my-api/src/tests.rs", &tests);
    cargo(&root, &["test", "tests::"], &url);
    assert!(Path::new(&root.path().join("my-api/src/queries/notes.rs")).exists());
}
