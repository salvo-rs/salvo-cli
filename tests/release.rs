//! `salvo new` and `salvo update` look for a newer salvo-cli where `cargo install` would.

mod common;

use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// A crate registry on this machine that has salvo-cli in the given versions.
struct Mirror {
    index: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Mirror {
    fn new(versions: &[(&str, bool)]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let mut lines = String::new();
        let mut files = vec![(
            "/index/config.json".to_owned(),
            json!({"dl": format!("{address}/crates/{{crate}}-{{version}}")})
                .to_string()
                .into_bytes(),
        )];
        for (version, yanked) in versions {
            let archive = archive(version);
            let mut checksum = String::new();
            for byte in Sha256::digest(&archive) {
                write!(checksum, "{byte:02x}").unwrap();
            }
            let line = json!({
                "name": "salvo-cli", "vers": version, "deps": [], "features": {},
                "cksum": checksum, "yanked": yanked,
            });
            writeln!(lines, "{line}").unwrap();
            files.push((format!("/crates/salvo-cli-{version}"), archive));
        }
        files.push(("/index/sa/lv/salvo-cli".to_owned(), lines.into_bytes()));

        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                if let Ok(path) = answer(stream, &files) {
                    log.lock().unwrap().push(path);
                }
            }
        });
        Self {
            index: format!("sparse+{address}/index/"),
            requests,
        }
    }
}

fn answer(mut stream: TcpStream, files: &[(String, Vec<u8>)]) -> std::io::Result<String> {
    let mut lines = BufReader::new(stream.try_clone()?).lines();
    let request = lines.next().unwrap_or_else(|| Ok(String::new()))?;
    for line in lines {
        if line?.is_empty() {
            break;
        }
    }
    let path = request.split(' ').nth(1).unwrap_or_default().to_owned();
    let (status, body) = match files.iter().find(|(name, _)| *name == path) {
        Some((_, body)) => ("200 OK", body.as_slice()),
        None => ("404 Not Found", &b""[..]),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    Ok(path)
}

/// What `cargo publish` would upload.
fn archive(version: &str) -> Vec<u8> {
    let manifest =
        format!("[package]\nname = \"salvo-cli\"\nversion = \"{version}\"\nedition = \"2024\"\n");
    let package = project(&[("Cargo.toml", &manifest), ("src/main.rs", "fn main() {}\n")]);
    let output = Command::new("cargo")
        .args(["package", "--no-verify", "--offline", "--target-dir"])
        .arg(package.path().join("target"))
        .current_dir(package.path())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    let name = format!("target/package/salvo-cli-{version}.crate");
    fs::read(package.path().join(name)).unwrap()
}

/// Cargo's home directory, set up as people do for a mirror.
fn home(index: &str) -> TempDir {
    let configuration = format!(
        "[source.crates-io]\nreplace-with = 'company-mirror'\n\n\
        [source.company-mirror]\nregistry = '{index}'\n"
    );
    project(&[("config.toml", &configuration)])
}

fn run(directory: &Path, home: &TempDir, skip: &str, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_salvo"))
        .args(args)
        .current_dir(directory)
        .env("CARGO_HOME", home.path())
        .env("SALVO_SKIP_UPDATE_CHECK", skip)
        .env("NO_PROXY", "127.0.0.1")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    output
}

fn document(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn a_newer_version_in_the_configured_source() {
    let mirror = Mirror::new(&[("0.1.0", false), ("99.0.0", false), ("99.1.0", true)]);
    let home = home(&mirror.index);
    let root = tempfile::tempdir().unwrap();

    let output = run(root.path(), &home, "1", &["new", "skipped", "--json"]);
    assert!(document(&output).get("newer_cli").is_none());
    assert!(mirror.requests.lock().unwrap().is_empty());

    let newer = json!({
        "version": "99.0.0", "source": "company-mirror", "command": "cargo install salvo-cli",
    });
    let output = run(root.path(), &home, "", &["new", "my-api", "--json"]);
    assert_eq!(document(&output)["newer_cli"], newer);

    let project = root.path().join("my-api");
    let output = run(&project, &home, "", &["update", "--json"]);
    assert_eq!(document(&output)["newer_cli"], newer);

    // The result stays free of it, for those who read only that.
    let output = run(&project, &home, "", &["update"]);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stdout.contains("99.0.0"), "{stdout}");
    assert!(
        stderr.contains("salvo-cli 99.0.0 is available from company-mirror"),
        "{stderr}"
    );
}

#[test]
fn nothing_to_say() {
    let root = tempfile::tempdir().unwrap();
    // A mirror that lags behind.
    let mirror = Mirror::new(&[("0.1.0", false)]);
    let output = run(root.path(), &home(&mirror.index), "", &["new", "one"]);
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    let requests = mirror.requests.lock().unwrap();
    assert!(requests.iter().any(|path| path.ends_with("/salvo-cli")));

    // No network.
    let home = home("sparse+http://127.0.0.1:1/index/");
    let output = run(root.path(), &home, "", &["new", "two"]);
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert!(root.path().join("two/Cargo.toml").is_file());
}
