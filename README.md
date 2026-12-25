<div align="center">
    <img alt="Salvo" width="132" src="https://salvo.rs/images/logo-text.svg" />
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

# Salvo CLI

The command line tool for the [Salvo](https://github.com/salvo-rs/salvo) web framework. Use it while you develop, not
only on the first day:

- **`salvo new`** creates an API that runs: Salvo 2.0, [sqlx](https://github.com/launchbadge/sqlx), Postgres, logins,
  migrations, API docs and tests.
- **`salvo generate`** turns SQL into structs, query functions, handlers, routes and API docs, again and again as the SQL
  changes.
- **`salvo add`** puts features such as rate limits or file storage into your project, as source code that you own.

No command asks questions, so scripts and AI agents can use all of them.

## Install

```bash
cargo install salvo-cli    # the same command updates it
```

Or copy this to your AI agent, in an empty directory or in a project with Salvo 2.0:

```text
Install the salvo CLI with `cargo install salvo-cli`, learn it from `salvo --help` and the `--help` of each command you need, use it for the API in this project, and make sure that AGENTS.md says: "This project uses the salvo CLI (`cargo install salvo-cli`), start with `salvo --help`."
```

`salvo new` and `salvo update` say when there is a newer version, because it brings the template and the modules. They
ask the source that Cargo installs from: with a mirror such as rsproxy.cn in `~/.cargo/config.toml`, you hear of a
version once the mirror has it. Both work without a network, and `SALVO_SKIP_UPDATE_CHECK=1` turns the question off.

## Start a project

```bash
salvo new my-api               # or `salvo new .` in an empty directory
cd my-api
docker compose up -d --wait    # starts Postgres. For another server, change DATABASE_URL in .env
cargo run                      # applies the migrations and serves http://127.0.0.1:8008/docs
```

There is one template. Users can sign up and log in, passwords are hashed with Argon2, ids are UUIDv7, and requests are
logged with an id. `cargo test` gives every test a database of its own. `AGENTS.md` tells people and AI agents how to
work on the project.

```text
migrations/       tables, applied when the server starts or with `cargo run -- migrate`
queries/          your SQL and its routes
src/queries/      what `salvo generate` makes of it
src/auth.rs       sign-up and login
src/main.rs       startup, the router, API docs
```

To use the other commands in a project that exists already, run `salvo init` in it once. It needs Salvo 2.0, detects
the crate, the hoops directory and the error type, and writes `salvo.toml`.

## Generate an API from SQL

It works like sqlc, for sqlx and Postgres. First the table, for example in `migrations/0002_posts.sql`. Apply it with
`cargo run -- migrate`, or however your project does that:

```sql
create table posts (
    id uuid primary key,
    user_id uuid not null references users,
    title text not null,
    body text
);
```

Then the queries, in `queries/posts.toml`:

```toml
[list_posts]
summary = "Finds posts by title, newest first"
route = "GET /posts"
returns = "many"
row = "Post"
sql = '''
select id, title, body from posts
where :keyword?::text is null or title ilike '%' || :keyword || '%'
order by id desc limit least(coalesce(:limit?, 20), 100)
'''

[create_post]
route = "POST /posts"
returns = "one"
row = "Post"
params.id = "uuidv7"
sql = '''
insert into posts (id, user_id, title, body) values (:id, :user_id, :title, :body?)
returning id, title, body
'''

[update_post]
route = "PATCH /posts/{id}"
returns = "one"
row = "Post"
sql = '''
update posts set title = coalesce(:title?, title), body = case when :body.sent then :body else body end
where id = :id and user_id = :user_id
returning id, title, body
'''

[delete_post]
route = "DELETE /posts/{id}"
sql = "delete from posts where id = :id and user_id = :user_id"
```

```bash
salvo generate            # writes src/queries/, reads types from the database in DATABASE_URL
salvo generate --check    # for CI: fails if someone forgot to run it
salvo generate --help     # every key, with examples
```

That is all in a project from `salvo new`: the endpoints are under `/api` and in the API docs. In other projects, mount
`queries::router(pool)`. You can also call `queries::posts::create_post(&pool, &params)` yourself, inside a transaction
too. A query without a `route` only gets the function.

- `:name` is a parameter and `:name?` one that may be left out and is then null. Values come from the path, then from
  the query string or the JSON body. `:body.sent` is true when the client sent a value, and be it `null`, so
  `update_post` can clear the body, while `coalesce(:title?, title)` keeps the old title.
- `returns = "one"` answers 404 when no row matched. A query that returns nothing answers 204, or 404 when its path has a
  parameter and no row matched. With a list of objects it is always 204, as an empty list is fine too.
- Types, including enums, and whether a column can be null come from the database. Queries are prepared there but never
  executed. A column on the far side of an outer join becomes an `Option`, and so does an expression unless it is
  known to have a value. End an alias with `!` or `?` to overrule that, as in `sum(price) as "total!"`.
- Commit the generated code, but change the query file instead of the code. What is yours to edit is
  `src/query_error.rs`, which decides what a failed request answers.

Building the project needs no database.

### Joins, lists and batches

JSON has objects and lists, SQL has rows. Three ways to write a query connect them:

| In the SQL | In the JSON |
| --- | --- |
| `u.name as "author.name"` | An object: `{"author": {"name": "Ann"}}`. After a left join without a match it is `null`, if a column is selected that is never null otherwise, such as the id. |
| `array(select c.id, c.body from comments c where …) as comments` | A list of objects in the answer, `[]` without rows. |
| `from :posts p`, with fields like `p.title` and `p.body?` | A list of objects in the request: `{"posts": [{"title": "One"}]}`. |

A page of posts, each with its author and comments, is one query:

```toml
[list_posts]
route = "GET /posts"
returns = "many"
sql = '''
select p.id, p.title, u.id as "author.id", u.name as "author.name",
  array(select c.id, c.body from comments c where c.post_id = p.id order by c.id) as comments
from posts p join users u on u.id = p.user_id
order by p.id desc limit 20
'''
```

A list from the client is a table in the SQL, so the usual statements work on it: `insert … select`, `update … from`,
`on conflict` and `merge`. For ids alone, use `id = any(:ids)`:

```toml
# {"posts": [{"title": "New"}, {"id": "…", "title": "Changed"}]}
[save_posts]
route = "PUT /posts/batch"
returns = "many"
sql = '''
merge into posts t
using (select s.id?::uuid, s.title from :posts s order by s.id) p on t.id = p.id and t.user_id = :user_id
when matched then update set title = p.title
when not matched and p.id is null then insert (user_id, title) values (:user_id, p.title)
returning t.id, t.title
'''

# {"ids": ["…", "…"]}, answers {"count": 2}
[delete_posts]
route = "POST /posts/delete"
returns = "count"
sql = '''
with own as (select id from posts where id = any(:ids) and user_id = :user_id order by id for update),
  children as (delete from comments where post_id in (select id from own))
delete from posts where id in (select id from own)
'''
```

The first one expects that the table has `default uuidv7()` for its ids (Postgres 18). `salvo generate --examples` prints
these and more, ready to copy: change many rows at once, upsert, save a row together with its children, replace the
children of a row, and delete rows because of what another table says.

- Each query is a single statement. It goes to the database once, however long the list is, and either all of it happens
  or nothing.
- Rows that do not match, for example because they belong to someone else, are skipped without an error. The count or
  the returned ids tell the client what happened.
- Two requests that change the same rows in a different order can end in a deadlock. Nothing of one of them happens then,
  and it answers 409 `TRY_AGAIN`. The `order by` in the examples is there to avoid that.
- `p.body.sent` and `params.posts.id = "uuidv7"` work for each object in a list, and private columns stay private inside
  objects and lists.
- A request with a list may have 1 MiB, for example 25,000 ids, others 64 KiB as usual in Salvo. To change that, add the
  hoop `salvo::http::request::SecureMaxSize`.
- `array(select …)` makes a list of objects only as a column of the result itself, not inside an expression.
- Postgres finds out the type of every field from what is next to it. In the `select` of a subquery there is nothing, so
  add a cast: `s.id?::uuid`.

### What clients can send and see

A route takes and returns exactly what its SQL names. `returning id` returns only the id, and a parameter that is not
in the SQL is ignored. For everything else, settings in `salvo.toml` apply to all queries, so that nobody has to
remember them. `salvo new` has the first two, in other projects add them yourself:

```toml
[generate]
private = ["password_hash", "posts.internal_note"]

[generate.params]
user_id = "login"
tenant_id = "crate::auth::tenant_id"
```

- **Private columns.** `salvo generate` fails when a route returns one, also under another name or inside an expression.
  Queries without a route may read them, but their structs leave them out of JSON. A route for admins can say
  `allow_private = ["internal_note"]`. SQL that is too unusual to follow counts as private. What a view or an SQL
  function does inside is not looked into.
- **Values that the client must not choose.** In every route, `:user_id` is now the user who is logged in, and the route
  answers 401 without a login. A path stands for a function of yours, `fn(&Depot) -> Option<T>`. A single query can set
  its own, like `params.id = "uuidv7"` for a new id, or `params.user_id = "client"` where the client may choose. If the
  table has `default uuidv7()` (Postgres 18), leave the id out of the SQL instead.
- **No `select *` in a route,** and no whole rows as in `json_agg(posts)`, unless a subquery names the columns. One that
  is added to the table later would show up in the API.
- **Dates and flags that the server sets** go into the SQL: `updated_at = now()`, `where deleted_at is null`.

A route is as open as its SQL, and `salvo generate` lists each one as `(login)` or `(public)`. Compare with `:user_id`
where a row belongs to a user. If any user may do it, but nobody without a login, add `login = true` to the query. For
other checks, such as a role, add a hoop to the router of a file: `queries::posts::router(pool).hoop(require_admin)`.

### API docs

The generated endpoints describe themselves for OpenAPI: parameters, bodies, enums, which values can be null, who needs
a login, and what errors look like. A project from `salvo new` serves them at `/docs`. In other projects, `salvo generate`
prints the lines to add. Your own handlers appear there too if they use `#[endpoint]` instead of `#[handler]`.

The document is public like any other route, so remove it or put it behind a hoop if outsiders should not see it.

## Add modules

`salvo add` copies a module's source into your project and wires it up. The code is yours to edit from then on.

```bash
salvo list                        # which modules there are
salvo add rate-limit --dry-run    # shows every file that would change
salvo add rate-limit              # adds the source, crates, environment variables and `mod` lines
salvo diff                        # what you changed, and what is new in the registry since you added it
salvo update                      # merges what is new into your copy, keeping your changes
```

| Module | What it does |
| :-- | :-- |
| `jwt-auth` | Signed bearer tokens: `issue`, a hoop that reads the caller, and a hoop that requires a login |
| `rate-limit` | Requests per client and minute, with `Retry-After`. Sees the real client behind a trusted proxy |
| `query-error` | What the API from `salvo generate` answers when a request fails. Added by itself when needed |
| `s3` | Files in S3 or compatible storage: put, get, delete, and signed URLs for uploads and downloads from a browser |

A project from `salvo new` has `jwt-auth` and `query-error` already. There is no module for request ids and access logs,
because Salvo has both: enable the `request-id` and `logging` features and add
`.hoop(RequestId::new()).hoop(Logger::new())`.

`salvo add` ends with the steps only you can do, such as choosing which routes need a limit. It never overwrites a
file it did not create: if the name is taken, pick another with `--as`. When something does not fit, such as an
unsupported Salvo version, it reports why and changes nothing.

When you and the registry changed the same lines, `salvo update` leaves conflict markers in the file, as `git merge`
does.

Commit `salvo.toml` and `.salvo/`. The latter keeps each module as it was installed, so that `salvo diff` and
`salvo update` can tell your changes from new ones.

### Your own registry

`salvo add <name> --from <dir>` takes modules from a directory, such as a checkout of a private repository. Each
module is `<name>/module.toml` and `<name>/module.rs`. See [`registry/jwt-auth`](registry/jwt-auth) for an example.

## For scripts and AI agents

The sentence under [Install](#install) is all that an agent needs. Its last part is for the agents after it, and
`AGENTS.md` in a project from `salvo new` says that already. From there each command explains itself: `salvo list` says
what can be added, `salvo <command> --help` has examples and what to do when it fails, and results end with the steps
that are left.

With `--json`, every command prints a single JSON document to stdout, also when it fails:
`{"error": {"code": "FILE_EXISTS", "message": "..."}}`. When there is a newer salvo-cli to install, the document of `new`
and `update` has it in `newer_cli`.

| Exit code | Meaning |
| :-: | :-- |
| 0 | Done |
| 1 | Failed |
| 2 | Wrong arguments, explained on stderr and not as JSON |
| 3 | Run `salvo init` first |
| 4 | A file is in the way |
| 5 | Updated, with conflicts to resolve |

## Projects from older versions

Up to 0.5, `salvo new` had templates for Salvo 1.3 with SeaORM, Diesel, Rbatis, MongoDB, MySQL and SQLite. They are gone,
and projects made from them keep working. To create one, install `salvo-cli --version 0.5.0`.

Versions before 0.4.2 put the same signing key into every project. If yours is that old, replace `secret` under `[jwt]`
in its configuration with at least 32 random bytes of your own. Users have to log in again after that.

## Contributing

Issues and pull requests are welcome. `cargo test` runs without a database. The tests that need Postgres 18 are ignored
by default:

```bash
SALVO_CLI_TEST_POSTGRES_URL=postgres://postgres:postgres@127.0.0.1:5432/postgres cargo test -- --include-ignored
```

## License

Apache-2.0
