# Working on this project

An API with Salvo 2.0, sqlx and Postgres.

This project uses the salvo CLI (`cargo install salvo-cli`), start with `salvo --help`.

## Add or change an endpoint

1. If the tables change, add `migrations/<next number>_<name>.sql` and apply it with `cargo run -- migrate`. Never edit
   a migration that others may have applied.
2. For a new table, `salvo generate --table <name>` writes `queries/<name>.toml` with routes to list, get, create,
   change and delete rows. Read the comments at its top, they say who may do that, and make it fit.
3. Write the SQL and its route in `queries/<name>.toml`. `salvo generate --help` explains every key, for example for
   pages, sorting and what a request may contain. `salvo generate --examples` has queries to copy for joins, for lists
   of objects in requests and answers, and for creating, changing, upserting or deleting many rows at once. Prefer one
   such query to a loop.
4. Run `salvo generate`. It checks the SQL against the database and writes `src/queries/`. New routes are under `/api`
   right away.
5. Add a test to `src/tests.rs` and run `cargo test`.

An endpoint that does more than run one query is a handler of its own, like those in `src/auth.rs`. It can call the
functions in `src/queries/`, and return `QueryError`.

`cargo run -- openapi > openapi.json` writes the API description, and with it `npx openapi-typescript openapi.json -o
api.ts` makes the types for a TypeScript client.

## Rules

- Do not edit `src/queries/`, `salvo generate` overwrites it.
- When rows belong to a user, compare them with `:user_id` in the SQL. In a route that is always the user who is logged
  in, because of `[generate.params]` in `salvo.toml`. For a route that needs a login without that, add `login = true` to
  the query. Every other route is public, and `salvo generate` marks it as such.
- A route that only some users may use needs a hoop that checks it, in the query: `hoops = ["crate::auth::…"]`.
- What a text may contain, and how long a list may be, belongs in `check`. For a name that is the same everywhere there
  is `[generate.check]` in `salvo.toml`.
- A route returns exactly the columns that its SQL names, so name only what the client needs. Add columns that no client
  may see to `private` in `salvo.toml`.
- New ids are UUIDv7: `params.id = "uuidv7"`, or `Uuid::now_v7()` in Rust.
- Before writing rate limits or file storage, look at `salvo list`.

## Where things are

- `src/main.rs`: startup, the router, API docs
- `src/auth.rs`: sign-up and login
- `src/hoops/jwt_auth.rs`: reads and checks login tokens
- `src/query_error.rs`: what a failed request answers
- `.env`: settings for development, explained in `.env.example`
