//! `#[sqlx::test]` gives each test a new database with all migrations, on the server in DATABASE_URL.

use salvo::http::StatusCode;
use salvo::prelude::*;
use salvo::test::{ResponseExt, TestClient};
use serde_json::{Value, json};
use sqlx::PgPool;

async fn post(service: &Service, path: &str, body: Value) -> (Option<StatusCode>, Value) {
    let mut res = TestClient::post(format!("http://localhost{path}"))
        .json(&body)
        .send(service)
        .await;
    (res.status_code, res.take_json().await.unwrap())
}

#[sqlx::test]
async fn users_sign_up_log_in_and_change_their_name(pool: PgPool) {
    let service = crate::service(pool);
    let ann = json!({"email": "Ann@example.com", "password": "correct horse", "name": "Ann"});
    let (status, _) = post(&service, "/api/register", ann.clone()).await;
    assert_eq!(status, Some(StatusCode::OK));
    let (status, body) = post(&service, "/api/register", ann.clone()).await;
    assert_eq!(status, Some(StatusCode::CONFLICT), "{body}");

    let (status, body) = post(&service, "/api/login", ann).await;
    assert_eq!(status, Some(StatusCode::OK), "{body}");
    let token = body["token"].as_str().unwrap();

    let mut res = TestClient::patch("http://localhost/api/me")
        .bearer_auth(token)
        .json(&json!({"name": "Anna"}))
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::OK));
    let me: Value = res.take_json().await.unwrap();
    assert_eq!(
        (&me["name"], &me["email"]),
        (&json!("Anna"), &json!("ann@example.com"))
    );
    assert_eq!(me.get("password_hash"), None);

    let res = TestClient::patch("http://localhost/api/me")
        .bearer_auth(token)
        .json(&json!({"name": "a".repeat(101)}))
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
}

#[sqlx::test]
async fn others_are_turned_away(pool: PgPool) {
    let service = crate::service(pool);
    let res = TestClient::get("http://localhost/api/me")
        .send(&service)
        .await;
    assert_eq!(res.status_code, Some(StatusCode::UNAUTHORIZED));

    let wrong = json!({"email": "bob@example.com", "password": "short", "name": " "});
    let (status, body) = post(&service, "/api/register", wrong).await;
    assert_eq!(status, Some(StatusCode::BAD_REQUEST));
    let fields = body["error"]["fields"].as_object().unwrap();
    assert_eq!(fields.keys().collect::<Vec<_>>(), ["name", "password"]);

    let bob = json!({"email": "bob@example.com", "password": "correct horse", "name": "Bob"});
    post(&service, "/api/register", bob).await;
    for email in ["bob@example.com", "nobody@example.com"] {
        let wrong = json!({"email": email, "password": "battery staple"});
        let (status, body) = post(&service, "/api/login", wrong).await;
        assert_eq!(status, Some(StatusCode::UNAUTHORIZED));
        assert_eq!(body["error"]["code"], "WRONG_LOGIN");
    }
}
