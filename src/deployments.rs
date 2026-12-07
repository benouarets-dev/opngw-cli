//! `opngw deployments`: one deployment of the linked application with its builds, containers and
//! DNS status, and the explicit DNS sync of a live deployment (opngw ADR-0168 §3).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;

use clap::Subcommand;
use http::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::project::Target;
use crate::{Error, write};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// One deployment: status, images, builds, containers and the DNS status of its hosts.
    Show {
        /// Deployment id.
        id: String,
        /// Application name or id instead of the link.
        #[arg(long)]
        app: Option<String>,
        /// The API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Publish a live deployment's hosts in DNS again through its environment's DNS binding
    /// and print the DNS status; provider failures of the automatic sync are retried this way.
    #[command(name = "dns-sync")]
    DnsSync {
        /// Deployment id.
        id: String,
        /// Application name or id instead of the link.
        #[arg(long)]
        app: Option<String>,
        /// The API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
}

impl Command {
    /// `--app`, if given.
    pub(crate) fn app(&self) -> Option<&str> {
        match self {
            Self::Show { app, .. } | Self::DnsSync { app, .. } => app.as_deref(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct Deployment {
    pub id: String,
    pub environment: String,
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub builds: Vec<Build>,
    #[serde(default)]
    pub containers: Vec<Container>,
    #[serde(default)]
    pub dns: Option<Dns>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Build {
    pub component: String,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Container {
    pub component: String,
    pub replica: u32,
    pub state: String,
}

/// The DNS status of a deployment.
#[derive(Debug, Deserialize)]
pub(crate) struct Dns {
    /// `synced`, `pending`, `conflict` or `error`.
    pub state: String,
    #[serde(default)]
    pub records: Vec<DnsRecord>,
    #[serde(default)]
    pub synced_at: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct DnsRecord {
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
    pub action: String,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Runs a `deployments` command on `target`.
pub(crate) async fn run(
    target: &Target,
    command: Command,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        Command::Show { id, json, .. } => {
            let path = format!("{}/deployments/{id}", target.base());
            if json {
                let view: Value = target.client.call(Method::GET, &path, None::<&()>).await?;
                return write(out, &format!("{view:#}\n"));
            }
            let deployment: Deployment =
                target.client.call(Method::GET, &path, None::<&()>).await?;
            write(out, &show(&target.app.name, &deployment))
        }
        Command::DnsSync { id, json, .. } => {
            let path = format!("{}/deployments/{id}/dns-sync", target.base());
            if json {
                let view: Value = target.client.call(Method::POST, &path, None::<&()>).await?;
                return write(out, &format!("{view:#}\n"));
            }
            let dns: Dns = target.client.call(Method::POST, &path, None::<&()>).await?;
            write(out, &dns_text(&dns))?;
            match dns.state.as_str() {
                "synced" => Ok(()),
                state => Err(Error::Invalid(format!(
                    "DNS {state}: see the records above"
                ))),
            }
        }
    }
}

/// A deployment as text.
pub(crate) fn show(application: &str, d: &Deployment) -> String {
    let mut text = format!(
        "Deployment {} of {application} ({}): {}\n",
        d.id, d.environment, d.status
    );
    if let Some(message) = d.message.as_deref().filter(|m| !m.is_empty()) {
        let _ = writeln!(text, "  {message}");
    }
    if !d.created_at.is_empty() {
        let _ = writeln!(text, "Created {}", d.created_at);
    }
    if !d.images.is_empty() {
        text.push_str("Images:\n");
        for (component, image) in &d.images {
            let _ = writeln!(text, "  {component}  {image}");
        }
    }
    if !d.builds.is_empty() {
        text.push_str("Builds:\n");
        for b in &d.builds {
            let _ = writeln!(text, "  {}  {}", b.component, b.status);
        }
    }
    if !d.containers.is_empty() {
        text.push_str("Containers:\n");
        for c in &d.containers {
            let _ = writeln!(text, "  {}#{}  {}", c.component, c.replica, c.state);
        }
    }
    match &d.dns {
        Some(dns) => text.push_str(&dns_text(dns)),
        None => text.push_str("DNS: no binding\n"),
    }
    text
}

/// The DNS status with one line per record.
pub(crate) fn dns_text(dns: &Dns) -> String {
    let mut text = format!("DNS: {}", dns.state);
    if !dns.synced_at.is_empty() {
        let _ = write!(text, " ({})", dns.synced_at);
    }
    text.push('\n');
    let rows: Vec<[&str; 4]> = dns
        .records
        .iter()
        .map(|r| {
            [
                if r.name.is_empty() {
                    "-"
                } else {
                    r.name.as_str()
                },
                if r.kind.is_empty() {
                    "-"
                } else {
                    r.kind.as_str()
                },
                r.action.as_str(),
                r.detail.as_deref().unwrap_or_default(),
            ]
        })
        .collect();
    let width = |i: usize| rows.iter().map(|r| r[i].len()).max().unwrap_or(0);
    let (name, kind, action) = (width(0), width(1), width(2));
    for r in rows {
        let line = format!(
            "  {:<name$}  {:<kind$}  {:<action$}  {}",
            r[0], r[1], r[2], r[3]
        );
        let _ = writeln!(text, "{}", line.trim_end());
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deployment_shows_its_dns_status() {
        let d: Deployment = serde_json::from_value(serde_json::json!({
            "id": "d1",
            "environment": "production",
            "status": "succeeded",
            "message": null,
            "images": { "web": "registry/shop/web@sha256:00" },
            "created_at": "2026-12-07T10:00:00Z",
            "builds": [{ "component": "web", "status": "succeeded" }],
            "containers": [{ "component": "web", "replica": 0, "state": "healthy" }],
            "dns": {
                "state": "conflict",
                "synced_at": "2026-12-07T10:01:00Z",
                "records": [
                    { "name": "shop.example.com", "type": "CNAME", "action": "unchanged" },
                    { "name": "taken.example.com", "type": "CNAME", "action": "conflict",
                      "detail": "a record opngw does not own is in the way; it is never changed" }
                ]
            }
        }))
        .unwrap();
        let text = show("shop", &d);
        assert!(text.starts_with("Deployment d1 of shop (production): succeeded\n"));
        assert!(text.contains("  web  registry/shop/web@sha256:00\n"));
        assert!(text.contains("  web#0  healthy\n"));
        assert!(text.contains("DNS: conflict (2026-12-07T10:01:00Z)\n"));
        assert!(
            text.contains("  shop.example.com   CNAME  unchanged\n"),
            "{text}"
        );
        assert!(text.contains(
            "  taken.example.com  CNAME  conflict   a record opngw does not own is in the way"
        ));

        let plain: Deployment = serde_json::from_value(serde_json::json!({
            "id": "d2", "environment": "staging", "status": "failed", "message": "boom"
        }))
        .unwrap();
        let text = show("shop", &plain);
        assert!(text.contains("  boom\n"));
        assert!(text.ends_with("DNS: no binding\n"));
    }
}
