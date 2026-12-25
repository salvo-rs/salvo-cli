//! Sign-up and login with an email address and a password.

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use salvo::http::StatusCode;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::hoops::jwt_auth;
use crate::queries::users::{self, CreateUserParams};
use crate::query_error::QueryError;

const TOKEN_LIFETIME: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Hashing a password keeps one core busy and takes 19 MiB, and anyone can ask for it. So there is one at a time
/// for each core.
static HASHING: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(std::thread::available_parallelism().map_or(1, usize::from)));

/// How long a request waits for its turn.
const PATIENCE: Duration = Duration::from_secs(5);

pub fn router(pool: PgPool) -> Router {
    Router::new()
        .hoop(affix_state::inject(pool))
        .push(Router::with_path("register").post(register))
        .push(Router::with_path("login").post(login))
}

#[derive(Deserialize, ToSchema)]
#[salvo(schema(name = "Registration"))]
struct Registration {
    email: String,
    /// At least 8 characters.
    password: String,
    name: String,
}

#[derive(Deserialize, ToSchema)]
#[salvo(schema(name = "Credentials"))]
struct Credentials {
    email: String,
    password: String,
}

#[derive(Serialize, ToSchema)]
#[salvo(schema(name = "Token"))]
struct Token {
    /// Send it as `Authorization: Bearer <token>`.
    token: String,
}

/// Creates a user and logs them in
#[endpoint(
    tags("auth"),
    request_body = Registration,
    status_codes(200, 400, 409, 413, 500, 503),
    responses((status_code = 503, description = "Too many people are logging in"))
)]
async fn register(req: &mut Request, depot: &Depot) -> Result<Json<Token>, QueryError> {
    let form: Registration = req.parse_json().await?;
    let email = normalize(&form.email);
    let mut problems = BTreeMap::new();
    let mut add =
        |field: &str, problem: &str| problems.insert(field.to_owned(), problem.to_owned());
    if !email.contains('@') {
        add("email", "is not an email address");
    }
    if form.password.chars().count() < 8 {
        add("password", "needs at least 8 characters");
    }
    // As in [generate.check] in salvo.toml, which is for the queries with a route.
    if form.name.trim().is_empty() || form.name.chars().count() > 100 {
        add("name", "needs 1 to 100 characters");
    }
    if !problems.is_empty() {
        return Err(QueryError::InvalidFields(problems));
    }
    let params = CreateUserParams {
        id: Uuid::now_v7(),
        email,
        password_hash: hash(form.password).await?,
        name: form.name,
    };
    users::create_user(pool(depot)?, &params).await?;
    token(params.id)
}

/// Exchanges an email address and a password for a token
#[endpoint(
    tags("auth"),
    request_body = Credentials,
    status_codes(200, 400, 401, 413, 500, 503),
    responses((status_code = 503, description = "Too many people are logging in"))
)]
async fn login(req: &mut Request, depot: &Depot) -> Result<Json<Token>, QueryError> {
    let form: Credentials = req.parse_json().await?;
    let user = users::find_login(pool(depot)?, &normalize(&form.email)).await?;
    let (id, password_hash) = user.map(|user| (user.id, user.password_hash)).unzip();
    let is_right = verify(form.password, password_hash).await?;
    match id {
        Some(id) if is_right => token(id),
        _ => Err(QueryError::Answer(
            StatusCode::UNAUTHORIZED,
            "WRONG_LOGIN",
            "the email address or the password is wrong".into(),
        )),
    }
}

fn normalize(email: &str) -> String {
    email.trim().to_lowercase()
}

fn token(user_id: Uuid) -> Result<Json<Token>, QueryError> {
    let token = jwt_auth::issue(user_id, TOKEN_LIFETIME)
        .map_err(|error| QueryError::Internal(format!("{error:?}")))?;
    Ok(Json(Token { token }))
}

fn pool(depot: &Depot) -> Result<&PgPool, QueryError> {
    depot
        .get_typed()
        .map_err(|_| QueryError::Internal("the router has no pool".into()))
}

async fn hash(password: String) -> Result<String, QueryError> {
    blocking(move || {
        let hash = Argon2::default().hash_password(password.as_bytes());
        hash.map(|hash| hash.to_string())
            .map_err(|error| QueryError::Internal(format!("cannot hash a password: {error}")))
    })
    .await
}

/// Takes as long without a user as with a wrong password, so that nobody can find out who has an account.
async fn verify(password: String, password_hash: Option<String>) -> Result<bool, QueryError> {
    let Some(password_hash) = password_hash else {
        hash(password).await?;
        return Ok(false);
    };
    blocking(move || {
        let hash = PasswordHash::new(&password_hash)
            .map_err(|error| QueryError::Internal(format!("a stored hash is broken: {error}")))?;
        Ok(Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok())
    })
    .await
}

/// Password hashing is slow on purpose and must not hold up other requests.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, QueryError> + Send + 'static,
) -> Result<T, QueryError> {
    let turn = tokio::time::timeout(PATIENCE, HASHING.acquire())
        .await
        .map_err(|_| {
            QueryError::Answer(
                StatusCode::SERVICE_UNAVAILABLE,
                "BUSY",
                "too many people are logging in, try again".into(),
            )
        })?
        .map_err(|error| QueryError::Internal(error.to_string()))?;
    tokio::task::spawn_blocking(move || {
        // Held until the work is done, even when the client is gone by then.
        let _turn = turn;
        work()
    })
    .await
    .map_err(|error| QueryError::Internal(error.to_string()))?
}
