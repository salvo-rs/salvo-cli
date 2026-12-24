//! What the handlers from `salvo generate` answer when a request fails.
//!
//! The database's own message goes to the log and never to the client.

use salvo::http::{ParseError, StatusCode};
use salvo::prelude::*;
use serde::Serialize;

#[derive(Debug)]
pub enum QueryError {
    /// The path, query string or body does not fit the query's parameters.
    InvalidRequest(ParseError),
    /// The route needs a login.
    #[allow(dead_code, reason = "not every project has such a query")]
    Unauthorized,
    /// The query found no row.
    #[allow(dead_code, reason = "not every project has such a query")]
    NotFound,
    Database(sqlx::Error),
}

impl From<ParseError> for QueryError {
    fn from(error: ParseError) -> Self {
        Self::InvalidRequest(error)
    }
}

impl From<sqlx::Error> for QueryError {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl QueryError {
    fn answer(&self) -> (StatusCode, &'static str, String) {
        match self {
            Self::InvalidRequest(ParseError::PayloadTooLarge) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "PAYLOAD_TOO_LARGE",
                "the request body is too large".into(),
            ),
            Self::InvalidRequest(error) => (
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                error.to_string(),
            ),
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "log in first".into(),
            ),
            Self::NotFound => (StatusCode::NOT_FOUND, "NOT_FOUND", "not found".into()),
            Self::Database(error) => database_answer(error),
        }
    }
}

/// Errors that the client caused have their own answers. See
/// <https://www.postgresql.org/docs/current/errcodes-appendix.html> for the codes.
fn database_answer(error: &sqlx::Error) -> (StatusCode, &'static str, String) {
    let code = error.as_database_error().and_then(|error| error.code());
    match code.as_deref() {
        Some("23505") => (
            StatusCode::CONFLICT,
            "ALREADY_EXISTS",
            "this already exists".into(),
        ),
        Some("23503") => (
            StatusCode::CONFLICT,
            "REFERENCE_CONFLICT",
            "something this refers to does not exist, or something still refers to this".into(),
        ),
        // A missing value, a failed check, or a value out of range.
        Some(code) if code == "23502" || code == "23514" || code.starts_with("22") => (
            StatusCode::BAD_REQUEST,
            "INVALID_VALUE",
            "a value is missing or not allowed".into(),
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "internal error".into(),
        ),
    }
}

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: String,
}

/// Change the JSON here if this project reports errors in another shape.
impl Scribe for QueryError {
    fn render(self, res: &mut Response) {
        let (status, code, message) = self.answer();
        if let Self::Database(error) = &self {
            if status.is_server_error() {
                tracing::error!(%error, "query failed");
            } else {
                tracing::debug!(%error, "query rejected");
            }
        }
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

    #[handler]
    async fn broken() -> Result<(), QueryError> {
        Err(sqlx::Error::Protocol("secret detail".into()).into())
    }

    #[handler]
    async fn missing() -> Result<(), QueryError> {
        Err(QueryError::NotFound)
    }

    #[tokio::test]
    async fn database_details_stay_out_of_the_response() {
        let router = Router::new()
            .push(Router::with_path("broken").get(broken))
            .push(Router::with_path("missing").get(missing));
        let service = Service::new(router);

        let mut res = TestClient::get("http://127.0.0.1/broken")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
        let body = res.take_string().await.unwrap();
        assert!(body.contains("INTERNAL_ERROR") && !body.contains("secret detail"));

        let res = TestClient::get("http://127.0.0.1/missing")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::NOT_FOUND));
    }
}
