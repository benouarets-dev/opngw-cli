//! Where each component of `opngw dev` answers and in which state it is; the gateway, the
//! bindings endpoint and the invocations wait here for a component that starts.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::watch;

/// A component's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    Starting,
    Ready,
    Failed(String),
    Skipped(String),
}

/// One component.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    /// `isolate`, `process` or `static`.
    pub runtime: &'static str,
    /// Where it answers.
    pub addr: Option<SocketAddr>,
    /// Its class host (opngw ADR-0121).
    pub class_host: Option<SocketAddr>,
    pub state: State,
    pub class_host_state: State,
}

/// The components by name.
#[derive(Debug)]
pub(crate) struct Registry {
    entries: Mutex<BTreeMap<String, Entry>>,
    changed: watch::Sender<u64>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            changed: watch::channel(0).0,
        }
    }
}

impl Registry {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn insert(&self, name: &str, entry: Entry) {
        self.lock().insert(name.to_owned(), entry);
        self.changed.send_modify(|n| *n += 1);
    }

    /// Changes a component's state (`class_host`: its class host's).
    pub(crate) fn set(&self, name: &str, class_host: bool, state: State) {
        if let Some(entry) = self.lock().get_mut(name) {
            if class_host {
                entry.class_host_state = state;
            } else {
                entry.state = state;
            }
        }
        self.changed.send_modify(|n| *n += 1);
    }

    pub(crate) fn get(&self, name: &str) -> Option<Entry> {
        self.lock().get(name).cloned()
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    /// The address of a component (or its class host) once it is ready, waiting at most
    /// `patience` while it starts.
    pub(crate) async fn ready(
        &self,
        name: &str,
        class_host: bool,
        patience: Duration,
    ) -> Result<SocketAddr, String> {
        let mut changes = self.changed.subscribe();
        let deadline = tokio::time::Instant::now() + patience;
        loop {
            let Some(entry) = self.get(name) else {
                return Err(format!("no component {name}"));
            };
            let (state, addr) = if class_host {
                (entry.class_host_state, entry.class_host)
            } else {
                (entry.state, entry.addr)
            };
            match (state, addr) {
                (State::Ready, Some(addr)) => return Ok(addr),
                (State::Failed(e) | State::Skipped(e), _) => {
                    return Err(format!("{name}: {e}"));
                }
                _ => {}
            }
            if tokio::time::timeout_at(deadline, changes.changed())
                .await
                .is_err()
            {
                return Err(format!("{name} did not become ready in time"));
            }
        }
    }

    /// The components as JSON (`GET /__opngw`, the `ready` event).
    pub(crate) fn snapshot(&self) -> Value {
        let state = |s: &State| match s {
            State::Starting => json!({ "state": "starting" }),
            State::Ready => json!({ "state": "ready" }),
            State::Failed(e) => json!({ "state": "failed", "error": e }),
            State::Skipped(e) => json!({ "state": "skipped", "reason": e }),
        };
        let map: serde_json::Map<String, Value> = self
            .lock()
            .iter()
            .map(|(name, e)| {
                let mut value = state(&e.state);
                value["runtime"] = json!(e.runtime);
                value["address"] = json!(e.addr.map(|a| format!("http://{a}")));
                if let Some(host) = e.class_host {
                    let mut class_host = state(&e.class_host_state);
                    class_host["address"] = json!(format!("http://{host}"));
                    value["class_host"] = class_host;
                }
                (name.clone(), value)
            })
            .collect();
        Value::Object(map)
    }
}
