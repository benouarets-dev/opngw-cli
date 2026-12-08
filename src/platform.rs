//! Platform commands with the login of `opngw login --platform` (opngw ADR-0089 addendum): a
//! platform admin signs in at the platform console, approves the login in the opngw app, and gets
//! a short-lived `opngw_pt_` token (an hour without use, eight hours at most). Platform commands
//! use only that login, never `OPNGW_TOKEN`.
//!
//! `opngw platform tenant delete` schedules, cancels or runs the deletion of a tenant (opngw
//! ADR-0164 addendum); deleting now needs the tenant's name typed and a confirmation in the opngw
//! app, which the tool waits for. `opngw platform deletions` lists what is scheduled.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use http::{Method, StatusCode};
use hyper::body::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::profile::{PlatformLogin, Profile};
use crate::project::Prompt;
use crate::{Client, Error, device, login, write};

/// Client label in the platform console's list of command line logins.
const CLIENT: &str = "opngw cli";

/// Pause between two requests while the app confirmation is open.
#[cfg(not(test))]
const POLL: Duration = Duration::from_secs(2);
#[cfg(test)]
const POLL: Duration = Duration::from_millis(10);

/// Longest wait for the app confirmation (the server ends a challenge sooner).
const WAIT: Duration = Duration::from_mins(10);

/// `opngw platform …`.
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Tenants of the whole installation.
    #[command(subcommand)]
    Tenant(TenantCommand),
    /// Scheduled and running deletions of tenants and organizations, the soonest first.
    Deletions {
        /// Print them as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `opngw platform tenant …`.
#[derive(Debug, Subcommand)]
pub(crate) enum TenantCommand {
    /// Delete a tenant on a date (`--at`), cancel that (`--cancel`), or delete it now (`--now`,
    /// confirmed by typing its name and in the opngw app).
    #[command(visible_alias = "rm")]
    Delete {
        /// Tenant id or `<organization>/<tenant>` (slugs).
        tenant: String,
        /// When to delete: RFC 3339 (`2026-12-24T09:00:00Z`) or from now (`+2d`, `+36h`,
        /// `+90m`); at least an hour ahead. The owners are e-mailed.
        #[arg(long, conflicts_with_all = ["cancel", "now"], required_unless_present_any = ["cancel", "now"])]
        at: Option<String>,
        /// Keep the tenant running until the date (by default it is suspended until then).
        #[arg(long, requires = "at")]
        no_suspend: bool,
        /// Cancel the scheduled deletion; a suspended tenant runs again.
        #[arg(long, conflicts_with = "now")]
        cancel: bool,
        /// Delete now. Needs the tenant's name (`--confirm-name` or typed) and a confirmation in
        /// the opngw app.
        #[arg(long)]
        now: bool,
        /// The tenant's name, instead of typing it.
        #[arg(long, requires = "now")]
        confirm_name: Option<String>,
        /// Do not ask before deleting now; only together with `--confirm-name`.
        #[arg(long, short, requires = "confirm_name")]
        yes: bool,
    },
}

/// The platform login's client; never `OPNGW_TOKEN`.
fn client(options: &login::Options, dir: &Path) -> Result<Client, Error> {
    let profile = Profile::load(dir)?;
    let Some(PlatformLogin {
        server,
        token: Some(token),
        ..
    }) = profile.platform
    else {
        return Err(Error::Usage(
            "not logged in to the platform: run `opngw login --platform --server <platform \
             console>` (management tokens have no platform access)"
                .into(),
        ));
    };
    Client::platform(&server, &token, options.ca_file.as_deref())
}

/// Says how to go on when the platform login ended or the tool may not do something.
fn explain(error: Error) -> Error {
    match error {
        Error::Api(StatusCode::UNAUTHORIZED, _) => Error::Usage(
            "the platform login ended (an hour without use, eight hours at most, or revoked): run \
             `opngw login --platform`"
                .into(),
        ),
        other => other,
    }
}

/// `opngw login --platform`: the device login at the platform console, approved there with a
/// confirmation in the opngw app.
pub(crate) async fn login(
    options: &login::Options,
    server: Option<&str>,
    browser: bool,
    dir: &Path,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let mut profile = Profile::load(dir)?;
    let remembered = profile.platform.as_ref().map(|p| p.server.clone());
    let server = server.map(str::to_owned).or(remembered).ok_or_else(|| {
        Error::Usage(
            "name the platform console: `opngw login --platform --server https://platform.example.com`"
                .into(),
        )
    })?;
    let server = login::server_url(&server)?;
    let ca_file = options.ca_file.as_deref();
    let name = device::machine_name();
    let tokens = device::login(
        device::Flow {
            base: &server,
            device: "/api/v1/cli/device",
            token: "/api/v1/cli/token",
            client: CLIENT,
            extra: &[],
            browser,
            ca_file,
            device_name: name.as_deref(),
        },
        out,
    )
    .await?;
    let token = tokens
        .access_token
        .filter(|t| t.starts_with("opngw_pt_"))
        .ok_or_else(|| {
            Error::Http(format!(
                "{server} returned no platform login; is it the platform console?"
            ))
        })?;
    let client = Client::platform(&server, &token, ca_file)?;
    let me: Me = client.call(Method::GET, "/me", None::<&()>).await?;
    // The previous platform login of this tool ends: one per installation and machine.
    if let Some(PlatformLogin {
        server: old_server,
        token: Some(old),
        ..
    }) = profile.platform.take()
    {
        let _ = device::post(
            &old_server,
            "/api/v1/cli/revoke",
            &[("token", &old)],
            ca_file,
        )
        .await;
    }
    profile.platform = Some(PlatformLogin {
        server: server.clone(),
        token: Some(token),
        user: Some(me.user.email.clone()),
        max_expires_at: tokens.max_expires_at.clone(),
    });
    profile.save(dir)?;
    let mut text = format!(
        "Logged in to the platform at {server} as {}.\n",
        me.user.email
    );
    text.push_str("The login ends after an hour without use");
    match &tokens.max_expires_at {
        Some(at) => {
            let _ = writeln!(text, " and at {at} at the latest.");
        }
        None => text.push_str(" and after eight hours at the latest.\n"),
    }
    write(out, &text)
}

/// `opngw logout --platform`: ends the platform login and forgets it.
pub(crate) async fn logout(
    options: &login::Options,
    dir: &Path,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let mut profile = Profile::load(dir)?;
    let Some(PlatformLogin {
        server,
        token: Some(token),
        ..
    }) = profile.platform.clone()
    else {
        return write(out, "Not logged in to the platform.\n");
    };
    let (status, _) = device::post(
        &server,
        "/api/v1/cli/revoke",
        &[("token", &token)],
        options.ca_file.as_deref(),
    )
    .await?;
    if !status.is_success() {
        return Err(Error::Api(status, "the login could not be ended".into()));
    }
    if let Some(platform) = profile.platform.as_mut() {
        platform.token = None;
        platform.user = None;
        platform.max_expires_at = None;
    }
    profile.save(dir)?;
    write(out, &format!("Logged out of the platform at {server}.\n"))
}

#[derive(Debug, Deserialize)]
struct Me {
    user: User,
}

#[derive(Debug, Deserialize)]
struct User {
    email: String,
    #[serde(default)]
    display_name: String,
}

/// `opngw whoami --platform`: the platform admin of the platform login.
pub(crate) async fn whoami(
    options: &login::Options,
    dir: &Path,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let client = client(options, dir)?;
    let me: Me = client
        .call(Method::GET, "/me", None::<&()>)
        .await
        .map_err(explain)?;
    let name = if me.user.display_name.is_empty() {
        me.user.email.clone()
    } else {
        format!("{} <{}>", me.user.display_name, me.user.email)
    };
    let profile = Profile::load(dir)?;
    let mut text = format!("{name} (platform admin)\nServer: {}\n", client.base());
    if let Some(at) = profile.platform.and_then(|p| p.max_expires_at) {
        let _ = writeln!(
            text,
            "Login ends after an hour without use, at {at} at the latest."
        );
    }
    write(out, &text)
}

/// A deletion as `GET /platform/deletions` lists it.
#[derive(Debug, Serialize, Deserialize)]
struct Deletion {
    id: String,
    kind: String,
    organization_id: String,
    #[serde(default)]
    organization_name: Option<String>,
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    tenant_name: Option<String>,
    run_at: String,
    #[serde(default)]
    suspend: bool,
    state: String,
}

/// What deleting the tenant means (`GET /platform/deletions/preview`).
#[derive(Debug, Deserialize)]
struct Preview {
    /// The tenant's name, to type for `--now`.
    confirm: String,
    organization_name: String,
    #[serde(default)]
    tenant_name: Option<String>,
    organization_after: String,
    #[serde(default)]
    scheduled: Option<Deletion>,
}

#[derive(Debug, Deserialize)]
struct Named {
    id: String,
    slug: String,
}

/// A step-up the app has to confirm (`428 mfa_confirmation_required`).
#[derive(Debug, Deserialize)]
struct StepUp {
    challenge: String,
    number: u32,
    expires_at: String,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    diagnostics: Value,
}

/// Runs `opngw platform …`.
pub(crate) async fn run(
    command: Command,
    options: &login::Options,
    dir: &Path,
    prompt: &mut Prompt<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let client = client(options, dir)?;
    match command {
        Command::Deletions { json } => deletions(&client, json, out).await.map_err(explain),
        Command::Tenant(TenantCommand::Delete {
            tenant,
            at,
            no_suspend,
            cancel,
            // Neither --at nor --cancel: clap made sure --now was given.
            now: _,
            confirm_name,
            yes,
        }) => {
            let id = tenant_id(&client, &tenant).await.map_err(explain)?;
            let preview: Preview = client
                .call(
                    Method::GET,
                    &format!("/platform/deletions/preview?tenant_id={id}"),
                    None::<&()>,
                )
                .await
                .map_err(explain)?;
            let title = format!(
                "{} in {}",
                preview.tenant_name.as_deref().unwrap_or(&preview.confirm),
                preview.organization_name
            );
            if cancel {
                return cancel_deletion(&client, &preview, &title, out).await;
            }
            if let Some(at) = at {
                let at = when(&at, now_seconds())?;
                return schedule(&client, &id, &at, !no_suspend, &preview, &title, out).await;
            }
            let typed = match confirm_name {
                Some(name) if yes => name,
                given => {
                    write(
                        out,
                        &format!(
                            "This deletes the tenant {title} now with its applications, \
                             databases, buckets, domains and tokens. It cannot be undone.\n{}\n",
                            preview.organization_after
                        ),
                    )?;
                    if !prompt.interactive() {
                        return Err(Error::Usage(
                            "pass --confirm-name <tenant name> --yes to delete without a terminal"
                                .into(),
                        ));
                    }
                    match given {
                        Some(name) => {
                            if !prompt.confirm("Delete it now?", false, out)? {
                                return write(out, "Nothing deleted.\n");
                            }
                            name
                        }
                        None => prompt.ask(
                            &format!("Type the tenant's name ({}) to confirm: ", preview.confirm),
                            out,
                        )?,
                    }
                }
            };
            if typed.trim() != preview.confirm {
                return Err(Error::Usage(format!(
                    "the name does not match {:?}; nothing deleted",
                    preview.confirm
                )));
            }
            delete_now(&client, &id, &preview.confirm, &title, out).await
        }
    }
}

/// The tenant id of `wanted`: an id as it is, or `<organization>/<tenant>` by slugs.
async fn tenant_id(client: &Client, wanted: &str) -> Result<String, Error> {
    let wanted = wanted.trim();
    let Some((org, tenant)) = wanted.split_once('/') else {
        if wanted.is_empty() {
            return Err(Error::Usage("name the tenant".into()));
        }
        return Ok(wanted.to_owned());
    };
    let orgs: Vec<Named> = client
        .call(Method::GET, "/organizations", None::<&()>)
        .await?;
    let org = orgs
        .into_iter()
        .find(|o| o.slug == org || o.id == org)
        .ok_or_else(|| Error::Usage(format!("no organization {org:?}")))?;
    let tenants: Vec<Named> = client
        .call(
            Method::GET,
            &format!("/organizations/{}/tenants", org.id),
            None::<&()>,
        )
        .await?;
    tenants
        .into_iter()
        .find(|t| t.slug == tenant || t.id == tenant)
        .map(|t| t.id)
        .ok_or_else(|| Error::Usage(format!("no tenant {wanted:?}")))
}

async fn schedule(
    client: &Client,
    id: &str,
    at: &str,
    suspend: bool,
    preview: &Preview,
    title: &str,
    out: &mut dyn Write,
) -> Result<(), Error> {
    #[derive(Serialize)]
    struct Body<'a> {
        tenant_id: &'a str,
        at: &'a str,
        suspend: bool,
    }
    #[derive(Deserialize)]
    struct Created {
        scheduled: Option<Deletion>,
    }
    if let Some(s) = &preview.scheduled {
        write(
            out,
            &format!("Already scheduled for {}; moving it.\n", s.run_at),
        )?;
    }
    let created: Created = client
        .call(
            Method::POST,
            "/platform/deletions",
            Some(&Body {
                tenant_id: id,
                at,
                suspend,
            }),
        )
        .await
        .map_err(explain)?;
    let run_at = created
        .scheduled
        .map_or_else(|| at.to_owned(), |s| s.run_at);
    let mut text = format!("The tenant {title} will be deleted at {run_at}.\n");
    text.push_str(if suspend {
        "It is suspended until then.\n"
    } else {
        "It keeps running until then.\n"
    });
    let _ = writeln!(
        text,
        "{}\nThe owners were e-mailed. Cancel with `opngw platform tenant delete {id} --cancel`.",
        preview.organization_after
    );
    write(out, &text)
}

async fn cancel_deletion(
    client: &Client,
    preview: &Preview,
    title: &str,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let Some(scheduled) = &preview.scheduled else {
        return write(out, &format!("No deletion of {title} is scheduled.\n"));
    };
    let _: Value = client
        .call(
            Method::DELETE,
            &format!("/platform/deletions/{}", scheduled.id),
            None::<&()>,
        )
        .await
        .map_err(explain)?;
    write(
        out,
        &format!(
            "Cancelled the deletion of {title}{}.\n",
            if scheduled.suspend {
                "; it runs again"
            } else {
                ""
            }
        ),
    )
}

/// Deletes now: the first request asks the app for a confirmation (428 with a number), the
/// same request with that challenge is sent every two seconds until the app approved or denied it.
async fn delete_now(
    client: &Client,
    id: &str,
    confirm: &str,
    title: &str,
    out: &mut dyn Write,
) -> Result<(), Error> {
    #[derive(Serialize)]
    struct Body<'a> {
        tenant_id: &'a str,
        now: bool,
        confirm: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        mfa_challenge: Option<&'a str>,
    }
    let started = tokio::time::Instant::now();
    let mut challenge: Option<String> = None;
    loop {
        let body = serde_json::to_vec(&Body {
            tenant_id: id,
            now: true,
            confirm,
            mfa_challenge: challenge.as_deref(),
        })
        .map_err(|e| Error::Usage(e.to_string()))?;
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            http::header::ACCEPT,
            http::HeaderValue::from_static("application/json"),
        );
        let answer = client
            .exchange(
                Method::POST,
                "/platform/deletions",
                &headers,
                Bytes::from(body),
            )
            .await?;
        let status = answer.status();
        if status.is_success() {
            return write(out, &format!("Deleted the tenant {title}.\n"));
        }
        let error: ErrorBody = serde_json::from_slice(answer.body()).unwrap_or(ErrorBody {
            error: String::new(),
            message: String::from_utf8_lossy(answer.body()).trim().to_owned(),
            diagnostics: Value::Null,
        });
        match error.error.as_str() {
            "mfa_confirmation_required" => {
                let step: StepUp = serde_json::from_value(error.diagnostics["step_up"].clone())
                    .map_err(|_| Error::Api(status, error.message.clone()))?;
                if challenge.as_deref() != Some(step.challenge.as_str()) {
                    write(
                        out,
                        &format!(
                            "Approve the number {} in the opngw app (until {}). Waiting…\n",
                            step.number, step.expires_at
                        ),
                    )?;
                    let _ = out.flush();
                    challenge = Some(step.challenge);
                }
                if started.elapsed() > WAIT {
                    return Err(Error::Invalid(
                        "the app confirmation did not come; nothing deleted".into(),
                    ));
                }
                tokio::time::sleep(POLL).await;
            }
            "mfa_denied" => {
                return Err(Error::Invalid(
                    "the request was denied in the opngw app; nothing deleted".into(),
                ));
            }
            "mfa_expired" => {
                return Err(Error::Invalid(
                    "the request in the opngw app expired; nothing deleted, run it again".into(),
                ));
            }
            "mfa_enrollment_required" => {
                return Err(Error::Invalid(
                    "deleting now needs the opngw app connected to your account (platform \
                     console, settings)"
                        .into(),
                ));
            }
            _ if status == StatusCode::UNAUTHORIZED => {
                return Err(explain(Error::Api(status, error.message)));
            }
            _ => return Err(Error::Api(status, error.message)),
        }
    }
}

/// `opngw platform deletions`.
async fn deletions(client: &Client, json: bool, out: &mut dyn Write) -> Result<(), Error> {
    let list: Vec<Deletion> = client
        .call(Method::GET, "/platform/deletions", None::<&()>)
        .await?;
    if json {
        let text =
            serde_json::to_string_pretty(&list).map_err(|e| Error::Document(e.to_string()))?;
        return write(out, &format!("{text}\n"));
    }
    if list.is_empty() {
        return write(out, "No deletions scheduled.\n");
    }
    let mut text = String::new();
    for d in &list {
        let what = match (&d.kind[..], &d.tenant_name) {
            ("tenant", Some(tenant)) => format!(
                "tenant {tenant} in {}",
                d.organization_name.as_deref().unwrap_or(&d.organization_id)
            ),
            ("tenant", None) => format!("tenant {}", d.tenant_id.as_deref().unwrap_or("(unknown)")),
            _ => format!(
                "organization {}",
                d.organization_name.as_deref().unwrap_or(&d.organization_id)
            ),
        };
        let _ = writeln!(
            text,
            "{}  {:<9}  {what}{}",
            d.run_at,
            d.state,
            if d.suspend { "  (suspended)" } else { "" }
        );
    }
    write(out, &text)
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `--at`: RFC 3339 as it is (the server checks it), or `+<n>d|h|m` from `now` (Unix seconds)
/// as RFC 3339 in UTC.
fn when(text: &str, now: i64) -> Result<String, Error> {
    let text = text.trim();
    let Some(relative) = text.strip_prefix('+') else {
        let looks_like_rfc3339 = text.is_ascii()
            && text.len() >= 20
            && text
                .as_bytes()
                .get(10)
                .is_some_and(|b| *b == b'T' || *b == b't')
            && (text.ends_with('Z') || text.ends_with('z') || text[19..].contains(['+', '-']));
        if !looks_like_rfc3339 {
            return Err(Error::Usage(format!(
                "--at {text:?}: use RFC 3339 (2026-12-24T09:00:00Z) or +2d, +36h, +90m"
            )));
        }
        return Ok(text.to_owned());
    };
    let (number, unit) = relative.split_at(relative.len().saturating_sub(1));
    let n: i64 = number
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| Error::Usage(format!("--at {text:?}: use +2d, +36h or +90m")))?;
    let seconds = match unit {
        "d" => n.checked_mul(86_400),
        "h" => n.checked_mul(3_600),
        "m" => n.checked_mul(60),
        _ => None,
    }
    .ok_or_else(|| Error::Usage(format!("--at {text:?}: use +2d, +36h or +90m")))?;
    Ok(rfc3339(now + seconds))
}

/// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ` (days to civil date after Howard Hinnant).
fn rfc3339(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_rfc3339_or_from_now() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_798_761_600), "2027-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        let now = 1_796_731_200; // 2026-12-08T12:00:00Z
        assert_eq!(rfc3339(now), "2026-12-08T12:00:00Z");
        assert_eq!(when("+2d", now).unwrap(), "2026-12-10T12:00:00Z");
        assert_eq!(when("+36h", now).unwrap(), "2026-12-10T00:00:00Z");
        assert_eq!(when("+90m", now).unwrap(), "2026-12-08T13:30:00Z");
        assert_eq!(
            when("2026-12-24T09:00:00+01:00", now).unwrap(),
            "2026-12-24T09:00:00+01:00"
        );
        assert_eq!(
            when("2026-12-24T09:00:00Z", now).unwrap(),
            "2026-12-24T09:00:00Z"
        );
        for bad in ["tomorrow", "+2w", "+0d", "+d", "2026-12-24", "+-1h"] {
            assert!(when(bad, now).is_err(), "{bad}");
        }
    }
}
