<div align="center">
    <img alt="Savlo" width="132" src="https://salvo.rs/images/logo-text.svg" />
</div>
<div align="center">
    <a href="https://github.com/salvo-rs/salvo-cli/actions">
        <img alt="build status" src="https://github.com/salvo-rs/salvo-cli/actions/workflows/rust.yml/badge.svg?branch=main" />
    </a>
    <a href="https://crates.io/crates/salvo-cli">
        <img alt="crates.io" src="https://img.shields.io/crates/v/salvo-cli" />
    </a>
    <a href="https://crates.io/crates/salvo-cli">
        <img alt="Download" src="https://img.shields.io/crates/d/salvo-cli.svg" />
    </a>
    <img alt="License" src="https://img.shields.io/crates/l/salvo-cli.svg" />
</div>

## Introduction

Salvo CLI, a tool for the [Salvo](https://github.com/salvo-rs/salvo) web framework, creates clean, easy-to-read code, saving you time for the more enjoyable aspects of life.

If you've got a knack for making  CLI even better, or if you've noticed a few quirks that could use some attention, don't be shy! Drop us an issue, we welcome your insights. 
## Installation

```bash
cargo install salvo-cli
```

## Usage

To create a new Salvo project, use the new command followed by the name of your project:

```bash
//use the local language
salvo new project_name

// Use English
salvo new project_name --lang=en

// 使用简体中文
salvo new project_name --lang=zh

// 使用繁體中文
salvo new project_name --lang=zh_TW

// Utilisez le français
salvo new project_name --lang=fr

// 日本語を使用する
salvo new project_name --lang=ja

// Usa el español
salvo new project_name --lang=es

// Verwenden Sie Deutsch
salvo new project_name --lang=de

// Используйте русский
salvo new project_name --lang=ru

// Usa l `italiano
salvo new project_name --lang=it

// Use o português
salvo new project_name --lang=pt

// 한국어를 사용하십시오
salvo new project_name --lang=ko

// Bruk norsk
salvo new project_name --lang=no

// Notaðu íslensku
salvo new project_name --lang=is

// Використовуйте українську
salvo new project_name --lang=uk

// ใช้ภาษาไทย
salvo new project_name --lang=th

// Χρησιμοποιήστε την ελληνική
salvo new project_name --lang=el

// Brug dansk
salvo new project_name --lang=da
```

## Add modules to an existing project

`salvo add` copies a module's source into your project and wires it up. The code is yours to edit from then on.
Modules target Salvo 2.0.

```bash
salvo init                       # once: detects your crate, hoops directory and error type, writes salvo.toml
salvo list                       # which modules there are
salvo add jwt-auth --dry-run     # shows every file that would change
salvo add jwt-auth               # adds the source, crates, environment variables and `mod` lines
salvo diff                       # what you changed, and what is new in the registry since you added it
salvo update                     # merges what is new into your copy, keeping your changes
```

| Module | What it does |
| :-- | :-- |
| `jwt-auth` | Signed bearer tokens: `issue`, a hoop that reads the caller, and a hoop that requires a login |
| `rate-limit` | Requests per client and minute, with `Retry-After`. Sees the real client behind a trusted proxy |
| `query-error` | What the API from `salvo generate` answers when a request fails. Added by itself when needed |
| `s3` | Files in S3 or compatible storage: put, get, delete, and signed URLs for uploads and downloads from a browser |

There is no module for request ids and access logs, because Salvo has both: enable the `request-id` and `logging`
features and add `.hoop(RequestId::new()).hoop(Logger::new())`.

`salvo add` ends with the steps only you can do, such as choosing which routes need a login. It never overwrites a
file it did not create: if the name is taken, pick another with `--as`. When something does not fit, such as an
unsupported Salvo version, it reports why and changes nothing.

When you and the registry changed the same lines, `salvo update` leaves conflict markers in the file, as `git merge`
does.

Commit `salvo.toml` and `.salvo/`. The latter keeps each module as it was installed, so that `salvo diff` and
`salvo update` can tell your changes from new ones.

## Generate an API from SQL

`salvo generate` turns SQL into the structs that go in and out, a function per query, handlers, a router and API docs.
It works like sqlc, for [sqlx](https://github.com/launchbadge/sqlx) and Postgres. Write the queries in `queries/users.toml`:

```toml
[list_users]
summary = "Finds users by name, newest first"
route = "GET /users"
returns = "many"
row = "User"
sql = '''
select id, name, bio from users
where :keyword?::text is null or name ilike '%' || :keyword || '%'
order by id desc limit least(coalesce(:limit?, 20), 100)
'''

[create_user]
route = "POST /users"
returns = "one"
row = "User"
params.id = "uuidv7"
sql = "insert into users (id, name, bio) values (:id, :name, :bio?) returning id, name, bio"

[my_orders]
route = "GET /orders"
returns = "many"
params.user_id = "login"
sql = "select id, amount from orders where user_id = :user_id"
```

```bash
salvo generate            # writes src/queries/, reads types from the database in DATABASE_URL
salvo generate --check    # for CI: fails if someone forgot to run it
salvo generate --help     # every key, with examples
```

Then mount `queries::router(pool)`, or call `queries::users::create_user(&pool, &params)` yourself, also inside a
transaction. A query without a `route` only gets the function.

- `:name` is a parameter and `:name?` one that may be left out. Values come from the path, then from the query string
  or the JSON body, where `null` and left out are the same.
- `returns = "one"` answers 404 when no row matched. A query that returns nothing answers 204, or 404 when its path has a
  parameter and no row matched.
- `params` marks values that the client must not choose: `"login"` is the id of the user who is logged in, `"uuidv7"` a
  new id. If the table has `default uuidv7()` (Postgres 18), leave the id out of the SQL instead.
- Types, including enums, and whether a column can be null come from the database. Queries are prepared there but never
  executed. A column on the far side of an outer join becomes an `Option`, and so does an expression unless it is
  known to have a value. End an alias with `!` or `?` to overrule that, as in `sum(price) as "total!"`.
- A generated route is as open as its SQL. Filter by `:user_id` where a row belongs to a user, or add a hoop that
  requires a login to the router of that file: `queries::orders::router(pool).hoop(require_auth)`.
- Commit the generated code, but change the query file instead of the code. What is yours to edit is
  `src/query_error.rs`, which decides what a failed request answers.

Building the project needs no database.

### API docs

The generated endpoints describe themselves for OpenAPI: parameters, bodies, enums, which values can be null, who needs
a login, and what errors look like. Serve the document and a page to try it out next to your router:

```rust
use salvo::oapi::SecurityScheme;
use salvo::oapi::security::{Http, HttpAuthScheme};
use salvo::prelude::*;

let router = Router::new()
    .hoop(hoops::jwt_auth::jwt_auth)
    .push(queries::router(pool));
let doc = OpenApi::new("My API", "1.0.0")
    .add_security_scheme("bearer", SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)))
    .merge_router(&router);
let router = router
    .push(doc.into_router("/openapi.json"))
    .push(SwaggerUi::new("/openapi.json").into_router("/docs"));
```

Your own handlers appear there too if they use `#[endpoint]` instead of `#[handler]`. The document is public like any
other route, so leave it out or put it behind a hoop if outsiders should not see it.

### For scripts and AI agents

An agent needs to know one thing, for example from your `AGENTS.md`: "This project uses the salvo CLI, start with
`salvo --help`." From there each command explains itself: `salvo list` says what can be added, `salvo <command> --help`
has examples and what to do when it fails, and results end with the steps that are left.

Only `salvo new` prompts. Every other command takes `--json` and then prints a single JSON document to stdout, also when
it fails: `{"error": {"code": "FILE_EXISTS", "message": "..."}}`. Exit codes: `0` done, `1` failed, `2` wrong arguments
(explained on stderr, not as JSON), `3` run `salvo init` first, `4` a file is in the way, `5` updated, with conflicts to
resolve.

### Your own registry

`salvo add <name> --from <dir>` takes modules from a directory, such as a checkout of a private repository. Each
module is `<name>/module.toml` and `<name>/module.rs`. See [`registry/jwt-auth`](registry/jwt-auth) for an example.

### JWT signing keys

`salvo new` generates an independent signing key in the project's Git-ignored
`.jwt.toml`. After cloning or when deploying, supply a persistent random key
using `APP_JWT__SECRET` or the `jwt.secret` field in a private configuration
selected with `APP_CONFIG`. Use the same key across replicas of one application.

For an application generated by an older CLI, replace the template signing key
in its own `[jwt]` configuration with a private random value containing at least
32 bytes of entropy. Users will need to sign in again after rotation.

## Update

```bashs
cargo install --force salvo-cli
```

### Feature Development Plan

| Status |                                        Plan                                        |
| :----: | :--------------------------------------------------------------------------------: |
|   ✅   |                                  web api template                                  |
|   ✅   |                                 web site template                                  |
|   ✅   | Template with SQLx, SeaORM, Diesel, Rbatis (support for SQLite, PostgreSQL, MySQL) |
|   ✅   |                                jwt,cors... middleware                              |
|   ✅   |                                Support for MongoDB                                 |
|   ⏳   |                                command:salvo run                                   |
|   ⏳   |                                  Support for docker                                |
|   ⏳   | More integrations with good crates (validation, permissions or others?)            |
|   ⏳   | Split into multiple crates for clearer code organization                           |

## License

This project is licensed under the Apache-2.0 License.

## Contributing

Contributions are welcome! Please feel free to submit a Pull Request.

### Creating projects offline

`salvo new` renders the embedded templates without querying a version registry.
Use your package manager to update the CLI. Building the generated application
may still require downloading its dependencies.

Generation uses a temporary directory beside the destination. An existing
project is never replaced, and a failed render can be retried with the same
name. Git initialization is best effort.
