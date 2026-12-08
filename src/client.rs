//! Client of the management API, authenticated with a management token (ADR-0034) or the login
//! token of `opngw login` (ADR-0089).

use std::sync::Arc;
use std::time::Duration;

use http::{Method, Request, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client as HttpClient;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::Error;

/// Time a request may take, including the upload of a large document.
const TIMEOUT: Duration = Duration::from_secs(60);
/// Largest response accepted (an export carries the OpenAPI documents of all APIs).
const MAX_RESPONSE: usize = 32 * 1024 * 1024;
/// Time an object upload or download may take.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(3600);

/// A connection to the management API of one installation.
pub struct Client {
    base: String,
    token: String,
    http: HttpClient<HttpsConnector<HttpConnector>, Full<Bytes>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// A client for `url` (`https://…`, or `http://…` on a trusted network). The server
    /// certificate is checked against the public roots and, if given, the PEM file `ca_file`.
    ///
    /// # Errors
    ///
    /// Fails on an invalid URL or CA file.
    pub fn new(url: &str, token: &str, ca_file: Option<&str>) -> Result<Self, Error> {
        if !token.starts_with("opngw_pat_") && !token.starts_with("opngw_rt_") {
            return Err(Error::Usage(
                "OPNGW_TOKEN must be a management token (opngw_pat_…)".into(),
            ));
        }
        Self::with_token(url, token, ca_file)
    }

    /// A client of the platform surface with the login of `opngw login --platform`
    /// (`opngw_pt_…`, opngw ADR-0089 addendum).
    pub(crate) fn platform(url: &str, token: &str, ca_file: Option<&str>) -> Result<Self, Error> {
        if !token.starts_with("opngw_pt_") {
            return Err(Error::Usage(
                "the platform login is damaged: run `opngw login --platform` again".into(),
            ));
        }
        Self::with_token(url, token, ca_file)
    }

    fn with_token(url: &str, token: &str, ca_file: Option<&str>) -> Result<Self, Error> {
        let base = url.trim_end_matches('/').to_owned();
        let uri: Uri = base
            .parse()
            .map_err(|_| Error::Usage(format!("invalid URL {url:?}")))?;
        if !matches!(uri.scheme_str(), Some("https" | "http")) || uri.host().is_none() {
            return Err(Error::Usage(format!(
                "the URL must start with https:// (or http://): {url:?}"
            )));
        }
        Ok(Self {
            base,
            token: token.to_owned(),
            http: http_client(ca_file)?,
        })
    }

    /// The HTTP client with the installation's TLS settings, for requests without the
    /// management credentials (the WebSocket of realtime changes).
    pub(crate) fn http(&self) -> &HttpClient<HttpsConnector<HttpConnector>, Full<Bytes>> {
        &self.http
    }

    /// The server's address.
    #[must_use]
    pub fn base(&self) -> &str {
        &self.base
    }

    /// Sends a request to `/api/v1{path}` and decodes the JSON answer. The console passes
    /// `/api/v1/*` on to the control plane, so its address works as well as the API's.
    ///
    /// # Errors
    ///
    /// Fails when the server cannot be reached or answers with an error.
    pub async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T, Error> {
        let bytes = self.send(method, path, body).await?;
        let bytes = if bytes.is_empty() {
            Bytes::from_static(b"null")
        } else {
            bytes
        };
        serde_json::from_slice(&bytes)
            .map_err(|e| Error::Http(format!("unexpected answer from the server: {e}")))
    }

    /// Fetches `/api/v1{path}` as text (e.g. a JSON Lines export).
    ///
    /// # Errors
    ///
    /// Fails when the server cannot be reached, answers with an error or not with UTF-8.
    pub async fn text(&self, path: &str) -> Result<String, Error> {
        let bytes = self.send(Method::GET, path, None::<&()>).await?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| Error::Http("unexpected answer from the server: not UTF-8".into()))
    }

    /// Sends a request and returns the body of a successful answer.
    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<Bytes, Error> {
        let body = match body {
            Some(b) => Bytes::from(serde_json::to_vec(b).map_err(|e| Error::Usage(e.to_string()))?),
            None => Bytes::new(),
        };
        let request = Request::builder()
            .method(method)
            .uri(format!("{}/api/v1{path}", self.base))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, format!("opngw-cli/{}", crate::VERSION))
            .body(Full::new(body))
            .map_err(|e| Error::Usage(e.to_string()))?;
        let exchange = async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|e| Error::Http(format!("{}: {e}", self.base)))?;
            let status = response.status();
            let bytes = http_body_util::Limited::new(response.into_body(), MAX_RESPONSE)
                .collect()
                .await
                .map_err(|e| Error::Http(e.to_string()))?
                .to_bytes();
            Ok::<_, Error>((status, bytes))
        };
        let (status, bytes) = tokio::time::timeout(TIMEOUT, exchange)
            .await
            .map_err(|_| Error::Http(format!("{}: no answer within 60 s", self.base)))??;
        if !status.is_success() {
            return Err(api_error(status, &bytes));
        }
        Ok(bytes)
    }
}

impl Client {
    /// Sends a request to `/api/v1{path}` as it is (method, the given headers, raw body) and
    /// returns the answer whatever its status: `opngw dev --remote` passes binding calls on
    /// (opngw ADR-0124 §10).
    ///
    /// # Errors
    ///
    /// Fails when the server cannot be reached or the answer is too large.
    pub async fn exchange(
        &self,
        method: Method,
        path: &str,
        headers: &http::HeaderMap,
        body: Bytes,
    ) -> Result<http::Response<Bytes>, Error> {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{}/api/v1{path}", self.base))
            .body(Full::new(body))
            .map_err(|e| Error::Usage(e.to_string()))?;
        for (name, value) in headers {
            request.headers_mut().append(name, value.clone());
        }
        let own = request.headers_mut();
        own.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", self.token)
                .parse()
                .map_err(|_| Error::Usage("invalid token".into()))?,
        );
        own.insert(
            header::USER_AGENT,
            format!("opngw-cli/{}", crate::VERSION)
                .parse()
                .map_err(|_| Error::Usage("invalid version".into()))?,
        );
        let exchange = async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|e| Error::Http(format!("{}: {e}", self.base)))?;
            let (parts, body) = response.into_parts();
            let bytes = http_body_util::Limited::new(body, MAX_RESPONSE)
                .collect()
                .await
                .map_err(|e| Error::Http(e.to_string()))?
                .to_bytes();
            Ok::<_, Error>(http::Response::from_parts(parts, bytes))
        };
        tokio::time::timeout(TIMEOUT, exchange)
            .await
            .map_err(|_| Error::Http(format!("{}: no answer within 60 s", self.base)))?
    }
}

impl Client {
    /// Sends raw bytes (an object or a part of one) to `/api/v1{path}` and returns the answer.
    ///
    /// # Errors
    ///
    /// Fails when the server cannot be reached or answers with an error.
    pub async fn upload(
        &self,
        method: Method,
        path: &str,
        body: Bytes,
        content_type: &str,
    ) -> Result<Bytes, Error> {
        let request = Request::builder()
            .method(method)
            .uri(format!("{}/api/v1{path}", self.base))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, content_type)
            .header(header::USER_AGENT, format!("opngw-cli/{}", crate::VERSION))
            .body(Full::new(body))
            .map_err(|e| Error::Usage(e.to_string()))?;
        let exchange = async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|e| Error::Http(format!("{}: {e}", self.base)))?;
            let status = response.status();
            let bytes = http_body_util::Limited::new(response.into_body(), MAX_RESPONSE)
                .collect()
                .await
                .map_err(|e| Error::Http(e.to_string()))?
                .to_bytes();
            Ok::<_, Error>((status, bytes))
        };
        let (status, bytes) = tokio::time::timeout(TRANSFER_TIMEOUT, exchange)
            .await
            .map_err(|_| Error::Http(format!("{}: the transfer took too long", self.base)))??;
        if !status.is_success() {
            return Err(api_error(status, &bytes));
        }
        Ok(bytes)
    }

    /// Streams the answer of `GET /api/v1{path}` into `out`; returns the bytes written.
    ///
    /// # Errors
    ///
    /// Fails when the server cannot be reached, answers with an error or `out` fails.
    pub async fn download(&self, path: &str, out: &mut dyn std::io::Write) -> Result<u64, Error> {
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("{}/api/v1{path}", self.base))
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::USER_AGENT, format!("opngw-cli/{}", crate::VERSION))
            .body(Full::new(Bytes::new()))
            .map_err(|e| Error::Usage(e.to_string()))?;
        let exchange = async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|e| Error::Http(format!("{}: {e}", self.base)))?;
            let status = response.status();
            let mut body = response.into_body();
            if !status.is_success() {
                let bytes = http_body_util::Limited::new(body, MAX_RESPONSE)
                    .collect()
                    .await
                    .map_err(|e| Error::Http(e.to_string()))?
                    .to_bytes();
                return Err(api_error(status, &bytes));
            }
            let mut written = 0u64;
            while let Some(frame) = body.frame().await {
                let frame = frame.map_err(|e| Error::Http(e.to_string()))?;
                if let Some(data) = frame.data_ref() {
                    out.write_all(data)
                        .map_err(|e| Error::Io("output".into(), e))?;
                    written += data.len() as u64;
                }
            }
            Ok(written)
        };
        tokio::time::timeout(TRANSFER_TIMEOUT, exchange)
            .await
            .map_err(|_| Error::Http(format!("{}: the transfer took too long", self.base)))?
    }
}

/// An HTTP client that trusts the public roots and, if given, the PEM file `ca_file`.
pub(crate) fn http_client(
    ca_file: Option<&str>,
) -> Result<HttpClient<HttpsConnector<HttpConnector>, Full<Bytes>>, Error> {
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if let Some(path) = ca_file {
        let pem = std::fs::read(path).map_err(|e| Error::Io(path.into(), e))?;
        let mut found = false;
        for cert in CertificateDer::pem_slice_iter(&pem) {
            let cert = cert.map_err(|e| Error::Usage(format!("{path}: {e}")))?;
            roots
                .add(cert)
                .map_err(|e| Error::Usage(format!("{path}: {e}")))?;
            found = true;
        }
        if !found {
            return Err(Error::Usage(format!("{path}: no certificate")));
        }
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| Error::Usage(e.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .build();
    Ok(HttpClient::builder(TokioExecutor::new()).build(connector))
}

/// A pending approval of a deployment (`422 approval_required`, opngw ADR-0138): the grant that
/// waits, its code and the console page that approves it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, Serialize)]
pub struct Approval {
    /// Id of the grant.
    pub grant: String,
    /// `ABCD-EFGH`.
    pub code: String,
    /// `https://<console>/grants?code=ABCD-EFGH`.
    pub url: String,
    /// What is asked for, in one line.
    pub summary: String,
}

/// The message of an error answer (`{"error": …, "message": …}`, or Cloudflare's envelope); a
/// refused Wrangler configuration (`422 wrangler_unsupported`, opngw ADR-0122) and a deployment
/// the installation cannot serve (`422 runtime_incompatible`, ADR-0166) keep their diagnostics, a deployment waiting for approval (`422 approval_required`, opngw ADR-0138) its
/// approvals.
fn api_error(status: StatusCode, body: &[u8]) -> Error {
    #[derive(serde::Deserialize)]
    struct ErrorBody {
        #[serde(default)]
        error: String,
        message: String,
        #[serde(default)]
        diagnostics: serde_json::Value,
    }
    #[derive(serde::Deserialize)]
    struct Approvals {
        approvals: Vec<Approval>,
    }
    // Cloudflare's envelope of the email sending calls (opngw ADR-0117 §3).
    if let Some(message) = crate::email::envelope_error(body) {
        return Error::Api(status, message);
    }
    let Ok(b) = serde_json::from_slice::<ErrorBody>(body) else {
        return Error::Api(status, String::from_utf8_lossy(body).trim().to_owned());
    };
    match b.error.as_str() {
        // A deployment the installation cannot serve has the same diagnostics (ADR-0166 §4).
        "wrangler_unsupported" | "runtime_incompatible" => {
            match serde_json::from_value::<Vec<crate::wrangler::Diagnostic>>(b.diagnostics) {
                Ok(diagnostics) if !diagnostics.is_empty() => Error::Wrangler(diagnostics),
                _ => Error::Api(status, b.message),
            }
        }
        "approval_required" => match serde_json::from_value::<Approvals>(b.diagnostics) {
            Ok(a) if !a.approvals.is_empty() => Error::Approval(b.message, a.approvals),
            _ => Error::Api(status, b.message),
        },
        // A deployment pinned to a commit (opngw ADR-0054 addendum 2026-12-08): what to do.
        "reference_not_found" => Error::Api(
            status,
            format!(
                "{}\n  the connected branch or commit is not in the repository (or the token \
                 cannot see it); a rollback (`opngw deployments redeploy <id>` without \
                 --current) does not read the repository",
                b.message
            ),
        ),
        "repository_unreachable" => Error::Api(
            status,
            format!(
                "{}\n  the repository did not answer; try again, or roll back with \
                 `opngw deployments redeploy <id>` without --current, which does not read it",
                b.message
            ),
        ),
        _ => Error::Api(status, b.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deployment_the_installation_cannot_serve_keeps_its_diagnostics() {
        let body = br#"{"error":"runtime_incompatible","message":"no","diagnostics":[{"level":"error","path":"resources.files","code":"binding_unavailable","message":"resources.files (bucket): this installation has no approved storage node; add one","docs":"https://developers.opngw.com/reference/wrangler#binding_unavailable"}]}"#;
        match api_error(StatusCode::UNPROCESSABLE_ENTITY, body) {
            Error::Wrangler(diagnostics) => assert_eq!(diagnostics.len(), 1),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn repository_errors_say_what_to_do() {
        let body = br#"{"error":"reference_not_found","message":"branch main not found"}"#;
        match api_error(StatusCode::UNPROCESSABLE_ENTITY, body) {
            Error::Api(status, message) => {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert!(message.starts_with("branch main not found\n"), "{message}");
                assert!(message.contains("without --current"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        let body = br#"{"error":"repository_unreachable","message":"timeout"}"#;
        match api_error(StatusCode::BAD_GATEWAY, body) {
            Error::Api(_, message) => assert!(message.contains("try again"), "{message}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn error_answers_keep_their_diagnostics() {
        let approval = br#"{"error":"approval_required","message":"resources.mgmt: asks\nthe deployment starts once a person of the tenant approves","diagnostics":{"approvals":[{"grant":"g1","code":"ABCD-EFGH","url":"https://c/grants?code=ABCD-EFGH","summary":"resources.mgmt: asks"}]}}"#;
        match api_error(StatusCode::UNPROCESSABLE_ENTITY, approval) {
            Error::Approval(message, approvals) => {
                assert!(message.starts_with("resources.mgmt: asks\n"), "{message}");
                assert_eq!(approvals[0].code, "ABCD-EFGH");
                assert_eq!(approvals[0].grant, "g1");
            }
            other => panic!("{other:?}"),
        }
        // Diagnostics of another shape do not hide the message.
        let odd =
            br#"{"error":"wrangler_unsupported","message":"no","diagnostics":{"approvals":[]}}"#;
        assert!(matches!(
            api_error(StatusCode::UNPROCESSABLE_ENTITY, odd),
            Error::Api(_, m) if m == "no"
        ));
        let plain = br#"{"error":"approval_required","message":"wait"}"#;
        assert!(matches!(
            api_error(StatusCode::UNPROCESSABLE_ENTITY, plain),
            Error::Api(_, m) if m == "wait"
        ));
        assert!(matches!(
            api_error(StatusCode::BAD_GATEWAY, b"bad gateway"),
            Error::Api(_, m) if m == "bad gateway"
        ));
    }
}
