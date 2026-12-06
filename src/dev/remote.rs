//! `opngw dev --remote` (opngw ADR-0124 §10): binding calls go to a real environment's bindings
//! proxy through the control plane, with the CLI's login or management token.
//!
//! An installation without the relay answers `404` without `x-opngw-error` (every error of the
//! relay carries its code there); that is reported as `501 not_supported`.

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING};
use http::request::Parts;
use http::{Response, StatusCode};

use super::http::{Body, failure, full};
use crate::Client;

/// Largest body of a remote binding call, each way.
pub(crate) const MAX_BODY: usize = 4 << 20;
/// Tells the control plane that `production` was named with `--remote-env production`.
pub(crate) const ALLOW_PRODUCTION: &str = "x-opngw-allow-production";

/// The bindings of one environment of the linked application.
#[derive(Debug)]
pub(crate) struct Remote {
    pub client: Client,
    /// `/tenants/{tenant}/applications/{id}/environments/{env}/bindings`.
    pub base: String,
    /// The environment's name.
    pub environment: String,
    /// `--remote-env production` named it.
    pub allow_production: bool,
}

impl Remote {
    /// Passes one call of the bindings RPC on (`/v1/…` → `<base>/v1/…`).
    pub(crate) async fn forward(&self, parts: Parts, body: Bytes) -> Response<Body> {
        let path = parts
            .uri
            .path_and_query()
            .map_or("/", http::uri::PathAndQuery::as_str);
        let mut headers = parts.headers.clone();
        for name in [
            AUTHORIZATION,
            HOST,
            CONNECTION,
            CONTENT_LENGTH,
            TRANSFER_ENCODING,
        ] {
            headers.remove(name);
        }
        // Only the CLI's own flag names production, never a header of the component.
        headers.remove(ALLOW_PRODUCTION);
        if self.allow_production {
            headers.insert(ALLOW_PRODUCTION, http::HeaderValue::from_static("1"));
        }
        match self
            .client
            .exchange(
                parts.method,
                &format!("{}{path}", self.base),
                &headers,
                body,
            )
            .await
        {
            Ok(response) => {
                let (parts, body) = response.into_parts();
                if parts.status == StatusCode::NOT_FOUND
                    && !parts.headers.contains_key("x-opngw-error")
                {
                    return failure(
                        501,
                        "not_supported",
                        "the installation does not relay binding calls (opngw ADR-0124 §10)",
                    );
                }
                Response::from_parts(parts, full(body))
            }
            Err(e) => failure(502, "unavailable", &e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use http::Request;
    use tokio::net::TcpListener;

    use super::*;
    use crate::dev::http::{read, serve};

    /// What the installation saw: path with query, production flag, the component's header.
    type Seen = Arc<Mutex<Vec<(String, Option<String>, Option<String>)>>>;

    async fn installation(seen: Seen) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        serve(listener, move |request, _| {
            let seen = Arc::clone(&seen);
            async move {
                let path = request.uri().path_and_query().unwrap().to_string();
                let header = |name: &str| {
                    request
                        .headers()
                        .get(name)
                        .map(|v| v.to_str().unwrap().to_owned())
                };
                seen.lock().unwrap().push((
                    path.clone(),
                    header(ALLOW_PRODUCTION),
                    header("x-opngw-session"),
                ));
                if path.contains("/old/") {
                    // An installation before the relay: the router's own 404.
                    return Response::builder().status(404).body(full("")).unwrap();
                }
                if path.contains("/v1/kv/missing/") {
                    return Response::builder()
                        .status(404)
                        .header("x-opngw-error", "binding_not_found")
                        .header("content-type", "application/json")
                        .body(full(r#"{"error":{"code":"binding_not_found","message":"no binding missing"}}"#))
                        .unwrap();
                }
                Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(full(r#"{"version":1,"bindings":{}}"#))
                    .unwrap()
            }
        });
        format!("http://{address}")
    }

    fn remote(url: &str, environment: &str, allow_production: bool) -> Remote {
        Remote {
            client: Client::new(url, "opngw_pat_test", None).unwrap(),
            base: format!("/tenants/t/applications/a/environments/{environment}/bindings"),
            environment: environment.to_owned(),
            allow_production,
        }
    }

    async fn ask(remote: &Remote, path: &str, production: bool) -> (u16, String) {
        let mut request = Request::builder()
            .method("GET")
            .uri(path)
            .header("x-opngw-session", "s1");
        if production {
            // A component cannot name production itself.
            request = request.header(ALLOW_PRODUCTION, "1");
        }
        let (parts, ()) = request.body(()).unwrap().into_parts();
        let response = remote.forward(parts, Bytes::new()).await;
        let status = response.status().as_u16();
        let body = read(response.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn calls_go_to_the_relay_and_old_installations_are_told_apart() {
        let seen: Seen = Arc::default();
        let url = installation(Arc::clone(&seen)).await;

        let staging = remote(&url, "staging", false);
        assert_eq!(ask(&staging, "/v1/bindings?x=1", true).await.0, 200);
        let (status, body) = ask(&staging, "/v1/kv/missing/values/a", false).await;
        assert_eq!(status, 404, "the relay's own 404 is passed on");
        assert!(body.contains("binding_not_found"), "{body}");
        let production = remote(&url, "production", true);
        assert_eq!(ask(&production, "/v1/bindings", false).await.0, 200);
        let old = remote(&url, "old", false);
        let (status, body) = ask(&old, "/v1/bindings", false).await;
        assert_eq!(status, 501);
        assert!(body.contains("not_supported"), "{body}");

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen[0],
            (
                "/api/v1/tenants/t/applications/a/environments/staging/bindings/v1/bindings?x=1"
                    .to_owned(),
                None,
                Some("s1".to_owned())
            )
        );
        assert_eq!(seen[2].1.as_deref(), Some("1"));
    }
}
