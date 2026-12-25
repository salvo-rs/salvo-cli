//! `salvo generate`: turns SQL in `queries/*.toml` into structs, query functions, handlers and
//! routers.

mod draft;
mod nullable;
mod postgres;
mod private;
mod query_file;
mod render;
mod sql;
mod trace;
mod typed;
mod types;

use std::collections::BTreeMap;
use std::fmt::{self, Display};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use semver::VersionReq;
use serde::Serialize;

use self::draft::Draft;
use self::postgres::{Database, Problem};
use self::private::Rules;
use self::query_file::{Defaults, QueryFile, Route, Source};
use self::render::{MARKER, Schemas, Settings};
use self::typed::Typed;
pub use self::types::Limits;
use self::types::{Enums, RustType};
use super::add::{self, FileChange, declare_module, file_changes, relative, rust_path};
use super::config::{Config, Installed};
use super::detect::{Package, Workspace};
use super::plan::Plan;
use super::registry::Dependency;
use super::{Failure, Outcome, declare, dependencies, env_file};

/// The registry module with the error type of the handlers.
const ERROR_MODULE: &str = "query-error";

const SALVO_VERSIONS: &str = ">=2.0.0-rc.3, <3";

pub const EXAMPLES: &str = include_str!("examples.toml");

const HELP: &str = r#"For a new table, `salvo generate --table posts` writes `queries/posts.toml` with five
routes: list, get, create, update and delete. It follows the settings below, so set those up first: a column under
[generate.params], such as `user_id`, says whose a row is, and without one every user who is logged in can do all of it.
Then change the file as you like, and run `salvo generate` after every change.

Each file in `queries/` becomes one Rust module. In `queries/users.toml`:

  [list_users]
  summary = "Finds users by name"
  route = "GET /users"
  returns = "page"
  row = "User"
  sort = ["-id", "name"]
  sql = '''
  select id, name, bio from users
  where :keyword?::text is null or name ilike '%' || :keyword || '%'
  '''

  [create_user]
  route = "POST /users"
  returns = "one"
  row = "User"
  params.id = "uuidv7"
  check.name = { min = 1, max = 100 }
  sql = "insert into users (id, name, bio) values (:id, :name, :bio?) returning id, name, bio"

  [update_user]
  route = "PATCH /users/{id}"
  sql = '''
  update users set name = coalesce(:name?, name), bio = case when :bio.sent then :bio else bio end
  where id = :id
  '''

What the client sends and gets is exactly what the SQL names. A parameter or column that is not there does not
exist for the client, and other fields in the request are ignored.

Joins, lists and batches. `salvo generate --examples` prints complete queries for all of this: pages, reading from
several tables, creating, updating, upserting and deleting many rows, and saving a row together with its children.
  u.id as "author.id", u.name as "author.name"
           An object `author`. After a left join it is null when there is no such row. Select a column that is
           never null otherwise, such as the id, or nobody can tell.
  array(select c.id, c.body from comments c where …) as comments
           A list of objects. It has to be a column of the result itself. With one column, as in
           `array(select t.name …) as tags`, it is a list of plain values.
  insert into posts (title, body) select p.title, p.body? from :posts p
           `:posts` is a list of objects from the client, here {"posts": [{"title": "…", "body": "…"}]}. In the SQL it
           is a table with the fields that the SQL names, for `from`, `join` and `using` in any statement. One
           statement handles the whole list, so it is fast, and either all of it happens or nothing. The list
           itself cannot be optional, a client that has nothing sends [].
  where id = any(:ids)
           A list of single values.
  order by id for update
           Requests that change many rows lock them in the same order this way, as in the examples. Otherwise two of
           them can end in a deadlock, and one answers 409.
A request with a list may have 1 MiB, others 64 KiB. The hoop `salvo::http::request::SecureMaxSize` changes that.

Keys:
  sql      `:name` is a parameter, `:name?` one that may be left out and is then null. `coalesce(:name?, name)`
           keeps the old value then. It also does for a null in the JSON body, so to let clients clear a value,
           ask with `:bio.sent` whether there was one, as above.
           In a route, the columns that it returns need names: `*` and whole rows, as in `json_agg(posts)`, are
           refused, unless they come from a subquery that has the names.
  returns  "one" (404 without a row), "many", or "page". When the SQL returns no columns, "count" answers how many
           rows changed, as in {"count": 2}. Without `returns` the route then answers 204, or 404 when it has a
           parameter in the path and no row matched. With a list of objects it is always 204, use "count" to tell.
           "page" answers {"items": […], "total": 57} for ?page=2&size=50. It adds `limit` and `offset` to the SQL.
           A page has 20 rows and at most 100, unless `page = { size = 50, max = 500 }` says something else.
  sort     Columns of the result that the client can sort by: `sort = ["-id", "name"]` allows ?sort=name and
           ?sort=-name, which is descending. The first is the default, and the others end with it, so start with
           something unique. It writes the `order by`, null comes last. For "page" and "many".
  check    What the client may send, else the route answers 400 and names the field. `check.title = { min = 1, max = 200 }`
           is about the characters in a text (for `min` without spaces at its ends), the items in a list, or the
           value of a number. In a list of objects, `check.posts.max = 100` is for the list and
           `check.posts.title = { max = 200 }` for a field.
  route    Method and path. Parameters come from the path, then from the query string (GET, DELETE)
           or the JSON body (POST, PUT, PATCH). Without a route there is only a query function.
  summary  What it does, for the function and the API docs.
  row      Name of the row struct. Queries in one file that return the same columns can share it.
  login    `login = true` makes the route answer 401 without a login, also when the SQL has no `:user_id`. The output of
           `salvo generate` says for each route whether it is "login" or "public".
  hoops    Hoops for this route: `hoops = ["crate::auth::require_admin"]`, or calls like
           "crate::hoops::rate_limit::per_minute(10)". At the top of a file, before the first query, they are for
           all its routes. A hoop that turns someone down renders an answer and calls `ctrl.skip_rest()`.
  params   Only with a route: parameters that the client must not choose.
           "login"   the id of the user who is logged in, 401 without a login. Limits a query to the user's own
                     rows: `where id = :id and user_id = :user_id`
           "uuidv7"  a new id. For each object in a list: `params.posts.id = "uuidv7"`
           a path    a function of yours, e.g. "crate::auth::tenant_id". It is a `fn(&Depot) -> Option<T>`,
                     and none means 401
           "client"  the client may choose, although [generate.params] in salvo.toml says something else
  allow_private  Columns that this route returns although they are private in salvo.toml.

Types come from the database in DATABASE_URL. It needs the current tables, which `salvo generate` does not create: write
them in `migrations/0001_<name>.sql` and run `cargo run -- migrate` in a project from `salvo new`, elsewhere
`sqlx migrate run` from sqlx-cli, or `sqlx::migrate!().run(&pool)` in `main`. Queries are prepared there but never
executed. `numeric` is text in JSON, "9.99", so that no digit gets lost. End a column alias with `!` or `?` to overrule
whether it can be null, as in `sum(price) as "total!"`. An array becomes a `Vec<T>` and must not contain null: collect with
`array_agg(x) filter (where x is not null)`. In a slice, put a space between the colon and a
parameter: `tags[1: :last]`.

Settings in salvo.toml, all optional:
  [generate]
  queries = "queries"             # relative to salvo.toml
  output = "src/queries"          # relative to the crate
  login = "crate::auth::user_id"  # fn(&Depot) -> Option<T>, found by itself with `salvo add jwt-auth`
  # Columns that no route may return, also under another name or inside an expression. Queries without a route
  # may, but their structs leave them out of JSON. SQL that is too unusual to follow counts as private. What a view
  # or an SQL function does inside is not looked into.
  private = ["password_hash", "posts.internal_note"]

  # `params` for every query with a route, so that nobody forgets it. Set these two up first.
  [generate.params]
  user_id = "login"
  tenant_id = "crate::auth::tenant_id"

  # `check` for the body of every request that has such a field. In a query, `check.title = { max = 50 }` changes
  # only the `max` for it, and `check.title = {}` turns both off.
  [generate.check]
  title = { min = 1, max = 200 }"#;

#[derive(clap::Args, Debug)]
#[command(after_long_help = HELP)]
pub struct Args {
    /// Only fail if the generated code is out of date, e.g. in CI
    #[arg(long)]
    check: bool,
    /// Postgres database with the current schema [default: DATABASE_URL, also from .env]
    #[arg(long, value_name = "URL")]
    database_url: Option<String>,
    /// Write a query file for this table first: list, get, create, update and delete. Can be used
    /// several times
    #[arg(long, value_name = "NAME", conflicts_with = "check")]
    table: Vec<String>,
    /// Print complete queries for pages, joins, lists and batches, with the JSON that clients send
    /// and get
    #[arg(long, conflicts_with_all = ["check", "database_url", "table", "json"])]
    pub examples: bool,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Serialize)]
pub struct Report {
    status: Status,
    /// E.g. `crate::queries`.
    module: String,
    queries: Vec<Generated>,
    files: Vec<FileChange>,
    dependencies: Vec<String>,
    notes: Vec<String>,
    next: Vec<String>,
}

#[derive(Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Generated,
    UpToDate,
}

#[derive(Serialize)]
struct Generated {
    /// E.g. `users::list_users`.
    function: String,
    route: Option<String>,
    /// Whether the route answers 401 without a login. Only for a route.
    #[serde(skip_serializing_if = "Option::is_none")]
    login: Option<bool>,
    /// Hoops of its own and of its file.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hoops: Vec<String>,
}

impl Generated {
    /// Who may use the route: `login, require_admin`
    fn access(&self) -> String {
        let login = (self.login == Some(true)).then_some("login");
        let hoops = self.hoops.iter().map(|hoop| {
            let path = hoop.split('(').next().unwrap_or(hoop);
            let start = path.rfind("::").map_or(0, |at| at + 2);
            &hoop[start..]
        });
        let all: Vec<_> = login.into_iter().chain(hoops).collect();
        if all.is_empty() {
            "public".into()
        } else {
            all.join(", ")
        }
    }
}

pub fn run(args: &Args) -> Result<Report> {
    let (root, config) = Config::find()?;
    if let Some(database) = config
        .database
        .as_deref()
        .filter(|name| *name != "postgres")
    {
        return Err(Failure::error(
            "UNSUPPORTED_DATABASE",
            format!("salvo generate needs Postgres, this project uses {database}"),
        ));
    }
    let workspace = Workspace::load(&root)?;
    let package = workspace.package(&config.package)?;
    let defaults = Defaults {
        sources: default_sources(&config)?,
        checks: config.generate.check.clone(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut written = Written::default();
    if !args.table.is_empty() {
        let url = database_url(args, &root, package)?;
        for (path, text) in runtime.block_on(drafts(&args.table, &url, &root, &config))? {
            written.write(path, &text)?;
        }
    }
    let files = read_files(&root, &config, &defaults)?;
    let url = database_url(args, &root, package)?;
    let mut enums = Enums::new();
    let typed = runtime.block_on(describe(&files, &url, &config.generate.private, &mut enums))?;

    let mut plan = Plan::default();
    let mut added = Vec::new();
    let mut next = Vec::new();
    if !args.table.is_empty() {
        next.push(format!(
            "Read the new files in {}/ and change what does not fit: who may use a route, which columns it takes and \
             returns, and what clients can sort by. Then run `salvo generate` again.",
            config.generate.queries
        ));
    }
    let has_routes = files
        .iter()
        .any(|file| file.queries.iter().any(|query| query.route.is_some()));
    let error_module = match config.modules.get(ERROR_MODULE) {
        _ if !has_routes => None,
        Some(installed) => {
            let source = std::fs::read_to_string(root.join(&installed.path)).unwrap_or_default();
            if render::has_checks(typed.iter().flatten()) && !source.contains("InvalidFields") {
                return Err(Failure::error(
                    "OLD_MODULE",
                    "checks and pages need `InvalidFields` in query-error. Run `salvo update query-error` to get it",
                ));
            }
            Some(module_path(&root, package, installed)?)
        }
        None => {
            let module = add::install(
                &mut plan,
                &root,
                &config,
                &workspace,
                ERROR_MODULE,
                None,
                None,
            )?;
            added.extend(module.dependencies);
            next.extend(module.next);
            Some(module.module)
        }
    };
    let uses_login = typed
        .iter()
        .flatten()
        .any(|typed| typed.query.login || typed.uses(&Source::Login));
    let bearer = config.generate.login.is_none() && config.modules.contains_key("jwt-auth");
    let login_type = typed.iter().flatten().find_map(Typed::login_type);
    let settings = Settings {
        login_type: login_type.or_else(|| bearer.then(|| "String".to_owned())),
        error_module,
        login: uses_login
            .then(|| login(&root, &config, package))
            .transpose()?,
        bearer,
        schemas: Schemas::new(&files, &typed, &enums),
    };

    let output = package.directory().join(&config.generate.output);
    let code = render(&files, &typed, &enums, &config, &settings)?;
    write_code(&mut plan, &root, package, &output, code)?;
    let queries: Vec<_> = typed.iter().flatten().collect();
    let crates = require_crates(&mut plan, &workspace, package, &queries, has_routes)?;
    // The error module needs some of the same crates, with fewer features.
    let name = |text: &String| text.split(' ').next().map(str::to_owned);
    added.retain(|old| !crates.iter().any(|new| name(new) == name(old)));
    added.extend(crates);

    let name = output.file_name().unwrap_or_default().to_string_lossy();
    let parent = output.parent().unwrap_or(&output);
    let module = rust_path(package, parent, &name)?;
    if declare_output(&mut plan, package, parent, &name)? && has_routes {
        for step in add::setup_steps(package, true, true) {
            if !next.contains(&step) {
                next.push(step);
            }
        }
        let needs_login = typed.iter().flatten().any(Typed::needs_login);
        next.extend(mounting_steps(&module, &settings, needs_login));
    }

    let mut changes = file_changes(&plan, &root);
    if args.check && !changes.is_empty() {
        let paths: Vec<_> = changes.into_iter().map(|change| change.path).collect();
        return Err(Failure::error(
            "OUT_OF_DATE",
            format!("run `salvo generate`, it would change {}", paths.join(", ")),
        ));
    }
    plan.apply()?;
    changes.splice(0..0, written.keep(&root));
    Ok(Report {
        status: if changes.is_empty() {
            Status::UpToDate
        } else {
            Status::Generated
        },
        module,
        queries: files
            .iter()
            .flat_map(|file| {
                file.queries.iter().map(|query| Generated {
                    function: format!("{}::{}", file.name, query.name),
                    route: query
                        .route
                        .as_ref()
                        .map(|route| format!("{} {}", route.method, route.path)),
                    login: query.route.is_some().then(|| query.needs_login()),
                    hoops: match &query.route {
                        Some(_) => file.hoops.iter().chain(&query.hoops).cloned().collect(),
                        None => Vec::new(),
                    },
                })
            })
            .collect(),
        files: changes,
        dependencies: added,
        notes: unused(&defaults, &files),
        next,
    })
}

/// Query files that go away again when something fails later.
#[derive(Default)]
struct Written {
    paths: Vec<PathBuf>,
}

impl Written {
    fn write(&mut self, path: PathBuf, text: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::File::create_new(&path)?.write_all(text.as_bytes())?;
        self.paths.push(path);
        Ok(())
    }

    fn keep(&mut self, root: &Path) -> Vec<FileChange> {
        let paths = std::mem::take(&mut self.paths);
        let change = |path: PathBuf| FileChange {
            path: relative(root, &path),
            action: "create",
        };
        paths.into_iter().map(change).collect()
    }
}

impl Drop for Written {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The query files for new tables, by their path.
async fn drafts(
    tables: &[String],
    url: &str,
    root: &Path,
    config: &Config,
) -> Result<Vec<(PathBuf, String)>> {
    let context = draft::Context {
        private: &config.generate.private,
        params: config.generate.params.keys().map(String::as_str).collect(),
        checks: &config.generate.check,
        has_login: config.generate.login.is_some() || config.modules.contains_key("jwt-auth"),
    };
    let mut database = Database::connect(url).await?;
    let mut drafts: Vec<(PathBuf, String)> = Vec::new();
    for table in tables {
        let draft = Draft::new(table, &mut database, &context).await?;
        let path = root
            .join(&config.generate.queries)
            .join(format!("{}.toml", draft.name));
        if path.exists() || drafts.iter().any(|(other, _)| *other == path) {
            return Err(Failure::error(
                "FILE_EXISTS",
                format!(
                    "{} already exists. Nothing was changed. `--table` only writes the first version of a query file",
                    relative(root, &path)
                ),
            ));
        }
        drafts.push((path, draft.text));
    }
    Ok(drafts)
}

/// Names in the settings that nothing uses are likely misspelled, and then clients choose the value
/// or send what they like.
fn unused(defaults: &Defaults, files: &[QueryFile]) -> Vec<String> {
    let queries = files.iter().flat_map(|file| &file.queries);
    let params = queries.flat_map(|query| &query.sql.params);
    let params: Vec<_> = params
        .flat_map(|param| param.fields.iter().chain([param]))
        .collect();
    let sources = defaults.sources.keys().map(|name| (name, "params"));
    let checks = defaults.checks.keys().map(|name| (name, "check"));
    sources
        .chain(checks)
        .filter(|(name, _)| !params.iter().any(|param| param.name.eq_ignore_ascii_case(name)))
        .map(|(name, table)| {
            format!("No query uses `:{name}`, which is under [generate.{table}] in salvo.toml. Check its spelling.")
        })
        .collect()
}

fn mounting_steps(module: &str, settings: &Settings, needs_login: bool) -> [String; 3] {
    let (scheme, imports) = if settings.bearer && needs_login {
        (
            ".add_security_scheme(\"bearer\", SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)))",
            " `SecurityScheme` is in `salvo::oapi`, `Http` and `HttpAuthScheme` in `salvo::oapi::security`.",
        )
    } else {
        ("", "")
    };
    [
        format!(
            "Mount the routes with `.push({module}::router(pool))`, after \
             `let pool = sqlx::PgPool::connect(&std::env::var(\"DATABASE_URL\")?).await?;`. \
             The tables have to exist, `salvo generate` does not run migrations. Routes marked (public) need no login, \
             `login = true` in the query changes that."
        ),
        format!(
            "Handlers of your own can call the functions in `{module}` and return `{}::QueryError` too. They get the \
             pool with `depot.get_typed::<sqlx::PgPool>()` behind `.hoop(affix_state::inject(pool.clone()))`.",
            settings
                .error_module
                .as_deref()
                .unwrap_or("crate::query_error")
        ),
        format!(
            "To serve API docs for the finished `router`, build `let doc = OpenApi::new(\"My API\", \"1.0.0\"){scheme}\
             .merge_router(&router);` and add `.push(doc.into_router(\"/openapi.json\"))\
             .push(SwaggerUi::new(\"/openapi.json\").into_router(\"/docs\"))`.{imports}"
        ),
    ]
}

fn invalid(problems: &[String]) -> anyhow::Error {
    Failure::error("INVALID_QUERY", problems.join("\n"))
}

fn invalid_settings(problem: impl Display) -> anyhow::Error {
    Failure::error(
        "INVALID_SETTINGS",
        format!("[generate] in salvo.toml: {problem}"),
    )
}

/// Where parameters come from unless a query says something else.
fn default_sources(config: &Config) -> Result<BTreeMap<String, Source>> {
    let read = |(name, text): (&String, &String)| {
        let problem = match Source::parse(text) {
            Ok(Source::Uuidv7) => format!(
                "a new id is for queries that insert a row, write `params.{name} = \"uuidv7\"` there"
            ),
            Ok(Source::Client) => "\"client\" is only for a single query".to_owned(),
            Ok(source) => return Ok((name.clone(), source)),
            Err(error) => error.to_string(),
        };
        Err(invalid_settings(format!("params.{name}: {problem}")))
    };
    config.generate.params.iter().map(read).collect()
}

fn read_files(root: &Path, config: &Config, defaults: &Defaults) -> Result<Vec<QueryFile>> {
    let directory = root.join(&config.generate.queries);
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "toml")
        })
        .collect();
    paths.sort();
    if paths.is_empty() {
        return Err(Failure::error(
            "NO_QUERIES",
            format!(
                "no .toml files in {}/. `salvo generate --help` shows what they look like",
                config.generate.queries
            ),
        ));
    }

    let mut problems = Vec::new();
    let mut files = Vec::new();
    for path in &paths {
        let mut file = QueryFile::read(root, path, &mut problems)?;
        for query in &mut file.queries {
            if let Err(problem) = query.apply(defaults) {
                problems.push(format!("{} [{}]: {problem}", file.path, query.name));
            }
        }
        files.push(file);
    }
    check_routes(&files, &mut problems);
    if problems.is_empty() {
        Ok(files)
    } else {
        Err(invalid(&problems))
    }
}

fn check_routes(files: &[QueryFile], problems: &mut Vec<String>) {
    let mut earlier: Vec<(usize, &Route, String)> = Vec::new();
    for (index, file) in files.iter().enumerate() {
        for query in &file.queries {
            let Some(route) = &query.route else { continue };
            let place = format!("{} [{}]", file.path, query.name);
            for (other_index, other, other_place) in &earlier {
                if other.shape() == route.shape() {
                    problems.push(format!(
                        "{place}: {other_place} already answers {}",
                        route.shape()
                    ));
                } else if *other_index != index && other.hides(route) {
                    // Within one file the routes are sorted.
                    problems.push(format!(
                        "{place}: {other_place} would answer {} {} first, move both into one file",
                        route.method, route.path
                    ));
                }
            }
            earlier.push((index, route, place));
        }
    }
}

fn database_url(args: &Args, root: &Path, package: &Package) -> Result<String> {
    let from_file = || {
        [root, package.directory()]
            .into_iter()
            .find_map(|directory| {
                let text = std::fs::read_to_string(directory.join(".env")).ok()?;
                env_file::get(&text, "DATABASE_URL")
            })
    };
    let url = args
        .database_url
        .clone()
        .or_else(|| std::env::var("DATABASE_URL").ok())
        .or_else(from_file)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            Failure::error(
                "NO_DATABASE_URL",
                "set DATABASE_URL, in the environment or in .env, to a Postgres database with the current schema",
            )
        })?;
    if !url.starts_with("postgres://") && !url.starts_with("postgresql://") {
        return Err(Failure::error(
            "UNSUPPORTED_DATABASE",
            "salvo generate needs Postgres, DATABASE_URL must start with postgres://",
        ));
    }
    Ok(url)
}

/// One list per file. Reports the problems of all queries together.
async fn describe<'a>(
    files: &'a [QueryFile],
    url: &str,
    private: &[String],
    enums: &mut Enums,
) -> Result<Vec<Vec<Typed<'a>>>> {
    let mut database = Database::connect(url).await?;
    let tables = database.tables().await?;
    let rules = Rules::new(private, tables)
        .map_err(|error| invalid_settings(format!("private: {error}")))?;
    let mut problems = Vec::new();
    let mut typed = Vec::new();
    for file in files {
        let mut queries = Vec::new();
        for query in &file.queries {
            match Typed::new(query, &mut database, &rules, enums).await {
                Ok(query) => queries.push(query),
                Err(Problem::Query(problem)) => {
                    problems.push(format!("{} [{}]: {problem}", file.path, query.name));
                }
                Err(Problem::Database(error)) => return Err(error),
            }
        }
        typed.push(queries);
    }
    if problems.is_empty() {
        Ok(typed)
    } else {
        Err(invalid(&problems))
    }
}

/// The function that returns the id of the user who is logged in.
fn login(root: &Path, config: &Config, package: &Package) -> Result<String> {
    if let Some(function) = &config.generate.login {
        return Ok(function.clone());
    }
    if let Some(installed) = config.modules.get("jwt-auth") {
        let source = std::fs::read_to_string(root.join(&installed.path)).unwrap_or_default();
        if source.contains("fn user_id") {
            let module = module_path(root, package, installed)?;
            return Ok(format!("{module}::user_id"));
        }
        return Err(Failure::error(
            "NO_LOGIN",
            "a query uses \"login\", which needs `user_id` in jwt-auth. Run `salvo update jwt-auth` to get it",
        ));
    }
    Err(Failure::error(
        "NO_LOGIN",
        "a query uses \"login\", so salvo.toml has to say who is logged in. Under [generate], set `login` to the path \
         of a `fn(&Depot) -> Option<T>` that returns the user's id, or run `salvo add jwt-auth`",
    ))
}

fn module_path(root: &Path, package: &Package, installed: &Installed) -> Result<String> {
    let path = root.join(&installed.path);
    let name = path.file_stem().unwrap_or_default().to_string_lossy();
    rust_path(package, path.parent().unwrap_or(root), &name)
}

/// File names with their contents.
fn render(
    files: &[QueryFile],
    typed: &[Vec<Typed>],
    enums: &Enums,
    config: &Config,
    settings: &Settings,
) -> Result<Vec<(String, String)>> {
    let mut code = Vec::new();
    let mut problems = Vec::new();
    let mut modules = Vec::new();
    for (file, queries) in files.iter().zip(typed) {
        modules.push((file, queries.as_slice()));
        match render::query_file(file, queries, settings) {
            Ok(text) => code.push((format!("{}.rs", file.name), text)),
            Err(found) => problems.extend(found),
        }
    }
    match render::root(&modules, &config.generate.queries, enums, settings) {
        Ok(text) => code.push(("mod.rs".into(), text)),
        Err(found) => problems.extend(found),
    }
    if problems.is_empty() {
        Ok(code)
    } else {
        Err(invalid(&problems))
    }
}

/// Plans the generated files, and the removal of those whose query file is gone.
fn write_code(
    plan: &mut Plan,
    root: &Path,
    package: &Package,
    output: &Path,
    code: Vec<(String, String)>,
) -> Result<()> {
    let old: Vec<PathBuf> = std::fs::read_dir(output)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|extension| extension == "rs"))
        .collect();
    for path in old {
        let name = path.file_name().unwrap_or_default();
        if code.iter().all(|(new, _)| name != new.as_str())
            && plan
                .read(&path)?
                .is_some_and(|text| text.starts_with(MARKER))
        {
            plan.delete(path)?;
        }
    }
    for (name, text) in code {
        let path = output.join(name);
        let text = format_code(package, &text).unwrap_or(text);
        if let Some(existing) = plan.read(&path)? {
            if !existing.starts_with(MARKER) {
                return Err(Failure::error(
                    "FILE_EXISTS",
                    format!(
                        "{} already exists and was not generated. Nothing was changed. \
                         Set `output` under [generate] in salvo.toml to another directory",
                        relative(root, &path)
                    ),
                ));
            }
            // The project may format with options that only a nightly rustfmt knows.
            if format_code(package, &existing).as_ref() == Some(&text) {
                continue;
            }
        }
        plan.write(path, text)?;
    }
    Ok(())
}

/// Formats the way `cargo fmt` does in this crate. `None` without rustfmt.
fn format_code(package: &Package, code: &str) -> Option<String> {
    let mut rustfmt = Command::new("rustfmt")
        .args(["--edition", &package.edition])
        .current_dir(package.directory())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // rustfmt reads everything before it writes, so this cannot block on a full pipe.
    rustfmt.stdin.take()?.write_all(code.as_bytes()).ok()?;
    let output = rustfmt.wait_with_output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// Returns `true` if the crate did not have the module yet.
fn declare_output(plan: &mut Plan, package: &Package, parent: &Path, name: &str) -> Result<bool> {
    let root_file = package.root_file()?;
    let owner = if parent == package.source_directory()? {
        root_file.to_owned()
    } else {
        let candidates = [parent.join("mod.rs"), parent.with_extension("rs")];
        let existing = candidates.iter().find(|path| path.is_file());
        existing.unwrap_or(&candidates[0]).clone()
    };
    let source = plan.read(&owner)?.unwrap_or_default();
    if declare::is_inline(&source, name)? {
        return Err(Failure::error(
            "INLINE_MODULE",
            format!(
                "{} already has the code of a `mod {name}`. Nothing was changed. \
                 Set `output` under [generate] in salvo.toml to another directory",
                owner.display()
            ),
        ));
    }
    if declare::declares(&source, name)? {
        return Ok(false);
    }
    declare_module(plan, package, parent, name)?;
    Ok(true)
}

/// The crates that the generated code uses.
fn require_crates(
    plan: &mut Plan,
    workspace: &Workspace,
    package: &Package,
    queries: &[&Typed],
    has_routes: bool,
) -> Result<Vec<String>> {
    let types: Vec<_> = queries.iter().flat_map(|typed| typed.types()).collect();
    let uses = |wanted: &[RustType]| types.iter().any(|ty| wanted.contains(ty));
    let time = uses(&[
        RustType::DateTime,
        RustType::NaiveDateTime,
        RustType::NaiveDate,
        RustType::NaiveTime,
    ]);
    let (uuid, json, decimal) = (
        uses(&[RustType::Uuid]),
        uses(&[RustType::Json]),
        uses(&[RustType::Decimal]),
    );

    let mut sqlx = vec!["postgres"];
    match package.dependency("sqlx") {
        // The project decides about the runtime and TLS once it has sqlx.
        None => sqlx.extend(["runtime-tokio", "tls-rustls"]),
        Some(found) if !found.uses_default_features => {
            if !found.features.iter().any(|feature| feature == "macros") {
                sqlx.push("derive");
            }
            let sends_json = queries.iter().any(|typed| typed.uses_json());
            sqlx.extend((json || sends_json).then_some("json"));
        }
        Some(_) => {}
    }
    sqlx.extend(uuid.then_some("uuid"));
    sqlx.extend(time.then_some("chrono"));
    sqlx.extend(decimal.then_some("rust_decimal"));

    let mut wanted = vec![
        ("sqlx", "0.9", ">=0.8, <0.10", sqlx),
        ("serde", "1", "^1", vec!["derive"]),
    ];
    // Salvo describes these types in the API docs only with features of its own crate for them. The
    // version has to be the one that the project's Salvo brings along.
    let mut documented = Vec::new();
    documented.extend(uuid.then_some("uuid"));
    documented.extend(time.then_some("chrono"));
    documented.extend(decimal.then_some("decimal"));
    let found = package
        .dependency("salvo")
        .map(|salvo| salvo.req.to_string());
    let salvo = found.as_deref().filter(|version| *version != "*");
    let salvo = salvo.map_or("2.0.0-rc.3", |version| version.trim_start_matches('^'));
    if has_routes {
        let features = vec!["affix-state", "oapi"];
        wanted.push(("salvo", "2.0.0-rc.3", SALVO_VERSIONS, features));
        if !documented.is_empty() {
            wanted.push(("salvo-oapi", salvo, SALVO_VERSIONS, documented));
        }
    }
    if uuid {
        wanted.push(("uuid", "1", "^1", vec!["serde", "v7"]));
    }
    if time {
        wanted.push(("chrono", "0.4", "^0.4", vec!["serde"]));
    }
    if json {
        wanted.push(("serde_json", "1", "^1", vec![]));
    }
    if decimal {
        wanted.push(("rust_decimal", "1", "^1", vec!["serde"]));
    }
    let wanted: Vec<(String, Dependency)> = wanted
        .into_iter()
        .map(|(name, version, supports, features)| {
            let dependency = Dependency {
                version: version.into(),
                supports: VersionReq::parse(supports).context("invalid version")?,
                features: features.into_iter().map(str::to_owned).collect(),
            };
            Ok((name.to_owned(), dependency))
        })
        .collect::<Result<_>>()?;

    let all = wanted.iter().map(|(name, wanted)| (name, wanted, false));
    dependencies::check(package, all)?;
    let mut added = Vec::new();
    for (name, wanted) in &wanted {
        added.extend(dependencies::require(
            plan, workspace, package, name, wanted, false,
        )?);
    }
    Ok(added)
}

impl Outcome for Report {}

impl Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Status::Generated => write!(f, "Generated {}", self.module)?,
            Status::UpToDate => write!(f, "{} is up to date", self.module)?,
        }
        for query in &self.queries {
            write!(f, "\n  {}", query.function)?;
            if let Some(route) = &query.route {
                write!(f, "  {route}  ({})", query.access())?;
            }
        }
        if !self.files.is_empty() {
            writeln!(f)?;
        }
        for file in &self.files {
            write!(f, "\n  {:<6}  {}", file.action, file.path)?;
        }
        if !self.dependencies.is_empty() {
            write!(f, "\n  crates  {}", self.dependencies.join(", "))?;
        }
        for note in &self.notes {
            write!(f, "\n\nNote: {note}")?;
        }
        if !self.next.is_empty() {
            write!(f, "\n\nNext:")?;
        }
        for (index, step) in self.next.iter().enumerate() {
            write!(f, "\n  {}. {step}", index + 1)?;
        }
        Ok(())
    }
}
