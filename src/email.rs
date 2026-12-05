//! `opngw email sending`: sending domains and messages like wrangler's `email sending` commands
//! (opngw ADR-0117 §7). Domains go through the management API's `email/domains` calls, messages
//! through `email/sending/send` and `send_raw`, which answer in Cloudflare's envelope.
//!
//! `opngw email domains`: a domain onboarded for sending, routing or both in one flow (opngw
//! ADR-0133) through `email/onboarding`: added, its DNS records applied through a DNS provider or
//! printed, then verified once for sending and routing.

use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::{ArgGroup, Subcommand, ValueEnum};
use http::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::project::Prompt;
use crate::{Client, Error};

/// Page size of `list` (the API's maximum).
const PAGE: i64 = 200;

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Sending domains and messages, like `wrangler email sending`.
    #[command(subcommand)]
    Sending(Sending),
    /// Onboard domains for sending, routing or both in one flow (opngw ADR-0133).
    #[command(subcommand)]
    Domains(Domains),
}

#[derive(Debug, Subcommand)]
pub(crate) enum Domains {
    /// Onboard a domain: add it, create its DNS records through a DNS provider (or print them
    /// to create by hand) and optionally verify. Safe to run again; existing mail records of
    /// the zone (Microsoft 365, Exchange, …) are never changed.
    Enable(Box<EnableArgs>),
    /// Verify a domain once for sending and routing; routing turns on when it is verified.
    Verify {
        /// The domain.
        domain: String,
        /// Print the onboarding as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Steps, DNS records and state of a domain's onboarding.
    Status {
        /// The domain.
        domain: String,
        /// Print the onboarding as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, clap::Args)]
pub(crate) struct EnableArgs {
    /// The domain, e.g. `example.com` or `mail.example.com`.
    domain: String,
    /// DNS zone the domain is in when it is a subdomain (default: the domain itself).
    #[arg(long)]
    zone: Option<String>,
    /// What the domain is for (default: `sending`, or what it has).
    #[arg(long, value_enum)]
    purpose: Option<Purpose>,
    /// `auto` creates the records through a DNS provider of the tenant, `manual` prints them
    /// (default: `auto` with `--provider` or when the domain uses one, else `manual`).
    #[arg(long, value_enum)]
    dns: Option<DnsMode>,
    /// DNS provider id for `--dns auto` (default: the tenant's only one).
    #[arg(long)]
    provider: Option<String>,
    /// Receive at `<label>.<domain>` instead of the domain itself, e.g. next to Microsoft 365.
    #[arg(long)]
    routing_subdomain: Option<String>,
    /// Receive at a name whose MX records point at another provider (you replace them).
    #[arg(long)]
    takeover_apex: bool,
    /// Verify right away.
    #[arg(long)]
    verify: bool,
    /// Print the onboarding as JSON.
    #[arg(long)]
    json: bool,
}

/// What a domain is onboarded for.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum Purpose {
    Sending,
    Routing,
    Both,
}

/// How the records get into DNS.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum DnsMode {
    Auto,
    Manual,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Sending {
    /// Enable sending for a domain: add it to the tenant (or turn sending on again) and print
    /// the DNS records to create.
    Enable {
        /// Domain to send from, e.g. `example.com` or `mail.example.com`.
        domain: String,
        /// DNS zone the domain is in when it is a subdomain, e.g. `example.com` for
        /// `mail.example.com` (default: the domain itself).
        #[arg(long)]
        zone: Option<String>,
        /// Check the DNS records right away.
        #[arg(long)]
        verify: bool,
        /// Print the domain as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check the DNS records of a domain now; sending starts once the required ones are found.
    Verify {
        /// Sending domain.
        domain: String,
        /// Print the domain as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Disable sending for a domain: messages from it are refused until `enable`; the domain,
    /// its key and records stay.
    Disable {
        /// Sending domain.
        domain: String,
        /// Do not ask.
        #[arg(long, short = 'y', visible_alias = "yes")]
        force: bool,
        /// Print the domain as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Settings and state of a sending domain (wrangler's `settings`).
    #[command(visible_alias = "settings")]
    Status {
        /// Sending domain.
        domain: String,
        /// Drop suppressed recipients and send to the rest (`on`), or fail the message
        /// (`off`, the default).
        #[arg(long, value_enum)]
        drop_suppressed_recipients: Option<Switch>,
        /// Print the domain as JSON.
        #[arg(long)]
        json: bool,
    },
    /// DNS records of a sending domain with the result of the last check (wrangler's `dns get`).
    Dns {
        /// Sending domain.
        domain: String,
        /// Print the records as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Sending domains of the tenant.
    #[command(visible_alias = "ls")]
    List {
        /// One JSON object per line.
        #[arg(long)]
        json: bool,
    },
    /// Send a message built from its parts.
    Send(Box<SendArgs>),
    /// Send a raw MIME message.
    SendRaw {
        /// Sender address (envelope).
        #[arg(long)]
        from: String,
        /// Recipient address (envelope); repeat for more.
        #[arg(long, required = true)]
        to: Vec<String>,
        /// The MIME message itself.
        #[arg(
            long,
            conflicts_with = "mime_file",
            required_unless_present = "mime_file"
        )]
        mime: Option<String>,
        /// File with the MIME message.
        #[arg(long)]
        mime_file: Option<PathBuf>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// `on` or `off`.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum Switch {
    On,
    Off,
}

#[derive(Debug, clap::Args)]
#[command(group(ArgGroup::new("body").required(true).multiple(true).args(["text", "html"])))]
pub(crate) struct SendArgs {
    /// Sender address.
    #[arg(long)]
    from: String,
    /// Recipient address; repeat for more.
    #[arg(long, required = true)]
    to: Vec<String>,
    /// Subject line.
    #[arg(long)]
    subject: String,
    /// Plain text body.
    #[arg(long)]
    text: Option<String>,
    /// HTML body.
    #[arg(long)]
    html: Option<String>,
    /// Cc address; repeat for more.
    #[arg(long)]
    cc: Vec<String>,
    /// Bcc address; repeat for more.
    #[arg(long)]
    bcc: Vec<String>,
    /// Reply-to address.
    #[arg(long)]
    reply_to: Option<String>,
    /// Display name of the sender.
    #[arg(long)]
    from_name: Option<String>,
    /// Display name of the reply-to address.
    #[arg(long, requires = "reply_to")]
    reply_to_name: Option<String>,
    /// Header as `Name:Value`; repeat for more.
    #[arg(long = "header")]
    headers: Vec<String>,
    /// File to attach; repeat for more.
    #[arg(long = "attachment")]
    attachments: Vec<PathBuf>,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
}

/// A sending domain as the API shows it.
#[derive(Debug, Deserialize)]
struct SendingDomain {
    domain: String,
    status: String,
    /// Missing on installations before opngw ADR-0117: on.
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    drop_suppressed_recipients: Option<bool>,
    #[serde(default)]
    selector: String,
    #[serde(default)]
    return_path: String,
    #[serde(default)]
    dns_mode: String,
    #[serde(default)]
    records: Vec<Record>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    verified_at: Option<String>,
}

impl SendingDomain {
    fn enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// One DNS record of a sending domain.
#[derive(Debug, Deserialize)]
struct Record {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    value: String,
    #[serde(default)]
    priority: Option<u16>,
    #[serde(default)]
    ttl: Option<u32>,
    #[serde(default = "yes")]
    required: bool,
    #[serde(default)]
    status: String,
    #[serde(default)]
    detail: Option<String>,
}

const fn yes() -> bool {
    true
}

/// The result of `send` and `send_raw`.
#[derive(Debug, Deserialize)]
struct Sent {
    message_id: String,
    #[serde(default)]
    delivered: Vec<String>,
    #[serde(default)]
    queued: Vec<String>,
    #[serde(default)]
    permanent_bounces: Vec<String>,
    #[serde(default)]
    suppressed_recipients: Vec<String>,
}

/// Cloudflare's answer envelope (opngw ADR-0117 §1).
#[derive(Debug, Deserialize)]
struct Envelope {
    result: Option<Value>,
}

/// The message of a failure in Cloudflare's envelope (`{"success": false, "errors": [{code,
/// message, detail}]}`, opngw ADR-0117 §3): each error's `detail` (else `message`) with its code.
pub(crate) fn envelope_error(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Failure {
        success: bool,
        errors: Vec<Problem>,
    }
    #[derive(Deserialize)]
    struct Problem {
        code: i64,
        #[serde(default)]
        message: String,
        #[serde(default)]
        detail: Option<String>,
    }
    let failure: Failure = serde_json::from_slice(body).ok()?;
    if failure.success || failure.errors.is_empty() {
        return None;
    }
    let texts: Vec<String> = failure
        .errors
        .iter()
        .map(|e| {
            let text = e.detail.as_deref().filter(|d| !d.is_empty());
            format!("{} (code {})", text.unwrap_or(&e.message), e.code)
        })
        .collect();
    Some(texts.join("; "))
}

/// Runs an `opngw email` command; `disable` asks on the terminal, if there is one.
pub(crate) async fn run_on_terminal(
    client: &Client,
    tenant: &str,
    command: Command,
    out: &mut dyn Write,
) -> Result<(), Error> {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    let mut lock = stdin.is_terminal().then(|| stdin.lock());
    let mut prompt = Prompt {
        input: lock.as_mut().map(|l| l as &mut dyn std::io::BufRead),
    };
    run(client, tenant, command, &mut prompt, out).await
}

/// Runs an `opngw email` command.
pub(crate) async fn run(
    client: &Client,
    tenant: &str,
    command: Command,
    prompt: &mut Prompt<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let api = Api { client, tenant };
    let command = match command {
        Command::Sending(command) => command,
        Command::Domains(command) => return domains(&api, command, out).await,
    };
    match command {
        Sending::Enable {
            domain,
            zone,
            verify,
            json,
        } => enable(&api, &name(&domain)?, zone.as_deref(), verify, json, out).await,
        Sending::Verify { domain, json } => {
            let view = api.verify(&name(&domain)?).await?;
            if json {
                return print_json(out, &view);
            }
            let domain: SendingDomain = decode(view)?;
            line(out, &format!("{}: {}", domain.domain, domain.status))?;
            line(out, "")?;
            write_records(out, &domain.records)
        }
        Sending::Disable {
            domain,
            force,
            json,
        } => disable(&api, &name(&domain)?, force, json, prompt, out).await,
        Sending::Status {
            domain,
            drop_suppressed_recipients,
            json,
        } => {
            let domain = name(&domain)?;
            let view = match drop_suppressed_recipients {
                Some(switch) => {
                    let on = matches!(switch, Switch::On);
                    api.patch(&domain, &json!({ "drop_suppressed_recipients": on }))
                        .await?
                }
                None => api.domain(&domain).await?,
            };
            if json {
                return print_json(out, &view);
            }
            write_status(out, &decode(view)?)
        }
        Sending::Dns { domain, json } => {
            let view = api.domain(&name(&domain)?).await?;
            if json {
                return print_json(out, &view["records"]);
            }
            let domain: SendingDomain = decode(view)?;
            write_records(out, &domain.records)
        }
        Sending::List { json } => list(&api, json, out).await,
        Sending::Send(args) => {
            let body = message(&args)?;
            let sent = api.send("send", &body).await?;
            write_sent(out, sent, args.json)
        }
        Sending::SendRaw {
            from,
            to,
            mime,
            mime_file,
            json,
        } => {
            let mime_message = match (mime, mime_file) {
                (Some(mime), _) => mime,
                (None, Some(file)) => std::fs::read_to_string(&file)
                    .map_err(|e| Error::Io(file.display().to_string(), e))?,
                (None, None) => return Err(Error::Usage("pass --mime or --mime-file".into())),
            };
            let body = json!({ "from": from, "recipients": to, "mime_message": mime_message });
            let sent = api.send("send_raw", &body).await?;
            write_sent(out, sent, json)
        }
    }
}

/// Runs an `opngw email domains` command.
async fn domains(api: &Api<'_>, command: Domains, out: &mut dyn Write) -> Result<(), Error> {
    let (view, json, domain) = match command {
        Domains::Enable(args) => {
            let domain = name(&args.domain)?;
            let body = onboarding_body(&domain, &args)?;
            let path = format!("/tenants/{}/email/onboarding", api.tenant);
            let view = api.client.call(Method::POST, &path, Some(&body)).await?;
            (view, args.json, domain)
        }
        Domains::Verify { domain, json } => {
            let domain = name(&domain)?;
            let path = format!("/tenants/{}/email/onboarding/{domain}/verify", api.tenant);
            let view = api.client.call(Method::POST, &path, None::<&()>).await?;
            (view, json, domain)
        }
        Domains::Status { domain, json } => {
            let domain = name(&domain)?;
            let path = format!("/tenants/{}/email/onboarding/{domain}", api.tenant);
            let view = api.client.call(Method::GET, &path, None::<&()>).await?;
            (view, json, domain)
        }
    };
    if json {
        return print_json(out, &view);
    }
    write(out, &onboarding_text(&decode(view)?, &domain))
}

/// The body of `POST …/email/onboarding`: only what was given, so a re-run keeps the rest.
fn onboarding_body(domain: &str, args: &EnableArgs) -> Result<Value, Error> {
    let mut body = Map::new();
    body.insert("name".into(), json!(domain));
    if let Some(zone) = &args.zone {
        body.insert("zone".into(), json!(name(zone)?));
    }
    if let Some(purpose) = args.purpose {
        let purpose = match purpose {
            Purpose::Sending => "sending",
            Purpose::Routing => "routing",
            Purpose::Both => "both",
        };
        body.insert("purpose".into(), json!(purpose));
    }
    if let Some(dns) = args.dns {
        let dns = match dns {
            DnsMode::Auto => "auto",
            DnsMode::Manual => "manual",
        };
        body.insert("dns".into(), json!(dns));
    }
    if let Some(provider) = &args.provider {
        body.insert("provider_id".into(), json!(provider));
    }
    if let Some(sub) = &args.routing_subdomain {
        body.insert("routing_subdomain".into(), json!(sub));
    }
    if args.takeover_apex {
        body.insert("takeover_apex".into(), json!(true));
    }
    if args.verify {
        body.insert("verify".into(), json!(true));
    }
    Ok(Value::Object(body))
}

/// A domain's onboarding (opngw ADR-0133).
#[derive(Debug, Deserialize)]
struct Onboarding {
    domain: String,
    purpose: String,
    status: String,
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    records: Vec<Record>,
    dns: OnboardingDns,
}

#[derive(Debug, Deserialize)]
struct Step {
    id: String,
    status: String,
    #[serde(default)]
    detail: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OnboardingDns {
    mode: String,
    #[serde(default)]
    errors: Vec<DnsFailure>,
}

#[derive(Debug, Deserialize)]
struct DnsFailure {
    name: String,
    error: String,
}

/// The onboarding for people: status, steps, the records and what to do next.
fn onboarding_text(o: &Onboarding, domain: &str) -> String {
    let purpose = match o.purpose.as_str() {
        "both" => "sending and routing",
        other => other,
    };
    let mut text = format!(
        "{} ({purpose}): {}

",
        o.domain, o.status
    );
    for s in &o.steps {
        let detail = s.detail.as_deref().unwrap_or_default();
        let row = format!("  {:<14}{:<17}{detail}", s.id, s.status);
        text.push_str(row.trim_end());
        text.push('\n');
    }
    for e in &o.dns.errors {
        let _ = writeln!(text, "  DNS provider: {}: {}", e.name, e.error);
    }
    if o.status == "active" {
        return text;
    }
    text.push('\n');
    text.push_str(if o.dns.mode == "automatic" {
        "DNS records (created through the DNS provider):\n\n"
    } else {
        "Create these DNS records at the domain's DNS provider:\n\n"
    });
    text.push_str(&records_text(&o.records));
    if let Some(next) = &o.next {
        let _ = writeln!(text, "Next: {next}");
    }
    let _ = writeln!(text, "Then verify: opngw email domains verify {domain}");
    text
}

/// The management API's email calls of one tenant.
struct Api<'a> {
    client: &'a Client,
    tenant: &'a str,
}

impl Api<'_> {
    fn path(&self, domain: &str) -> String {
        format!("/tenants/{}/email/domains/{domain}", self.tenant)
    }

    async fn domain(&self, domain: &str) -> Result<Value, Error> {
        self.client
            .call(Method::GET, &self.path(domain), None::<&()>)
            .await
    }

    /// The domain, or `None` when the tenant has no such sending domain.
    async fn find(&self, domain: &str) -> Result<Option<Value>, Error> {
        match self.domain(domain).await {
            Ok(view) => Ok(Some(view)),
            Err(Error::Api(StatusCode::NOT_FOUND, _)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn add(&self, body: &Value) -> Result<Value, Error> {
        let path = format!("/tenants/{}/email/domains", self.tenant);
        self.client.call(Method::POST, &path, Some(body)).await
    }

    async fn patch(&self, domain: &str, body: &Value) -> Result<Value, Error> {
        self.client
            .call(Method::PATCH, &self.path(domain), Some(body))
            .await
    }

    async fn verify(&self, domain: &str) -> Result<Value, Error> {
        let path = format!("{}/verify", self.path(domain));
        self.client.call(Method::POST, &path, None::<&()>).await
    }

    async fn send(&self, call: &str, body: &Value) -> Result<Value, Error> {
        let path = format!("/tenants/{}/email/sending/{call}", self.tenant);
        let envelope: Envelope = self.client.call(Method::POST, &path, Some(body)).await?;
        envelope
            .result
            .ok_or_else(|| Error::Http("unexpected answer from the server: no result".into()))
    }
}

async fn enable(
    api: &Api<'_>,
    domain: &str,
    zone: Option<&str>,
    verify: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (mut view, note) = match api.find(domain).await? {
        None => {
            let view = api.add(&add_body(domain, zone)?).await?;
            (view, format!("Email Sending enabled for {domain}."))
        }
        Some(view) if !decode::<SendingDomain>(view.clone())?.enabled() => {
            let view = api.patch(domain, &json!({ "enabled": true })).await?;
            (view, format!("Email Sending enabled again for {domain}."))
        }
        Some(view) => (
            view,
            format!("Email Sending is already enabled for {domain}."),
        ),
    };
    if verify {
        view = api.verify(domain).await?;
    }
    if json {
        return print_json(out, &view);
    }
    let parsed: SendingDomain = decode(view)?;
    line(out, &note)?;
    if parsed.status == "verified" {
        return line(
            out,
            &format!(
                "The domain is verified; send with `opngw email sending send --from you@{domain} …`."
            ),
        );
    }
    if parsed.dns_mode == "automatic" {
        line(
            out,
            "opngw creates these DNS records through the DNS provider:",
        )?;
    } else {
        line(
            out,
            "Create these DNS records at the domain's DNS provider:",
        )?;
    }
    line(out, "")?;
    write_records(out, &parsed.records)?;
    line(
        out,
        &format!("Then check them: opngw email sending verify {domain}"),
    )
}

async fn disable(
    api: &Api<'_>,
    domain: &str,
    force: bool,
    json: bool,
    prompt: &mut Prompt<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    if !force {
        if !prompt.interactive() {
            return Err(Error::Usage(
                "pass --force to disable without asking".into(),
            ));
        }
        let question = format!("Are you sure you want to disable Email Sending for {domain}?");
        if !prompt.confirm(&question, false, out)? {
            return line(out, "Not disabling.");
        }
    }
    let view = api.patch(domain, &json!({ "enabled": false })).await?;
    if json {
        return print_json(out, &view);
    }
    line(out, &format!("Email Sending disabled for {domain}"))
}

async fn list(api: &Api<'_>, json: bool, out: &mut dyn Write) -> Result<(), Error> {
    #[derive(Deserialize)]
    struct Page {
        domains: Vec<Value>,
        total: i64,
    }
    let mut all = Vec::new();
    let mut offset = 0;
    loop {
        let path = format!(
            "/tenants/{}/email/domains?offset={offset}&limit={PAGE}",
            api.tenant
        );
        let page: Page = api.client.call(Method::GET, &path, None::<&()>).await?;
        let count = i64::try_from(page.domains.len()).unwrap_or(PAGE);
        all.extend(page.domains);
        offset += count;
        if count == 0 || offset >= page.total {
            break;
        }
    }
    if json {
        for view in &all {
            line(out, &view.to_string())?;
        }
        return Ok(());
    }
    if all.is_empty() {
        return line(
            out,
            "No sending domains; add one with `opngw email sending enable <domain>`.",
        );
    }
    let domains = all
        .into_iter()
        .map(decode::<SendingDomain>)
        .collect::<Result<Vec<_>, _>>()?;
    write(out, &table(&domains))
}

/// The body that adds `domain`: as a subdomain of `zone`, or as its own zone.
fn add_body(domain: &str, zone: Option<&str>) -> Result<Value, Error> {
    let Some(zone) = zone else {
        return Ok(json!({ "domain": domain }));
    };
    let zone = name(zone)?;
    if zone == domain {
        return Ok(json!({ "zone": zone }));
    }
    match domain.strip_suffix(&format!(".{zone}")) {
        Some(subdomain) => Ok(json!({ "zone": zone, "subdomain": subdomain })),
        None => Err(Error::Usage(format!("{domain} is not in the zone {zone}"))),
    }
}

/// A domain name as the API keeps it: lowercase, without a trailing dot.
fn name(domain: &str) -> Result<String, Error> {
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let valid = !domain.is_empty()
        && domain
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
    if valid {
        Ok(domain)
    } else {
        Err(Error::Usage(format!("not a domain name: {domain:?}")))
    }
}

/// The body of `send` (Cloudflare's `EmailBuilder`, opngw ADR-0117 §1).
fn message(args: &SendArgs) -> Result<Value, Error> {
    let mut body = Map::new();
    let from = match &args.from_name {
        Some(name) => json!({ "address": args.from, "name": name }),
        None => json!(args.from),
    };
    body.insert("from".into(), from);
    body.insert(
        "to".into(),
        match args.to.as_slice() {
            [one] => json!(one),
            many => json!(many),
        },
    );
    body.insert("subject".into(), json!(args.subject));
    if let Some(text) = &args.text {
        body.insert("text".into(), json!(text));
    }
    if let Some(html) = &args.html {
        body.insert("html".into(), json!(html));
    }
    if !args.cc.is_empty() {
        body.insert("cc".into(), json!(args.cc));
    }
    if !args.bcc.is_empty() {
        body.insert("bcc".into(), json!(args.bcc));
    }
    if let Some(reply_to) = &args.reply_to {
        let reply_to = match &args.reply_to_name {
            Some(name) => json!({ "address": reply_to, "name": name }),
            None => json!(reply_to),
        };
        body.insert("reply_to".into(), reply_to);
    }
    if !args.headers.is_empty() {
        body.insert("headers".into(), Value::Object(headers(&args.headers)?));
    }
    if !args.attachments.is_empty() {
        let attachments = args
            .attachments
            .iter()
            .map(|p| attachment(p))
            .collect::<Result<Vec<_>, _>>()?;
        body.insert("attachments".into(), Value::Array(attachments));
    }
    Ok(Value::Object(body))
}

/// `Name:Value` arguments as a header object.
fn headers(args: &[String]) -> Result<Map<String, Value>, Error> {
    let mut headers = Map::new();
    for arg in args {
        let Some((name, value)) = arg.split_once(':') else {
            return Err(Error::Usage(format!(
                "invalid header {arg:?}: expected Name:Value"
            )));
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(Error::Usage(format!(
                "invalid header {arg:?}: the name is empty"
            )));
        }
        headers.insert(name.to_owned(), json!(value.trim()));
    }
    Ok(headers)
}

/// A file as an attachment: base64 content, file name and a type guessed from the extension.
fn attachment(path: &Path) -> Result<Value, Error> {
    let content = std::fs::read(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| Error::Usage(format!("not a file: {}", path.display())))?;
    Ok(json!({
        "content": base64(&content),
        "type": mime_type(&filename),
        "filename": filename,
        "disposition": "attachment",
    }))
}

/// The media type of a file name, by extension (wrangler's table).
fn mime_type(filename: &str) -> &'static str {
    let extension = filename
        .rsplit_once('.')
        .map_or_else(String::new, |(_, e)| e.to_ascii_lowercase());
    match extension.as_str() {
        "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "csv" => "text/csv",
        "ics" => "text/calendar",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

/// Standard base64 with padding (RFC 4648 §4).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                text.push(char::from(ALPHABET[(n >> (18 - 6 * i)) as usize & 63]));
            } else {
                text.push('=');
            }
        }
    }
    text
}

fn decode<T: serde::de::DeserializeOwned>(view: Value) -> Result<T, Error> {
    serde_json::from_value(view)
        .map_err(|e| Error::Http(format!("unexpected answer from the server: {e}")))
}

/// The records in wrangler's `dns get` format, with opngw's check result.
fn records_text(records: &[Record]) -> String {
    if records.is_empty() {
        return "No DNS records found for this sending domain.\n".into();
    }
    let mut text = String::new();
    for r in records {
        let _ = writeln!(text, "{} record:", r.kind);
        let _ = writeln!(text, "  Name:     {}", r.name);
        let _ = writeln!(text, "  Content:  {}", r.value);
        if let Some(priority) = r.priority {
            let _ = writeln!(text, "  Priority: {priority}");
        }
        if let Some(ttl) = r.ttl {
            let _ = writeln!(text, "  TTL:      {ttl}");
        }
        let optional = if r.required { "" } else { " (optional)" };
        let status = if r.status.is_empty() {
            "unchecked"
        } else {
            &r.status
        };
        let _ = writeln!(text, "  Status:   {status}{optional}");
        if let Some(detail) = r.detail.as_deref().filter(|d| !d.is_empty()) {
            let _ = writeln!(text, "  Detail:   {detail}");
        }
        text.push('\n');
    }
    text
}

fn write_records(out: &mut dyn Write, records: &[Record]) -> Result<(), Error> {
    write(out, &records_text(records))
}

/// The settings in wrangler's `settings` format.
fn status_text(d: &SendingDomain) -> String {
    let flag = |v: bool| if v { "true" } else { "false" };
    let rows = [
        ("Status", d.status.clone()),
        ("Enabled", flag(d.enabled()).to_owned()),
        (
            "Drop suppressed recipients",
            flag(d.drop_suppressed_recipients.unwrap_or(false)).to_owned(),
        ),
        ("DKIM selector", d.selector.clone()),
        ("Return-path domain", d.return_path.clone()),
        ("DNS mode", d.dns_mode.clone()),
        ("Created", d.created_at.clone().unwrap_or_default()),
        ("Verified", d.verified_at.clone().unwrap_or_default()),
    ];
    let mut text = format!("Email Sending for {}:\n", d.domain);
    for (label, value) in rows {
        let label = format!("{label}:");
        text.push_str(format!("  {label:<28}{value}").trim_end());
        text.push('\n');
    }
    text
}

fn write_status(out: &mut dyn Write, domain: &SendingDomain) -> Result<(), Error> {
    write(out, &status_text(domain))
}

/// Name, status and whether sending is on, as a table.
fn table(domains: &[SendingDomain]) -> String {
    let width = domains
        .iter()
        .map(|d| d.domain.len())
        .max()
        .unwrap_or(0)
        .max("DOMAIN".len());
    let mut text = format!("{:<width$}  {:<8}  ENABLED\n", "DOMAIN", "STATUS");
    for d in domains {
        let enabled = if d.enabled() { "yes" } else { "no" };
        let _ = writeln!(text, "{:<width$}  {:<8}  {enabled}", d.domain, d.status);
    }
    text
}

/// The result of a send, like wrangler's.
fn sent_text(sent: &Sent) -> String {
    let mut text = format!("Message-ID: {}\n", sent.message_id);
    let lists = [
        ("Delivered to", &sent.delivered),
        ("Queued for", &sent.queued),
        ("Permanently bounced", &sent.permanent_bounces),
        ("Suppressed, not sent to", &sent.suppressed_recipients),
    ];
    for (label, list) in lists {
        if !list.is_empty() {
            let _ = writeln!(text, "{label}: {}", list.join(", "));
        }
    }
    text
}

fn write_sent(out: &mut dyn Write, result: Value, json: bool) -> Result<(), Error> {
    if json {
        return print_json(out, &result);
    }
    write(out, &sent_text(&decode(result)?))
}

fn print_json(out: &mut dyn Write, value: &Value) -> Result<(), Error> {
    let text = serde_json::to_string_pretty(value).map_err(|e| Error::Document(e.to_string()))?;
    line(out, &text)
}

fn line(out: &mut dyn Write, text: &str) -> Result<(), Error> {
    write(out, &format!("{text}\n"))
}

fn write(out: &mut dyn Write, text: &str) -> Result<(), Error> {
    crate::write(out, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(value: serde_json::Value) -> Record {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn base64_matches_rfc_4648() {
        for (input, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64(input.as_bytes()), encoded);
        }
        assert_eq!(base64(&[0xfb, 0xff]), "+/8=");
    }

    #[test]
    fn types_come_from_the_extension() {
        assert_eq!(mime_type("report.PDF"), "application/pdf");
        assert_eq!(mime_type("photo.jpeg"), "image/jpeg");
        assert_eq!(mime_type("README"), "application/octet-stream");
        assert_eq!(mime_type("archive.tar.gz"), "application/gzip");
    }

    #[test]
    fn headers_are_name_colon_value() {
        let parsed = headers(&["X-Campaign: spring ".into(), "List-Id:a:b".into()]).unwrap();
        assert_eq!(parsed["X-Campaign"], "spring");
        assert_eq!(parsed["List-Id"], "a:b");
        assert!(matches!(headers(&["nocolon".into()]), Err(Error::Usage(_))));
        assert!(matches!(headers(&[" :v".into()]), Err(Error::Usage(_))));
    }

    #[test]
    fn domains_are_normalized_and_zones_split() {
        assert_eq!(name(" Mail.Example.COM. ").unwrap(), "mail.example.com");
        assert!(name("a/b").is_err());
        assert!(name("").is_err());
        assert_eq!(
            add_body("example.com", None).unwrap(),
            json!({ "domain": "example.com" })
        );
        assert_eq!(
            add_body("mail.example.com", Some("Example.com")).unwrap(),
            json!({ "zone": "example.com", "subdomain": "mail" })
        );
        assert_eq!(
            add_body("example.com", Some("example.com")).unwrap(),
            json!({ "zone": "example.com" })
        );
        assert!(add_body("mail.example.org", Some("example.com")).is_err());
    }

    #[test]
    fn envelope_errors_prefer_the_detail() {
        let body = json!({
            "success": false,
            "errors": [{ "code": 10205, "message": "email.sending.error.email.recipient_suppressed",
                         "detail": "on the suppression list: a@x.test" }],
            "messages": [], "result": null,
        });
        assert_eq!(
            envelope_error(body.to_string().as_bytes()).as_deref(),
            Some("on the suppression list: a@x.test (code 10205)")
        );
        let body = json!({ "success": false, "errors": [{ "code": 10001, "message": "scope_immutable" }] });
        assert_eq!(
            envelope_error(body.to_string().as_bytes()).as_deref(),
            Some("scope_immutable (code 10001)")
        );
        assert!(envelope_error(br#"{"error":"not_found","message":"not found"}"#).is_none());
        assert!(envelope_error(br#"{"success":true,"errors":[]}"#).is_none());
    }

    #[test]
    fn records_print_like_wrangler() {
        let records = [
            record(
                json!({ "purpose": "dkim", "type": "TXT", "name": "s1._domainkey.example.com",
                "value": "v=DKIM1; k=rsa; p=AAA", "required": true, "status": "missing",
                "detail": "nothing at the name" }),
            ),
            record(
                json!({ "purpose": "return_path_mx", "type": "MX", "name": "bounce.example.com",
                "value": "mx.opngw.test", "priority": 10, "required": false, "status": "ok" }),
            ),
        ];
        assert_eq!(
            records_text(&records),
            "TXT record:\n  Name:     s1._domainkey.example.com\n  Content:  v=DKIM1; k=rsa; p=AAA\n  Status:   missing\n  Detail:   nothing at the name\n\nMX record:\n  Name:     bounce.example.com\n  Content:  mx.opngw.test\n  Priority: 10\n  Status:   ok (optional)\n\n"
        );
        assert_eq!(
            records_text(&[]),
            "No DNS records found for this sending domain.\n"
        );
    }

    #[test]
    fn status_and_table_show_the_settings() {
        let domain: SendingDomain = serde_json::from_value(json!({
            "domain": "example.com", "status": "verified", "enabled": false,
            "drop_suppressed_recipients": true, "selector": "s1",
            "return_path": "bounce.example.com", "dns_mode": "manual",
            "created_at": "2026-12-01T10:00:00Z", "verified_at": null, "records": [],
        }))
        .unwrap();
        let text = status_text(&domain);
        assert!(
            text.starts_with("Email Sending for example.com:\n"),
            "{text}"
        );
        assert!(
            text.contains("  Enabled:                    false\n"),
            "{text}"
        );
        assert!(
            text.contains("  Drop suppressed recipients: true\n"),
            "{text}"
        );
        assert!(
            text.contains("  Return-path domain:         bounce.example.com\n"),
            "{text}"
        );
        assert!(text.contains("  Verified:\n"), "{text}");
        assert_eq!(
            table(&[domain]),
            "DOMAIN       STATUS    ENABLED\nexample.com  verified  no\n"
        );
    }

    #[test]
    fn send_bodies_follow_the_email_builder() {
        let dir = crate::testing::temp("email-send");
        let file = dir.join("hello.txt");
        std::fs::write(&file, "hi").unwrap();
        let cli = crate::command();
        let parse = |args: &[&str]| {
            let mut line = vec!["opngw", "email", "sending", "send"];
            line.extend_from_slice(args);
            cli.clone().try_get_matches_from(line)
        };
        assert!(
            parse(&["--from", "a@x.test", "--to", "b@y.test", "--subject", "s"]).is_err(),
            "--text or --html is required"
        );
        assert!(
            parse(&[
                "--from",
                "a@x.test",
                "--to",
                "b@y.test",
                "--subject",
                "s",
                "--text",
                "t"
            ])
            .is_ok()
        );
        let args = SendArgs {
            from: "a@x.test".into(),
            to: vec!["b@y.test".into()],
            subject: "Hello".into(),
            text: Some("Hi".into()),
            html: None,
            cc: vec!["c@y.test".into()],
            bcc: vec![],
            reply_to: Some("r@x.test".into()),
            from_name: Some("Shop".into()),
            reply_to_name: None,
            headers: vec!["X-Tag: one".into()],
            attachments: vec![file],
            json: false,
        };
        assert_eq!(
            message(&args).unwrap(),
            json!({
                "from": { "address": "a@x.test", "name": "Shop" },
                "to": "b@y.test",
                "subject": "Hello",
                "text": "Hi",
                "cc": ["c@y.test"],
                "reply_to": "r@x.test",
                "headers": { "X-Tag": "one" },
                "attachments": [{ "content": "aGk=", "filename": "hello.txt",
                                  "type": "text/plain", "disposition": "attachment" }],
            })
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sends_print_the_message_id_and_lists() {
        let sent: Sent = serde_json::from_value(json!({
            "message_id": "<1@x.test>", "delivered": [], "queued": ["a@y.test", "b@y.test"],
            "permanent_bounces": [], "suppressed_recipients": ["c@y.test"],
        }))
        .unwrap();
        assert_eq!(
            sent_text(&sent),
            "Message-ID: <1@x.test>\nQueued for: a@y.test, b@y.test\nSuppressed, not sent to: c@y.test\n"
        );
    }
}
