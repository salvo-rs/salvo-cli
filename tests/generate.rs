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
