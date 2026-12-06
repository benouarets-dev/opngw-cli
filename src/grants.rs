//! `opngw grants` and the approval wait of `opngw deploy` (opngw ADR-0138): an application's
//! management access needs a person of the tenant to approve it. A deployment that asks for it
//! answers `422 approval_required` with a code and a link; once approved, the control plane
//! starts the deployment itself and records it on the grant.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;
use std::time::Duration;

use clap::Subcommand;
use http::Method;
use serde::Deserialize;
use serde_json::Value;

use crate::client::Approval;
use crate::project::Prompt;
use crate::{Client, Error, login, write};

/// How often a waiting deployment asks its grants whether they were decided.
const POLL: Duration = crate::deploy::POLL;
/// Longest a deployment waits for approval.
const WAIT: Duration = Duration::from_mins(30);
/// Polls an approved grant may take to record the deployment it started.
const SETTLE: u32 = 15;

/// `opngw grants …`.
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Management access of the tenant's applications (opngw ADR-0138); the pending requests
    /// unless `--all`.
    #[command(visible_alias = "list")]
    Ls {
        /// Every grant: approved and denied ones too.
        #[arg(long)]
        all: bool,
        /// Only this application (name or id).
        #[arg(long)]
        app: Option<String>,
        /// Print the API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Approve a pending request (by its code `ABCD-EFGH` or the grant's id); the deployment
    /// that waits on it starts. Needs a person's login (`opngw login`), not a token.
    Approve {
        /// Code `ABCD-EFGH` or grant id.
        grant: String,
    },
    /// Deny a pending request (by its code or the grant's id); an earlier approval stays.
    Deny {
        /// Code `ABCD-EFGH` or grant id.
        grant: String,
    },
    /// Issue a new token and redeploy the environment with it; the old one works 10 more
    /// minutes.
    Rotate {
        /// Grant id.
        id: String,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
    /// Revoke a grant: its token stops working and the next deployment asks again.
    #[command(visible_alias = "rm")]
    Revoke {
        /// Grant id.
        id: String,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
}

/// A grant (`GrantView`).
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Grant {
    pub id: String,
    pub tenant_id: String,
    #[serde(default)]
    pub application: Option<String>,
    pub environment: String,
    pub resource: String,
    pub status: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub realm_name: Option<String>,
    #[serde(default)]
    pub approved_at: Option<String>,
    #[serde(default)]
    pub request: Option<GrantRequest>,
    #[serde(default)]
    pub denied_at: Option<String>,
    #[serde(default)]
    pub resumed_deployment: Option<String>,
    #[serde(default)]
    pub resume_error: Option<String>,
}

/// The pending request of a grant.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct GrantRequest {
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub realm_name: Option<String>,
    pub code: String,
    #[serde(default)]
    pub waiting_deployment: bool,
}

#[derive(Debug, Deserialize)]
struct Page {
    grants: Vec<Grant>,
    total: u64,
}

#[derive(Debug, Deserialize)]
struct Rotated {
    grant: Grant,
    deployment: Option<String>,
    deployment_error: Option<String>,
}

impl Grant {
    /// `resources.mgmt of crm (production)`.
    fn title(&self) -> String {
        format!(
            "resources.{} of {} ({})",
            self.resource,
            self.application
                .as_deref()
                .unwrap_or("a removed application"),
            self.environment
        )
    }

    fn pending(&self) -> bool {
        self.status == "pending"
    }

    /// `/tenants/{tenant}/grants/{id}`.
    fn path(&self) -> String {
        format!("/tenants/{}/grants/{}", self.tenant_id, self.id)
    }
}

/// `people:manage, people:read in user directory Crm`.
fn asks(scopes: &[String], directory: Option<&str>) -> String {
    let scopes = if scopes.is_empty() {
        "nothing".to_owned()
    } else {
        scopes.join(", ")
    };
    match directory {
        Some(d) => format!("{scopes} in user directory {d}"),
        None => scopes,
    }
}

/// Runs `opngw grants …`.
pub(crate) async fn run(
    command: Command,
    options: &login::Options,
    dir: &std::path::Path,
    prompt: &mut Prompt<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let connection = login::connect(options, dir).await?;
    let (client, tenant) = (&connection.client, connection.tenant.as_str());
    match command {
        Command::Ls { all, app, json } => {
            list(client, tenant, (all, app.as_deref(), json), out).await
        }
        Command::Approve { grant } => {
            let grant = find(client, tenant, &grant).await?;
            approve(client, &grant, out).await
        }
        Command::Deny { grant } => {
            let grant = find(client, tenant, &grant).await?;
            deny(client, &grant, out).await
        }
        Command::Rotate { id, yes } => {
            let grant = by_id(client, tenant, &id).await?;
            if !confirm(
                prompt,
                yes,
                &format!(
                    "Rotate the token of {} and redeploy the environment?",
                    grant.title()
                ),
                out,
            )? {
                return write(out, "Nothing rotated.\n");
            }
            rotate(client, &grant, out).await
        }
        Command::Revoke { id, yes } => {
            let grant = by_id(client, tenant, &id).await?;
            if !confirm(
                prompt,
                yes,
                &format!(
                    "Revoke the management access {}? Its token stops working.",
                    grant.title()
                ),
                out,
            )? {
                return write(out, "Nothing revoked.\n");
            }
            let _: Value = client
                .call(Method::DELETE, &grant.path(), None::<&()>)
                .await?;
            write(
                out,
                &format!(
                    "Revoked {}; its next deployment asks for approval again.\n",
                    grant.title()
                ),
            )
        }
    }
}

/// `--yes`, else a question on the terminal.
fn confirm(
    prompt: &mut Prompt<'_>,
    yes: bool,
    question: &str,
    out: &mut dyn Write,
) -> Result<bool, Error> {
    if yes {
        return Ok(true);
    }
    if !prompt.interactive() {
        return Err(Error::Usage("pass --yes to go on without asking".into()));
    }
    prompt.confirm(question, false, out)
}

/// `opngw grants ls`.
async fn list(
    client: &Client,
    tenant: &str,
    (all, app, json): (bool, Option<&str>, bool),
    out: &mut dyn Write,
) -> Result<(), Error> {
    let mut query = String::new();
    if !all {
        query.push_str("status=pending&");
    }
    if let Some(app) = app {
        let found = crate::project::resolve(client, tenant, app).await?;
        let _ = write!(query, "application={}&", found.id);
    }
    let path = format!("/tenants/{tenant}/grants?{query}offset=0&limit=200");
    if json {
        let page: Value = client.call(Method::GET, &path, None::<&()>).await?;
        return write(out, &format!("{page:#}\n"));
    }
    let page: Page = client.call(Method::GET, &path, None::<&()>).await?;
    let mut text = table(&page.grants);
    if page.grants.is_empty() {
        text = if all {
            "No grants.\n".to_owned()
        } else {
            "Nothing waits for approval.\n".to_owned()
        };
    } else if page.total > page.grants.len() as u64 {
        let _ = writeln!(
            text,
            "{} of {} shown; filter with --app.",
            page.grants.len(),
            page.total
        );
    }
    write(out, &text)
}

/// The grants as a table: what each has, and what a pending request asks for with its code.
pub(crate) fn table(grants: &[Grant]) -> String {
    let rows: Vec<[String; 7]> = grants
        .iter()
        .map(|g| {
            let (asked, code) = match &g.request {
                Some(r) => (asks(&r.scopes, r.realm_name.as_deref()), r.code.clone()),
                None if g.scopes.is_empty() => ("-".to_owned(), "-".to_owned()),
                None => (asks(&g.scopes, g.realm_name.as_deref()), "-".to_owned()),
            };
            [
                g.id.clone(),
                g.application.clone().unwrap_or_else(|| "-".to_owned()),
                g.environment.clone(),
                g.resource.clone(),
                g.status.clone(),
                code,
                asked,
            ]
        })
        .collect();
    let headers = [
        "ID",
        "APPLICATION",
        "ENVIRONMENT",
        "RESOURCE",
        "STATUS",
        "CODE",
        "SCOPES",
    ];
    let widths: Vec<usize> = (0..6)
        .map(|i| {
            rows.iter()
                .map(|r| r[i].len())
                .chain([headers[i].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: [&str; 7]| {
        let mut l = String::new();
        for (i, cell) in cells.iter().enumerate().take(6) {
            let _ = write!(l, "{cell:<w$}  ", w = widths[i]);
        }
        l.push_str(cells[6]);
        l.trim_end().to_owned()
    };
    let mut text = String::new();
    let _ = writeln!(text, "{}", line(headers));
    for r in &rows {
        let _ = writeln!(
            text,
            "{}",
            line([&r[0], &r[1], &r[2], &r[3], &r[4], &r[5], &r[6]])
        );
    }
    text
}

/// A grant by id in the tenant.
async fn by_id(client: &Client, tenant: &str, id: &str) -> Result<Grant, Error> {
    if !crate::project::is_id(id) {
        return Err(Error::Usage(format!(
            "{id:?} is not a grant id; `opngw grants ls --all` lists them"
        )));
    }
    client
        .call(
            Method::GET,
            &format!("/tenants/{tenant}/grants/{id}"),
            None::<&()>,
        )
        .await
}

/// A grant by its pending request's code (`ABCD-EFGH`, any tenant of the person) or by id.
async fn find(client: &Client, tenant: &str, grant: &str) -> Result<Grant, Error> {
    if crate::project::is_id(grant) {
        return by_id(client, tenant, grant).await;
    }
    if grant.is_empty()
        || !grant
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Error::Usage(format!(
            "{grant:?} is neither a code (ABCD-EFGH) nor a grant id"
        )));
    }
    match client
        .call(Method::GET, &format!("/grant-codes/{grant}"), None::<&()>)
        .await
    {
        Err(Error::Api(http::StatusCode::NOT_FOUND, _)) => Err(Error::Usage(format!(
            "no pending request has the code {grant}; `opngw grants ls` lists them"
        ))),
        other => other,
    }
}

/// `opngw grants approve`.
async fn approve(client: &Client, grant: &Grant, out: &mut dyn Write) -> Result<(), Error> {
    let Some(request) = grant.request.as_ref().filter(|_| grant.pending()) else {
        return Err(Error::Usage(format!(
            "nothing of {} waits for approval",
            grant.title()
        )));
    };
    let approved: Grant = client
        .call(
            Method::POST,
            &format!("{}/approve", grant.path()),
            None::<&()>,
        )
        .await?;
    write(
        out,
        &format!(
            "Approved {}: {}.\n",
            approved.title(),
            asks(&approved.scopes, approved.realm_name.as_deref())
        ),
    )?;
    if !request.waiting_deployment {
        return write(
            out,
            "No deployment waited on it; the next deployment of the environment uses it.\n",
        );
    }
    match (&approved.resumed_deployment, &approved.resume_error) {
        (_, Some(error)) => Err(Error::Invalid(format!(
            "approved, but the waiting deployment did not start: {error}"
        ))),
        (Some(deployment), None) => write(
            out,
            &format!(
                "The waiting deployment started (deployment {deployment}); follow it with \
                 `opngw logs --build --follow --env {}{}`.\n",
                approved.environment,
                approved
                    .application
                    .as_deref()
                    .map_or_else(String::new, |a| format!(" --app {a}"))
            ),
        ),
        (None, None) => write(
            out,
            "The waiting deployment did not start; deploy the environment again.\n",
        ),
    }
}

/// `opngw grants deny`.
async fn deny(client: &Client, grant: &Grant, out: &mut dyn Write) -> Result<(), Error> {
    if grant.request.is_none() || !grant.pending() {
        return Err(Error::Usage(format!(
            "nothing of {} waits for approval",
            grant.title()
        )));
    }
    let denied: Grant = client
        .call(Method::POST, &format!("{}/deny", grant.path()), None::<&()>)
        .await?;
    let kept = if denied.scopes.is_empty() {
        String::new()
    } else {
        format!(
            "; the earlier approval stays ({})",
            asks(&denied.scopes, denied.realm_name.as_deref())
        )
    };
    write(
        out,
        &format!(
            "Denied the request of {}{kept}. The next deployment asks again.\n",
            denied.title()
        ),
    )
}

/// `opngw grants rotate`.
async fn rotate(client: &Client, grant: &Grant, out: &mut dyn Write) -> Result<(), Error> {
    let rotated: Rotated = client
        .call(
            Method::POST,
            &format!("{}/rotate", grant.path()),
            None::<&()>,
        )
        .await?;
    write(
        out,
        &format!(
            "Rotated the token of {}; the previous one works 10 more minutes.\n",
            rotated.grant.title()
        ),
    )?;
    match (rotated.deployment, rotated.deployment_error) {
        (_, Some(error)) => Err(Error::Invalid(format!(
            "the redeployment with the new token did not start: {error}"
        ))),
        (Some(deployment), None) => write(
            out,
            &format!("Deployment {deployment} injects the new token.\n"),
        ),
        (None, None) => write(out, "The next deployment injects the new token.\n"),
    }
}

/// What a waiting deployment prints: per approval what is asked for, the link and the code.
pub(crate) fn instructions(application: &str, environment: &str, approvals: &[Approval]) -> String {
    let mut text = format!("Deploying {application} to {environment} needs approval:\n");
    for a in approvals {
        // The summary ends with the link and the code, which follow on their own lines.
        let summary = a
            .summary
            .split("; approve at ")
            .next()
            .unwrap_or(&a.summary);
        let _ = writeln!(text, "  {summary}");
        let _ = writeln!(text, "  Open {}", a.url);
        let _ = writeln!(
            text,
            "  and approve the code {} (or run `opngw grants approve {}`).",
            a.code, a.code
        );
    }
    text.push_str("Waiting for approval…\n");
    text
}

/// Waits until every grant of `approvals` is decided; returns the deployment the control plane
/// started once the last was approved. A denial, an approval whose deployment could not start
/// and the timeout are errors.
pub(crate) async fn wait(
    client: &Client,
    tenant: &str,
    (application, environment): (&str, &str),
    approvals: &[Approval],
    out: &mut dyn Write,
) -> Result<String, Error> {
    write(out, &instructions(application, environment, approvals))?;
    let _ = out.flush();
    let deadline = tokio::time::Instant::now() + WAIT;
    // What the grants recorded before: an earlier approval leaves its deployment on the grant.
    let mut before: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    let mut settling = 0;
    loop {
        let mut grants = Vec::new();
        for a in approvals {
            let grant: Grant = client
                .call(
                    Method::GET,
                    &format!("/tenants/{tenant}/grants/{}", a.grant),
                    None::<&()>,
                )
                .await?;
            before
                .entry(grant.id.clone())
                .or_insert_with(|| (grant.resumed_deployment.clone(), grant.resume_error.clone()));
            grants.push(grant);
        }
        if let Some(denied) = grants
            .iter()
            .find(|g| !g.pending() && g.denied_at.is_some())
        {
            return Err(Error::Invalid(format!(
                "the request of {} was denied; nothing was deployed",
                denied.title()
            )));
        }
        if grants.iter().all(|g| !g.pending()) {
            // The control plane started the deployment when the last one was approved.
            let last = grants
                .iter()
                .max_by(|a, b| a.approved_at.cmp(&b.approved_at))
                .ok_or_else(|| Error::Invalid("no grant to wait for".into()))?;
            let earlier = before.get(&last.id).cloned().unwrap_or_default();
            let fresh = (last.resumed_deployment.clone(), last.resume_error.clone()) != earlier;
            settling += 1;
            if fresh || settling > SETTLE {
                return match (&last.resumed_deployment, &last.resume_error) {
                    (_, Some(error)) => Err(Error::Invalid(format!(
                        "approved, but the deployment did not start: {error}"
                    ))),
                    (Some(deployment), None) => {
                        write(out, "Approved.\n")?;
                        Ok(deployment.clone())
                    }
                    (None, None) => Err(Error::Invalid(
                        "approved, but no deployment started; deploy again".into(),
                    )),
                };
            }
        }
        if tokio::time::Instant::now() > deadline {
            return Err(Error::Invalid(
                "still waiting for approval after 30 minutes; once approved, the deployment \
                 starts by itself (`opngw grants ls` shows the requests)"
                    .into(),
            ));
        }
        tokio::time::sleep(POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(status: &str, request: bool) -> Grant {
        Grant {
            id: "0b0c3c1e-6a43-4c37-9a6e-2f1d1f5e9a10".into(),
            tenant_id: "t1".into(),
            application: Some("crm".into()),
            environment: "production".into(),
            resource: "mgmt".into(),
            status: status.into(),
            scopes: if request {
                Vec::new()
            } else {
                vec!["people:read".into()]
            },
            realm_name: Some("Crm".into()),
            approved_at: None,
            request: request.then(|| GrantRequest {
                scopes: vec!["people:manage".into(), "people:read".into()],
                realm_name: Some("Crm".into()),
                code: "ABCD-EFGH".into(),
                waiting_deployment: true,
            }),
            denied_at: None,
            resumed_deployment: None,
            resume_error: None,
        }
    }

    #[test]
    fn the_table_shows_codes_of_pending_requests() {
        let text = table(&[grant("pending", true), grant("approved", false)]);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[0].starts_with("ID "), "{text}");
        assert!(
            lines[1]
                .contains("pending   ABCD-EFGH  people:manage, people:read in user directory Crm"),
            "{text}"
        );
        assert!(
            lines[2].contains("approved  -          people:read in user directory Crm"),
            "{text}"
        );
    }

    #[test]
    fn instructions_name_link_and_code() {
        let text = instructions(
            "crm",
            "production",
            &[Approval {
                grant: "g1".into(),
                code: "ABCD-EFGH".into(),
                url: "https://console.example.com/grants?code=ABCD-EFGH".into(),
                summary: "resources.mgmt: crm (production) requests people:read in user \
                          directory Crm; approve at https://console.example.com/grants?code=ABCD-EFGH (code ABCD-EFGH)"
                    .into(),
            }],
        );
        assert_eq!(
            text,
            "Deploying crm to production needs approval:\n  resources.mgmt: crm (production) \
             requests people:read in user directory Crm\n  Open \
             https://console.example.com/grants?code=ABCD-EFGH\n  and approve the code \
             ABCD-EFGH (or run `opngw grants approve ABCD-EFGH`).\nWaiting for approval…\n"
        );
    }
}
