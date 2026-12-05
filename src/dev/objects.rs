//! Durable Objects through the dev bindings endpoint (opngw ADR-0124 §5, after ADR-0121 §3–§8):
//! `/v1/objects/{namespace}/{id}/{fetch|rpc}/…`. Classes of isolates go to the defining isolate's
//! entry module; classes of container components to their class host, one event at a time per
//! object (re-entry by the object chain), with the alarms the host reports.

#![allow(clippy::result_large_err)] // answers are the errors here

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::header::{AUTHORIZATION, CONTENT_TYPE, HOST};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use opngw_core::manifest::ObjectRuntime;
use serde_json::{Value, json};

use super::Context;
use super::http::{Body, empty, failure, forward, full, incoming, is_upgrade, read};
use super::project::Namespace;

const CHAIN: &str = "x-opngw-object-chain";
const NAME: &str = "x-opngw-object-name";
const NAMESPACE: &str = "x-opngw-object-namespace";
const URL: &str = "x-opngw-object-url";
const AUTHORIZATION_MOVED: &str = "x-opngw-object-authorization";
const BINDING: &str = "x-opngw-object-binding";
const ALARM: &str = "x-opngw-alarm";
/// How long an event waits for a class host that starts.
const HOST_WAIT: Duration = Duration::from_mins(1);
/// A throwing `alarm()` is tried again after 2, 4, 8, … seconds, at most this often.
const ALARM_RETRIES: u32 = 6;
const MAX_RPC: usize = 32 << 20;

/// The objects' queues and alarms.
#[derive(Debug, Default)]
pub(crate) struct Objects {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
}

#[derive(Debug, Default)]
struct Slot {
    gate: Arc<tokio::sync::Mutex<()>>,
    alarm: Mutex<Option<(i64, tokio::task::JoinHandle<()>)>>,
}

impl Objects {
    fn slot(&self, key: &str) -> Arc<Slot> {
        Arc::clone(
            self.slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(key.to_owned())
                .or_default(),
        )
    }
}

/// One object of a class host.
#[derive(Debug, Clone)]
struct Target {
    binding: String,
    class: String,
    unique_key: String,
    component: String,
    id: String,
}

impl Target {
    fn key(&self) -> String {
        format!("{}/{}", self.unique_key, self.id)
    }
}

/// Whether `id` is 64 lowercase hex digits whose second half is the namespace's mark of its
/// first half, as workerd makes ids.
pub(crate) fn valid_id(unique_key: &str, id: &str) -> bool {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }
    let Some(bytes) = (0..32)
        .map(|i| u8::from_str_radix(&id[i * 2..i * 2 + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()
    else {
        return false;
    };
    let digest = ring::digest::digest(&ring::digest::SHA256, unique_key.as_bytes());
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, digest.as_ref());
    let mark = ring::hmac::sign(&key, &bytes[..16]);
    mark.as_ref()[..16] == bytes[16..]
}

/// `idFromName` as workerd computes it.
#[cfg(test)]
pub(crate) fn id_from_name(unique_key: &str, name: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, unique_key.as_bytes());
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, digest.as_ref());
    let first = ring::hmac::sign(&key, name.as_bytes());
    let second = ring::hmac::sign(&key, &first.as_ref()[..16]);
    let mut bytes = first.as_ref()[..16].to_vec();
    bytes.extend_from_slice(&second.as_ref()[..16]);
    super::http::hex(&bytes)
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

fn value(text: &str) -> Result<HeaderValue, Response<Body>> {
    HeaderValue::from_str(text).map_err(|_| failure(400, "invalid", "a header value is not valid"))
}

/// `ANY /v1/objects/{rest}`.
pub(crate) async fn serve(
    ctx: Arc<Context>,
    request: Request<Incoming>,
    rest: &str,
) -> Response<Body> {
    match route(ctx, request, rest).await {
        Ok(response) | Err(response) => response,
    }
}

async fn route(
    ctx: Arc<Context>,
    request: Request<Incoming>,
    rest: &str,
) -> Result<Response<Body>, Response<Body>> {
    let mut parts = rest.splitn(4, '/');
    let binding = parts.next().unwrap_or_default().to_owned();
    let id = parts.next().unwrap_or_default().to_owned();
    let call = parts.next().unwrap_or_default().to_owned();
    let tail = parts.next().unwrap_or_default().to_owned();
    let Some(namespace) = ctx.namespaces.get(&binding).cloned() else {
        return Err(failure(
            404,
            "binding_not_found",
            &format!("no Durable Object namespace {binding}"),
        ));
    };
    if !valid_id(&namespace.unique_key, &id) {
        return Err(failure(
            400,
            "invalid",
            "the id is not an id of this namespace (64 hex digits)",
        ));
    }
    match (call.as_str(), namespace.runtime) {
        ("fetch" | "rpc", ObjectRuntime::Isolate) => {
            isolate(&ctx, request, &binding, &namespace, &id, (&call, &tail)).await
        }
        ("fetch" | "rpc", ObjectRuntime::Container) => {
            let target = Target {
                binding,
                class: namespace.class_name.clone(),
                unique_key: namespace.unique_key.clone(),
                component: namespace.component.clone(),
                id,
            };
            if call == "fetch" {
                fetch(&ctx, request, &target, &tail).await
            } else if request.method() != Method::POST {
                Err(failure(405, "method_not_allowed", "use POST"))
            } else {
                rpc(&ctx, request, &target, &tail).await
            }
        }
        ("websockets" | "auto-response", _) => Err(failure(
            501,
            "not_supported",
            "hibernatable WebSockets of class hosts are not available in opngw dev",
        )),
        _ => Err(failure(404, "unknown_call", "unknown call")),
    }
}

/// The URL the object's `fetch` sees.
fn object_url(binding: &str, rest: &str, query: Option<&str>) -> String {
    let mut url = format!("http://{binding}/{rest}");
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}

/// A call to a class in workerd: to the isolate that defines it, whose entry module calls the
/// object.
async fn isolate(
    ctx: &Context,
    mut request: Request<Incoming>,
    binding: &str,
    namespace: &Namespace,
    id: &str,
    (call, tail): (&str, &str),
) -> Result<Response<Body>, Response<Body>> {
    if call == "rpc" && request.method() != Method::POST {
        return Err(failure(405, "method_not_allowed", "use POST"));
    }
    let upgrade = (call == "fetch" && is_upgrade(request.headers()))
        .then(|| hyper::upgrade::on(&mut request));
    let url = header(request.headers(), URL)
        .unwrap_or_else(|| object_url(binding, tail, request.uri().query()));
    let path = if call == "fetch" {
        format!("/.opngw/v1/objects/{}/{id}/fetch", namespace.class_name)
    } else {
        format!(
            "/.opngw/v1/objects/{}/{id}/rpc/{tail}",
            namespace.class_name
        )
    };
    let (mut parts, body) = request.into_parts();
    let headers = &mut parts.headers;
    for name in [CHAIN, URL, BINDING, AUTHORIZATION_MOVED] {
        headers.remove(name);
    }
    if let Some(authorization) = headers.remove(AUTHORIZATION) {
        headers.insert(AUTHORIZATION_MOVED, authorization);
    }
    headers.insert(AUTHORIZATION, value(&format!("Bearer {}", ctx.token))?);
    headers.insert(BINDING, value(binding)?);
    headers.insert(NAMESPACE, value(&namespace.unique_key)?);
    headers.insert(URL, value(&url)?);
    parts.uri = path
        .parse()
        .map_err(|_| failure(400, "invalid", "invalid path"))?;
    let addr = ctx
        .registry
        .ready(&namespace.component, false, HOST_WAIT)
        .await
        .map_err(|e| failure(502, "unavailable", &e))?;
    let request = Request::from_parts(parts, incoming(body));
    forward(request, addr, upgrade)
        .await
        .map_err(|e| failure(502, "unavailable", &e))
}

/// Waits for the object's turn: one event at a time, except a call from an event the object is
/// already in (re-entry).
async fn turn(
    ctx: &Context,
    target: &Target,
    chain: &str,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    let key = target.key();
    if chain.split(',').any(|c| c.trim() == key) {
        return None;
    }
    let slot = ctx.objects.slot(&key);
    Some(Arc::clone(&slot.gate).lock_owned().await)
}

fn chain_with(chain: &str, target: &Target) -> String {
    if chain.trim().is_empty() {
        target.key()
    } else {
        format!("{chain},{}", target.key())
    }
}

/// Sends one event to the class host; the alarm it reports is scheduled.
async fn deliver(
    ctx: &Arc<Context>,
    target: &Target,
    event: &str,
    mut request: Request<Body>,
    (name, chain): (Option<&str>, &str),
) -> Result<Response<Body>, Response<Body>> {
    let addr = ctx
        .registry
        .ready(&target.component, true, HOST_WAIT)
        .await
        .map_err(|e| failure(502, "unavailable", &e))?;
    *request.uri_mut() = format!("/.opngw/v1/objects/{}/{}/{event}", target.class, target.id)
        .parse()
        .map_err(|_| failure(400, "invalid", "invalid event"))?;
    let headers = request.headers_mut();
    headers.insert(HOST, value(&addr.to_string())?);
    headers.insert(AUTHORIZATION, value(&format!("Bearer {}", ctx.token))?);
    headers.insert(NAMESPACE, value(&target.unique_key)?);
    headers.insert(CHAIN, value(&chain_with(chain, target))?);
    headers.remove(NAME);
    if let Some(name) = name {
        headers.insert(NAME, value(name)?);
    }
    let mut response = forward(request, addr, None)
        .await
        .map_err(|e| failure(502, "unavailable", &e))?;
    if let Some(alarm) = response.headers_mut().remove(ALARM)
        && let Ok(alarm) = alarm.to_str()
    {
        set_alarm(ctx, target, alarm);
    }
    Ok(response)
}

/// `ANY …/{id}/fetch/{rest}`.
async fn fetch(
    ctx: &Arc<Context>,
    request: Request<Incoming>,
    target: &Target,
    rest: &str,
) -> Result<Response<Body>, Response<Body>> {
    if is_upgrade(request.headers()) {
        return Err(failure(
            501,
            "not_supported",
            "WebSockets to objects of class hosts are not available in opngw dev",
        ));
    }
    let chain = header(request.headers(), CHAIN).unwrap_or_default();
    let name = header(request.headers(), NAME);
    let url = header(request.headers(), URL)
        .unwrap_or_else(|| object_url(&target.binding, rest, request.uri().query()));
    let (mut parts, body) = request.into_parts();
    for name in [CHAIN, NAMESPACE, URL, AUTHORIZATION_MOVED, BINDING, ALARM] {
        parts.headers.remove(name);
    }
    if let Some(authorization) = parts.headers.remove(AUTHORIZATION) {
        parts.headers.insert(AUTHORIZATION_MOVED, authorization);
    }
    parts.headers.insert(URL, value(&url)?);
    let request = Request::from_parts(parts, incoming(body));
    let guard = turn(ctx, target, &chain).await;
    let response = deliver(ctx, target, "fetch", request, (name.as_deref(), &chain)).await;
    // The answer is read inside the object's turn, so the next event waits for it.
    let response = match response {
        Ok(response) => {
            let (parts, body) = response.into_parts();
            let bytes = read(body, MAX_RPC)
                .await
                .map_err(|e| failure(502, "unavailable", &e))?;
            Response::from_parts(parts, full(bytes))
        }
        Err(e) => e,
    };
    drop(guard);
    Ok(response)
}

/// `POST …/{id}/rpc/{method}`.
async fn rpc(
    ctx: &Arc<Context>,
    request: Request<Incoming>,
    target: &Target,
    method: &str,
) -> Result<Response<Body>, Response<Body>> {
    let valid = method
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'$')
        && method
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$');
    if !valid {
        return Err(failure(400, "invalid", "not a method name"));
    }
    let chain = header(request.headers(), CHAIN).unwrap_or_default();
    let name = header(request.headers(), NAME);
    let content_type = request.headers().get(CONTENT_TYPE).cloned();
    let body = read(request.into_body(), MAX_RPC)
        .await
        .map_err(|e| failure(400, "invalid", &e))?;
    let mut forwarded = Request::new(full(body));
    *forwarded.method_mut() = Method::POST;
    if let Some(kind) = content_type {
        forwarded.headers_mut().insert(CONTENT_TYPE, kind);
    }
    let guard = turn(ctx, target, &chain).await;
    let response = deliver(
        ctx,
        target,
        &format!("rpc/{method}"),
        forwarded,
        (name.as_deref(), &chain),
    )
    .await?;
    let status = response.status();
    let bytes = read(response.into_body(), MAX_RPC)
        .await
        .map_err(|e| failure(502, "unavailable", &e))?;
    drop(guard);
    let mut answer = Response::new(full(bytes));
    *answer.status_mut() = status;
    answer
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Ok(answer)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// Schedules (or, with `none`, cancels) an object's alarm.
fn set_alarm(ctx: &Arc<Context>, target: &Target, value: &str) {
    let slot = ctx.objects.slot(&target.key());
    let mut alarm = slot
        .alarm
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Ok(at) = value.trim().parse::<i64>() else {
        if let Some((_, task)) = alarm.take() {
            task.abort();
        }
        return;
    };
    if alarm.as_ref().is_some_and(|(time, _)| *time == at) {
        return;
    }
    if let Some((_, task)) = alarm.take() {
        task.abort();
    }
    let (ctx, target) = (Arc::clone(ctx), target.clone());
    let task = tokio::spawn(async move {
        let wait = u64::try_from(at - now_ms()).unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(wait)).await;
        fire(&ctx, &target, at).await;
    });
    *alarm = Some((at, task));
}

/// Runs an alarm as an event of the object's queue, with retries while it throws.
async fn fire(ctx: &Arc<Context>, target: &Target, at: i64) {
    for retry in 0..=ALARM_RETRIES {
        {
            let slot = ctx.objects.slot(&target.key());
            let mut alarm = slot
                .alarm
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if alarm.as_ref().is_some_and(|(time, _)| *time == at) {
                *alarm = None;
            }
        }
        let body = json!({ "retry_count": retry, "is_retry": retry > 0 }).to_string();
        let mut request = Request::new(full(body));
        *request.method_mut() = Method::POST;
        request
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let guard = turn(ctx, target, "").await;
        let outcome = deliver(ctx, target, "alarm", request, (None, "")).await;
        drop(guard);
        match outcome {
            Ok(response) if response.status().is_success() => return,
            Ok(response) => ctx.output.error(
                Some(&target.component),
                &format!(
                    "alarm of {} {} failed with HTTP {}",
                    target.class,
                    target.id,
                    response.status().as_u16()
                ),
            ),
            Err(_) => ctx.output.error(
                Some(&target.component),
                &format!(
                    "alarm of {} {}: the class host did not answer",
                    target.class, target.id
                ),
            ),
        }
        tokio::time::sleep(Duration::from_secs(2u64 << retry.min(10))).await;
    }
}

/// Loads the alarms of a class host that came up (`GET /.opngw/v1/objects/alarms`).
pub(crate) async fn load_alarms(ctx: Arc<Context>, component: String) {
    let Ok(addr) = ctx.registry.ready(&component, true, HOST_WAIT).await else {
        return;
    };
    let mut request = Request::new(empty());
    *request.uri_mut() = http::Uri::from_static("/.opngw/v1/objects/alarms");
    if let Ok(v) = HeaderValue::from_str(&format!("Bearer {}", ctx.token)) {
        request.headers_mut().insert(AUTHORIZATION, v);
    }
    let Ok(response) = forward(request, addr, None).await else {
        return;
    };
    if response.status() != StatusCode::OK {
        return;
    }
    let Ok(bytes) = read(response.into_body(), MAX_RPC).await else {
        return;
    };
    let list: Value = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
    for alarm in list["alarms"].as_array().into_iter().flatten() {
        let (Some(key), Some(id), Some(time)) = (
            alarm["namespace"].as_str(),
            alarm["id"].as_str(),
            alarm["time"].as_i64(),
        ) else {
            continue;
        };
        let Some((binding, namespace)) = ctx
            .namespaces
            .iter()
            .find(|(_, n)| n.unique_key == key && n.component == component)
        else {
            continue;
        };
        let target = Target {
            binding: binding.clone(),
            class: namespace.class_name.clone(),
            unique_key: namespace.unique_key.clone(),
            component: component.clone(),
            id: id.to_owned(),
        };
        set_alarm(&ctx, &target, &time.to_string());
    }
}
