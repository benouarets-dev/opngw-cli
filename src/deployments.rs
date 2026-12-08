//! `opngw deployments`: the deployments of the linked application with their commits, one with its
//! builds, containers and DNS status, a redeployment (rollback) of an earlier one, and the explicit
//! DNS sync of a live deployment (opngw ADR-0168 §3, ADR-0054 addendum 2026-12-08).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;

use clap::Subcommand;
use http::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::project::{Prompt, Target};
use crate::{Error, write};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// The deployments of the application, newest first: environment, status, commit and when.
    #[command(alias = "ls")]
    List {
        /// Application name or id instead of the link.
        #[arg(long)]
        app: Option<String>,
        /// Page to show, from 1.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        page: u32,
        /// Deployments per page (1–200).
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=200))]
        per_page: u32,
        /// The API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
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
    /// Deploy an earlier deployment again. Without `--current` it is a rollback to exactly what
    /// it deployed: its images, `opngw.yaml`, OpenAPI documents and commit. Databases, data,
    /// secrets and variables stay as they are. Asks first unless `--yes`.
    Redeploy {
        /// Deployment id.
        id: String,
        /// Keep the earlier images but use the current `opngw.yaml` (read again from the
        /// connected repository).
        #[arg(long)]
        current: bool,
        /// Do not ask (needed without a terminal).
        #[arg(short, long)]
        yes: bool,
        /// Application name or id instead of the link.
        #[arg(long)]
        app: Option<String>,
        /// The new deployment as JSON.
        #[arg(long)]
        json: bool,
    },
}

impl Command {
    /// `--app`, if given.
    pub(crate) fn app(&self) -> Option<&str> {
        match self {
            Self::List { app, .. }
            | Self::Show { app, .. }
            | Self::DnsSync { app, .. }
            | Self::Redeploy { app, .. } => app.as_deref(),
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
    /// The repository commit (full SHA) it deployed; `None` without a connected repository.
    #[serde(default)]
    pub commit_sha: Option<String>,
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

/// A page of deployments.
#[derive(Debug, Deserialize)]
struct Page {
    deployments: Vec<Deployment>,
    total: u64,
}

/// The first seven characters of a commit, `-` without one.
pub(crate) fn short_commit(sha: Option<&str>) -> &str {
    sha.map_or("-", |s| s.get(..7).unwrap_or(s))
}

/// Runs a `deployments` command on `target`.
pub(crate) async fn run(
    target: &Target,
    command: Command,
    prompt: &mut Prompt<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        Command::List {
            page,
            per_page,
            json,
            ..
        } => {
            let offset = u64::from(page - 1) * u64::from(per_page);
            let path = format!(
                "{}/deployments?offset={offset}&limit={per_page}",
                target.base()
            );
            if json {
                let view: Value = target.client.call(Method::GET, &path, None::<&()>).await?;
                return write(out, &format!("{view:#}\n"));
            }
            let list: Page = target.client.call(Method::GET, &path, None::<&()>).await?;
            write(out, &list_text(&list, page, per_page))
        }
        Command::Redeploy {
            id,
            current,
            yes,
            json,
            ..
        } => {
            let base = format!("{}/deployments/{id}", target.base());
            let earlier: Deployment = target.client.call(Method::GET, &base, None::<&()>).await?;
            let question = redeploy_question(&target.app.name, &earlier, current);
            if !yes {
                if !prompt.interactive() {
                    return Err(Error::Usage(format!(
                        "{question}\npass --yes to redeploy without asking"
                    )));
                }
                if !prompt.confirm(&question, false, out)? {
                    return write(out, "Nothing deployed.\n");
                }
            }
            let body = current.then(|| serde_json::json!({ "source": "current" }));
            let path = format!("{base}/redeploy");
            if json {
                let view: Value = target
                    .client
                    .call(Method::POST, &path, body.as_ref())
                    .await?;
                return write(out, &format!("{view:#}\n"));
            }
            let started: Deployment = target
                .client
                .call(Method::POST, &path, body.as_ref())
                .await?;
            write(
                out,
                &format!(
                    "Deployment {} of {} ({}) started from {} (commit {}).\n",
                    started.id,
                    target.app.name,
                    started.environment,
                    earlier.id,
                    short_commit(started.commit_sha.as_deref()),
                ),
            )
        }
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
    if let Some(sha) = d.commit_sha.as_deref() {
        let _ = writeln!(text, "Commit {sha}");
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

/// What a redeployment resets, as the question before it.
fn redeploy_question(application: &str, d: &Deployment, current: bool) -> String {
    let commit = short_commit(d.commit_sha.as_deref());
    if current {
        format!(
            "Redeploy {application} ({}) with the images of deployment {} and the current \
             opngw.yaml? Databases, data, secrets and variables stay.",
            d.environment, d.id
        )
    } else {
        format!(
            "Roll {application} ({}) back to deployment {} at commit {commit}: its code and \
             configuration (images, opngw.yaml, OpenAPI documents)? Databases, data, secrets and \
             variables stay.",
            d.environment, d.id
        )
    }
}

/// A page of deployments as a table.
fn list_text(list: &Page, page: u32, per_page: u32) -> String {
    if list.deployments.is_empty() {
        return if page == 1 {
            "No deployments yet.\n".to_owned()
        } else {
            format!("No deployments on page {page}.\n")
        };
    }
    let rows: Vec<[&str; 5]> = list
        .deployments
        .iter()
        .map(|d| {
            [
                d.id.as_str(),
                d.environment.as_str(),
                d.status.as_str(),
                short_commit(d.commit_sha.as_deref()),
                d.created_at.as_str(),
            ]
        })
        .collect();
    let header = ["ID", "ENVIRONMENT", "STATUS", "COMMIT", "CREATED"];
    let width = |i: usize| {
        rows.iter()
            .map(|r| r[i].len())
            .chain([header[i].len()])
            .max()
            .unwrap_or(0)
    };
    let (id, env, status, commit) = (width(0), width(1), width(2), width(3));
    let mut text = String::new();
    for r in std::iter::once(&header).chain(rows.iter()) {
        let _ = writeln!(
            text,
            "{:<id$}  {:<env$}  {:<status$}  {:<commit$}  {}",
            r[0], r[1], r[2], r[3], r[4]
        );
    }
    let pages = list.total.div_ceil(u64::from(per_page)).max(1);
    let _ = write!(text, "Page {page} of {pages} ({} deployments)", list.total);
    if u64::from(page) < pages {
        let _ = write!(text, "; --page {} for more", page + 1);
    }
    text.push('\n');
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

    fn deployment(id: &str, commit: Option<&str>) -> Deployment {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "environment": "production",
            "status": "succeeded",
            "images": {},
            "commit_sha": commit,
            "created_at": "2026-12-08T10:00:00Z",
        }))
        .unwrap()
    }

    #[test]
    fn the_list_shows_short_commits_and_pages() {
        let page = Page {
            deployments: vec![
                deployment("d2", Some("0123456789abcdef0123456789abcdef01234567")),
                deployment("d1", None),
            ],
            total: 3,
        };
        let text = list_text(&page, 1, 2);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].starts_with("ID  ENVIRONMENT  STATUS     COMMIT   CREATED"),
            "{text}"
        );
        assert!(lines[1].contains("  0123456  "), "{text}");
        assert!(lines[2].contains("  -        "), "{text}");
        assert_eq!(lines[3], "Page 1 of 2 (3 deployments); --page 2 for more");
        let last = list_text(&page, 2, 2);
        assert!(last.ends_with("Page 2 of 2 (3 deployments)\n"), "{last}");
        let empty = Page {
            deployments: vec![],
            total: 0,
        };
        assert_eq!(list_text(&empty, 1, 20), "No deployments yet.\n");
    }

    #[test]
    fn a_rollback_says_what_it_resets() {
        let d = deployment("d1", Some("abcdef0123456789abcdef0123456789abcdef01"));
        let rollback = redeploy_question("shop", &d, false);
        assert!(
            rollback.contains("back to deployment d1 at commit abcdef0"),
            "{rollback}"
        );
        assert!(
            rollback.contains("Databases, data, secrets and variables stay"),
            "{rollback}"
        );
        let current = redeploy_question("shop", &d, true);
        assert!(current.contains("the current opngw.yaml"), "{current}");
        assert_eq!(short_commit(None), "-");
        assert_eq!(short_commit(Some("abc")), "abc");
    }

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
