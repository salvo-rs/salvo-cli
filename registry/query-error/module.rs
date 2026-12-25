//! What the handlers from `salvo generate` answer when a request fails.
//!
//! The database's own message goes to the log and never to the client.

use std::collections::BTreeMap;

use salvo::http::{ParseError, StatusCode};
use salvo::oapi::{Components, Content, Operation};
use salvo::prelude::*;
use serde::Serialize;
use sqlx::postgres::PgDatabaseError;

#[derive(Debug)]
pub enum QueryError {
    /// The path, query string or body does not fit the query's parameters.
    InvalidRequest(ParseError),
    /// Values that are not allowed: what is wrong, by the name of the field.
    #[allow(dead_code, reason = "not every project has such a query")]
    InvalidFields(BTreeMap<String, String>),
    /// The route needs a login.
    #[allow(dead_code, reason = "not every project has such a query")]
    Unauthorized,
    /// The query found no row.
    #[allow(dead_code, reason = "not every project has such a query")]
    NotFound,
    Database(sqlx::Error),
    /// For handlers of your own that turn a request down: the status, a code for programs, and a message.
    #[allow(dead_code, reason = "the generated handlers do not need it")]
    Answer(StatusCode, &'static str, String),
    /// For handlers of your own that fail in some other way. Logged, never shown to the client.
    #[allow(dead_code, reason = "the generated handlers do not need it")]
    Internal(String),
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
            Self::InvalidFields(fields) => {
                let problems = fields
                    .iter()
                    .map(|(name, problem)| format!("{name} {problem}"));
                (
                    StatusCode::BAD_REQUEST,
                    "INVALID_VALUE",
                    problems.collect::<Vec<_>>().join(", "),
                )
            }
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "log in first".into(),
            ),
            Self::NotFound => (StatusCode::NOT_FOUND, "NOT_FOUND", "not found".into()),
            Self::Database(error) => database_answer(error),
            Self::Answer(status, code, message) => (*status, code, message.clone()),
            Self::Internal(_) => internal_error(),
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
        // A deadlock with another request, or a transaction that can not be serialized. Nothing has happened.
        Some("40P01" | "40001") => (
            StatusCode::CONFLICT,
            "TRY_AGAIN",
            "someone else changed this at the same time, try again".into(),
        ),
        // A list has the same key twice, for `on conflict do update` or `merge`. Other mistakes with this
        // code are in the SQL.
        Some("21000") if is_twice_in_list(error) => (
            StatusCode::BAD_REQUEST,
            "INVALID_VALUE",
            "the list has the same thing twice".into(),
        ),
        _ => internal_error(),
    }
}

fn is_twice_in_list(error: &sqlx::Error) -> bool {
    let error = error.as_database_error();
    let error = error.and_then(|error| error.try_downcast_ref::<PgDatabaseError>());
    let routine = error.and_then(PgDatabaseError::routine);
    routine.is_some_and(|name| name.starts_with("ExecOnConflict") || name.starts_with("ExecMerge"))
}

fn internal_error() -> (StatusCode, &'static str, String) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
        "internal error".into(),
    )
}

#[derive(Serialize, ToSchema)]
#[salvo(schema(name = "Error"))]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize, ToSchema)]
#[salvo(schema(name = "ErrorDetail"))]
struct ErrorDetail {
    code: &'static str,
    message: String,
    /// What is wrong with each field, if that is known
    #[serde(skip_serializing_if = "Option::is_none")]
    fields: Option<BTreeMap<String, String>>,
}

/// Change the JSON here if this project reports errors in another shape.
impl Scribe for QueryError {
    fn render(self, res: &mut Response) {
        let (status, code, message) = self.answer();
        match &self {
            Self::Internal(detail) => tracing::error!(detail, "request failed"),
            Self::Database(error) if status.is_server_error() => {
                tracing::error!(%error, "query failed");
            }
            Self::Database(error) => tracing::debug!(%error, "query rejected"),
            _ => {}
        }
        let fields = match self {
            Self::InvalidFields(fields) => Some(fields),
            _ => None,
        };
        res.status_code(status);
        res.render(Json(ErrorBody {
            error: ErrorDetail {
                code,
                message,
                fields,
            },
        }));
    }
}

/// For the API docs. Each generated endpoint lists those of these status codes that it can answer.
impl EndpointOutRegister for QueryError {
    fn register(components: &mut Components, operation: &mut Operation) {
        for (code, description) in [
            ("400", "The request is not valid"),
            ("401", "Not logged in"),
            ("404", "Not found"),
            (
                "409",
                "Conflicts with what is already there, or with another request",
            ),
            ("413", "The request body is too large"),
            ("500", "Something went wrong on the server"),
        ] {
            let content = Content::new(ErrorBody::to_schema(components));
            let response = salvo::oapi::Response::new(description);
            operation.merge_response(
                components,
                code,
                response.add_content("application/json", content),
            );
        }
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
    async fn failed() -> Result<(), QueryError> {
        Err(QueryError::Internal("secret detail".into()))
    }

    #[handler]
    async fn refused() -> Result<(), QueryError> {
        Err(QueryError::Answer(
            StatusCode::PAYMENT_REQUIRED,
            "NO_CREDIT",
            "buy more".into(),
        ))
    }

    #[handler]
    async fn invalid() -> Result<(), QueryError> {
        let problem = |name: &str| (name.to_owned(), "is too long".to_owned());
        Err(QueryError::InvalidFields(
            ["name", "title"].map(problem).into(),
        ))
    }

    #[handler]
    async fn missing() -> Result<(), QueryError> {
        Err(QueryError::NotFound)
    }

    #[tokio::test]
    async fn database_details_stay_out_of_the_response() {
        let router = Router::new()
            .push(Router::with_path("broken").get(broken))
            .push(Router::with_path("failed").get(failed))
            .push(Router::with_path("refused").get(refused))
            .push(Router::with_path("invalid").get(invalid))
            .push(Router::with_path("missing").get(missing));
        let service = Service::new(router);

        for path in ["broken", "failed"] {
            let mut res = TestClient::get(format!("http://127.0.0.1/{path}"))
                .send(&service)
                .await;
            assert_eq!(res.status_code, Some(StatusCode::INTERNAL_SERVER_ERROR));
            let body = res.take_string().await.unwrap();
            assert!(body.contains("INTERNAL_ERROR") && !body.contains("secret detail"));
        }

        let mut res = TestClient::get("http://127.0.0.1/refused")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::PAYMENT_REQUIRED));
        assert_eq!(
            res.take_string().await.unwrap(),
            r#"{"error":{"code":"NO_CREDIT","message":"buy more"}}"#
        );

        let mut res = TestClient::get("http://127.0.0.1/invalid")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::BAD_REQUEST));
        assert_eq!(
            res.take_string().await.unwrap(),
            r#"{"error":{"code":"INVALID_VALUE","message":"name is too long, title is too long","fields":{"name":"is too long","title":"is too long"}}}"#
        );

        let res = TestClient::get("http://127.0.0.1/missing")
            .send(&service)
            .await;
        assert_eq!(res.status_code, Some(StatusCode::NOT_FOUND));
    }
}
