//! Limits how many requests one client can make.
//!
//! ```ignore
//! Router::with_path("login").hoop(rate_limit::per_minute(10)).post(login)
//! ```
//!
//! Counts live in memory, so every replica of the server has its own.

use std::net::IpAddr;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use salvo::http::StatusCode;
use salvo::http::header::{HeaderValue, RETRY_AFTER};
use salvo::prelude::*;
use salvo::rate_limiter::{
    CelledQuota, MokaStore, RateIssuer, RateLimiter, SlidingGuard, TrustedProxyIssuer,
};
use serde::Serialize;

/// Forwarded headers count only when the request comes from one of these addresses.
static CLIENT_ADDRESS: LazyLock<TrustedProxyIssuer> = LazyLock::new(|| {
    let proxies = std::env::var("TRUSTED_PROXIES").unwrap_or_default();
    TrustedProxyIssuer::new(parse_addresses(&proxies))
});

fn parse_addresses(list: &str) -> Vec<IpAddr> {
    list.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .filter_map(|item| {
            item.parse()
                .inspect_err(|_| tracing::error!(item, "TRUSTED_PROXIES has an invalid address"))
                .ok()
        })
        .collect()
}

/// Decides who shares a limit.
struct Client;

impl RateIssuer for Client {
    type Key = IpAddr;

    /// To count per user instead, return the user id from `depot` and change `Key`.
    async fn issue(&self, req: &mut Request, depot: &Depot) -> Option<IpAddr> {
        let address = CLIENT_ADDRESS.issue(req, depot).await;
        // Connections without an address, such as Unix sockets, share one limit.
        Some(address.unwrap_or(IpAddr::from([0, 0, 0, 0])))
    }
}

pub struct RateLimit {
    limiter: RateLimiter<SlidingGuard, MokaStore<IpAddr, SlidingGuard>, Client, CelledQuota>,
}

/// Allows `limit` requests per client in any 60 seconds. Every call returns a limiter with its own counts.
pub fn per_minute(limit: usize) -> RateLimit {
    let quota = CelledQuota::per_minute(limit, 6);
    RateLimit {
        limiter: RateLimiter::new(SlidingGuard::new(), MokaStore::new(), Client, quota)
            .add_headers(true),
    }
}

#[async_trait]
impl Handler for RateLimit {
    async fn handle(
        &self,
        req: &mut Request,
        depot: &mut Depot,
        res: &mut Response,
        ctrl: &mut FlowCtrl,
    ) {
        self.limiter.handle(req, depot, res, ctrl).await;
        if res.status_code == Some(StatusCode::TOO_MANY_REQUESTS) {
            let wait = seconds_until_reset(res).unwrap_or(60);
            res.headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(wait));
            res.render(Json(ErrorBody {
                error: ErrorDetail {
                    code: "TOO_MANY_REQUESTS",
                    message: "too many requests, try again later",
                },
            }));
        }
    }
}

fn seconds_until_reset(res: &Response) -> Option<u64> {
    let reset: u64 = res
        .headers()
        .get("x-ratelimit-reset")?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(reset.saturating_sub(now).max(1))
}

/// Change the JSON here if this project reports errors in another shape.
#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: &'static str,
}

#[cfg(test)]
mod tests {
    use salvo::test::{ResponseExt, TestClient};

    use super::*;

    #[handler]
    async fn hello() -> &'static str {
        "hello"
    }

    async fn get(service: &Service, path: &str) -> Response {
        TestClient::get(format!("http://localhost/{path}"))
            .send(service)
            .await
    }

    #[tokio::test]
    async fn requests_over_the_limit_get_429() {
        let router = Router::new()
            .push(Router::with_path("a").hoop(per_minute(2)).get(hello))
            .push(Router::with_path("b").hoop(per_minute(2)).get(hello));
        let service = Service::new(router);
        for _ in 0..2 {
            let mut res = get(&service, "a").await;
            assert_eq!(res.status_code, Some(StatusCode::OK));
            assert_eq!(res.take_string().await.unwrap(), "hello");
        }

        let mut res = get(&service, "a").await;
        assert_eq!(res.status_code, Some(StatusCode::TOO_MANY_REQUESTS));
        let wait: u64 = res.headers()[RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=61).contains(&wait), "{wait}");
        let body = res.take_string().await.unwrap();
        assert!(
            body.starts_with(r#"{"error":{"code":"TOO_MANY_REQUESTS""#),
            "{body}"
        );

        assert_eq!(get(&service, "b").await.status_code, Some(StatusCode::OK));
    }

    #[test]
    fn trusted_proxies_skip_invalid_entries() {
        assert_eq!(
            parse_addresses(" 10.0.0.5, nope,,::1"),
            [
                "10.0.0.5".parse::<IpAddr>().unwrap(),
                "::1".parse().unwrap()
            ]
        );
    }
}
