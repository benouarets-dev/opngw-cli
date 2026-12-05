//! The bindings of `opngw dev` (opngw ADR-0124 §4, §8, §10): opngw-sdk's Rust dev runtime in this
//! process, behind the dev bindings endpoint that adds Durable Objects and routes the runtime's
//! invocations (cron, queue batches, workflow calls) to the components; with `--remote` the
//! binding calls go to a real environment instead.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use opngw_core::manifest::{Manifest, ResourceKind};
use serde_json::{Value, json};

use super::Context;
use super::http::{Body, failure, forward, full, incoming, json_response, read, respond};

/// Prefix of the runtime's invocation target on the bindings endpoint.
pub(crate) const INVOKE: &str = "/__invoke";
const SCHEDULED: &str = "/.opngw/v1/scheduled";
const QUEUE: &str = "/.opngw/v1/queue";
const WORKFLOW: &str = "/.opngw/v1/workflow";
/// How long an invocation waits for its component to start.
const START_WAIT: Duration = Duration::from_mins(2);
const MAX_INVOCATION: usize = 4 << 20;

/// `<BINDING>_DATABASE_URL`: a PostgreSQL binding's connection string in dev.
pub(crate) fn postgres_variable(name: &str) -> String {
    format!(
        "{}_DATABASE_URL",
        name.to_ascii_uppercase().replace('-', "_")
    )
}

/// The runtime's bindings for the manifest's resources; `addresses` are the components' local
/// addresses (service bindings reach them).
pub(crate) fn runtime_bindings(
    manifest: &Manifest,
    addresses: &BTreeMap<String, SocketAddr>,
    vars: &BTreeMap<String, String>,
) -> (BTreeMap<String, opngw::dev::Binding>, Vec<String>) {
    use opngw::dev::{Binding, Consumer};
    let mut warnings = Vec::new();
    let mut out = BTreeMap::new();
    for (name, spec) in &manifest.resources {
        let binding = match spec.kind {
            ResourceKind::Bucket if spec.is_binding() => Binding {
                // Versions are kept locally, so the version API answers (ADR-0107).
                versioning: true,
                ..Binding::new("bucket")
            },
            ResourceKind::Sqlite => Binding::new("sqlite"),
            ResourceKind::Kv => Binding::new("kv"),
            ResourceKind::Queue => {
                let consumer = manifest
                    .components
                    .iter()
                    .flat_map(|c| c.consumers.iter())
                    .find(|q| &q.queue == name)
                    .map(|q| Consumer {
                        batch_size: q.batch_size,
                        retries: Some(q.retries),
                        retry_delay: Duration::from_secs(q.retry_delay_seconds),
                        dead_letter: q.dead_letter.clone(),
                    });
                Binding {
                    consumer,
                    delivery_delay: Duration::from_secs(
                        spec.queue.as_ref().map_or(0, |q| q.delivery_delay_seconds),
                    ),
                    ..Binding::new("queue")
                }
            }
            ResourceKind::Workflow => {
                let component = spec.workflow.clone().unwrap_or_else(|| name.clone());
                let retries = manifest
                    .components
                    .iter()
                    .find(|c| c.name == component)
                    .and_then(|c| c.workflow.as_ref())
                    .map(|w| w.retries);
                Binding {
                    workflow: Some(component),
                    retries,
                    ..Binding::new("workflow")
                }
            }
            ResourceKind::Service => {
                let local = spec
                    .service
                    .as_ref()
                    .filter(|s| s.application == manifest.name)
                    .and_then(|s| addresses.get(&s.component));
                if local.is_none() {
                    warnings.push(format!(
                        "service binding {name} reaches another application; it answers only \
                         with --remote"
                    ));
                }
                Binding {
                    target: local.map(|a| format!("http://{a}")),
                    ..Binding::new("service")
                }
            }
            ResourceKind::Email => {
                let policy = spec.email.clone().unwrap_or_default();
                Binding {
                    allowed_sender_addresses: policy.allowed_sender_addresses,
                    destination_address: policy.destination_address,
                    allowed_destination_addresses: policy.allowed_destination_addresses,
                    ..Binding::new("email")
                }
            }
            ResourceKind::Postgres if spec.is_binding() || spec.runs_postgres() => {
                let variable = postgres_variable(name);
                let url = vars.get(&variable).cloned();
                if url.is_none() {
                    warnings.push(format!(
                        "PostgreSQL binding {name} has no database: pass --var \
                         {variable}=postgres://… (your own PostgreSQL)"
                    ));
                }
                Binding {
                    connection_string: url.clone(),
                    owner_connection_string: url,
                    ..Binding::new("postgres")
                }
            }
            _ => continue,
        };
        out.insert(name.clone(), binding);
    }
    (out, warnings)
}

/// Starts the runtime: its state in `dir`, invocations to `target`.
pub(crate) fn start_runtime(
    dir: &Path,
    bindings: BTreeMap<String, opngw::dev::Binding>,
    crons: Vec<String>,
    target: String,
    token: String,
) -> Result<opngw::dev::Runtime, crate::Error> {
    opngw::dev::Runtime::start(opngw::dev::Options {
        dir: Some(dir.to_owned()),
        bindings,
        crons,
        target: Some(target),
        token: Some(token),
        ..opngw::dev::Options::default()
    })
    .map_err(|e| crate::Error::Usage(format!("the bindings runtime: {e}")))
}

/// Every request to the dev bindings endpoint.
pub(crate) async fn serve(ctx: Arc<Context>, request: Request<Incoming>) -> Response<Body> {
    let path = request.uri().path().to_owned();
    if let Some(rest) = path.strip_prefix(INVOKE) {
        return invoke(&ctx, rest, request).await;
    }
    if let Some(rest) = path.strip_prefix("/v1/objects/") {
        let rest = rest.to_owned();
        return super::objects::serve(ctx, request, &rest).await;
    }
    if path == "/v1/bindings" && request.method() == Method::GET {
        return discovery(&ctx, request).await;
    }
    pass(&ctx, request).await
}

/// A binding call for the runtime, or the remote environment.
async fn pass(ctx: &Context, request: Request<Incoming>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    if let Some(remote) = &ctx.remote {
        let body = match read(body, super::remote::MAX_BODY).await {
            Ok(body) => body,
            Err(e) => return failure(413, "too_large", &e),
        };
        return remote.forward(parts, body).await;
    }
    forward(
        Request::from_parts(parts, incoming(body)),
        ctx.runtime,
        None,
    )
    .await
    .unwrap_or_else(|e| failure(502, "unavailable", &e))
}

/// `GET /v1/bindings`: the runtime's (or the remote environment's) bindings and the manifest's
/// Durable Object namespaces.
async fn discovery(ctx: &Context, request: Request<Incoming>) -> Response<Body> {
    let response = pass(ctx, request).await;
    let (parts, body) = response.into_parts();
    let Ok(bytes) = read(body, 1 << 20).await else {
        return failure(502, "unavailable", "the bindings answer was cut off");
    };
    let mut value: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    if !parts.status.is_success() {
        return respond(parts.status, "application/json", bytes);
    }
    if let Some(bindings) = value.get_mut("bindings").and_then(Value::as_object_mut) {
        for (name, ns) in &ctx.namespaces {
            bindings.insert(
                name.clone(),
                json!({
                    "kind": "durable_object",
                    "class_name": ns.class_name,
                    "component": ns.component,
                    "runtime": ns.runtime.as_str(),
                    "unique_key": ns.unique_key,
                }),
            );
        }
    }
    json_response(StatusCode::OK, &value)
}

/// An invocation of the runtime (`POST /__invoke/.opngw/v1/…`) for the components it concerns.
async fn invoke(ctx: &Context, path: &str, request: Request<Incoming>) -> Response<Body> {
    let body = match read(request.into_body(), MAX_INVOCATION).await {
        Ok(body) => body,
        Err(e) => return failure(413, "too_large", &e),
    };
    let value: Value = serde_json::from_slice(&body).unwrap_or_default();
    let field = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
    let targets: Vec<String> = match path {
        SCHEDULED => ctx
            .crons
            .get(field("cron"))
            .map_or_else(Vec::new, |set| set.iter().cloned().collect()),
        QUEUE => ctx
            .consumers
            .get(field("queue"))
            .cloned()
            .into_iter()
            .collect(),
        WORKFLOW => vec![field("workflow").to_owned()],
        _ => return failure(404, "unknown_call", "not an invocation"),
    };
    if targets.is_empty() {
        return failure(404, "not_found", "no component for this invocation");
    }
    let mut last = failure(404, "not_found", "no component for this invocation");
    for target in targets {
        let response = call(ctx, &target, path, body.clone()).await;
        let failed = !response.status().is_success();
        last = response;
        if failed {
            break;
        }
    }
    last
}

/// `POST <path>` with the invocation token to a component.
pub(crate) async fn call(
    ctx: &Context,
    component: &str,
    path: &str,
    body: Bytes,
) -> Response<Body> {
    let addr = match ctx.registry.ready(component, false, START_WAIT).await {
        Ok(addr) => addr,
        Err(e) => return failure(502, "unavailable", &e),
    };
    let mut request = Request::new(full(body));
    *request.method_mut() = Method::POST;
    let Ok(uri) = path.parse() else {
        return failure(400, "invalid", "invalid path");
    };
    *request.uri_mut() = uri;
    let headers = request.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Ok(v) = HeaderValue::from_str(&format!("Bearer {}", ctx.token)) {
        headers.insert(AUTHORIZATION, v);
    }
    match forward(request, addr, None).await {
        Ok(response) => {
            let (parts, body) = response.into_parts();
            match read(body, MAX_INVOCATION).await {
                Ok(bytes) => Response::from_parts(parts, full(bytes)),
                Err(e) => failure(502, "unavailable", &e),
            }
        }
        Err(e) => failure(502, "unavailable", &e),
    }
}
