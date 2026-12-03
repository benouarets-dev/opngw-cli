//! `opngw environments`: the linked application's environments and pull request previews with
//! their branch, addresses and newest deployment (opngw ADR-0100).

use std::fmt::Write as _;
use std::io::Write;

use http::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::project::Target;
use crate::{Error, write};

#[derive(Debug, Deserialize)]
pub(crate) struct Environment {
    pub name: String,
    pub kind: String,
    pub branch: Option<String>,
    pub pull_request: Option<PullRequest>,
    #[serde(default)]
    pub urls: Vec<String>,
    pub deployment: Option<Deployment>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PullRequest {
    pub number: u64,
    pub title: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Deployment {
    pub status: String,
    pub created_at: String,
}

/// Lists the environments; `json` prints the answer of the API as it is.
pub(crate) async fn list(target: &Target, json: bool, out: &mut dyn Write) -> Result<(), Error> {
    let path = format!("{}/environments", target.base());
    if json {
        let view: Value = target.client.call(Method::GET, &path, None::<&()>).await?;
        return write(out, &format!("{view:#}\n"));
    }
    let environments: Vec<Environment> =
        target.client.call(Method::GET, &path, None::<&()>).await?;
    write(out, &table(&target.app.name, &environments))
}

/// The environments as a table.
pub(crate) fn table(application: &str, environments: &[Environment]) -> String {
    let rows: Vec<[String; 5]> = environments
        .iter()
        .map(|e| {
            let source = match (&e.pull_request, &e.branch) {
                (Some(pr), _) => format!("#{} {}", pr.number, pr.title),
                (None, Some(branch)) => branch.clone(),
                (None, None) if e.kind == "previews" => "pull requests".to_owned(),
                (None, None) => "-".to_owned(),
            };
            let deployment = e.deployment.as_ref().map_or_else(
                || "not deployed".to_owned(),
                |d| format!("{} ({})", d.status, d.created_at),
            );
            [
                e.name.clone(),
                e.kind.clone(),
                source,
                deployment,
                e.urls.first().cloned().unwrap_or_default(),
            ]
        })
        .collect();
    let mut text = format!("{application}\n");
    if rows.is_empty() {
        text.push_str("No environments.\n");
        return text;
    }
    let headers = ["NAME", "KIND", "BRANCH", "DEPLOYMENT", "URL"];
    let widths: Vec<usize> = (0..4)
        .map(|i| {
            rows.iter()
                .map(|r| r[i].len())
                .chain([headers[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: [&str; 5]| {
        let mut l = String::new();
        for (i, cell) in cells.iter().enumerate().take(4) {
            let _ = write!(l, "{cell:<w$}  ", w = widths[i]);
        }
        l.push_str(cells[4]);
        l.trim_end().to_owned()
    };
    let _ = writeln!(text, "{}", line(headers));
    for r in &rows {
        let _ = writeln!(text, "{}", line([&r[0], &r[1], &r[2], &r[3], &r[4]]));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn environments_become_a_table() {
        let environments: Vec<Environment> = serde_json::from_value(serde_json::json!([
            { "name": "production", "kind": "production", "branch": "main", "pull_request": null,
              "urls": ["https://shop.example.com"],
              "deployment": { "status": "succeeded", "created_at": "2026-12-04T10:00:00Z" } },
            { "name": "preview", "kind": "previews", "branch": null, "pull_request": null,
              "urls": [], "deployment": null },
            { "name": "preview-pr-7", "kind": "preview", "branch": "checkout",
              "pull_request": { "number": 7, "title": "New checkout" },
              "urls": ["https://pr-7-shop.example.com"],
              "deployment": { "status": "rolling_out", "created_at": "2026-12-04T11:00:00Z" } }
        ]))
        .unwrap();
        let text = table("shop", &environments);
        assert!(text.starts_with("shop\nNAME"));
        assert!(text.contains("preview-pr-7  preview"));
        assert!(text.contains("#7 New checkout"));
        assert!(text.contains("https://pr-7-shop.example.com"));
        assert!(text.contains("pull requests"));
        assert!(text.contains("not deployed"));
    }
}
