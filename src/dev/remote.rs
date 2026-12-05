//! `opngw dev --remote` (opngw ADR-0124 §10): binding calls go to a real environment's bindings
//! proxy through the control plane, with the CLI's login or management token.

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING};
use http::request::Parts;
use http::{Response, StatusCode};

use super::http::{Body, failure, full};
use crate::Client;

/// Largest body of a remote binding call, each way.
pub(crate) const MAX_BODY: usize = 4 << 20;

/// The bindings of one environment of the linked application.
#[derive(Debug)]
pub(crate) struct Remote {
    pub client: Client,
    /// `/tenants/{tenant}/applications/{id}/environments/{env}/bindings`.
    pub base: String,
    /// The environment's name.
    pub environment: String,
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
