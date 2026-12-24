//! Looks for a newer salvo-cli in the source that `cargo install` would take it from.
//!
//! Mirrors lag behind crates.io, so only that source knows which version can be installed. Cargo
//! does the request, because it knows about proxies, certificates and both kinds of sources.

use std::fmt::{self, Display};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use semver::Version;
use serde::Serialize;
use toml_edit::DocumentMut;

use super::cargo;

/// How long a command may take longer because of this.
const PATIENCE: Duration = Duration::from_secs(5);

/// Mirrors that people also use by the Git address of their index. Cargo would have to clone it,
/// which takes minutes, and all of these offer the same index as single files.
const SPARSE: [(&str, &str); 3] = [
    ("rsproxy.cn", "sparse+https://rsproxy.cn/index/"),
    (
        "mirrors.ustc.edu.cn",
        "sparse+https://mirrors.ustc.edu.cn/crates.io-index/",
    ),
    (
        "mirrors.tuna.tsinghua.edu.cn",
        "sparse+https://mirrors.tuna.tsinghua.edu.cn/crates.io-index/",
    ),
];

#[derive(Serialize)]
pub struct Newer {
    version: String,
    /// The name of the source in Cargo's configuration, or crates.io.
    source: String,
    command: &'static str,
}

impl Display for Newer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "salvo-cli {} is available from {}, this is {}. To update, run `{}`.",
            self.version,
            self.source,
            env!("CARGO_PKG_VERSION"),
            self.command
        )
    }
}

/// Runs next to the command, which goes on when it fails for any reason.
pub struct LookUp {
    cargo: Child,
    source: String,
    deadline: Instant,
}

impl LookUp {
    pub fn start() -> Option<Self> {
        if is_on(std::env::var("SALVO_SKIP_UPDATE_CHECK").ok().as_deref()) {
            return None;
        }
        let home = cargo_home()?;
        let source = source(&configuration(&home))?;
        let mut command = cargo();
        command.args(["info", "salvo-cli"]);
        if let Some(index) = &source.index {
            command.args(["--index", index]);
        }
        let cargo = command
            // `cargo install` ignores the configuration of the project it is called in, too.
            .current_dir(&home)
            .env("CARGO_HOME", &home)
            .env("CARGO_NET_RETRY", "0")
            .env("CARGO_TERM_COLOR", "never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        Some(Self {
            cargo,
            source: source.name,
            deadline: Instant::now() + PATIENCE,
        })
    }

    pub fn finish(mut self) -> Option<Newer> {
        while self.cargo.try_wait().ok()?.is_none() {
            if Instant::now() >= self.deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut output = String::new();
        self.cargo.stdout.take()?.read_to_string(&mut output).ok()?;
        let version = version(&output)?;
        let current = Version::parse(env!("CARGO_PKG_VERSION")).ok()?;
        (version.pre.is_empty() && version > current).then(|| Newer {
            version: version.to_string(),
            source: std::mem::take(&mut self.source),
            command: "cargo install salvo-cli",
        })
    }
}

impl Drop for LookUp {
    fn drop(&mut self) {
        let _ = self.cargo.kill();
        let _ = self.cargo.wait();
    }
}

fn is_on(variable: Option<&str>) -> bool {
    variable.is_some_and(|value| {
        !["", "0", "false"].contains(&value.trim().to_ascii_lowercase().as_str())
    })
}

fn cargo_home() -> Option<PathBuf> {
    let home = std::env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(std::env::home_dir()?.join(".cargo")))?;
    std::path::absolute(home).ok()
}

fn configuration(home: &Path) -> String {
    ["config", "config.toml"]
        .iter()
        .find_map(|name| std::fs::read_to_string(home.join(name)).ok())
        .unwrap_or_default()
}

#[derive(Debug, PartialEq)]
struct Source {
    name: String,
    /// `None` for Cargo's default.
    index: Option<String>,
}

/// Follows `replace-with` from crates.io to the source that is used in its place. `None` when that
/// is one that cannot be asked, such as a directory.
fn source(configuration: &str) -> Option<Source> {
    let configuration: DocumentMut = configuration.parse().ok()?;
    let read = |table: &str, name: &str, key: &str| {
        let value = configuration.get(table)?.get(name)?.get(key)?.as_str()?;
        Some(value.to_owned())
    };
    let mut name = "crates-io".to_owned();
    // More steps than anyone needs, but an end for sources that replace each other.
    for _ in 0..10 {
        if let Some(replacement) = read("source", &name, "replace-with") {
            name = replacement;
        } else if name == "crates-io" {
            return Some(Source {
                name: "crates.io".into(),
                index: None,
            });
        } else {
            let index =
                read("source", &name, "registry").or_else(|| read("registries", &name, "index"))?;
            return Some(Source {
                name,
                index: Some(sparse(index)?),
            });
        }
    }
    None
}

fn sparse(index: String) -> Option<String> {
    if index.starts_with("sparse+") {
        return Some(index);
    }
    let host = index.split_once("://")?.1.split('/').next()?;
    SPARSE
        .iter()
        .find(|(mirror, _)| *mirror == host)
        .map(|(_, index)| (*index).to_owned())
}

/// From a line like `version: 0.5.0 (latest 0.6.0 from registry …)`. The first is the one for the
/// installed Rust.
fn version(output: &str) -> Option<Version> {
    let line = output
        .lines()
        .find_map(|line| line.strip_prefix("version:"))?;
    Version::parse(line.split_whitespace().next()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(configuration: &str) -> Option<(String, Option<String>)> {
        source(configuration).map(|source| (source.name, source.index))
    }

    fn found(name: &str, index: &str) -> Option<(String, Option<String>)> {
        Some((name.into(), Some(index.into())))
    }

    #[test]
    fn crates_io_unless_it_is_replaced() {
        let default = Some(("crates.io".to_owned(), None));
        assert_eq!(index(""), default);
        // Mirrors that are there but not in use.
        let unused = "[source.crates-io]\n# replace-with = 'rsproxy-sparse'\n\
            [source.rsproxy-sparse]\nregistry = 'sparse+https://rsproxy.cn/index/'\n";
        assert_eq!(index(unused), default);
    }

    #[test]
    fn follows_replacements() {
        // As in the instructions of rsproxy.cn.
        let rsproxy = |name: &str| {
            format!(
                "[source.crates-io]\nreplace-with = '{name}'\n\
                [source.rsproxy]\nregistry = \"https://rsproxy.cn/crates.io-index\"\n\
                [source.rsproxy-sparse]\nregistry = \"sparse+https://rsproxy.cn/index/\"\n\
                [registries.rsproxy]\nindex = \"https://rsproxy.cn/crates.io-index\"\n"
            )
        };
        let sparse = "sparse+https://rsproxy.cn/index/";
        assert_eq!(
            index(&rsproxy("rsproxy-sparse")),
            found("rsproxy-sparse", sparse)
        );
        assert_eq!(index(&rsproxy("rsproxy")), found("rsproxy", sparse));

        let chain = "source.crates-io = { registry = 'https://github.com/rust-lang/crates.io-index', replace-with = 'a' }\n\
            source.a.replace-with = 'company'\n\
            registries.company.index = 'sparse+https://crates.example.com/'\n";
        assert_eq!(
            index(chain),
            found("company", "sparse+https://crates.example.com/")
        );
    }

    #[test]
    fn leaves_out_sources_that_cannot_be_asked() {
        for replacement in [
            "directory = 'vendor'",
            "local-registry = 'registry'",
            "registry = 'https://git.example.com/index.git'",
            "replace-with = 'crates-io'",
            "",
        ] {
            let configuration = format!(
                "[source.crates-io]\nreplace-with = 'other'\n[source.other]\n{replacement}\n"
            );
            assert_eq!(index(&configuration), None, "{replacement}");
        }
        assert_eq!(index("not toml"), None);
    }

    #[test]
    fn reads_the_version_that_cargo_would_install() {
        let output = "salvo-cli #salvo #cli\nCreates projects\n\
            version: 0.5.0 (latest 0.6.0 from registry `rsproxy-sparse`)\nrust-version: 1.99\n";
        assert_eq!(version(output), Some(Version::new(0, 5, 0)));
        assert_eq!(version("version: 0.6.0\n"), Some(Version::new(0, 6, 0)));
        assert_eq!(version("rust-version: 1.99\n"), None);
    }

    #[test]
    fn the_variable_turns_it_off() {
        assert!(is_on(Some("1")) && is_on(Some("true")));
        for value in [None, Some(""), Some(" "), Some("0"), Some("False")] {
            assert!(!is_on(value), "{value:?}");
        }
    }
}
