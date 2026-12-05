//! What `opngw dev` prints (opngw ADR-0124 §1): lines prefixed with the component, or one JSON
//! object per line with `--json`.

use std::io::Write as _;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// Prints events to standard output; cheap to clone.
#[derive(Debug, Clone)]
pub(crate) struct Output {
    json: bool,
    lock: Arc<Mutex<()>>,
}

impl Output {
    pub(crate) fn new(json: bool) -> Self {
        Self {
            json,
            lock: Arc::new(Mutex::new(())),
        }
    }

    fn write(&self, text: &str) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{text}");
        let _ = stdout.flush();
    }

    /// One event: `fields` is an object; `text` is the human line.
    pub(crate) fn event(&self, event: &str, fields: Value, text: &str) {
        if self.json {
            let mut object = json!({ "event": event });
            if let (Some(out), Value::Object(fields)) = (object.as_object_mut(), fields) {
                out.extend(fields);
            }
            self.write(&object.to_string());
        } else if !text.is_empty() {
            self.write(text);
        }
    }

    /// A line a component printed (`stream`: `stdout` or `stderr`).
    pub(crate) fn log(&self, component: &str, stream: &str, line: &str) {
        self.event(
            "log",
            json!({ "component": component, "stream": stream, "message": line }),
            &format!("[{component}] {line}"),
        );
    }

    /// A message of `opngw dev` itself about a component (or none).
    pub(crate) fn info(&self, component: Option<&str>, message: &str) {
        let text = component.map_or_else(
            || format!("opngw dev: {message}"),
            |c| format!("[{c}] {message}"),
        );
        self.event(
            "info",
            json!({ "component": component, "message": message }),
            &text,
        );
    }

    /// A problem that does not stop `opngw dev`.
    pub(crate) fn error(&self, component: Option<&str>, message: &str) {
        let text = component.map_or_else(
            || format!("opngw dev: error: {message}"),
            |c| format!("[{c}] error: {message}"),
        );
        self.event(
            "error",
            json!({ "component": component, "message": message }),
            &text,
        );
    }
}
