use std::fmt::{self, Display};
use std::path::PathBuf;

use anyhow::Result;
use serde::Serialize;

use super::Outcome;
use super::config::Config;
use super::registry::{Module, names};

const HELP: &str = "\
Shows the name, purpose and, inside a project, where each module is installed.

  salvo list
  salvo add jwt-auth --dry-run    # what one of them would change
  salvo list --from ../modules    # a registry of your own";

#[derive(clap::Args, Debug)]
#[command(after_long_help = HELP)]
pub struct Args {
    /// List the modules in this directory instead of the built-in registry
    #[arg(long, value_name = "DIR")]
    from: Option<PathBuf>,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub struct Report {
    modules: Vec<Listed>,
}

#[derive(Serialize)]
struct Listed {
    name: String,
    summary: String,
    /// Where it is in this project, relative to `salvo.toml`.
    installed: Option<String>,
}

pub fn run(args: &Args) -> Result<Report> {
    let from = args.from.as_deref();
    // Also useful before `salvo init`.
    let config = Config::find().ok().map(|(_, config)| config);
    let modules = names(from)?
        .into_iter()
        .map(|name| {
            let installed = config.as_ref().and_then(|config| config.modules.get(&name));
            Ok(Listed {
                summary: Module::load(&name, from)?.manifest.summary,
                installed: installed.map(|installed| installed.path.clone()),
                name,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Report { modules })
}

impl Outcome for Report {}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for module in &self.modules {
            writeln!(f, "{:<12}  {}", module.name, module.summary)?;
            if let Some(path) = &module.installed {
                writeln!(f, "{:<12}  installed at {path}", "")?;
            }
        }
        write!(
            f,
            "\n`salvo add <name> --dry-run` shows what adding one would change."
        )
    }
}
