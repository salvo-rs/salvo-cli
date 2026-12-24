//! Logins with signed bearer tokens (JWT, HS256).
//!
//! `jwt_auth` reads the token and never rejects a request. `require_auth` rejects requests without a valid one:
//!
//! ```ignore
//! Router::with_path("api")
//!     .hoop(jwt_auth)
//!     .push(Router::with_path("login").post(login))
//!     .push(Router::with_path("me").hoop(require_auth).get(me))
//! ```
//!
//! A token stays valid until it expires. To lock an account out sooner, look the user up in a hoop after `jwt_auth`.

use std::str::FromStr;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation};
use salvo::http::StatusCode;
use salvo::http::header::AUTHORIZATION;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};

static SECRET: OnceLock<String> = OnceLock::new();

/// What the token says. Fields added here must be `Option`, or tokens issued earlier stop working.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    /// The user id.
    pub sub: String,
    /// Expiry, in seconds since 1970.
    pub exp: u64,
    pub iat: u64,
}

#[derive(Debug)]
pub enum AuthError {
    /// The token is missing, malformed, forged or expired.
    Unauthorized,
    /// Something is wrong on the server. Logged, never shown to the client.
    Internal(String),
}

/// Loads `JWT_SECRET`. Call once at startup.
pub fn init() -> Result<(), String> {
    let secret = std::env::var("JWT_SECRET").map_err(|_| "JWT_SECRET is not set".to_owned())?;
    if secret.len() < 32 {
        return Err("JWT_SECRET must have at least 32 characters".into());
    }
    SECRET.get_or_init(|| secret);
    Ok(())
}

fn secret() -> Result<&'static [u8], AuthError> {
    #[cfg(test)]
    SECRET.get_or_init(|| "only-for-tests-only-for-tests-only-for-tests".into());
    let secret = SECRET
        .get()
        .ok_or_else(|| AuthError::Internal("jwt_auth init() was not called at startup".into()))?;
    // Explicit, because jsonwebtoken cannot choose when another crate enables a second crypto backend.
    static CRYPTO: OnceLock<()> = OnceLock::new();
    CRYPTO.get_or_init(|| {
        let _ = jsonwebtoken::crypto::aws_lc::DEFAULT_PROVIDER.install_default();
    });
    Ok(secret.as_bytes())
}

/// Signs a token for a user who has just proven who they are.
pub fn issue(user_id: impl ToString, lifetime: Duration) -> Result<String, AuthError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| AuthError::Internal(error.to_string()))?
        .as_secs();
    let claims = Claims {
        sub: user_id.to_string(),
        exp: now + lifetime.as_secs(),
        iat: now,
    };
    let secret = secret()?;
    EncodingKey::from_secret(secret)
        .and_then(|key| jsonwebtoken::encode(&Header::default(), &claims, &key))
        .map_err(|error| AuthError::Internal(format!("cannot sign a token: {error}")))
}

pub fn verify(token: &str) -> Result<Claims, AuthError> {
    let key = DecodingKey::from_secret(secret()?)
        .map_err(|error| AuthError::Internal(format!("JWT_SECRET is not usable: {error}")))?;
    jsonwebtoken::decode(token, &key, &Validation::default())
        .map(|data| data.claims)
        .map_err(|_| AuthError::Unauthorized)
}

/// Stores the caller's claims for later handlers. Requests without a valid token go through as anonymous.
#[handler]
pub async fn jwt_auth(req: &mut Request, depot: &mut Depot) -> Result<(), AuthError> {
    let token = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match token.map(verify) {
        Some(Ok(claims)) => {
            depot.insert_typed(claims);
        }
        None | Some(Err(AuthError::Unauthorized)) => {}
        Some(Err(error)) => return Err(error),
    }
    Ok(())
}

/// Answers 401 unless `jwt_auth` found a valid token.
#[handler]
pub async fn require_auth(depot: &mut Depot) -> Result<(), AuthError> {
    claims(depot).map(|_| ())
}

/// The caller. Always `Ok` behind `require_auth`.
pub fn claims(depot: &Depot) -> Result<&Claims, AuthError> {
    depot.get_typed().map_err(|_| AuthError::Unauthorized)
}

/// The caller's id in the type the user table has, e.g. `Uuid`. `salvo generate` calls this for `"login"` parameters.
#[allow(dead_code)]
pub fn user_id<T: FromStr>(depot: &Depot) -> Option<T> {
    claims(depot).ok()?.sub.parse().ok()
}

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: &'static str,
}

/// Change the JSON here if this project reports errors in another shape.
impl Scribe for AuthError {
    fn render(self, res: &mut Response) {
        let (status, code, message) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "UNAUTHORIZED", "log in first"),
            Self::Internal(detail) => {
                tracing::error!(detail, "jwt_auth failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "INTERNAL_ERROR",
                    "internal error",
                )
            }
        };
        res.status_code(status);
        res.render(Json(ErrorBody {
            error: ErrorDetail { code, message },
        }));
    }
}

#[cfg(test)]
mod tests {
    use salvo::test::{ResponseExt, TestClient};

    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    #[handler]
    async fn whoami(depot: &mut Depot) -> String {
        user_id(depot).unwrap_or("anonymous".into())
    }

    fn service() -> Service {
        let router = Router::new()
            .hoop(jwt_auth)
            .push(Router::with_path("public").get(whoami))
            .push(Router::with_path("private").hoop(require_auth).get(whoami));
        Service::new(router)
    }

    async fn get(path: &str, token: Option<&str>) -> (Option<StatusCode>, String) {
        let mut request = TestClient::get(format!("http://localhost/{path}"));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let mut res = request.send(&service()).await;
        (res.status_code, res.take_string().await.unwrap())
    }

    #[tokio::test]
    async fn a_valid_token_identifies_the_caller() {
        let token = issue(42, HOUR).unwrap();
        for path in ["public", "private"] {
            assert_eq!(
                get(path, Some(&token)).await,
                (Some(StatusCode::OK), "42".into())
            );
        }
    }

    #[tokio::test]
    async fn without_a_token_only_public_routes_answer() {
        assert_eq!(
            get("public", None).await,
            (Some(StatusCode::OK), "anonymous".into())
        );
        let (status, body) = get("private", None).await;
        assert_eq!(status, Some(StatusCode::UNAUTHORIZED));
        assert_eq!(
            body,
            r#"{"error":{"code":"UNAUTHORIZED","message":"log in first"}}"#
        );
    }

    #[tokio::test]
    async fn forged_and_expired_tokens_are_rejected() {
        let claims = |exp| Claims {
            sub: "42".into(),
            exp,
            iat: 0,
        };
        let sign = |claims: &Claims, secret: &[u8]| {
            let key = EncodingKey::from_secret(secret).unwrap();
            jsonwebtoken::encode(&Header::default(), claims, &key).unwrap()
        };
        let forged = sign(
            &claims(u64::MAX / 2),
            b"some-other-secret-some-other-secret",
        );
        let expired = sign(&claims(1), secret().unwrap());
        for token in [forged.as_str(), expired.as_str(), "not-a-token"] {
            assert_eq!(
                get("private", Some(token)).await.0,
                Some(StatusCode::UNAUTHORIZED)
            );
        }
    }
}
