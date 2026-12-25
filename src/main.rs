use std::process::ExitCode;

use clap::Parser;

mod modules;

use modules::release::LookUp;
use modules::{add, diff, generate, init, list, new, report, report_with, update};

#[derive(Parser, Debug)]
#[clap(
    version = env!("CARGO_PKG_VERSION"),
    author = "Fankai liu <liufankai137@outlook.com>",
    about = "Creates Salvo projects, turns SQL into APIs, and adds features as source code",
    after_help = modules::OVERVIEW
)]
struct Opts {
    #[clap(subcommand)]
    subcmd: SubCommand,
}

#[derive(Parser, Debug)]
enum SubCommand {
    /// Create a project: an API with Salvo, sqlx and Postgres
    New(new::Args),
    /// Prepare an existing Salvo project for the commands below
    Init(init::Args),
    /// Turn SQL in `queries/*.toml` into structs, query functions, handlers, routes and API docs
    Generate(generate::Args),
    /// Show the modules that `salvo add` can add
    List(list::Args),
    /// Copy a module's source into the project and wire it up
    Add(add::Args),
    /// Show how installed modules differ from their originals and from the registry
    Diff(diff::Args),
    /// Merge new registry versions into installed modules, keeping local changes
    Update(update::Args),
}

fn main() -> ExitCode {
    let opts: Opts = Opts::parse();
    match opts.subcmd {
        SubCommand::New(args) => {
            let look_up = LookUp::start();
            report_with(args.json, new::run(&args), look_up)
        }
        SubCommand::Init(args) => report(args.json, init::run(&args)),
        SubCommand::Generate(args) if args.examples => {
            print!("{}", generate::EXAMPLES);
            ExitCode::SUCCESS
        }
        SubCommand::Generate(args) => report(args.json, generate::run(&args)),
        SubCommand::List(args) => report(args.json, list::run(&args)),
        SubCommand::Add(args) => report(args.json, add::run(&args)),
        SubCommand::Diff(args) => report(args.json, diff::run(&args)),
        SubCommand::Update(args) => {
            let look_up = LookUp::start();
            report_with(args.json, update::run(&args), look_up)
        }
    }
}
