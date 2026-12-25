//! `salvo generate`. The ignored tests need a Postgres server and create their own databases in it.

mod common;

use common::*;
use tempfile::TempDir;

const MANIFEST: &str = r#"[package]
name = "demo"
version = "0.1.0"
edition = "2024"

[dependencies]
salvo = "2.0.0-rc.3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }

[lints.rust]
warnings = "deny"
"#;

const SCHEMA: &str = r#"
create extension citext;
create type user_role as enum ('admin', 'member', 'read-only');
create domain tag_list as text[];
create table teams (id uuid primary key default uuidv7(), name text not null);
create table users (
    id uuid primary key,
    email text not null unique,
    name text not null check (name <> ''),
    bio text,
    role user_role not null default 'member',
    team_id uuid references teams
);
create table orders (
    id uuid primary key default uuidv7(),
    user_id uuid not null references users,
    amount numeric(12, 2) not null,
    note jsonb,
    due date,
    at time,
    roles user_role[] not null default '{}',
    "type" text not null default 'normal',
    nick citext,
    size int4range,
    created_at timestamptz not null default now()
);
"#;

const USERS: &str = r#"
[list_users]
summary = """
Finds users by name

Without a name it returns everyone."""
route = "GET /users"
returns = "many"
row = "User"
sql = '''
select id, name, bio, role from users
where (:keyword?::text is null or name ilike '%' || :keyword || '%')
  and (:roles?::user_role[] is null or role = any(:roles))
order by id limit least(coalesce(:limit?, 20), 100)
'''

[get_user]
route = "GET /users/{id}"
returns = "one"
row = "User"
sql = "select id, name, bio, role from users where id = :id"

[me]
route = "GET /users/me"
returns = "one"
params.id = "login"
allow_private = ["email"]
sql = '''
select u.id, u.email, t.name as team
from users u left join teams t on t.id = u.team_id
where u.id = :id
'''

[create_user]
route = "POST /users"
returns = "one"
row = "User"
params.id = "uuidv7"
sql = "insert into users (id, email, name, bio) values (:id, :email, :name, :bio?) returning id, name, bio, role"

[update_user]
route = "PATCH /users/{id}"
sql = "update users set name = coalesce(:name?, name) where id = :id"

[edit_user]
route = "PUT /users/{id}"
returns = "one"
row = "User"
sql = '''
update users set
  name = case when :name.sent then :name else name end,
  bio = case when :bio.sent then :bio else bio end,
  team_id = case when :team_id.sent then :team_id else team_id end
where id = :id
returning id, name, bio, role
'''

[colleagues]
route = "GET /users/colleagues"
returns = "many"
params.team_id = "crate::auth::team_id"
sql = "select name, bio is null as is_shy from users where team_id = :team_id order by id"

[delete_user]
route = "DELETE /users/{id}"
sql = "delete from users where id = :id"

[find_by_email]
returns = "one"
sql = "select id, email as address from users where email = :email"

[dump]
returns = "many"
sql = "select u.*, upper(email) as loud, to_jsonb(u) as everything, lower(name) as quiet from users u where id = :id"

[rename_all_teams]
route = "PUT /teams"
sql = "update teams set name = case when :name.sent then :name else name end"
"#;

const ORDERS: &str = r#"
[create_order]
route = "POST /orders"
returns = "one"
row = "Order"
sql = '''
insert into orders (user_id, amount, note, due, at, roles, "type")
values (:user_id, :amount, :note?, :due?, :at?, :roles, :type)
returning id, user_id, amount, note, due, at, roles, "type", created_at
'''

[my_orders]
route = "GET /orders"
returns = "many"
row = "Order"
sql = '''
select id, user_id, amount, note, due, at, roles, "type", created_at from orders
where user_id = :user_id and (:after?::time is null or at > :after)
'''

[edit_order]
route = "PATCH /orders/{id}"
returns = "one"
sql = '''
update orders set
  at = case when :at.sent then :at else at end,
  note = case when :note.sent then :note else note end,
  roles = coalesce(:roles?, roles)
where id = :id and user_id = :user_id
returning at, note, roles
'''

[orders_of]
route = "GET /users/{user_id}/orders"
returns = "one"
params.user_id = "client"
sql = '''
select coalesce(jsonb_agg(o), '[]') as "orders!"
from (select amount, "type" from orders where user_id = :user_id) o
'''

[total]
returns = "one"
sql = 'select count(*) as count, sum(amount) as sum, coalesce(sum(amount), 0) as "sum_or_zero!" from orders'
"#;

/// Stands in for a real login: the caller says who they are.
const MAIN: &str = r#"#[cfg(test)]
mod tests;

pub mod auth {
    pub fn user_id<T: std::str::FromStr>(depot: &salvo::Depot) -> Option<T> {
        depot.get::<String>("user").ok()?.parse().ok()
    }

    pub fn team_id(depot: &salvo::Depot) -> Option<uuid::Uuid> {
        depot.get::<String>("team").ok()?.parse().ok()
    }
}

#[salvo::handler]
async fn read_user(req: &mut salvo::Request, depot: &mut salvo::Depot) {
    if let Some(user) = req.header::<String>("x-user") {
        depot.insert("user", user);
    }
    if let Some(team) = req.header::<String>("x-team") {
        depot.insert("team", team);
    }
}

fn app(pool: sqlx::PgPool) -> salvo::Router {
    salvo::Router::new()
        .hoop(read_user)
        .push(queries::router(pool))
}

#[tokio::main]
async fn main() {
    let pool = sqlx::PgPool::connect_lazy("postgres://localhost").unwrap();
    println!("{:?}", app(pool));
}
"#;

const APP_TESTS: &str = r##"use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::queries::{orders, users};

#[tokio::test]
async fn the_api_docs_match() {
    let pool = PgPool::connect_lazy("postgres://localhost").unwrap();
    let doc = OpenApi::new("Demo", "1.0.0");
    let (doc, problems) = doc.merge_router_with_diagnostics(&crate::app(pool), "/");
    assert!(problems.is_empty(), "{problems:?}");
    let doc: Value = serde_json::from_str(&doc.to_json().unwrap()).unwrap();
    let codes = |operation: &Value| -> Vec<String> {
        operation["responses"].as_object().unwrap().keys().cloned().collect()
    };

    let list = &doc["paths"]["/users"]["get"];
    assert_eq!(list["operationId"], "users_list_users");
    assert_eq!(list["summary"], "Finds users by name");
    assert_eq!(list["description"], "Without a name it returns everyone.");
    assert_eq!(codes(list), ["200", "400", "500"]);
    let user = json!({"$ref": "#/components/schemas/User"});
    assert_eq!(
        list["responses"]["200"]["content"]["application/json"]["schema"],
        json!({"type": "array", "items": user})
    );
    let names: Vec<_> = list["parameters"].as_array().unwrap().iter().map(|item| &item["name"]).collect();
    assert_eq!(names, ["keyword", "roles", "limit"]);
    assert!(list["parameters"].as_array().unwrap().iter().all(|item| item["in"] == "query" && item["required"] == false));

    let update = &doc["paths"]["/users/{id}"]["patch"];
    assert_eq!(codes(update), ["204", "400", "404", "409", "413", "500"]);
    assert_eq!(update["parameters"][0]["in"], "path");
    assert_eq!(update["parameters"][0]["schema"]["format"], "uuid");
    let schemas = &doc["components"]["schemas"];
    assert_eq!(schemas["User"]["required"], json!(["id", "name", "role"]));
    assert_eq!(schemas["UserRole"]["enum"], json!(["admin", "member", "read-only"]));

    // The caller's id is not something to send.
    let create = &doc["paths"]["/orders"]["post"];
    assert_eq!(codes(create), ["200", "400", "401", "409", "413", "500"]);
    let body = &schemas["CreateOrderBody"]["properties"];
    assert_eq!(body.get("user_id"), None);
    assert_eq!(body["at"]["type"], json!(["string", "null"]));
    assert_eq!(body["due"]["format"], "date");

    // A value that can be cleared looks like any other that may be left out.
    let edit = &schemas["EditOrderBody"];
    assert_eq!(edit.get("required"), None);
    assert_eq!(edit["properties"]["at"]["type"], json!(["string", "null"]));
    assert_eq!(edit["properties"].as_object().unwrap().len(), 3);
    assert_eq!(schemas["EditUserBody"]["properties"]["team_id"]["format"], "uuid");
    assert_eq!(codes(&doc["paths"]["/users/colleagues"]["get"]), ["200", "401", "500"]);
    assert_eq!(schemas["Order"]["properties"]["created_at"]["format"], "date-time");
    assert_eq!(schemas["Error"]["required"], json!(["error"]));
}

struct Api(Service);

impl Api {
    async fn send(&self, method: &str, path: &str, user: &str, body: Value) -> (u16, Value) {
        let url = format!("http://127.0.0.1{path}");
        let request = match method {
            "GET" => TestClient::get(url),
            "PATCH" => TestClient::patch(url).json(&body),
            "PUT" => TestClient::put(url).json(&body),
            "DELETE" => TestClient::delete(url),
            _ => TestClient::post(url).json(&body),
        };
        let mut res = request.add_header("x-user", user, true).send(&self.0).await;
        let text = res.take_string().await.unwrap_or_default();
        let status = res.status_code.unwrap().as_u16();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str, user: &str) -> (u16, Value) {
        self.send("GET", path, user, Value::Null).await
    }
}

#[tokio::test]
async fn the_api_works() {
    let url = std::env::var("DATABASE_URL").unwrap();
    let pool = PgPool::connect(&url).await.unwrap();
    let api = Api(Service::new(crate::app(pool.clone())));

    // Create, with an id in time order that the client did not choose.
    let ann = json!({"id": "x", "email": "ann@example.com", "name": "Ann"});
    let (status, ann_row) = api.send("POST", "/users", "", ann.clone()).await;
    assert_eq!(status, 200, "{ann_row}");
    assert_eq!(ann_row["bio"], Value::Null);
    assert_eq!(ann_row["role"], "member");
    let id = ann_row["id"].as_str().unwrap();
    assert_eq!(&id[14..15], "7");
    let bob = json!({"email": "bob@example.com", "name": "Bob", "bio": "hi"});
    let (_, bob_row) = api.send("POST", "/users", "", bob).await;
    let bob_id = bob_row["id"].as_str().unwrap();
    assert!(bob_id > id);

    // What the client did wrong.
    let (status, body) = api.send("POST", "/users", "", ann).await;
    assert_eq!((status, &body["error"]["code"]), (409, &json!("ALREADY_EXISTS")));
    let (status, body) = api.send("POST", "/users", "", json!({"name": "Eve"})).await;
    assert_eq!((status, &body["error"]["code"]), (400, &json!("INVALID_REQUEST")));
    let nameless = json!({"email": "eve@example.com", "name": ""});
    let (status, body) = api.send("POST", "/users", "", nameless).await;
    assert_eq!((status, &body["error"]["code"]), (400, &json!("INVALID_VALUE")));
    assert_eq!(api.get("/users/1", "").await.0, 400);

    // Filters, alone and together.
    let count = async |query: &str| api.get(&format!("/users{query}"), "").await.1.as_array().map(Vec::len);
    assert_eq!(count("").await, Some(2));
    assert_eq!(count("?keyword=an").await, Some(1));
    assert_eq!(count("?limit=1").await, Some(1));
    assert_eq!(count("?roles=member&roles=read-only").await, Some(2));
    assert_eq!(count("?roles=admin&keyword=an").await, Some(0));
    assert_eq!(api.get("/users?roles=boss", "").await.0, 400);

    // `/users/me` is not taken for an id, needs a login, and the user has no team.
    assert_eq!(api.get("/users/me", "").await.0, 401);
    let (status, me) = api.get("/users/me", id).await;
    assert_eq!(
        (status, me),
        (200, json!({"id": id, "email": "ann@example.com", "team": null}))
    );

    // The order belongs to who is logged in, whatever the body says.
    let order = json!({
        "user_id": bob_id, "amount": 12.5, "note": {"a": [1]}, "due": "2030-01-31", "at": "09:30:00",
        "roles": ["admin", "read-only"], "type": "gift",
    });
    assert_eq!(api.send("POST", "/orders", "", order.clone()).await.0, 401);
    let (status, row) = api.send("POST", "/orders", id, order).await;
    assert_eq!(status, 200, "{row}");
    assert_eq!(row["user_id"], id);
    assert_eq!(row["amount"], "12.50");
    assert_eq!(row["note"], json!({"a": [1]}));
    assert_eq!(row["due"], "2030-01-31");
    assert_eq!(row["roles"], json!(["admin", "read-only"]));
    assert_eq!(row["type"], "gift");
    assert_eq!(row["at"], "09:30:00");
    assert_eq!(api.get("/orders", id).await.1, json!([row]));
    assert_eq!(api.get("/orders?after=09:00:00", id).await.1, json!([row]));
    assert_eq!(api.get("/orders?after=10:00:00", id).await.1, json!([]));
    assert_eq!(api.get("/orders", bob_id).await.1, json!([]));
    let orders = json!({"orders": [{"amount": 12.50, "type": "gift"}]});
    assert_eq!(api.get(&format!("/users/{id}/orders"), "").await.1, orders);

    // Left out, null and a value are three different things.
    let path = format!("/orders/{}", row["id"].as_str().unwrap());
    let edit = async |user: &str, body: Value| api.send("PATCH", &path, user, body).await;
    assert_eq!(edit("", json!({"at": null})).await.0, 401);
    assert_eq!(edit(bob_id, json!({"at": null})).await.0, 404);
    let mut order = json!({"at": "09:30:00", "note": {"a": [1]}, "roles": ["admin", "read-only"]});
    assert_eq!(edit(id, json!({})).await.1, order);
    order["at"] = Value::Null;
    assert_eq!(edit(id, json!({"at": null, "roles": null})).await.1, order);
    order["at"] = json!("10:00:00");
    order["note"] = Value::Null;
    assert_eq!(edit(id, json!({"at": "10:00:00", "note": null})).await.1, order);
    assert_eq!(edit(id, json!({"at": 1})).await.0, 400);

    let path = format!("/users/{bob_id}");
    let edit = async |body: Value| api.send("PUT", &path, "", body).await;
    assert_eq!(edit(json!({"name": "Bobby"})).await.1["bio"], "hi");
    let (_, row) = edit(json!({"bio": null})).await;
    assert_eq!((&row["name"], &row["bio"]), (&json!("Bobby"), &Value::Null));
    let (status, body) = edit(json!({"name": null})).await;
    assert_eq!((status, &body["error"]["code"]), (400, &json!("INVALID_VALUE")));

    // The team comes from the login, too.
    let team: uuid::Uuid = sqlx::query_scalar("insert into teams (name) values ('Red') returning id")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(edit(json!({"team_id": team})).await.0, 200);
    let colleagues = async |team: String| {
        let url = "http://127.0.0.1/users/colleagues?team_id=x";
        let mut res = TestClient::get(url).add_header("x-team", team, true).send(&api.0).await;
        res.take_json::<Value>().await.unwrap()
    };
    assert_eq!(colleagues(team.to_string()).await, json!([{"name": "Bobby", "is_shy": true}]));
    assert_eq!(colleagues("none".into()).await["error"]["code"], "UNAUTHORIZED");
    assert_eq!(edit(json!({"team_id": null})).await.0, 200);
    assert_eq!(colleagues(team.to_string()).await, json!([]));
    assert_eq!(api.send("PUT", "/teams", "", json!({})).await.0, 204);

    // Update and delete.
    let path = format!("/users/{bob_id}");
    assert_eq!(api.send("PATCH", &path, "", json!({"name": "Rob"})).await.0, 204);
    assert_eq!(api.get(&path, "").await.1["name"], "Rob");
    assert_eq!(api.send("DELETE", &path, "", Value::Null).await.0, 204);
    assert_eq!(api.send("DELETE", &path, "", Value::Null).await.0, 404);
    assert_eq!(api.send("PATCH", &path, "", json!({})).await.0, 404);
    assert_eq!(api.get(&path, "").await.0, 404);
    let (status, body) = api.send("DELETE", &format!("/users/{id}"), "", Value::Null).await;
    assert_eq!((status, &body["error"]["code"]), (409, &json!("REFERENCE_CONFLICT")));

    // The functions also work without a route, and inside a transaction.
    let mut transaction = pool.begin().await.unwrap();
    let params = users::CreateUserParams {
        id: uuid::Uuid::now_v7(),
        email: "eve@example.com".into(),
        name: "Eve".into(),
        bio: None,
    };
    users::create_user(&mut *transaction, &params).await.unwrap();
    let found = users::find_by_email(&mut *transaction, "eve@example.com").await.unwrap().unwrap();
    assert_eq!((found.id, found.address.as_str()), (params.id, "eve@example.com"));
    // Private columns stay out of the JSON, even under another name.
    assert_eq!(serde_json::to_value(&found).unwrap(), json!({"id": params.id}));
    let dump = users::dump(&mut *transaction, params.id).await.unwrap().remove(0);
    assert_eq!((dump.loud.as_deref(), dump.quiet.as_deref()), (Some("EVE@EXAMPLE.COM"), Some("eve")));
    let json = serde_json::to_value(&dump).unwrap();
    let keys: Vec<_> = json.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["bio", "id", "name", "quiet", "role", "team_id"]);
    let params = users::EditUserParams { id: params.id, name: None, bio: Some(Some("!".into())), team_id: Some(None) };
    let edited = users::edit_user(&mut *transaction, &params).await.unwrap().unwrap();
    assert_eq!((edited.name.as_str(), edited.bio.as_deref()), ("Eve", Some("!")));
    transaction.rollback().await.unwrap();
    assert!(users::find_by_email(&pool, "eve@example.com").await.unwrap().is_none());
    let total = orders::total(&pool).await.unwrap().unwrap();
    assert_eq!((total.count, total.sum), (1, Some(total.sum_or_zero)));
}
"##;

fn demo(files: &[(&str, &str)]) -> TempDir {
    let root = project(&[("Cargo.toml", MANIFEST), ("src/main.rs", MAIN)]);
    succeed(&root, &["init"]);
    let settings = read(&root, "salvo.toml");
    write(
        root.path(),
        "salvo.toml",
        &format!(
            "{settings}\n[generate]\nlogin = \"crate::auth::user_id\"\nprivate = [\"users.email\"]\n\
             \n[generate.params]\nuser_id = \"login\"\n"
        ),
    );
    for (path, text) in files {
        write(root.path(), path, text);
    }
    root
}

fn cargo(root: &TempDir, args: &[&str], url: &str) {
    let output = std::process::Command::new("cargo")
        .args(args)
        .current_dir(root.path())
        .env("CARGO_TARGET_DIR", TARGET)
        .env("DATABASE_URL", url)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn the_generated_api_works() {
    let database = Database::new("api", SCHEMA);
    let url = database.url();
    let generate = ["generate", "--database-url", &url];
    let root = demo(&[
        ("queries/users.toml", USERS),
        ("queries/orders.toml", ORDERS),
    ]);

    let report = succeed(&root, &generate);
    assert_eq!(report["status"], "generated");
    assert_eq!(report["module"], "crate::queries");
    assert_eq!(report["queries"][0]["route"], "POST /orders");
    assert_eq!(report["queries"][0]["login"], true);
    let next = report["next"].to_string();
    assert!(next.contains("crate::queries::router(pool)"));
    assert_eq!(next.matches("cargo add dotenvy").count(), 1, "{next}");

    write(root.path(), "src/tests.rs", APP_TESTS);
    let manifest = read(&root, "Cargo.toml");
    let dev = "\n[dev-dependencies]\n";
    assert!(manifest.contains(dev), "{manifest}");
    // Warnings are errors in this project. The first run leaves out the tests, which use more of
    // the code.
    cargo(&root, &["check"], &url);
    cargo(&root, &["test", "the_api"], &url);

    // Nothing to do, not even after the project was formatted in its own style.
    assert_eq!(succeed(&root, &generate)["status"], "up_to_date");
    write(root.path(), "rustfmt.toml", "max_width = 80\n");
    assert_eq!(succeed(&root, &generate)["status"], "generated");
    let check = [&generate[..], &["--check"]].concat();
    assert_eq!(succeed(&root, &check)["status"], "up_to_date");

    // A column that can now be null changes its type.
    execute(&url, "alter table users alter column name drop not null");
    let before = snapshot(root.path());
    let (code, json) = salvo(&root, &check);
    assert_eq!((code, &json["error"]["code"]), (1, &"OUT_OF_DATE".into()));
    assert!(
        json["error"]["message"]
            .to_string()
            .contains("src/queries/users.rs")
    );
    assert_eq!(before, snapshot(root.path()));
    succeed(&root, &generate);
    assert!(read(&root, "src/queries/users.rs").contains("pub name: Option<String>,\n    pub bio"));

    // Code goes away together with its query file, but only if it was generated.
    write(root.path(), "src/queries/own.rs", "// mine\n");
    std::fs::remove_file(root.path().join("queries/orders.toml")).unwrap();
    let report = succeed(&root, &generate);
    let deleted = serde_json::json!({"path": "src/queries/orders.rs", "action": "delete"});
    assert!(
        report["files"].as_array().unwrap().contains(&deleted),
        "{report:#}"
    );
    assert!(!read(&root, "src/queries/mod.rs").contains("orders"));
    assert!(root.path().join("src/queries/own.rs").exists());

    write(
        root.path(),
        "queries/own.toml",
        "[one]\nreturns = 'one'\nsql = 'select 1 as one'\n",
    );
    let (code, json) = salvo(&root, &generate);
    assert_eq!((code, &json["error"]["code"]), (4, &"FILE_EXISTS".into()));
    assert_eq!(read(&root, "src/queries/own.rs"), "// mine\n");
}

#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn small_projects_compile_without_warnings() {
    let database = Database::new("small", SCHEMA);
    let url = database.url();
    let list = "[q]\nreturns = 'many'\nsql = 'select name from teams'\n";
    let root = demo(&[("queries/a.toml", list)]);
    let main = "fn main() {}\n";
    write(root.path(), "src/main.rs", main);
    let generate = ["generate", "--database-url", &url];

    // Without routes there is no need for the error type.
    succeed(&root, &generate);
    assert!(!root.path().join("src/query_error.rs").exists());
    cargo(&root, &["check"], &url);

    // One route that needs no login and never answers 404, first unused and then mounted.
    write(
        root.path(),
        "queries/a.toml",
        &format!("{list}route = 'GET /teams'\n"),
    );
    succeed(&root, &generate);
    cargo(&root, &["check"], &url);
    let main = read(&root, "src/main.rs");
    let mounted = "fn main() {\n    let pool = sqlx::PgPool::connect_lazy(\"postgres://localhost\");\n    \
                   println!(\"{:?}\", queries::router(pool.unwrap()));\n}";
    write(
        root.path(),
        "src/main.rs",
        &main.replace("fn main() {}", mounted),
    );
    cargo(&root, &["check"], &url);
}

/// Names that are fine, although the code around them uses the same ones.
#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn similar_names_and_routes_get_along() {
    let database = Database::new(
        "names",
        &format!("{SCHEMA}create type error as enum ('a');"),
    );
    let teams = r#"
[query]
route = "GET /teams"
returns = "many"
row = "Team"
sql = "select id, name from teams where name = :name"

[params]
route = "POST /teams"
returns = "one"
row = "TeamsTeam"
sql = "insert into teams (id, name) values (:id, :name) returning id"

[body]
route = "PATCH /teams/{id}"
returns = "one"
row = "ErrorDetail"
sql = "update teams set name = :name where id = :id returning name, 'a'::error as error"

[row]
route = "GET /teams/{number:num}"
returns = "one"
sql = "select :number::int8 as number, (array[1, 2, 3])[1: :number::int] as first"

[pool_of]
route = "GET /teams/{code|[a-z]{3}}"
returns = "one"
sql = "select :code::text as code"
"#;
    let other = "[list]\nroute = 'GET /other'\nreturns = 'many'\nrow = 'Team'\nsql = 'select name from teams'\n";
    let root = demo(&[("queries/teams.toml", teams), ("queries/other.toml", other)]);
    let url = database.url();
    succeed(&root, &["generate", "--database-url", &url]);

    let code: String = ["mod", "teams", "other"]
        .map(|name| read(&root, &format!("src/queries/{name}.rs")))
        .concat();
    let mut schemas: Vec<&str> = code
        .split("schema(name = \"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    schemas.sort_unstable();
    assert_eq!(
        schemas,
        [
            "BodyBody",
            "Error2",
            "OtherTeam",
            "ParamsParams",
            "PoolOfRow",
            "RowRow",
            "TeamsErrorDetail",
            "TeamsTeam",
            "TeamsTeam2",
        ]
    );

    // Salvo reads the paths when the router is built.
    write(
        root.path(),
        "src/tests.rs",
        "#[test]\nfn paths() {\n    let runtime = tokio::runtime::Runtime::new().unwrap();\n    \
         let _guard = runtime.enter();\n    \
         crate::app(sqlx::PgPool::connect_lazy(\"postgres://localhost\").unwrap());\n}\n",
    );
    cargo(&root, &["check"], &url);
    cargo(&root, &["test", "paths"], &url);
}

#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn every_wrong_query_is_explained_at_once() {
    let database = Database::new("errors", SCHEMA);
    let cases = [
        (
            "returns = 'one'\nsql = 'select title from users'",
            r#"column "title" does not exist, in `select title from users`"#,
        ),
        (
            "returns = 'one'\nsql = 'select id from users where :x is null'",
            "Add a cast to `:x`",
        ),
        (
            "sql = 'delete from users where id in (select u.id from :users u)'",
            "write the type: `:name::uuid`, or `p.name::uuid`",
        ),
        (
            "sql = 'insert into teams (id, name) select s.id, s.name from (select t.id, t.name from :teams t) s'",
            "but expression is of type text",
        ),
        ("sql = 'select id from users'", "set `returns`"),
        (
            "returns = 'one'\nsql = 'delete from users'",
            "remove `returns`",
        ),
        (
            "returns = 'one'\nsql = 'select id, id from users'",
            "two columns are called `id`",
        ),
        ("returns = 'one'\nsql = 'select 1 + 1'", "name it with `as`"),
        (
            "returns = 'one'\nsql = 'select size from orders'",
            "`size::text as size`",
        ),
        (
            "returns = 'one'\nsql = 'select id from orders where nick = :nick'",
            "`:nick::text::citext`",
        ),
        (
            "route = 'POST /x'\nparams.name = 'uuidv7'\nsql = 'update users set name = :name'",
            "is not a uuid",
        ),
        (
            "sql = 'delete from users; delete from orders'",
            "multiple commands",
        ),
        (
            "route = 'GET /1'\nreturns = 'one'\nsql = 'select u.*, t.name as team from users u left join teams t on true'",
            "Instead of `*`, choose from: id, name, bio, role, team_id, team",
        ),
        (
            "route = 'GET /2'\nreturns = 'one'\nsql = 'select x.login from (select email as login from users) x'",
            "returns `email` as `login`, but `email` is private",
        ),
        (
            "route = 'GET /3'\nreturns = 'one'\nsql = 'select id, lower(email) as \"email!\" from users'",
            "returns `email`, which is private in salvo.toml",
        ),
        (
            "route = 'GET /4'\nreturns = 'one'\nsql = 'select id from users union select max(email)::uuid from users'",
            "returns `email` as `id`",
        ),
        (
            "route = 'GET /5'\nreturns = 'many'\nsql = 'select id, (select json_agg(o) from orders o) as orders from users'",
            "`orders` has whole rows of `o`",
        ),
        (
            "route = 'GET /6'\nreturns = 'one'\nallow_private = ['mail']\nsql = 'select id from users'",
            "no private column with this name",
        ),
        (
            "route = 'POST /7'\nreturns = 'one'\nsql = 'merge into teams t using users u on t.id = u.team_id \
             when matched then update set name = :name returning t.*'",
            "Instead of `*`, choose from: id, name",
        ),
        (
            "returns = 'count'\nsql = 'delete from users returning id'",
            "Remove `returning`",
        ),
        (
            "route = 'GET /8'\nreturns = 'many'\nsql = 'select id, array(select id, lower(email) as mail from users) as people from teams'",
            "returns `email` as `people`, but `email` is private",
        ),
        (
            "route = 'GET /9'\nreturns = 'many'\nsql = 'select u.email as \"author.email\" from users u'",
            "returns `email` as `author.email`",
        ),
        (
            "returns = 'one'\nsql = 'select id, id as \"id.x\" from users'",
            "two columns are called `id`",
        ),
        (
            "returns = 'one'\nsql = 'with x as (select array(select id, name from users) as y) select y from x'",
            "has to be a column of the result itself",
        ),
        (
            "returns = 'one'\nsql = 'select array(select id, id from users) as x'",
            "two columns are called `id`",
        ),
        (
            "returns = 'one'\nsql = \"select array(select id, 'x'::bytea as raw from users) as x\"",
            "`raw` is bytea",
        ),
        (
            "returns = 'one'\nsql = 'select array(select id, size from orders) as x'",
            "column `size` has the type INT4RANGE",
        ),
        (
            "route = 'POST /10'\nparams.teams.id = 'uuidv7'\nsql = 'insert into teams (id) select t.id from :teams t'",
            "the client would send nothing in `:teams`",
        ),
        (
            "route = 'POST /11'\nparams.teams.name = 'uuidv7'\nsql = 'insert into teams (name) select t.name from :teams t'",
            "`name` is not a uuid",
        ),
        (
            "sql = 'insert into users (id, name) select u.id, u.label from users x, :users u where u.x is null'",
            "Add a cast to `u.x`, e.g. `u.x::text`",
        ),
        (
            "sql = 'delete from orders using :list l where size = l.size'",
            "`l.size` has the type INT4RANGE",
        ),
        (
            "sql = \"\"\"\nupdate teams\nset label = t.name\nfrom :list t\"\"\"",
            "in `set label = t.name`",
        ),
        (
            "returns = 'page'\nsort = ['title']\nsql = 'select name from users'",
            "sort has `title`, but the SQL returns no column",
        ),
        (
            "returns = 'one'\nsort = ['id']\nsql = 'select id from users'",
            "sort is for",
        ),
        (
            "returns = 'many'\nsort = ['notes']\nsql = 'select id, note::json as notes from orders'",
            "sort `notes`: could not identify an ordering operator for type json",
        ),
        (
            "returns = 'many'\nsort = ['a', 'A']\nsql = 'select 1 as a, 2 as \"A\"'",
            "rename the column with `as`",
        ),
        (
            "route = 'POST /20'\ncheck.id.max = 3\nsql = 'delete from users where id = :id'",
            "check.id: only texts, numbers and lists can have limits",
        ),
        (
            "route = 'POST /21'\ncheck.name = { min = 3, max = 2 }\nsql = 'update users set name = :name'",
            "check.name: no value is at least 3 and at most 2",
        ),
        (
            "route = 'POST /22'\ncheck.name.min = 0.5\nsql = 'update users set name = :name'",
            "check.name: 0.5 is not a number of characters",
        ),
        (
            "route = 'POST /23'\ncheck.n.max = 40000\nsql = 'delete from users where length(name) = :n::int2'",
            "check.n: 40000 does not fit into its type",
        ),
        (
            "route = 'POST /24'\ncheck.teams.name.max = -1\nsql = 'insert into teams (name) select t.name from :teams t'",
            "check.teams.name: -1 is not a number of characters",
        ),
        (
            "returns = 'many'\nsort = ['people']\nsql = 'select id, array(select id, name from users) as people from teams'",
            "sort has `people`, but that is a list of rows",
        ),
    ];
    let file: String = cases
        .iter()
        .enumerate()
        .map(|(index, (entry, _))| format!("[q{index}]\n{entry}\n"))
        .collect();
    let root = demo(&[("queries/bad.toml", &file)]);
    let before = snapshot(root.path());
    let (code, json) = salvo(&root, &["generate", "--database-url", &database.url()]);
    assert_eq!((code, &json["error"]["code"]), (1, &"INVALID_QUERY".into()));
    let message = json["error"]["message"].as_str().unwrap();
    for (index, (_, expected)) in cases.iter().enumerate() {
        let line = message
            .lines()
            .find(|line| line.starts_with(&format!("queries/bad.toml [q{index}]: ")))
            .unwrap_or_default();
        assert!(
            line.contains(expected),
            "expected {expected} in {line:?}\n{message}"
        );
    }
    assert_eq!(before, snapshot(root.path()));

    // A misspelled setting protects nothing.
    let settings = read(&root, "salvo.toml");
    write(
        root.path(),
        "queries/bad.toml",
        "[x]\nsql = 'delete from users where id = :user_id'\n",
    );
    let generate = ["generate", "--database-url", &database.url()];
    assert_eq!(succeed(&root, &generate)["notes"], serde_json::json!([]));
    write(
        root.path(),
        "salvo.toml",
        &settings.replace("user_id = ", "usr_id = "),
    );
    let notes = succeed(&root, &generate)["notes"].to_string();
    assert!(notes.contains("No query uses `:usr_id`"), "{notes}");
    write(
        root.path(),
        "salvo.toml",
        &settings.replace("users.email", "users.mail"),
    );
    let (_, json) = salvo(&root, &generate);
    assert_eq!(json["error"]["code"], "INVALID_SETTINGS");
    assert!(json["error"]["message"].to_string().contains("no column"));

    // Names are only compared once every query makes sense to the database.
    execute(
        &database.url(),
        "create type query_error as enum ('a'); create type \"1_status\" as enum ('a');",
    );
    let clashes = r#"
[a]
returns = "one"
row = "Uuid"
sql = "select id from users"

[b]
returns = "one"
row = "Vec"
sql = "select name from users"

[c]
returns = "one"
row = "UserRole"
sql = "select name from users"

[d]
returns = "one"
sql = "select role from users"

[e]
route = "DELETE /users"
sql = "delete from users"

[handle_e]
sql = "delete from users"

[f]
returns = "one"
sql = "select 'a'::query_error as x, 'a'::\"1_status\" as y"
"#;
    let root = demo(&[("queries/bad.toml", clashes)]);
    let (_, json) = salvo(&root, &["generate", "--database-url", &database.url()]);
    let message = json["error"]["message"].as_str().unwrap();
    for expected in [
        "[a]: the name Uuid is taken",
        "[b]: the name Vec is taken",
        "[c]: the name UserRole is taken",
        "[handle_e]: the handler of [e] has this name",
        "the type query_error cannot become a Rust enum",
        "1_status",
    ] {
        assert!(message.contains(expected), "no {expected} in\n{message}");
    }
    assert_eq!(message.lines().count(), 6, "{message}");
}

#[test]
fn explains_what_it_needs_before_it_starts() {
    let code = |root: &TempDir, args: &[&str]| {
        let before = snapshot(root.path());
        let (exit, json) = salvo(root, args);
        assert_eq!(exit, 1, "{json:#}");
        assert_eq!(before, snapshot(root.path()));
        let error = &json["error"];
        (
            error["code"].as_str().unwrap().to_owned(),
            error["message"].as_str().unwrap().to_owned(),
        )
    };
    assert_eq!(code(&demo(&[]), &["generate"]).0, "NO_QUERIES");

    let root = demo(&[
        (
            "queries/a.toml",
            "[x]\nroute = 'GET /a/{id}'\nreturns = 'one'\nsql = 'select :id::int as id'\n",
        ),
        (
            "queries/b.toml",
            "[x]\nroute = 'GET /a/{key}'\nreturns = 'one'\nsql = 'select :key::int as key'\n",
        ),
        (
            "queries/c.toml",
            "[x]\nsql = 'select $1'\n[new]\nroute = 'GET /a/new'\nreturns = 'one'\nsql = 'select 1 as x'\n",
        ),
    ]);
    let (name, message) = code(&root, &["generate"]);
    assert_eq!(name, "INVALID_QUERY");
    assert!(message.contains("queries/b.toml [x]: queries/a.toml [x] already answers GET /a/{}"));
    assert!(message.contains("queries/c.toml [x]: use `:name`"));
    assert!(message.contains("queries/a.toml [x] would answer GET /a/new first"));

    // What is wrong with a list, without a look at the database.
    let cases = [
        (
            "route = 'GET /1'\nsql = 'delete from a using :list l where l.id = a.id'",
            "needs a JSON body",
        ),
        (
            "route = 'POST /2'\nsql = 'insert into a (user_id) select l.user_id from :list l'",
            "in the list `:list` the client would choose it. Write `:user_id` instead",
        ),
        (
            "route = 'POST /3'\nparams.list.x = 'login'\nsql = 'insert into a (x) select l.x from :list l'",
            "the same for every object",
        ),
        (
            "route = 'POST /4'\nparams.list = 'uuidv7'\nsql = 'insert into a (x) select l.x from :list l'",
            "`params.list.id = \"uuidv7\"`",
        ),
        (
            "route = 'POST /5'\nparams.list.y = 'uuidv7'\nsql = 'insert into a (x) select l.x from :list l'",
            "has no list `:list` with a field `y`",
        ),
        (
            "route = 'POST /6'\nparams.list.x = 7\nsql = 'insert into a (x) select l.x from :list l'",
            "expected text like",
        ),
        (
            "route = 'POST /{list}'\nsql = 'insert into a (x) select l.x from :list l'",
            "cannot be in the path",
        ),
        ("sql = 'insert into a select * from :list'", "an alias"),
        (
            "route = 'POST /12'\nsql = 'insert into orders (user_id, amount) select O.USER_ID, O.Amount from :orders O'",
            "says where `:user_id` comes from, but in the list `:orders`",
        ),
        (
            "sql = 'insert into teams (name) select t.name from :teams? t'",
            "cannot be left out",
        ),
        (
            "sql = 'delete from teams'\nlogin = true",
            "login only applies to a query with a route",
        ),
        (
            "sql = 'delete from teams'\nhoops = ['crate::a::b']",
            "hoops only applies to a query with a route",
        ),
        (
            "sql = 'delete from teams where name = :name'\ncheck.name.max = 3",
            "check only applies to a query with a route",
        ),
        (
            "returns = 'page'\nsql = 'select id from teams'",
            "without an order, rows can be on two pages or on none",
        ),
        (
            "returns = 'page'\nsql = 'select id from (select id from teams order by id limit 3) t'",
            "without an order",
        ),
        (
            "returns = 'page'\nsort = ['id']\nsql = 'select id from teams limit 3'",
            "remove them from the SQL",
        ),
        (
            "returns = 'many'\nsort = ['id']\nsql = 'select id from teams order by id'",
            "sort writes the `order by`",
        ),
        (
            "returns = 'many'\nsort = ['id', '-id']\nsql = 'select id from teams'",
            "sort has `id` twice",
        ),
        (
            "returns = 'many'\nsort = ['id']\nsql = 'delete from teams returning id'",
            "sort is for `select`",
        ),
        (
            "returns = 'many'\nsort = ['id']\nsql = 'select id from teams where name = :sort'",
            "the client already sends `sort` for the order",
        ),
        (
            "returns = 'page'\nsql = 'select id from teams where name = :size order by id'",
            "the client already sends `size` for the page",
        ),
        (
            "returns = 'page'\nsql = 'select id from teams where name = :limit order by id'",
            "has a `:limit` of its own",
        ),
        (
            "returns = 'many'\npage.size = 3\nsql = 'select id from teams'",
            "page only applies to",
        ),
        (
            "returns = 'page'\npage.size = 300\nsql = 'select id from teams order by id'",
            "at most page.max, which is 100",
        ),
        (
            "route = 'POST /30'\ncheck.label.max = 3\nsql = 'delete from teams where name = :name'",
            "check.label is not used in the SQL as `:label`",
        ),
        (
            "route = 'POST /31'\ncheck.list.y.max = 3\nsql = 'insert into a (x) select l.x from :list l'",
            "the SQL has no list `:list` with a field `y`",
        ),
        (
            "route = 'DELETE /32/{name}'\ncheck.name.max = 3\nsql = 'delete from teams where name = :name'",
            "`name` is in the path",
        ),
        (
            "route = 'POST /33'\ncheck.user_id.max = 3\nsql = 'delete from teams where name = :user_id'",
            "the client does not send `user_id`",
        ),
        (
            "route = 'POST /34'\ncheck.name.max = 'x'\nsql = 'delete from teams where name = :name'",
            "expected a number",
        ),
        (
            "route = 'POST /37'\ncheck.name = { mx = 3 }\nsql = 'delete from teams where name = :name'",
            "check.name: there is `min` and `max`, but no `mx`",
        ),
        (
            "route = 'POST /38'\nhoops = ['crate::a::b // c']\nsql = 'delete from teams'",
            "is not a path like",
        ),
        (
            "route = 'POST /35'\nhoops = ['require_admin']\nsql = 'delete from teams'",
            "is not a path like",
        ),
        (
            "route = 'POST /36'\nhoops = ['crate::a::b; panic!()']\nsql = 'delete from teams'",
            "is not a path like",
        ),
    ];
    for (query, expected) in cases {
        let root = demo(&[("queries/a.toml", &format!("[x]\n{query}\n"))]);
        let (name, message) = code(&root, &["generate"]);
        assert_eq!(name, "INVALID_QUERY", "{query}");
        assert!(
            message.contains(expected),
            "expected {expected} in {message}"
        );
    }

    let root = demo(&[(
        "queries/a.toml",
        "login = true\n[x]\nsql = 'delete from teams'\n",
    )]);
    let (_, message) = code(&root, &["generate"]);
    assert!(
        message.contains("Before the first one there can only be `hoops`"),
        "{message}"
    );

    let query =
        "[x]\nroute = 'GET /{user_id}'\nreturns = 'one'\nsql = 'select :user_id::int as x'\n";
    let root = demo(&[("queries/a.toml", query)]);
    let (name, message) = code(&root, &["generate"]);
    assert_eq!(name, "INVALID_QUERY");
    assert!(message.contains("it is in the path"), "{message}");
    let settings = read(&root, "salvo.toml");
    for (source, expected) in [
        ("uuidv7", "queries that insert a row"),
        ("client", "only for a single query"),
        ("cookie", "path of a function"),
    ] {
        let changed = settings.replace("user_id = \"login\"", &format!("user_id = \"{source}\""));
        write(root.path(), "salvo.toml", &changed);
        let (name, message) = code(&root, &["generate"]);
        assert_eq!(name, "INVALID_SETTINGS");
        assert!(message.contains(expected), "{message}");
    }

    let root = demo(&[("queries/a.toml", "[x]\nsql = 'delete from users'\n")]);
    assert_eq!(code(&root, &["generate"]).0, "NO_DATABASE_URL");
    let mysql = ["generate", "--database-url", "mysql://localhost/x"];
    assert_eq!(code(&root, &mysql).0, "UNSUPPORTED_DATABASE");
    write(
        root.path(),
        ".env",
        "DATABASE_URL=\"postgres://me:hidden@127.0.0.1:1/x\" # local\n",
    );
    let (name, message) = code(&root, &["generate"]);
    assert_eq!(name, "DATABASE_UNAVAILABLE");
    assert!(!message.contains("hidden"), "{message}");
}

/// The queries that `salvo generate --examples` prints, tried with the requests in their comments.
const EXAMPLE_TESTS: &str = r##"use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use sqlx::PgPool;

const ANN: &str = "019b0000-0000-7000-8000-000000000001";
const BOB: &str = "019b0000-0000-7000-8000-000000000002";

struct Api(Service, PgPool);

impl Api {
    async fn send(&self, method: &str, path: &str, user: &str, body: Value) -> (u16, Value) {
        let url = format!("http://127.0.0.1{path}");
        let request = match method {
            "GET" => TestClient::get(url),
            "PATCH" => TestClient::patch(url).json(&body),
            "PUT" => TestClient::put(url).json(&body),
            _ => TestClient::post(url).json(&body),
        };
        let mut res = request.add_header("x-user", user, true).send(&self.0).await;
        let text = res.take_string().await.unwrap_or_default();
        let status = res.status_code.unwrap().as_u16();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn posts(&self) -> Value {
        let (status, posts) = self.send("GET", "/posts", ANN, Value::Null).await;
        assert_eq!(status, 200, "{posts}");
        posts
    }

    async fn number(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.1).await.unwrap()
    }
}

#[tokio::test]
async fn the_examples_do_what_they_say() {
    let url = std::env::var("DATABASE_URL").unwrap();
    let pool = PgPool::connect(&url).await.unwrap();
    let api = Api(Service::new(crate::app(pool.clone())), pool.clone());
    for (id, name) in [(ANN, "Ann"), (BOB, "Bob")] {
        sqlx::query("insert into users values ($1::uuid, $2)").bind(id).bind(name).execute(&pool).await.unwrap();
    }

    // Create many. The ids come from the server, whatever the client says, and keep the order of the list.
    let list = json!({"posts": [
        {"id": ANN, "title": "One", "body": "b", "tags": ["a", "b,\"c\""]},
        {"title": "Two", "tags": []},
    ]});
    let (status, made) = api.send("POST", "/posts/batch", ANN, list.clone()).await;
    assert_eq!(status, 200, "{made}");
    assert_eq!((&made[0]["title"], &made[1]["title"]), (&json!("One"), &json!("Two")));
    let (one, two) = (made[0]["id"].as_str().unwrap(), made[1]["id"].as_str().unwrap());
    assert!(one != ANN && one < two);
    assert_eq!(api.number("select count(*) from posts where tags = '{a,\"b,\\\"c\\\"\"}'").await, 1);
    let bobs = json!({"posts": [{"title": "Bob's", "tags": []}]});
    let (_, bobs) = api.send("POST", "/posts/batch", BOB, bobs).await;
    let bobs = bobs[0]["id"].as_str().unwrap();
    // All or nothing, and an empty list is fine.
    let broken = json!({"posts": [{"title": "Fine", "tags": []}, {"title": null, "tags": []}]});
    assert_eq!(api.send("POST", "/posts/batch", ANN, broken).await.0, 400);
    assert_eq!(api.send("POST", "/posts/batch", ANN, json!({"posts": []})).await, (200, json!([])));
    assert_eq!(api.send("POST", "/posts/batch", ANN, json!({})).await.0, 400);
    assert_eq!(api.send("POST", "/posts/batch", "", list).await.0, 401);
    assert_eq!(api.number("select count(*) from posts").await, 3);

    // More than Salvo's usual 64 KiB, but not without a limit.
    let many = |count: usize| {
        let posts: Vec<_> = (0..count).map(|_| json!({"title": "x".repeat(1000), "tags": []})).collect();
        json!({"posts": posts})
    };
    assert_eq!(api.send("POST", "/posts/batch", BOB, many(900)).await.0, 200);
    assert_eq!(api.send("POST", "/posts/batch", BOB, many(1100)).await.0, 413);
    sqlx::query("delete from posts where length(title) = 1000").execute(&pool).await.unwrap();

    // Change many, each in its own way, and only one's own.
    let changes = json!({"posts": [{"id": one, "body": null}, {"id": two, "title": "2"}, {"id": bobs, "title": "Mine"}]});
    assert_eq!(api.send("PATCH", "/posts/batch", ANN, changes).await, (200, json!({"count": 2})));
    let now = "select count(*) from posts where (title, body is null) in (('One', true), ('2', true), ('Bob''s', true))";
    assert_eq!(api.number(now).await, 3);
    let tag = json!({"ids": [one, two, bobs], "tag": "news"});
    assert_eq!(api.send("POST", "/posts/tag", ANN, tag.clone()).await, (200, json!({"count": 2})));
    assert_eq!(api.send("POST", "/posts/tag", ANN, tag).await, (200, json!({"count": 0})));

    // Many at the same time, in any order.
    let made: Vec<_> = (0..300).map(|n| json!({"title": format!("Crowd {n}"), "tags": []})).collect();
    let (_, made) = api.send("POST", "/posts/batch", ANN, json!({"posts": made})).await;
    let crowd: Vec<_> = made.as_array().unwrap().iter().map(|post| json!({"id": post["id"], "title": "Crowd"})).collect();
    let keys: Vec<_> = (0..300).map(|n| json!({"key": format!("crowd {n}"), "value": "1"})).collect();
    let requests = (0..30).map(|n| {
        let mix = |list: &[Value]| {
            let mut list = list.to_vec();
            list.rotate_left(n * 10);
            if n % 2 == 0 {
                list.reverse();
            }
            list
        };
        let ids = |count: usize| mix(&crowd).iter().take(count).map(|post| post["id"].clone()).collect::<Vec<_>>();
        let (method, path, list) = [
            ("POST", "/posts/tag", json!({"ids": ids(300), "tag": format!("tag {n}")})),
            ("POST", "/posts/delete", json!({"ids": ids(100)})),
            ("PATCH", "/posts/batch", json!({"posts": mix(&crowd)})),
            ("PUT", "/posts/batch", json!({"posts": mix(&crowd)})),
            ("PUT", "/settings", json!({"settings": mix(&keys)})),
        ][n % 5].clone();
        let api = &api;
        async move { api.send(method, path, ANN, list).await.0 }
    });
    let answers = futures_util::future::join_all(requests).await;
    assert!(answers.iter().all(|status| [200, 204].contains(status)), "{answers:?}");
    sqlx::query("delete from posts where title = 'Crowd'").execute(&pool).await.unwrap();
    sqlx::query("delete from settings").execute(&pool).await.unwrap();

    // A deadlock with something else: nothing happens, and the client may try again.
    let mut other = pool.begin().await.unwrap();
    // The request is the one that gives up.
    sqlx::query("set local deadlock_timeout = '1min'").execute(&mut *other).await.unwrap();
    let touch = "update posts set tags = tags where id = $1::uuid";
    sqlx::query(touch).bind(two).execute(&mut *other).await.unwrap();
    let both = json!({"posts": [{"id": one, "title": "?"}, {"id": two, "title": "?"}]});
    let (answer, ()) = tokio::join!(api.send("PATCH", "/posts/batch", ANN, both), async {
        let waiting = "select count(*) from pg_stat_activity where datname = current_database() and wait_event_type = 'Lock'";
        while api.number(waiting).await == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        sqlx::query(touch).bind(one).execute(&mut *other).await.unwrap();
    });
    other.rollback().await.unwrap();
    assert_eq!((answer.0, &answer.1["error"]["code"]), (409, &json!("TRY_AGAIN")));
    assert_eq!(api.number("select count(*) from posts where title = '?'").await, 0);

    // Save by a key that the client knows.
    let settings = json!({"settings": [{"key": "theme", "value": "dark"}, {"key": "language", "value": "en"}]});
    assert_eq!(api.send("PUT", "/settings", ANN, settings).await.0, 204);
    let settings = json!({"settings": [{"key": "theme", "value": "light"}]});
    assert_eq!(api.send("PUT", "/settings", ANN, settings).await.0, 204);
    assert_eq!(api.number("select count(*) from settings where value in ('light', 'en')").await, 2);
    let twice = json!({"settings": [{"key": "x", "value": "1"}, {"key": "x", "value": "2"}]});
    let (status, error) = api.send("PUT", "/settings", ANN, twice).await;
    assert_eq!((status, &error["error"]["code"]), (400, &json!("INVALID_VALUE")));
    assert_eq!(api.send("PUT", "/settings", ANN, json!({"settings": []})).await.0, 204);

    // Save with an id if there is one.
    let save = json!({"posts": [{"title": "Three"}, {"id": two, "title": "Two"}, {"id": bobs, "title": "Mine"}, {"id": ANN, "title": "?"}]});
    let (status, saved) = api.send("PUT", "/posts/batch", ANN, save).await;
    assert_eq!((status, saved.as_array().unwrap().len()), (200, 2), "{saved}");
    let mut titles: Vec<_> = saved.as_array().unwrap().iter().map(|post| post["title"].as_str().unwrap()).collect();
    titles.sort();
    assert_eq!(titles, ["Three", "Two"]);
    let twice = json!({"posts": [{"id": two, "title": "a"}, {"id": two, "title": "b"}]});
    assert_eq!(api.send("PUT", "/posts/batch", ANN, twice).await.0, 400);

    // A row and its children in one request.
    let post = json!({"title": "Four", "comments": [{"body": "First!"}, {"body": "Second"}]});
    let (status, four) = api.send("POST", "/posts", ANN, post).await;
    assert_eq!((status, &four["title"]), (200, &json!("Four")), "{four}");
    assert_eq!((&four["comments"][0]["body"], &four["comments"][1]["body"]), (&json!("First!"), &json!("Second")));
    let edits = json!({"comments": [{"id": four["comments"][1]["id"], "body": "2nd"}]});
    assert_eq!(api.send("PATCH", "/comments/batch", BOB, edits.clone()).await, (200, json!({"count": 0})));
    assert_eq!(api.send("PATCH", "/comments/batch", ANN, edits).await, (200, json!({"count": 1})));
    assert_eq!(api.number("select count(*) from comments where body = '2nd'").await, 1);
    let four = four["id"].as_str().unwrap();
    let empty = json!({"title": "Five", "comments": []});
    assert_eq!(api.send("POST", "/posts", ANN, empty).await.1["comments"], json!([]));

    // Read them back: objects, lists in rows, and a comment whose writer is gone.
    sqlx::query("update comments set user_id = null where body = 'First!'").execute(&pool).await.unwrap();
    let posts = api.posts().await;
    let find = |posts: &Value, id: &str| posts.as_array().unwrap().iter().find(|post| post["id"] == id).unwrap().clone();
    let post = find(&posts, four);
    assert_eq!(post["author"], json!({"id": ANN, "name": "Ann"}));
    let comments = post["comments"].as_array().unwrap();
    assert_eq!((&comments[0]["body"], &comments[0]["writer"]), (&json!("First!"), &Value::Null));
    assert_eq!(comments[1]["writer"], json!({"id": ANN, "name": "Ann"}));
    assert_eq!(find(&posts, one)["comments"], json!([]));
    assert_eq!(posts[0]["title"], "Five");

    // Pages of them, and the way down a long list.
    let found = api.send("GET", "/posts/search?keyword=o&sort=title&size=2", ANN, Value::Null).await;
    assert_eq!(found.0, 200, "{}", found.1);
    let titles = |posts: &Value| -> Vec<String> {
        posts.as_array().unwrap().iter().map(|post| post["title"].as_str().unwrap().to_owned()).collect()
    };
    let total = api.number("select count(*) from posts where title ilike '%o%'").await;
    assert_eq!((&found.1["total"], found.1["items"].as_array().unwrap().len()), (&json!(total), 2));
    let all = api.send("GET", "/posts/older", ANN, Value::Null).await.1;
    assert_eq!(titles(&all), titles(&posts));
    let rest = api.send("GET", &format!("/posts/older?before={}", all[1]["id"].as_str().unwrap()), ANN, Value::Null).await.1;
    assert_eq!(titles(&rest), titles(&all)[2..]);
    let blank = json!({"comments": [{"id": four, "body": " "}]});
    let (status, error) = api.send("PATCH", "/comments/batch", ANN, blank).await;
    assert_eq!((status, &error["error"]["fields"]), (400, &json!({"comments.0.body": "needs 1 to 2000 characters"})));

    // Replace the children: one stays, one is new, one is gone.
    let second = comments[1]["id"].as_str().unwrap();
    let path = format!("/posts/{four}/comments");
    let next = json!({"comments": [{"id": second, "body": "Changed"}, {"body": "Third"}]});
    assert_eq!(api.send("PUT", &path, BOB, next.clone()).await.0, 204);
    assert_eq!(find(&api.posts().await, four), post);
    assert_eq!(api.send("PUT", &path, ANN, next).await.0, 204);
    let comments = find(&api.posts().await, four)["comments"].clone();
    assert_eq!((&comments[0]["id"], &comments[0]["body"]), (&json!(second), &json!("Changed")));
    assert_eq!((&comments[1]["body"], comments.as_array().unwrap().len()), (&json!("Third"), 2));
    // The id of a comment on another post changes nothing.
    let stolen = json!({"comments": [{"id": second, "body": "Stolen"}]});
    assert_eq!(api.send("PUT", &format!("/posts/{one}/comments"), ANN, stolen).await.0, 204);
    assert_eq!(find(&api.posts().await, four)["comments"], comments);

    // The author of a post decides about the comments on it.
    let ids = json!({"ids": [second]});
    assert_eq!(api.send("POST", "/comments/delete", BOB, ids.clone()).await, (200, json!([])));
    assert_eq!(api.send("POST", "/comments/delete", ANN, ids).await, (200, json!([{"id": second}])));

    // Delete many, with what belongs to them, and only one's own.
    let ids = json!({"ids": [one, two, four, bobs]});
    assert_eq!(api.send("POST", "/posts/delete", ANN, ids).await, (200, json!({"count": 3})));
    assert_eq!(api.number("select count(*) from comments").await, 0);
    assert_eq!(api.number("select count(*) from posts where user_id::text like '%2'").await, 1);
    assert_eq!(api.send("POST", "/posts/delete", ANN, json!({"ids": []})).await, (200, json!({"count": 0})));
}

#[tokio::test]
async fn the_docs_show_objects_and_lists() {
    let pool = PgPool::connect_lazy("postgres://localhost").unwrap();
    let (doc, problems) = OpenApi::new("Demo", "1.0.0").merge_router_with_diagnostics(&crate::app(pool), "/");
    assert!(problems.is_empty(), "{problems:?}");
    let doc: Value = serde_json::from_str(&doc.to_json().unwrap()).unwrap();
    let schemas = &doc["components"]["schemas"];
    let list = |name: &str| json!({"type": "array", "items": {"$ref": format!("#/components/schemas/{name}")}});
    assert_eq!(schemas["Post"]["properties"]["comments"], list("PostComment"));
    assert_eq!(schemas["Post"]["properties"]["author"]["$ref"], "#/components/schemas/PostAuthor");
    assert_eq!(schemas["Post"]["required"], json!(["id", "title", "author", "comments"]));
    assert_eq!(schemas["PostComment"]["required"], json!(["id", "body"]));
    assert_eq!(schemas["CreatePostsBody"]["properties"], json!({"posts": list("CreatePostsBodyPost")}));
    assert_eq!(schemas["CreatePostsBodyPost"]["required"], json!(["title", "tags"]));
    assert_eq!(schemas["CreatePostsBodyPost"]["properties"].get("id"), None);
    assert_eq!(schemas["Count"]["required"], json!(["count"]));
}
"##;

#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn the_examples_work() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_salvo"))
        .args(["generate", "--examples"])
        .output()
        .unwrap();
    let examples = String::from_utf8(output.stdout).unwrap();
    // The tables are in the comment at the top.
    let tables = examples.lines().take_while(|line| line.starts_with('#'));
    let tables = tables.filter_map(|line| line.strip_prefix("#   "));
    let tables: Vec<_> = tables.collect();
    let database = Database::new("examples", &tables.join("\n"));
    let url = database.url();
    let root = demo(&[("queries/examples.toml", &examples)]);
    let settings = read(&root, "salvo.toml").replace("\"users.email\"", "");
    write(root.path(), "salvo.toml", &settings);

    succeed(&root, &["generate", "--database-url", &url]);
    cargo(&root, &["check"], &url);
    let manifest = read(&root, "Cargo.toml");
    let dev = "[dev-dependencies]\nserde_json = \"1\"\nfutures-util = \"0.3\"\n";
    write(
        root.path(),
        "Cargo.toml",
        &manifest.replace("[dev-dependencies]\n", dev),
    );
    write(root.path(), "src/tests.rs", EXAMPLE_TESTS);
    cargo(&root, &["test", "the_"], &url);
}

const TEAMS: &str = r#"
[teams]
route = "GET /teams"
returns = "many"
sql = '''
select t.id, t.name, count(*) over () as "page.total", t.name as "page.first",
  array(
    select u.id, u.name, u.bio, u.role, array(
      select o.id, o.amount, o.note, o.due, o.at, o.roles, o."type", o.nick, o.created_at,
        array(select o.amount union all select null where false) as amounts
      from orders o where o.user_id = u.id order by o.id
    ) as orders
    from users u where u.team_id = t.id order by u.name
  ) as members
from teams t order by t.name
'''

[with_team]
route = "GET /users/with-team"
returns = "many"
row = "Member"
sql = '''
select u.name, t.id as "team.id", t.name as "team.name", b.id as "boss.id", c.name as "boss.team.name"
from users u left join teams t on t.id = u.team_id
left join users b on b.name = 'Boss' and b.id <> u.id left join teams c on c.id = b.team_id
order by u.name
'''

[add_orders]
route = "POST /orders/batch"
returns = "many"
sql = '''
insert into orders (user_id, amount, note, due, at, roles, "type", nick)
select :user_id, o.amount, o.note?, o.due?, o.at?, o.roles, o.type, o.nick? from :orders o
returning id
'''

[edit_orders]
route = "PATCH /orders/batch"
returns = "count"
sql = '''
update orders t set
  amount = coalesce(o.amount?, t.amount),
  note = case when o.note.sent then o.note else t.note end,
  due = case when o.due.sent then o.due else t.due end,
  roles = case when o.roles.sent then coalesce(o.roles, '{}'::user_role[]) else t.roles end
from :orders o where o.id = t.id and t.user_id = :user_id
'''

[set_roles]
route = "PUT /teams/{id}/roles"
params.changes.id = "client"
sql = "update users u set role = c.role from :changes c where u.id = c.id and u.team_id = :id"

# Without a route the private column is there for Rust and not in the JSON.
[contacts]
returns = "many"
sql = '''
select t.id, array(select u.id, u.email from users u where u.team_id = t.id) as people,
  min(m.email) as "first.email", min(m.name) as "first.name"
from teams t join users m on m.team_id = t.id group by t.id
'''

# What an outer join does not find is null, also when Postgres computes some of it or it is in a subquery.
[newest]
route = "GET /teams/newest"
returns = "many"
sql = '''
select t.name, array(select u.name from users u where u.team_id = t.id) as names,
  m.id as "member.id", upper(m.name) as "member.name", l.id as "last.id", l.name as "last.name", l.bio as "last.more.bio",
  array(
    select u.name, b.id as "boss.id", coalesce(b.name, b.bio) as "boss.name"
    from users u left join users b on b.name = 'Boss' and u.team_id = t.id and u.role = 'member'
    where u.team_id = t.id
  ) as people
from teams t left join users m on m.team_id = t.id
left join lateral (select u.id, u.name, u.bio from users u where u.team_id = t.id order by u.id desc limit 1) l on true
order by t.name
'''

[close_teams]
route = "POST /teams/close"
returns = "count"
login = true
sql = "delete from teams where id = any(:ids)"

# Postgres names the columns of a subquery after the fields.
[ways]
returns = "many"
sql = '''
select s.n, s.role, s.id, s.other, s.at, s.name, s.size, s.tags::text[] as tags from (
  select distinct on (w.n) W.N::int, w.role::public.user_role, (w.id)::uuid, w.other :: uuid,
    w.at::timestamp(3) with time zone, w.name, ((w.size)::numeric(10, 2)), w.tags::tag_list
  from :ways w order by w.n
) s
'''

# Names that the generator uses inside, too.
[max_size]
returns = "one"
sql = "select 1 as one"

[points]
returns = "many"
sql = '''
with a1 as (select 1 as x, 2 as c1)
select x, a1.c1, array(select l.x, l.c1, l.a1::text[], a1.x as v from :points l) as c2 from a1
'''

[echo]
returns = "many"
sql = '''
select r.a::bool as a, r.b::int2 as b, r.c::float8 as c, r.d::real as d, r.e::timestamptz as e, r.f::timestamp as f,
  r.g::json as g, r.h::char(3) as h, r.j?::user_role as j, r.k::bytea as k, r.l::varchar(9) as l,
  r.m::name as m, r.n::jsonb[] as n, r.o::int8 as o, r.p::numeric[] as p, r.q?::timestamptz[] as q, r.user::text as user,
  r.type?::jsonb as "type", r."Up"::int as "Up", r.k2?::bytea as k2, r.r::user_role[] as r
from :rows r
'''
"#;

const TEAM_TESTS: &str = r##"use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::queries::UserRole;
use crate::queries::teams::{self, EchoRow};

const ANN: &str = "019b0000-0000-7000-8000-000000000001";
const BOSS: &str = "019b0000-0000-7000-8000-000000000002";
const RED: &str = "019b0000-0000-7000-8000-00000000000a";

async fn send(service: &Service, method: &str, path: &str, body: Value) -> (u16, Value) {
    let url = format!("http://127.0.0.1{path}");
    let request = match method {
        "GET" => TestClient::get(url),
        "PATCH" => TestClient::patch(url).json(&body),
        "PUT" => TestClient::put(url).json(&body),
        _ => TestClient::post(url).json(&body),
    };
    let mut res = request.add_header("x-user", ANN, true).send(service).await;
    let text = res.take_string().await.unwrap_or_default();
    (res.status_code.unwrap().as_u16(), serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[tokio::test]
async fn lists_and_objects_keep_every_type() {
    let url = std::env::var("DATABASE_URL").unwrap();
    let pool = PgPool::connect(&url).await.unwrap();
    let service = Service::new(crate::app(pool.clone()));
    let people = format!(
        "insert into teams values ('{RED}', 'Red'), (uuidv7(), 'Blue');
         insert into users (id, email, name, team_id) values
         ('{ANN}', 'ann@x', 'Ann', '{RED}'), ('{BOSS}', 'boss@x', 'Boss', null)"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(people)).execute(&pool).await.unwrap();

    let order = json!({
        "amount": "12345678.90", "note": {"a": [1, null]}, "due": "2026-02-28", "at": "09:30:00",
        "roles": ["admin", "read-only"], "type": "it's \"new\"", "nick": "Nick",
    });
    let small = json!({"amount": 1.5, "roles": [], "type": "t"});
    let (status, ids) = send(&service, "POST", "/orders/batch", json!({"orders": [order, small]})).await;
    assert_eq!(status, 200, "{ids}");

    let (status, teams) = send(&service, "GET", "/teams", Value::Null).await;
    assert_eq!(status, 200, "{teams}");
    assert_eq!((&teams[0]["name"], &teams[0]["members"]), (&json!("Blue"), &json!([])));
    assert_eq!(teams[1]["page"], json!({"total": 2, "first": "Red"}));
    let ann = &teams[1]["members"][0];
    assert_eq!((&ann["name"], &ann["bio"], &ann["role"]), (&json!("Ann"), &Value::Null, &json!("member")));
    let orders = &ann["orders"];
    for (key, value) in order.as_object().unwrap() {
        assert_eq!(orders[0][key], *value, "{key}");
    }
    assert_eq!(orders[0]["amounts"], json!(["12345678.90"]));
    assert_eq!((&orders[1]["amount"], &orders[1]["roles"], &orders[1]["due"]), (&json!("1.50"), &json!([]), &Value::Null));
    assert!(orders[0]["created_at"].as_str().unwrap().ends_with('Z'), "{orders}");

    // Null clears, and what is left out stays.
    let changes = json!({"orders": [
        {"id": ids[0]["id"], "note": null, "roles": null},
        {"id": ids[1]["id"], "amount": 2, "due": "2026-03-01", "roles": ["member"]},
    ]});
    let (status, count) = send(&service, "PATCH", "/orders/batch", changes).await;
    assert_eq!((status, count), (200, json!({"count": 2})));
    let (_, teams) = send(&service, "GET", "/teams", Value::Null).await;
    let orders = &teams[1]["members"][0]["orders"];
    assert_eq!((&orders[0]["note"], &orders[0]["roles"], &orders[0]["due"]), (&Value::Null, &json!([]), &json!("2026-02-28")));
    assert_eq!((&orders[1]["amount"], &orders[1]["roles"], &orders[1]["due"]), (&json!("2.00"), &json!(["member"]), &json!("2026-03-01")));

    // An object is null when the join finds nothing. The one inside it depends on another table.
    let (_, members) = send(&service, "GET", "/users/with-team", Value::Null).await;
    let boss = json!({"id": BOSS, "team": null});
    let ann = json!({"name": "Ann", "team": {"id": RED, "name": "Red"}, "boss": boss});
    assert_eq!(members[0], ann, "{members}");
    assert_eq!(members[1], json!({"name": "Boss", "team": null, "boss": null}));

    let roles = json!({"changes": [{"id": ANN, "role": "admin"}, {"id": BOSS, "role": "admin"}]});
    let path = format!("/teams/{RED}/roles");
    assert_eq!(send(&service, "PUT", &path, roles).await.0, 204);
    assert_eq!(send(&service, "PUT", &path, json!({"changes": []})).await.0, 204);
    let wrong = json!({"changes": [{"id": ANN, "role": "king"}]});
    assert_eq!(send(&service, "PUT", &path, wrong).await.0, 400);
    let admins: i64 = sqlx::query_scalar("select count(*) from users where role = 'admin'").fetch_one(&pool).await.unwrap();
    assert_eq!(admins, 1);

    let (status, teams) = send(&service, "GET", "/teams/newest", Value::Null).await;
    assert_eq!(status, 200, "{teams}");
    let nothing = json!({"name": "Blue", "names": [], "member": null, "last": null, "people": []});
    assert_eq!(teams[0], nothing);
    assert_eq!(teams[1]["member"], json!({"id": ANN, "name": "ANN"}));
    assert_eq!(teams[1]["last"], json!({"id": ANN, "name": "Ann", "more": {"bio": null}}));
    // She is an admin by now.
    assert_eq!(teams[1]["people"], json!([{"name": "Ann", "boss": null}]));
    sqlx::query("update users set role = 'member'").execute(&pool).await.unwrap();
    let newest = teams::newest(&pool).await.unwrap();
    let names: &Vec<String> = &newest[1].names;
    assert_eq!(names, &["Ann"]);
    let boss = serde_json::to_value(&newest[1].people[0].boss).unwrap();
    assert_eq!(boss, json!({"id": BOSS, "name": "Boss"}));

    let ids = json!({"ids": vec![BOSS; 20_000]});
    assert_eq!(send(&service, "POST", "/teams/close", ids.clone()).await, (200, json!({"count": 0})));
    let close = TestClient::post("http://127.0.0.1/teams/close").json(&ids);
    assert_eq!(close.send(&service).await.status_code, Some(StatusCode::UNAUTHORIZED));

    let way = |n: i32, name: &str| teams::WaysWay {
        n,
        role: UserRole::Admin,
        id: ANN.parse().unwrap(),
        other: BOSS.parse().unwrap(),
        at: "2026-01-02T03:04:05Z".parse().unwrap(),
        name: name.into(),
        size: "1.50".parse().unwrap(),
        tags: vec!["a".into(), "b,c".into()],
    };
    let ways = teams::ways(&pool, &[way(2, "two"), way(1, "one"), way(1, "one")]).await.unwrap();
    let ways = serde_json::to_value(&ways).unwrap();
    assert_eq!((&ways[0]["name"], &ways[1]["name"], &ways[2]), (&json!("one"), &json!("two"), &Value::Null));
    assert_eq!((&ways[0]["size"], &ways[0]["tags"]), (&json!("1.50"), &json!(["a", "b,c"])));

    let point = teams::PointsPoint { x: "1".into(), c1: "2".into(), a1: vec!["3".into()] };
    let points = teams::points(&pool, &[point]).await.unwrap();
    let list = json!([{"x": "1", "c1": "2", "a1": ["3"], "v": 1}]);
    assert_eq!(serde_json::to_value(&points).unwrap(), json!([{"x": 1, "c1": 2, "c2": list}]));

    let contacts = teams::contacts(&pool).await.unwrap();
    assert_eq!(contacts[0].people[0].email, "ann@x");
    assert_eq!(serde_json::to_value(&contacts[0].people[0]).unwrap(), json!({"id": ANN}));
    assert_eq!(contacts[0].first.email.as_deref(), Some("ann@x"));
    let shown = serde_json::to_value(&contacts).unwrap();
    assert_eq!(shown[0], json!({"id": RED, "first": {"name": "Ann"}}));
}

#[tokio::test]
async fn an_echo_returns_what_it_got() {
    let url = std::env::var("DATABASE_URL").unwrap();
    let pool = PgPool::connect(&url).await.unwrap();
    let row = teams::EchoRowItem {
        a: true,
        b: -3,
        c: 0.1,
        d: 1.5,
        e: "2026-01-02T03:04:05.678901Z".parse().unwrap(),
        f: "2026-01-02T03:04:05".parse().unwrap(),
        g: json!({"x": "ü"}),
        h: "ab".into(),
        j: Some(UserRole::ReadOnly),
        k: vec![0, 255],
        l: "long, \"text\" {}".into(),
        m: "name".into(),
        n: vec![json!({"a": null}), json!(2)],
        o: i64::MAX,
        p: vec!["12345678901234567890.123".parse().unwrap()],
        q: Some(vec!["2026-01-02T03:04:05Z".parse().unwrap()]),
        user: "u\n'\\".into(),
        r#type: Some(json!([1])),
        Up: 7,
        k2: None,
        r: vec![UserRole::Admin, UserRole::ReadOnly],
    };
    let mut other = row.clone();
    (other.j, other.q, other.r#type, other.k2, other.p) = (None, None, None, Some(vec![1]), vec![]);
    let found = teams::echo(&pool, &[row, other]).await.unwrap();
    let first: &EchoRow = &found[0];
    assert_eq!((first.a, first.b, first.c, first.d), (Some(true), Some(-3), Some(0.1), Some(1.5)));
    assert_eq!(first.e.unwrap().to_rfc3339(), "2026-01-02T03:04:05.678901+00:00");
    assert_eq!(first.f.unwrap().to_string(), "2026-01-02 03:04:05");
    assert_eq!((&first.g, first.h.as_deref()), (&Some(json!({"x": "ü"})), Some("ab ")));
    assert_eq!(first.j, Some(UserRole::ReadOnly));
    assert_eq!((first.k.as_deref(), first.l.as_deref()), (Some(&[0, 255][..]), Some("long, \"te")));
    assert_eq!((first.m.as_deref(), first.o), (Some("name"), Some(i64::MAX)));
    assert_eq!(first.n, Some(vec![json!({"a": null}), json!(2)]));
    assert_eq!(first.p.as_ref().unwrap()[0].to_string(), "12345678901234567890.123");
    assert_eq!(first.q.as_ref().unwrap().len(), 1);
    assert_eq!((first.user.as_deref(), &first.r#type, first.Up), (Some("u\n'\\"), &Some(json!([1])), Some(7)));
    assert_eq!(first.r, Some(vec![UserRole::Admin, UserRole::ReadOnly]));
    let second = &found[1];
    assert_eq!((second.j, &second.q, &second.r#type, &second.k2), (None, &None, &None, &Some(vec![1])));
    assert_eq!(second.p, Some(vec![]));
}
"##;

#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn lists_and_objects_can_have_every_type() {
    let database = Database::new("types", SCHEMA);
    let url = database.url();
    let root = demo(&[("queries/teams.toml", TEAMS)]);
    succeed(&root, &["generate", "--database-url", &url]);
    cargo(&root, &["check"], &url);
    write(root.path(), "src/tests.rs", TEAM_TESTS);
    cargo(&root, &["test"], &url);
}

const PAGES: &str = r#"
hoops = ["crate::rules::mark"]

[list_orders]
route = "GET /orders"
returns = "page"
row = "Order"
page = { size = 2, max = 5 }
sort = ["-id", "due", "author.name", "type"]
sql = '''
select o.id, o.due, o."type", u.name as "author.name",
  array(select t.name from teams t where t.id = u.team_id and t.name <> :hidden) as teams
from orders o join users u on u.id = o.user_id
where (:type?::text is null or o."type" = :type) and (:not?::uuid[] is null or u.id <> all(:not))
for update of o;
'''

[list_teams]
route = "GET /teams"
returns = "page"
sql = "select name from teams order by name, id"

[some_teams]
route = "GET /teams/some"
returns = "many"
sort = ["name"]
sql = "select name from teams limit :limit -- few"

[all_teams]
route = "GET /teams/all"
returns = "many"
sort = ["name"]
sql = "select name from teams; -- everyone"

[big_orders]
returns = "page"
sort = ["-amount"]
sql = "select id, amount from orders where amount > :min; -- newest first"

[add_orders]
route = "POST /orders"
returns = "many"
hoops = ["crate::rules::only(\"ann\")"]
check.orders.min = 1
check.orders.type.max = 9
sql = '''
insert into orders (user_id, amount, due, "type")
select :user_id, o.amount, o.due?, o.type from :orders o returning id
'''

[edit_order]
route = "PATCH /orders/{id}"
returns = "one"
row = "Order"
check.type = {}
check.amount = { min = 0.5, max = 99.95 }
check.nick = { max = 5 }
check.roles.max = 1
sql = '''
with o as (
  update orders set amount = coalesce(:amount?, amount), "type" = coalesce(:type?, "type"),
    nick = case when :nick.sent then :nick::text::citext else nick end, roles = coalesce(:roles?, roles)
  where id = :id and user_id = :user_id returning *
)
select o.id, o.due, o."type", u.name as "author.name", array(select t.name from teams t where false) as teams
from o join users u on u.id = o.user_id
'''
"#;

const RULES: &str = r#"
pub mod rules {
    use salvo::prelude::*;

    #[handler]
    pub async fn mark(res: &mut Response) {
        res.add_header("x-mark", "1", true).unwrap();
    }

    pub struct Only(&'static str);

    pub fn only(role: &'static str) -> Only {
        Only(role)
    }

    #[handler]
    impl Only {
        async fn handle(&self, req: &mut Request, res: &mut Response, ctrl: &mut FlowCtrl) {
            if req.header::<String>("x-role").as_deref() != Some(self.0) {
                res.status_code(StatusCode::FORBIDDEN);
                ctrl.skip_rest();
            }
        }
    }
}
"#;

const PAGE_TESTS: &str = r##"use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::queries::orders::{self, BigOrdersParams, BigOrdersSort};

const ANN: &str = "019b0000-0000-7000-8000-000000000001";
const BOB: &str = "019b0000-0000-7000-8000-000000000002";

struct Api(Service);

impl Api {
    async fn send(&self, method: &str, path: &str, role: &str, body: Value) -> (u16, Value) {
        let url = format!("http://127.0.0.1{path}");
        let request = match method {
            "GET" => TestClient::get(url),
            "PATCH" => TestClient::patch(url).json(&body),
            _ => TestClient::post(url).json(&body),
        };
        let request = request.add_header("x-user", ANN, true).add_header("x-role", role, true);
        let mut res = request.send(&self.0).await;
        assert_eq!(res.headers()["x-mark"], "1", "the hoop of the file");
        let text = res.take_string().await.unwrap_or_default();
        let status = res.status_code.unwrap().as_u16();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// The total, and one field of every item.
    async fn page(&self, query: &str, field: &str) -> (i64, Vec<Value>) {
        let (status, page) = self.send("GET", &format!("/orders?hidden=-&{query}"), "", Value::Null).await;
        assert_eq!(status, 200, "{query}: {page}");
        let items = page["items"].as_array().unwrap().iter();
        (page["total"].as_i64().unwrap(), items.map(|item| item.pointer(field).unwrap().clone()).collect())
    }

    async fn wrong(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, body) = self.send(method, path, "ann", body).await;
        assert_eq!((status, &body["error"]["code"]), (400, &json!("INVALID_VALUE")), "{path} {body}");
        body["error"]["fields"].clone()
    }
}

#[tokio::test]
async fn pages_have_an_order_and_requests_have_limits() {
    let pool = PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
    let api = Api(Service::new(crate::app(pool.clone())));
    sqlx::raw_sql(
        "insert into teams (name) values ('Blue'), ('Red'), ('Green');
         insert into users (id, email, name) values
         ('019b0000-0000-7000-8000-000000000001', 'a', 'Ann'), ('019b0000-0000-7000-8000-000000000002', 'b', 'Bob')",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(api.send("GET", "/orders?hidden=-", "", Value::Null).await, (200, json!({"items": [], "total": 0})));

    // Who may do it, and what they may send. Fields of a list have a number, from 0.
    let one = json!({"amount": 1, "type": "a"});
    assert_eq!(api.send("POST", "/orders", "bob", json!({"orders": [one]})).await, (403, Value::Null));
    let fields = api.wrong("POST", "/orders", json!({"orders": []})).await;
    assert_eq!(fields, json!({"orders": "needs 1 to 3 items"}));
    let blank = json!({"amount": 1, "type": " \t"});
    let long = json!({"amount": 1, "type": "1234567890"});
    let fields = api.wrong("POST", "/orders", json!({"orders": [blank, one, long, one]})).await;
    assert_eq!(
        fields,
        json!({
            "orders": "needs 1 to 3 items",
            "orders.0.type": "needs 1 to 9 characters",
            "orders.2.type": "needs 1 to 9 characters",
        })
    );
    // What the hoop turned down and what was not valid changed nothing.
    assert_eq!(api.page("", "/id").await.0, 0);

    let order = |kind: &str, due: Option<&str>| json!({"amount": 2, "type": kind, "due": due});
    let list = json!({"orders": [order("ééééééééé", Some("2030-01-02")), order("b", None), order("c", Some("2030-01-01"))]});
    let (status, ids) = api.send("POST", "/orders", "ann", list).await;
    assert_eq!(status, 200, "{ids}");
    let list = json!({"orders": [order("b", None), order("b", Some("2030-01-03"))]});
    assert_eq!(api.send("POST", "/orders", "ann", list).await.0, 200);
    sqlx::query("update orders set user_id = $1::uuid where type = 'c'").bind(BOB).execute(&pool).await.unwrap();

    // Pages: two rows each here, and the total is right on the last one and after it, too.
    let kinds = |list: &[&str]| list.iter().map(|kind| json!(kind)).collect::<Vec<_>>();
    assert_eq!(api.page("", "/type").await, (5, kinds(&["b", "b"])));
    assert_eq!(api.page("page=2", "/type").await, (5, kinds(&["c", "b"])));
    assert_eq!(api.page("page=3", "/type").await, (5, kinds(&["ééééééééé"])));
    assert_eq!(api.page("page=4", "/type").await, (5, vec![]));
    assert_eq!(api.page("page=9223372036854775807&size=5", "/type").await, (5, vec![]));
    assert_eq!(api.page("size=5", "/type").await.1.len(), 5);
    assert_eq!(api.page("type=b", "/type").await, (3, kinds(&["b", "b"])));
    assert_eq!(api.page("type=x", "/type").await, (0, vec![]));
    assert_eq!(api.page(&format!("not={ANN}"), "/author/name").await, (1, vec![json!("Bob")]));
    let fields = api.wrong("GET", "/orders?hidden=-&page=0&size=6", Value::Null).await;
    assert_eq!(fields, json!({"page": "must be at least 1", "size": "must be from 1 to 5"}));

    // The order: null comes last both ways, and the same values follow the default column.
    let days = |list: &[Option<&str>]| list.iter().map(|day| json!(day)).collect::<Vec<_>>();
    let (one, two, three) = (Some("2030-01-01"), Some("2030-01-02"), Some("2030-01-03"));
    assert_eq!(api.page("size=5&sort=due", "/due").await.1, days(&[one, two, three, None, None]));
    assert_eq!(api.page("size=5&sort=-due", "/due").await.1, days(&[three, two, one, None, None]));
    let first = ids[1]["id"].clone();
    assert_eq!(api.page("size=5&sort=due", "/id").await.1[3], first);
    assert_eq!(api.page("size=5&sort=-due", "/id").await.1[4], first);
    assert_eq!(api.page("sort=-author.name", "/author/name").await.1, kinds(&["Bob", "Ann"]));
    assert_eq!(api.page("sort=id", "/id").await.1[0], ids[0]["id"]);
    for sort in ["nick", "amount", "--id", "", "id;"] {
        let (status, body) = api.send("GET", &format!("/orders?hidden=-&sort={sort}"), "", Value::Null).await;
        assert_eq!((status, &body["error"]["code"]), (400, &json!("INVALID_REQUEST")), "{sort}");
    }

    // An `order by` of its own, and an order without pages.
    let teams = json!({"items": [{"name": "Blue"}, {"name": "Green"}, {"name": "Red"}], "total": 3});
    assert_eq!(api.send("GET", "/teams", "", Value::Null).await.1, teams);
    let teams = json!({"items": [{"name": "Green"}], "total": 3});
    assert_eq!(api.send("GET", "/teams?page=2&size=1", "", Value::Null).await.1, teams);
    let all = api.send("GET", "/teams/all?sort=-name", "", Value::Null).await.1;
    assert_eq!(all, json!([{"name": "Red"}, {"name": "Green"}, {"name": "Blue"}]));
    let some = api.send("GET", "/teams/some?limit=2&sort=-name", "", Value::Null).await.1;
    assert_eq!(some, json!([{"name": "Red"}, {"name": "Green"}]));

    // Limits for one value: left out, null, and on the edge.
    let path = format!("/orders/{}", ids[0]["id"].as_str().unwrap());
    let edit = async |body: Value| api.send("PATCH", &path, "", body).await.0;
    for fine in [json!({}), json!({"nick": null}), json!({"nick": "ééééé"}), json!({"amount": 0.5}), json!({"amount": "99.95"})] {
        assert_eq!(edit(fine.clone()).await, 200, "{fine}");
    }
    // The limit from the settings is off here.
    assert_eq!(edit(json!({"type": "", "roles": ["admin"]})).await, 200);
    let wrong = json!({"amount": 0.49, "nick": "123456", "roles": ["admin", "member"]});
    assert_eq!(
        api.wrong("PATCH", &path, wrong).await,
        json!({"amount": "must be from 0.5 to 99.95", "nick": "needs at most 5 characters", "roles": "needs at most 1 item"})
    );
    assert_eq!(edit(json!({"amount": 99.96})).await, 400);

    // Without a route there are two functions.
    sqlx::query("update orders set amount = 9 where type = 'c'").execute(&pool).await.unwrap();
    let params = BigOrdersParams { min: "1.5".parse().unwrap(), limit: 1, offset: 0, sort: None };
    let big = orders::big_orders(&pool, &params).await.unwrap();
    assert_eq!((big.len(), big[0].amount.to_string().as_str()), (1, "99.95"));
    assert_eq!(orders::big_orders_total(&pool, &params).await.unwrap(), 5);
    let params = BigOrdersParams { offset: 4, sort: Some(BigOrdersSort::AmountDesc), ..params };
    assert_eq!(orders::big_orders(&pool, &params).await.unwrap()[0].amount.to_string(), "2.00");
}

#[tokio::test]
async fn the_docs_of_pages() {
    let pool = PgPool::connect_lazy("postgres://localhost").unwrap();
    let (doc, problems) = OpenApi::new("Demo", "1.0.0").merge_router_with_diagnostics(&crate::app(pool), "/");
    assert!(problems.is_empty(), "{problems:?}");
    let doc: Value = serde_json::from_str(&doc.to_json().unwrap()).unwrap();
    let schemas = &doc["components"]["schemas"];
    let list = &doc["paths"]["/orders"]["get"];
    let params = list["parameters"].as_array().unwrap();
    let names: Vec<_> = params.iter().map(|param| param["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["hidden", "type", "not", "sort", "page", "size"]);
    let sort = json!(["-id", "id", "due", "-due", "author.name", "-author.name", "type", "-type"]);
    assert_eq!(schemas["ListOrdersSort"]["enum"], sort);
    assert_eq!((&params[5]["schema"]["minimum"], &params[5]["schema"]["maximum"]), (&json!(1), &json!(5)));
    let answer = &list["responses"]["200"]["content"]["application/json"]["schema"]["$ref"];
    assert_eq!(answer, "#/components/schemas/OrderPage");
    assert_eq!(schemas["OrderPage"]["required"], json!(["items", "total"]));
    assert_eq!(schemas["OrderPage"]["properties"]["items"]["items"]["$ref"], "#/components/schemas/Order");
    assert_eq!(list["responses"].as_object().unwrap().keys().collect::<Vec<_>>(), ["200", "400", "500"]);
    let orders = &schemas["AddOrdersBody"]["properties"]["orders"];
    assert_eq!((&orders["minItems"], &orders["maxItems"]), (&json!(1), &json!(3)));
    let kind = &schemas["AddOrdersOrder"]["properties"]["type"];
    assert_eq!((&kind["minLength"], &kind["maxLength"]), (&json!(1), &json!(9)));
    let edit = &schemas["EditOrderBody"]["properties"];
    assert_eq!((&edit["nick"]["maxLength"], edit["type"].get("maxLength")), (&json!(5), None));
}
"##;

#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn pages_checks_and_hoops_work() {
    let database = Database::new("pages", SCHEMA);
    let url = database.url();
    let generate = ["generate", "--database-url", &url];
    let root = demo(&[("queries/orders.toml", PAGES)]);
    let main = MAIN.replace(
        "\n#[salvo::handler]",
        &format!("{RULES}\n#[salvo::handler]"),
    );
    write(
        root.path(),
        "src/main.rs",
        &read(&root, "src/main.rs").replace(MAIN, &main),
    );
    let settings = read(&root, "salvo.toml");
    let limits = "\n[generate.check]\ntype = { min = 1, max = 10 }\norders = { max = 3 }\nheading = { max = 9 }\n";
    write(root.path(), "salvo.toml", &format!("{settings}{limits}"));

    let report = succeed(&root, &generate);
    let notes = report["notes"].to_string();
    assert!(
        notes.contains("No query uses `:heading`, which is under [generate.check]"),
        "{notes}"
    );
    assert_eq!(report["notes"].as_array().unwrap().len(), 1);
    let queries = report["queries"].as_array().unwrap();
    let add = queries
        .iter()
        .find(|query| query["function"] == "orders::add_orders")
        .unwrap();
    assert_eq!(
        add["hoops"],
        serde_json::json!(["crate::rules::mark", "crate::rules::only(\"ann\")"])
    );
    cargo(&root, &["check"], &url);
    let manifest = read(&root, "Cargo.toml");
    let manifest = manifest.replace(
        "[dev-dependencies]\n",
        "[dev-dependencies]\nserde_json = \"1\"\n",
    );
    write(root.path(), "Cargo.toml", &manifest);
    write(root.path(), "src/tests.rs", PAGE_TESTS);
    cargo(&root, &["test", "pages"], &url);
    let check = [&generate[..], &["--check"]].concat();
    assert_eq!(succeed(&root, &check)["status"], "up_to_date");

    // A project from before there were pages has an error type that cannot name the fields.
    let error = read(&root, "src/query_error.rs");
    write(
        root.path(),
        "src/query_error.rs",
        &error.replace("InvalidFields", "Other"),
    );
    let (code, json) = salvo(&root, &generate);
    assert_eq!((code, &json["error"]["code"]), (1, &"OLD_MODULE".into()));
    assert!(
        json["error"]["message"]
            .to_string()
            .contains("salvo update query-error")
    );
}

const TABLES: &str = r#"
create table posts (
    id uuid primary key,
    user_id uuid not null references users,
    title varchar(20) not null,
    body text,
    state user_role not null default 'member',
    tags text[] not null default '{}',
    meta jsonb,
    "order" int not null default 0,
    "Weird Name" text,
    area int4range,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null,
    deleted_at timestamptz
);
create table product_categories (
    id bigint generated always as identity primary key,
    name citext not null,
    price numeric(10, 2) not null,
    double_price numeric generated always as (price * 2) stored
);
create table countries (code char(2) primary key, name text not null);
create table only_ids (id uuid primary key default uuidv7());
create table "order" (id serial primary key, note text);
create table post_tags (post_id uuid, tag text, primary key (post_id, tag));
create table secrets (id uuid primary key default uuidv7(), password_hash text not null, name text);
create table profiles (user_id uuid primary key references users, bio text, name varchar(9) not null);
create table contacts (id uuid primary key, name varchar(255) not null, "itemName" text, author_id uuid references users);
create table products (id uuid primary key, name jsonb not null, title varchar(5) not null);
create table "Odd-Names" (
    "item-id" uuid, "left" int, "right" int, "authorization" text, self text, "2fa" bool, "a-b" text, a_b text,
    "名" text, quotes text not null default '''''', "time" time, primary key ("item-id") include ("left")
);
create table match (id uuid primary key default uuidv7());
create table "2020_reports" (id uuid primary key default uuidv7());
create table hosts (address inet primary key);
create schema shop;
create table shop.carts (id uuid primary key default uuidv7(), user_id uuid not null, size real);
"#;

const DRAFT_TESTS: &str = r##"use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use sqlx::PgPool;

const ANN: &str = "019b0000-0000-7000-8000-000000000001";
const BOB: &str = "019b0000-0000-7000-8000-000000000002";

async fn send(service: &Service, method: &str, path: &str, user: &str, body: Value) -> (u16, Value) {
    let url = format!("http://127.0.0.1{path}");
    let request = match method {
        "GET" => TestClient::get(url),
        "PATCH" => TestClient::patch(url).json(&body),
        "DELETE" => TestClient::delete(url),
        _ => TestClient::post(url).json(&body),
    };
    let mut res = request.add_header("x-user", user, true).send(service).await;
    let text = res.take_string().await.unwrap_or_default();
    (res.status_code.unwrap().as_u16(), serde_json::from_str(&text).unwrap_or(Value::Null))
}

#[tokio::test]
async fn the_drafts_do_what_one_expects() {
    let pool = PgPool::connect(&std::env::var("DATABASE_URL").unwrap()).await.unwrap();
    let service = Service::new(crate::app(pool.clone()));
    let api = async |method: &str, path: &str, user: &str, body: Value| send(&service, method, path, user, body).await;
    for (id, name) in [(ANN, "Ann"), (BOB, "Bob")] {
        let insert = "insert into users (id, email, name) values ($1::uuid, $2, $2)";
        sqlx::query(insert).bind(id).bind(name).execute(&pool).await.unwrap();
    }

    // Rows that belong to someone.
    let post = json!({"id": ANN, "user_id": BOB, "title": "One", "deleted_at": "2020-01-01T00:00:00Z"});
    assert_eq!(api("POST", "/posts", "", post.clone()).await.0, 401);
    let (status, post) = api("POST", "/posts", ANN, post).await;
    assert_eq!(status, 200, "{post}");
    assert_ne!(post["id"], ANN);
    assert_eq!((&post["user_id"], &post["order"], &post["state"]), (&json!(ANN), &json!(0), &json!("member")));
    assert_eq!((post.get("deleted_at"), post.get("area"), &post["weird_name"]), (None, None, &Value::Null));
    let long = json!({"title": "123456789012345678901"});
    assert_eq!(api("POST", "/posts", ANN, long).await.1["error"]["fields"]["title"], "needs at most 20 characters");
    let path = format!("/posts/{}", post["id"].as_str().unwrap());
    let edit = json!({"body": "b", "weird_name": "w", "order": 7});
    let (status, edited) = api("PATCH", &path, ANN, edit).await;
    assert_eq!((status, &edited["title"], &edited["body"]), (200, &json!("One"), &json!("b")));
    assert_eq!((&edited["weird_name"], &edited["order"]), (&json!("w"), &json!(7)));
    assert_ne!(edited["updated_at"], post["updated_at"]);
    assert_eq!(api("PATCH", &path, ANN, json!({"body": null})).await.1["body"], Value::Null);
    for (method, body) in [("GET", Value::Null), ("PATCH", json!({"title": "?"})), ("DELETE", Value::Null)] {
        assert_eq!(api(method, &path, BOB, body).await.0, 404);
    }
    assert_eq!(api("GET", "/posts?keyword=ON", ANN, Value::Null).await.1["total"], 1);
    assert_eq!(api("GET", "/posts?keyword=x", ANN, Value::Null).await.1["total"], 0);
    assert_eq!(api("GET", "/posts", BOB, Value::Null).await.1["total"], 0);
    assert_eq!(api("DELETE", &path, ANN, Value::Null).await.0, 204);
    assert_eq!(api("GET", &path, ANN, Value::Null).await.0, 404);
    assert_eq!(api("DELETE", &path, ANN, Value::Null).await.0, 404);
    assert_eq!(api("GET", "/posts", ANN, Value::Null).await.1["total"], 0);
    let left: i64 = sqlx::query_scalar("select count(*) from posts").fetch_one(&pool).await.unwrap();
    assert_eq!(left, 1);

    // Rows of nobody, for whoever is logged in.
    let new = json!({"name": "Tea", "price": "1.50"});
    assert_eq!(api("POST", "/product-categories", "", new.clone()).await.0, 401);
    let (status, made) = api("POST", "/product-categories", ANN, new).await;
    assert_eq!((status, &made["id"], &made["double_price"]), (200, &json!(1), &json!("3.00")), "{made}");
    assert_eq!(api("PATCH", "/product-categories/1", "", json!({})).await.0, 401);
    assert_eq!(api("DELETE", "/product-categories/1", "", Value::Null).await.0, 401);
    assert_eq!(api("GET", "/product-categories?keyword=te", "", Value::Null).await.0, 401);
    assert_eq!(api("GET", "/product-categories?keyword=te", BOB, Value::Null).await.1["total"], 1);
    let france = json!({"code": "FR", "name": "France"});
    assert_eq!(api("POST", "/countries", ANN, france.clone()).await.1, france);
    assert_eq!(api("POST", "/countries", ANN, france.clone()).await.0, 409);
    assert_eq!(api("GET", "/countries/FR", BOB, Value::Null).await.1, france);
    assert_eq!(api("POST", "/only-ids", ANN, json!({})).await.0, 200);
    assert_eq!(api("POST", "/order", ANN, json!({"note": "n"})).await.1, json!({"id": 1, "note": "n"}));
    assert_eq!(api("POST", "/carts", ANN, json!({"size": 1.5})).await.1["user_id"], ANN);

    // A column that is private is not in the API at all, so there is no way to create such a row.
    assert_eq!(api("POST", "/secrets", ANN, json!({"password_hash": "x"})).await.0, 405);
    let secret = "insert into secrets (password_hash) values ('x') returning id::text";
    let secret: String = sqlx::query_scalar(secret).fetch_one(&pool).await.unwrap();
    let row = api("PATCH", &format!("/secrets/{secret}"), ANN, json!({"name": "s"})).await.1;
    assert_eq!(row, json!({"id": secret, "name": "s"}));

    // One row for each user.
    let profile = api("POST", "/profiles", ANN, json!({"user_id": BOB, "name": "A"})).await;
    assert_eq!(profile, (200, json!({"user_id": ANN, "bio": null, "name": "A"})));
    assert_eq!(api("PATCH", "/profiles/mine", ANN, json!({"bio": "b"})).await.1["bio"], "b");
    assert_eq!(api("GET", "/profiles/mine", BOB, Value::Null).await.0, 404);
    assert_eq!(api("DELETE", "/profiles/mine", ANN, Value::Null).await.0, 204);

    // Limits come from the settings and from the table, and names stay as they are where they can.
    let contact = |name: &str| json!({"name": name, "itemName": "i"});
    let problem = api("POST", "/contacts", ANN, contact(" ")).await.1["error"]["fields"].clone();
    assert_eq!(problem, json!({"name": "needs 1 to 100 characters"}));
    let (status, made) = api("POST", "/contacts", ANN, contact("n")).await;
    assert_eq!((status, &made["itemName"]), (200, &json!("i")), "{made}");
    let made = api("PATCH", &format!("/contacts/{}", made["id"].as_str().unwrap()), ANN, json!({"itemName": "j"})).await.1;
    assert_eq!(made["itemName"], "j");
    let product = json!({"name": {"any": [""]}, "title": "123456"});
    let problem = api("POST", "/products", ANN, product).await.1["error"]["fields"].clone();
    assert_eq!(problem, json!({"title": "needs at most 5 characters"}));

    let odd = json!({
        "left": 1, "right": 2, "authorization": "a", "self_": "s", "n2fa": true, "a_b_2": "-", "a_b": "_", "column": "名",
        "time": "10:00:00",
    });
    let (status, made) = api("POST", "/odd-names", ANN, odd.clone()).await;
    assert_eq!((status, &made["quotes"]), (200, &json!("''")), "{made}");
    for (name, value) in odd.as_object().unwrap() {
        assert_eq!(&made[name], value, "{name}");
    }
    assert_eq!(api("GET", "/odd-names?sort=item_id", ANN, Value::Null).await.1["items"], json!([made]));
    assert_eq!(api("POST", "/match", ANN, json!({})).await.0, 200);
    assert_eq!(api("POST", "/2020-reports", ANN, json!({})).await.0, 200);
}
"##;

#[test]
#[ignore = "requires a Postgres 18 server at SALVO_CLI_TEST_POSTGRES_URL"]
fn a_table_becomes_an_api() {
    let database = Database::new("drafts", &format!("{SCHEMA}{TABLES}"));
    let url = database.url();
    let root = demo(&[]);
    let settings = read(&root, "salvo.toml")
        .replace("\"users.email\"", "\"users.email\", \"password_hash\"")
        + "\n[generate.check]\nname = { min = 1, max = 100 }\n";
    write(root.path(), "salvo.toml", &settings);
    let draft = |tables: &[&str]| {
        let mut args = vec!["generate", "--database-url", &url];
        args.extend(tables.iter().flat_map(|table| ["--table", table]));
        salvo(&root, &args)
    };

    let fails = |tables: &[&str], expected: (i32, &str), text: &str| {
        let before = snapshot(root.path());
        let (exit, json) = draft(tables);
        assert_eq!((exit, json["error"]["code"].as_str().unwrap()), expected);
        assert!(
            json["error"]["message"].to_string().contains(text),
            "{json:#}"
        );
        assert_eq!(before, snapshot(root.path()));
    };
    fails(&["posts", "nothing"], (1, "NO_TABLE"), "no table nothing");
    fails(
        &["post_tags"],
        (1, "NO_KEY"),
        "no primary key of a single column",
    );
    fails(
        &["posts", "Posts"],
        (4, "FILE_EXISTS"),
        "queries/posts.toml",
    );
    fails(&["posts_pkey"], (1, "NO_TABLE"), "no table posts_pkey");
    fails(
        &["hosts"],
        (1, "NO_KEY"),
        "the primary key `address` of hosts is INET",
    );
    // What is wrong elsewhere also keeps the draft from being written.
    write(root.path(), "queries/bad.toml", "[x]\nsql = 'select 1'\n");
    fails(&["posts"], (1, "INVALID_QUERY"), "queries/bad.toml");
    std::fs::remove_file(root.path().join("queries/bad.toml")).unwrap();

    let tables = [
        "posts",
        "product_categories",
        "countries",
        "only_ids",
        "order",
        "secrets",
        "shop.carts",
        "profiles",
        "contacts",
        "products",
        "Odd-Names",
        "match",
        "2020_reports",
    ];
    let (exit, report) = draft(&tables);
    assert_eq!(exit, 0, "{report:#}");
    let created = serde_json::json!({"path": "queries/posts.toml", "action": "create"});
    assert_eq!(report["files"][0], created);
    assert!(
        report["next"][0]
            .to_string()
            .contains("change what does not fit")
    );
    let queries = report["queries"].as_array().unwrap();
    // No way to create a secret, to change a row that only has an id, or to list one's only
    // profile.
    assert_eq!(queries.len(), 13 * 5 - 5);
    let is_open = |query: &&serde_json::Value| query["login"] == false;
    assert_eq!(queries.iter().find(is_open), None);
    let posts = read(&root, "queries/posts.toml");
    assert!(posts.contains("# `area` is INT4RANGE"), "{posts}");
    assert!(!posts.contains("Every user who is logged in"));
    assert!(
        read(&root, "queries/order.toml")
            .contains("# Every user who is logged in may read and change all of these rows")
    );
    let contacts = read(&root, "queries/contacts.toml");
    assert!(
        contacts
            .contains("# If `author_id` does (it refers to users), add `author_id = \"login\"`")
    );
    assert!(!contacts.contains("check."), "{contacts}");
    assert!(
        read(&root, "queries/products.toml")
            .contains("\ncheck.name = {}\ncheck.title = { max = 5 }\n")
    );
    fails(
        &["posts"],
        (4, "FILE_EXISTS"),
        "queries/posts.toml already exists",
    );

    cargo(&root, &["check"], &url);
    let manifest = read(&root, "Cargo.toml");
    let manifest = manifest.replace(
        "[dev-dependencies]\n",
        "[dev-dependencies]\nserde_json = \"1\"\n",
    );
    write(root.path(), "Cargo.toml", &manifest);
    write(root.path(), "src/tests.rs", DRAFT_TESTS);
    cargo(&root, &["test", "the_drafts"], &url);
    let (exit, report) = draft(&[]);
    assert_eq!((exit, &report["status"]), (0, &"up_to_date".into()));
}
