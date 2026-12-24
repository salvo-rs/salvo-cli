#![recursion_limit = "256"]

use std::process::ExitCode;

use clap::Parser;
mod tests;
mod utils;
use i18n::set_locale;
mod git;
mod i18n;
mod modules;
mod namer;
mod printer;
mod project;
mod templates;

rust_i18n::i18n!("locales", fallback = "en");
#[derive(Parser, Debug)]
#[clap(
    version = env!("CARGO_PKG_VERSION"),
    author = "Fankai liu <liufankai137@outlook.com>",
    about = "Adds features to Salvo projects and turns SQL into APIs",
    after_help = modules::OVERVIEW
)]
struct Opts {
    #[clap(subcommand)]
    subcmd: SubCommand,
}

#[derive(Parser, Debug)]
enum SubCommand {
    /// Create a new project
    New(NewCmd),
    /// Prepare an existing Salvo project for the commands below
    Init(modules::init::Args),
    /// Show the modules that `salvo add` can add
    List(modules::list::Args),
    /// Copy a module's source into the project and wire it up
    Add(modules::add::Args),
    /// Show how installed modules differ from their originals and from the registry
    Diff(modules::diff::Args),
    /// Merge new registry versions into installed modules, keeping local changes
    Update(modules::update::Args),
    /// Turn SQL in `queries/*.toml` into structs, query functions, handlers, routes and API docs
    Generate(modules::generate::Args),
}
#[derive(Parser, Debug, Clone)]
pub struct NewCmd {
    pub project_name: String,
    #[clap(short, long)]
    lang: Option<String>,
}
#[derive(Debug, Clone)]
pub struct Project {
    pub name: String,
    pub lang: String,
}

fn main() -> ExitCode {
    let opts: Opts = Opts::parse();
    match opts.subcmd {
        SubCommand::New(cmd) => match new_project(cmd) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("Error: {error:?}");
                ExitCode::FAILURE
            }
        },
        SubCommand::Init(args) => modules::report(args.json, modules::init::run(&args)),
        SubCommand::List(args) => modules::report(args.json, modules::list::run(&args)),
        SubCommand::Add(args) => modules::report(args.json, modules::add::run(&args)),
        SubCommand::Diff(args) => modules::report(args.json, modules::diff::run(&args)),
        SubCommand::Update(args) => modules::report(args.json, modules::update::run(&args)),
        SubCommand::Generate(args) => modules::report(args.json, modules::generate::run(&args)),
    }
}

fn new_project(NewCmd { project_name, lang }: NewCmd) -> anyhow::Result<()> {
    printer::print_logo();
    set_locale(&lang);
    project::create(&Project {
        name: project_name,
        lang: rust_i18n::locale().to_string(),
    })
}
