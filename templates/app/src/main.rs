mod auth;
mod hoops;
mod queries;
mod query_error;
#[cfg(test)]
mod tests;

use std::env;
use std::error::Error;
use std::time::Duration;

use hoops::jwt_auth;
use salvo::oapi::SecurityScheme;
use salvo::oapi::security::{Http, HttpAuthScheme};
use salvo::prelude::*;
use salvo::server::ServerHandle;
use sqlx::PgPool;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    dotenvy::dotenv().ok();
    let command = env::args().nth(1);
    match command.as_deref() {
        None | Some("migrate") => {}
        // `cargo run -- openapi > openapi.json`, e.g. to generate a client. It needs no database.
        Some("openapi") => {
            let pool = PgPool::connect_lazy("postgres://localhost")?;
            println!("{}", api_docs(&api(pool)).to_pretty_json()?);
            return Ok(());
        }
        Some(other) => return Err(format!("there is no command {other}").into()),
    }

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let url = env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is not set")?;
    let pool = PgPool::connect(&url).await?;
    sqlx::migrate!().run(&pool).await?;
    // `cargo run -- migrate` stops here, so that `salvo generate` sees the new tables.
    if command.is_some() {
        return Ok(());
    }

    jwt_auth::init()?;
    let address = env::var("LISTEN_ADDR").unwrap_or_else(|_| "127.0.0.1:8008".into());
    let acceptor = TcpListener::new(address.clone()).try_bind().await?;
    tracing::info!("API docs at http://{address}/docs");
    let server = Server::new(acceptor);
    tokio::spawn(stop_on_signal(server.handle()));
    server.try_serve(service(pool)).await?;
    Ok(())
}

fn api(pool: PgPool) -> Router {
    let api = Router::with_path("api")
        .hoop(jwt_auth::jwt_auth)
        .push(auth::router(pool.clone()))
        .push(queries::router(pool));
    Router::new().push(api)
}

fn api_docs(router: &Router) -> OpenApi {
    let bearer = SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer));
    OpenApi::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
        .add_security_scheme("bearer", bearer)
        .merge_router(router)
}

fn service(pool: PgPool) -> Service {
    let router = api(pool);
    let docs = api_docs(&router);
    let router = router
        .push(docs.into_router("/openapi.json"))
        .push(SwaggerUi::new("/openapi.json").into_router("/docs"));
    Service::new(router)
        .hoop(RequestId::new())
        .hoop(Logger::new())
}

/// Ctrl+C, or SIGTERM from a container runtime. Requests that are running get time to finish.
async fn stop_on_signal(server: ServerHandle) {
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => signal.recv().await,
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate => {}
    }
    server.stop_graceful(Duration::from_secs(30));
}
