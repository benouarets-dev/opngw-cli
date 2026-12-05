//! The local gateway of `opngw dev` (opngw ADR-0124 §7): the manifest's routes by host and
//! longest prefix over every component, `<component>.localhost` for one component, and the
//! reserved paths `/__scheduled`, `/__queues/<queue>`, `/__email` and `/__opngw`.

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONTENT_TYPE, HOST};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use serde_json::{Value, json};

use super::Context;
use super::http::{Body, forward, incoming, is_upgrade, json_response, read, respond};

/// How long a request waits for a component that (re)starts.
const START_WAIT: Duration = Duration::from_secs(30);
const MAX_MESSAGE: usize = 128 << 10;

/// One route: host, path prefix and component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Route {
    pub host: String,
    pub prefix: String,
    pub component: String,
}

/// The manifest's routes.
pub(crate) fn routes(manifest: &opngw_core::manifest::Manifest) -> Vec<Route> {
    manifest
        .components
        .iter()
        .flat_map(|c| {
            c.routes.iter().map(|r| Route {
                host: r.host.to_ascii_lowercase(),
                prefix: r.prefix.clone(),
                component: c.name.clone(),
            })
        })
        .collect()
}

fn prefix_matches(prefix: &str, path: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    prefix.is_empty()
        || path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The component of a request: `<component>.localhost`, else the routes of the request's host
/// (or, when no route names it, of the first host) by longest prefix.
pub(crate) fn resolve(
    routes: &[Route],
    components: &[String],
    host: &str,
    path: &str,
) -> Option<String> {
    let host = host
        .rsplit_once(':')
        .filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(host, |(h, _)| h)
        .to_ascii_lowercase();
    if let Some(name) = host.strip_suffix(".localhost")
        && let Some(component) = components.iter().find(|c| c.eq_ignore_ascii_case(name))
    {
        return Some(component.clone());
    }
    let named = routes.iter().any(|r| r.host == host);
    let first = routes.first().map_or_else(String::new, |r| r.host.clone());
    routes
        .iter()
        .filter(|r| {
            if named {
                r.host == host
            } else {
                r.host == first
            }
        })
        .filter(|r| prefix_matches(&r.prefix, path))
        .max_by_key(|r| r.prefix.trim_end_matches('/').len())
        .map(|r| r.component.clone())
}

/// Every request to the gateway.
pub(crate) async fn serve(
    ctx: Arc<Context>,
    mut request: Request<Incoming>,
    peer: SocketAddr,
) -> Response<Body> {
    let path = request.uri().path().to_owned();
    if is_reserved(&path) {
        return reserved(&ctx, &path, request).await;
    }
    let host = request
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| request.uri().host())
        .unwrap_or("localhost")
        .to_owned();
    let Some(component) = resolve(&ctx.routes, &ctx.registry.names(), &host, &path) else {
        return not_found(&ctx);
    };
    let addr = match ctx.registry.ready(&component, false, START_WAIT).await {
        Ok(addr) => addr,
        Err(e) => {
            return respond(
                StatusCode::BAD_GATEWAY,
                "text/plain; charset=utf-8",
                format!("opngw dev: {e}\n"),
            );
        }
    };
    let upgrade = is_upgrade(request.headers()).then(|| hyper::upgrade::on(&mut request));
    let (mut parts, body) = request.into_parts();
    let headers = &mut parts.headers;
    if let Ok(v) = HeaderValue::from_str(&host) {
        headers.insert("x-forwarded-host", v);
    }
    headers.insert("x-forwarded-proto", HeaderValue::from_static("http"));
    if let Ok(v) = HeaderValue::from_str(&peer.ip().to_string()) {
        headers.insert("x-forwarded-for", v);
    }
    let method = parts.method.clone();
    let started = std::time::Instant::now();
    let response = forward(Request::from_parts(parts, incoming(body)), addr, upgrade)
        .await
        .unwrap_or_else(|e| {
            respond(
                StatusCode::BAD_GATEWAY,
                "text/plain; charset=utf-8",
                format!("opngw dev: {component}: {e}\n"),
            )
        });
    let status = response.status().as_u16();
    let elapsed = started.elapsed().as_millis();
    ctx.output.event(
        "request",
        json!({ "component": component, "method": method.as_str(), "path": path,
                "status": status, "duration_ms": elapsed }),
        &format!("[{component}] {method} {path} {status} ({elapsed} ms)"),
    );
    response
}

fn not_found(ctx: &Context) -> Response<Body> {
    let mut text = String::from("opngw dev: no route matches; the routes are:\n");
    for r in &ctx.routes {
        let _ = writeln!(text, "  {}{} -> {}", r.host, r.prefix, r.component);
    }
    text.push_str("and <component>.localhost for every component.\n");
    respond(StatusCode::NOT_FOUND, "text/plain; charset=utf-8", text)
}

/// Whether the dev gateway answers `path` itself.
pub(crate) fn is_reserved(path: &str) -> bool {
    path == "/__scheduled"
        || path == "/__opngw"
        || path == "/__email"
        || path.starts_with("/__email/")
        || path.starts_with("/__queues/")
}

/// The reserved paths.
async fn reserved(ctx: &Arc<Context>, path: &str, request: Request<Incoming>) -> Response<Body> {
    let query = request.uri().query().unwrap_or_default().to_owned();
    if path == "/__scheduled" {
        return scheduled(ctx, &query).await;
    }
    if let Some(queue) = path.strip_prefix("/__queues/") {
        if request.method() != Method::POST {
            return respond(
                StatusCode::METHOD_NOT_ALLOWED,
                "text/plain",
                "POST a message\n",
            );
        }
        let kind = request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let Ok(bytes) = read(request.into_body(), MAX_MESSAGE).await else {
            return respond(
                StatusCode::PAYLOAD_TOO_LARGE,
                "text/plain",
                "at most 128 KiB\n",
            );
        };
        return send_message(ctx, queue, &kind, &bytes).await;
    }
    if let Some(rest) = path.strip_prefix("/__email/").filter(|r| !r.is_empty()) {
        return email_message(&ctx.state, rest);
    }
    if path.starts_with("/__email") {
        return email_index(&ctx.state);
    }
    let routes: Vec<Value> = ctx
        .routes
        .iter()
        .map(|r| json!({ "host": r.host, "prefix": r.prefix, "component": r.component }))
        .collect();
    json_response(
        StatusCode::OK,
        &json!({ "components": ctx.registry.snapshot(), "routes": routes }),
    )
}

fn query_param(query: &str, key: &str) -> Option<String> {
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

/// `/__scheduled?cron=…&component=…`: fires cron now.
async fn scheduled(ctx: &Context, query: &str) -> Response<Body> {
    let cron = query_param(query, "cron");
    let only = query_param(query, "component");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let minute = now - now % 60_000;
    let mut fired = Vec::new();
    for (expression, components) in &ctx.crons {
        if cron.as_ref().is_some_and(|c| c != expression) {
            continue;
        }
        for component in components {
            if only.as_ref().is_some_and(|c| c != component) {
                continue;
            }
            if cron.is_none()
                && fired
                    .iter()
                    .any(|(c, _, _): &(String, String, u16)| c == component)
            {
                continue;
            }
            let body = json!({ "cron": expression, "scheduled_time": minute }).to_string();
            let response =
                super::bindings::call(ctx, component, "/.opngw/v1/scheduled", Bytes::from(body))
                    .await;
            fired.push((
                component.clone(),
                expression.clone(),
                response.status().as_u16(),
            ));
        }
    }
    if fired.is_empty() {
        return respond(
            StatusCode::NOT_FOUND,
            "text/plain",
            "no component has that cron trigger\n",
        );
    }
    let ok = fired.iter().all(|(_, _, s)| (200..300).contains(s));
    let list: Vec<Value> = fired
        .iter()
        .map(|(c, e, s)| json!({ "component": c, "cron": e, "status": s }))
        .collect();
    for (c, e, s) in &fired {
        ctx.output.event(
            "scheduled",
            json!({ "component": c, "cron": e, "status": s }),
            &format!("[{c}] cron {e:?} fired: HTTP {s}"),
        );
    }
    json_response(
        if ok {
            StatusCode::OK
        } else {
            StatusCode::BAD_GATEWAY
        },
        &json!({ "fired": list }),
    )
}

/// `POST /__queues/<queue>`: the body becomes one message.
async fn send_message(ctx: &Context, queue: &str, kind: &str, body: &[u8]) -> Response<Body> {
    use base64::Engine as _;
    let message = if kind.starts_with("application/json") {
        match serde_json::from_slice::<Value>(body) {
            Ok(v) => json!({ "body": v, "content_type": "json" }),
            Err(_) => return respond(StatusCode::BAD_REQUEST, "text/plain", "invalid JSON\n"),
        }
    } else if let Ok(text) = std::str::from_utf8(body)
        && (kind.is_empty() || kind.starts_with("text/"))
    {
        json!({ "body": text, "content_type": "text" })
    } else {
        json!({ "body": base64::engine::general_purpose::STANDARD.encode(body), "content_type": "bytes" })
    };
    let payload = json!({ "messages": [message] }).to_string();
    let mut request = Request::new(super::http::full(payload));
    *request.method_mut() = Method::POST;
    let Ok(uri) = format!("/v1/queue/{queue}/messages").parse() else {
        return respond(
            StatusCode::BAD_REQUEST,
            "text/plain",
            "invalid queue name\n",
        );
    };
    *request.uri_mut() = uri;
    request
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    match forward(request, ctx.bindings, None).await {
        Ok(response) => {
            ctx.output.event(
                "queue",
                json!({ "queue": queue, "status": response.status().as_u16() }),
                &format!(
                    "opngw dev: message for queue {queue}: HTTP {}",
                    response.status().as_u16()
                ),
            );
            response
        }
        Err(e) => respond(StatusCode::BAD_GATEWAY, "text/plain", format!("{e}\n")),
    }
}

/// Captured messages (`<state>/email/<binding>/<id>.eml`), newest first.
fn messages(state: &Path) -> Vec<(String, String, std::time::SystemTime)> {
    let mut out = Vec::new();
    let Ok(bindings) = std::fs::read_dir(state.join("email")) else {
        return out;
    };
    for binding in bindings.flatten() {
        let name = binding.file_name().to_string_lossy().into_owned();
        let Ok(files) = std::fs::read_dir(binding.path()) else {
            continue;
        };
        for file in files.flatten() {
            let file_name = file.file_name().to_string_lossy().into_owned();
            if let Some(id) = file_name.strip_suffix(".eml") {
                let modified = file
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                out.push((name.clone(), id.to_owned(), modified));
            }
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.2));
    out
}

fn header_of(text: &str, name: &str) -> String {
    text.lines()
        .take_while(|l| !l.is_empty())
        .find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim().to_owned())
        })
        .unwrap_or_default()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `GET /__email`: the captured messages.
fn email_index(state: &Path) -> Response<Body> {
    let mut rows = String::new();
    for (binding, id, _) in messages(state) {
        let text =
            std::fs::read_to_string(state.join("email").join(&binding).join(format!("{id}.eml")))
                .unwrap_or_default();
        let _ = writeln!(
            rows,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td><a href=\"/__email/{}/{}\">{}</a></td></tr>",
            escape(&header_of(&text, "date")),
            escape(&binding),
            escape(&header_of(&text, "from")),
            escape(&header_of(&text, "to")),
            escape(&binding),
            escape(&id),
            escape(&header_of(&text, "subject")),
        );
    }
    if rows.is_empty() {
        rows.push_str("<tr><td colspan=\"5\">No messages yet. Email bindings keep what they would send here; nothing is sent.</td></tr>\n");
    }
    let page = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>opngw dev: email</title>\
         <style>body{{font:14px system-ui;margin:24px}}td,th{{padding:4px 12px;text-align:left;border-bottom:1px solid #ddd}}</style>\
         <h1>Captured email</h1><table><tr><th>Date</th><th>Binding</th><th>From</th><th>To</th><th>Subject</th></tr>\n{rows}</table>"
    );
    respond(StatusCode::OK, "text/html; charset=utf-8", page)
}

/// `GET /__email/<binding>/<id>`: one message as text.
fn email_message(state: &Path, rest: &str) -> Response<Body> {
    let Some((binding, id)) = rest.split_once('/') else {
        return respond(StatusCode::NOT_FOUND, "text/plain", "no such message\n");
    };
    let safe = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
            && s != "."
            && s != ".."
    };
    let id = id.trim_end_matches(".eml");
    if !safe(binding) || !safe(id) {
        return respond(StatusCode::NOT_FOUND, "text/plain", "no such message\n");
    }
    match std::fs::read(state.join("email").join(binding).join(format!("{id}.eml"))) {
        Ok(bytes) => respond(StatusCode::OK, "text/plain; charset=utf-8", bytes),
        Err(_) => respond(StatusCode::NOT_FOUND, "text/plain", "no such message\n"),
    }
}
