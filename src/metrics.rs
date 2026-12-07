//! `opngw app metrics`: requests, status classes and latency of an environment's routed
//! components as the gateways count them (opngw ADR-0158).

use std::fmt::Write as _;
use std::io::Write;

use http::Method;
use serde::Deserialize;

use crate::{Client, Error, write};

/// What to show.
#[derive(Debug, Default)]
pub(crate) struct Range<'a> {
    pub since: Option<&'a str>,
    pub from: Option<&'a str>,
    pub to: Option<&'a str>,
    pub step: Option<&'a str>,
    pub component: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct View {
    environment: String,
    requests: Requests,
}

#[derive(Debug, Deserialize)]
struct Requests {
    from: String,
    to: String,
    step: i64,
    total: Stats,
    components: Vec<ComponentStats>,
    points: Vec<Point>,
}

#[derive(Debug, Deserialize)]
struct Stats {
    requests: u64,
    status_2xx: u64,
    status_3xx: u64,
    status_4xx: u64,
    status_5xx: u64,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    p99_ms: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ComponentStats {
    component: String,
    #[serde(flatten)]
    stats: Stats,
}

#[derive(Debug, Deserialize)]
struct Point {
    at: String,
    #[serde(flatten)]
    stats: Stats,
}

/// Seconds of `30s`, `5m`, `1h`, `1d` or plain seconds.
fn seconds(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, unit) = match text.chars().last()? {
        's' => (&text[..text.len() - 1], 1),
        'm' => (&text[..text.len() - 1], 60),
        'h' => (&text[..text.len() - 1], 3_600),
        'd' => (&text[..text.len() - 1], 86_400),
        _ => (text, 1),
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}

/// The query string of the metrics call; `--since` becomes `from` in Unix seconds.
fn query(environment: &str, range: &Range<'_>, now: u64) -> Result<String, Error> {
    let mut query = format!("environment={}", encode(environment));
    let from = match (range.since, range.from) {
        (Some(_), Some(_)) => {
            return Err(Error::Usage("--since and --from exclude each other".into()));
        }
        (Some(since), None) => Some(
            seconds(since)
                .map(|s| now.saturating_sub(s).to_string())
                .ok_or_else(|| Error::Usage(format!("--since {since:?}: e.g. 30m, 6h or 7d")))?,
        ),
        (None, from) => from.map(ToOwned::to_owned),
    };
    for (name, value) in [
        ("from", from.as_deref()),
        ("to", range.to),
        ("step", range.step),
        ("component", range.component),
    ] {
        if let Some(value) = value {
            let _ = write!(query, "&{name}={}", encode(value));
        }
    }
    Ok(query)
}

/// Percent-encodes what a query value must not carry as is (`+` of a time zone, `&`, …).
fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn ms(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |v| format!("{v:.1}"))
}

fn step_text(step: i64) -> String {
    match step {
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3_600 == 0 => format!("{}h", s / 3_600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// Columns padded to the widest cell; the last column is not padded.
fn columns(rows: &[Vec<String>]) -> String {
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..count)
        .map(|i| {
            rows.iter()
                .filter_map(|r| r.get(i))
                .map(String::len)
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut text = String::new();
    for row in rows {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            if i + 1 == row.len() {
                line.push_str(cell);
            } else {
                let _ = write!(line, "{cell:<width$}  ", width = widths[i]);
            }
        }
        text.push_str(line.trim_end());
        text.push('\n');
    }
    text
}

fn summary(name: &str, s: &Stats) -> Vec<String> {
    vec![
        name.to_owned(),
        s.requests.to_string(),
        s.status_2xx.to_string(),
        s.status_3xx.to_string(),
        s.status_4xx.to_string(),
        s.status_5xx.to_string(),
        ms(s.p50_ms),
        ms(s.p95_ms),
        ms(s.p99_ms),
    ]
}

/// The metrics as text: one line per component and the total, then the steps with requests.
fn text(application: &str, view: &View) -> String {
    let r = &view.requests;
    let mut text = format!(
        "{application} ({}), {} to {}, step {}\n\n",
        view.environment,
        r.from,
        r.to,
        step_text(r.step)
    );
    if r.components.is_empty() {
        text.push_str("No routed components.\n");
        return text;
    }
    let header = [
        "COMPONENT",
        "REQUESTS",
        "2XX",
        "3XX",
        "4XX",
        "5XX",
        "P50 MS",
        "P95 MS",
        "P99 MS",
    ];
    let mut rows = vec![header.map(ToOwned::to_owned).to_vec()];
    rows.extend(r.components.iter().map(|c| summary(&c.component, &c.stats)));
    if r.components.len() > 1 {
        rows.push(summary("total", &r.total));
    }
    text.push_str(&columns(&rows));
    let busy: Vec<&Point> = r.points.iter().filter(|p| p.stats.requests > 0).collect();
    if busy.is_empty() {
        text.push_str("\nNo requests in this range.\n");
        return text;
    }
    let mut rows = vec![
        [
            "TIME", "REQUESTS", "4XX", "5XX", "P50 MS", "P95 MS", "P99 MS",
        ]
        .map(ToOwned::to_owned)
        .to_vec(),
    ];
    rows.extend(busy.iter().map(|p| {
        vec![
            p.at.clone(),
            p.stats.requests.to_string(),
            p.stats.status_4xx.to_string(),
            p.stats.status_5xx.to_string(),
            ms(p.stats.p50_ms),
            ms(p.stats.p95_ms),
            ms(p.stats.p99_ms),
        ]
    }));
    text.push('\n');
    text.push_str(&columns(&rows));
    text
}

/// Prints the request metrics of `environment` of `application`.
pub(crate) async fn metrics(
    client: &Client,
    tenant: &str,
    (application, environment): (&str, &str),
    range: &Range<'_>,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let query = query(environment, range, now)?;
    let id = crate::app::find(client, tenant, application)
        .await?
        .ok_or_else(|| Error::Usage(format!("no application {application:?}")))?;
    let path = format!("/tenants/{tenant}/applications/{id}/metrics?{query}");
    if json {
        let view: serde_json::Value = client.call(Method::GET, &path, None::<&()>).await?;
        return write(out, &format!("{:#}\n", view["requests"]));
    }
    let view: View = client.call(Method::GET, &path, None::<&()>).await?;
    write(out, &text(application, &view))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_become_the_query() {
        let range = Range {
            since: Some("6h"),
            step: Some("5m"),
            component: Some("api"),
            ..Range::default()
        };
        assert_eq!(
            query("production", &range, 100_000).unwrap(),
            "environment=production&from=78400&step=5m&component=api"
        );
        let range = Range {
            from: Some("2026-12-06T10:00:00+01:00"),
            ..Range::default()
        };
        assert_eq!(
            query("pr-12", &range, 0).unwrap(),
            "environment=pr-12&from=2026-12-06T10:00:00%2B01:00"
        );
        let both = Range {
            since: Some("1h"),
            from: Some("0"),
            ..Range::default()
        };
        assert!(matches!(query("p", &both, 0), Err(Error::Usage(_))));
        let wrong = Range {
            since: Some("soon"),
            ..Range::default()
        };
        assert!(matches!(query("p", &wrong, 0), Err(Error::Usage(_))));
    }

    #[test]
    fn steps_read_back() {
        assert_eq!(step_text(60), "1m");
        assert_eq!(step_text(3_600), "1h");
        assert_eq!(step_text(172_800), "2d");
        assert_eq!(step_text(90), "90s");
    }
}
