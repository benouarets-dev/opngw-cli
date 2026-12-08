//! `opngw db changes`: realtime database changes of an application environment (opngw ADR-0170
//! §7): the public key, token version and limits, key rotation, changes tokens, open connections
//! and the short restart that applies realtime at once, and `listen`, a debugging subscriber
//! over the WebSocket that prints the events the server checked for its token as JSON lines.

use std::fmt::Write as _;
use std::io::Write;
use std::time::Duration;

use clap::{Args, Subcommand};
use http::{Method, StatusCode};
use serde_json::{Value, json};

use crate::db::{enc, str_of};
use crate::project::{Prompt, Target};
use crate::websocket::{self, Incoming};
use crate::{EnvScope, Error, write};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Realtime changes pushed to browsers (opngw ADR-0170): public key, limits, tokens and
    /// open connections of an environment.
    #[command(subcommand)]
    Realtime(RealtimeCommand),
    /// Subscribe to a database's changes like a browser would and print each event as one JSON
    /// line, for debugging (row-level security applies to the token's claims). Without
    /// `--access-token` an operator gets a changes token issued through the API (10 minutes,
    /// renewed while listening; claims from `--claims`, default `{}`, the `anon` role).
    /// Ctrl-C ends it.
    Listen(ListenArgs),
}

#[derive(Debug, Subcommand)]
pub(crate) enum RealtimeCommand {
    /// The environment's public key, token version, limits and WebSocket URL, and per database
    /// the realtime status with its connections and subscriptions.
    Show {
        #[command(flatten)]
        scope: EnvScope,
        /// The API's answers as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The environment's public key.
    #[command(subcommand)]
    Key(KeyCommand),
    /// Changes tokens of the environment.
    #[command(subcommand)]
    Tokens(TokensCommand),
    /// Revoke every changes token issued so far (same as `tokens revoke`).
    #[command(hide = true)]
    Revoke {
        #[command(flatten)]
        scope: EnvScope,
        /// Do not ask (needed without a terminal).
        #[arg(short, long)]
        yes: bool,
        #[arg(long)]
        json: bool,
    },
    /// Open WebSocket connections of the environment on this control plane, oldest first.
    Connections {
        #[command(flatten)]
        scope: EnvScope,
        /// Connections per page (1–100).
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
        /// The cursor a previous page printed.
        #[arg(long)]
        cursor: Option<String>,
        /// The API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Close an open connection (`system kicked`, then close 4001). The client may connect
    /// again; revoke its tokens to keep it out.
    Kick {
        /// Connection id (`opngw db changes realtime connections`).
        connection: String,
        #[command(flatten)]
        scope: EnvScope,
    },
    /// Turn realtime on now instead of at the next deployment: the database instances whose
    /// stream enables `changes.realtime` restart briefly (short restart). Asks first unless
    /// `--yes`.
    Apply {
        #[command(flatten)]
        scope: EnvScope,
        /// Do not ask (needed without a terminal).
        #[arg(short, long)]
        yes: bool,
        /// The API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum KeyCommand {
    /// Replace the public key: clients need the new one, open connections with the old one are
    /// closed. Changes tokens stay valid. Asks first unless `--yes`.
    Rotate {
        #[command(flatten)]
        scope: EnvScope,
        /// Do not ask (needed without a terminal).
        #[arg(short, long)]
        yes: bool,
        /// The API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum TokensCommand {
    /// Issue a changes token with the claims the subscriber's checks run with, for tools and
    /// debugging; prints it once (nothing keeps it).
    Create {
        /// The claims as a JSON object, e.g. `{"sub":"u1","role":"authenticated"}`; `{}` is
        /// the `anon` role.
        #[arg(long)]
        claims: String,
        /// Lifetime in seconds, 10 to 3600 (default 600).
        #[arg(long, value_parser = clap::value_parser!(u32).range(10..=3600))]
        ttl: Option<u32>,
        #[command(flatten)]
        scope: EnvScope,
        /// `{token, expires_at, public_key}` as JSON instead of the bare token.
        #[arg(long)]
        json: bool,
    },
    /// Revoke every changes token issued so far (raises the token version); connections with
    /// one are closed. Asks first unless `--yes`.
    Revoke {
        #[command(flatten)]
        scope: EnvScope,
        /// Do not ask (needed without a terminal).
        #[arg(short, long)]
        yes: bool,
        /// The API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
}

/// What `opngw db changes listen` subscribes to.
#[derive(Debug, Args)]
pub(crate) struct ListenArgs {
    /// The database resource as `opngw.yaml` names it.
    pub database: String,
    /// Table to subscribe to; repeat for several.
    #[arg(long = "table", required = true)]
    pub tables: Vec<String>,
    /// Schema of the tables.
    #[arg(long, default_value = "public")]
    pub schema: String,
    /// `INSERT`, `UPDATE`, `DELETE` or `*`.
    #[arg(long, default_value = "*", value_parser = ["*", "INSERT", "UPDATE", "DELETE", "insert", "update", "delete"])]
    pub event: String,
    /// A filter as `column=op.value` (`eq`, `neq`, `lt`, `lte`, `gt`, `gte`, `in.(a,b)`), for
    /// every table.
    #[arg(long)]
    pub filter: Option<String>,
    /// Resume after this cursor (an event's `cursor`): replays what followed, then live.
    #[arg(long)]
    pub after: Option<String>,
    /// A directory access token or a changes token to subscribe with (the WebSocket's
    /// `access_token`). Default: a changes token issued through the API for an operator.
    #[arg(long, env = "OPNGW_REALTIME_TOKEN", hide_env_values = true, conflicts_with_all = ["claims", "anon"])]
    pub access_token: Option<String>,
    /// Claims of the issued changes token as a JSON object (default `{}`, the `anon` role).
    #[arg(long, conflicts_with = "anon")]
    pub claims: Option<String>,
    /// Subscribe without a token (only where the database allows `anon`).
    #[arg(long)]
    pub anon: bool,
    #[command(flatten)]
    pub scope: EnvScope,
}

impl Command {
    /// `--app`, if given.
    pub(crate) fn scope(&self) -> &EnvScope {
        match self {
            Self::Listen(args) => &args.scope,
            Self::Realtime(command) => match command {
                RealtimeCommand::Show { scope, .. }
                | RealtimeCommand::Key(KeyCommand::Rotate { scope, .. })
                | RealtimeCommand::Tokens(
                    TokensCommand::Create { scope, .. } | TokensCommand::Revoke { scope, .. },
                )
                | RealtimeCommand::Revoke { scope, .. }
                | RealtimeCommand::Connections { scope, .. }
                | RealtimeCommand::Kick { scope, .. }
                | RealtimeCommand::Apply { scope, .. } => scope,
            },
        }
    }
}

/// `…/applications/{id}/environments/{env}`.
fn environment_base(target: &Target, environment: &str) -> String {
    format!("{}/environments/{}", target.base(), enc(environment))
}

/// Asks `question` unless `yes`; false: the person said no (and was told nothing changed).
fn confirmed(
    question: &str,
    yes: bool,
    prompt: &mut Prompt<'_>,
    out: &mut dyn Write,
) -> Result<bool, Error> {
    if yes {
        return Ok(true);
    }
    if !prompt.interactive() {
        return Err(Error::Usage(format!(
            "{question}\npass --yes to go ahead without asking"
        )));
    }
    if prompt.confirm(question, false, out)? {
        return Ok(true);
    }
    write(out, "Nothing changed.\n")?;
    Ok(false)
}

fn pretty(out: &mut dyn Write, value: &Value) -> Result<(), Error> {
    write(out, &format!("{value:#}\n"))
}

/// The claims of `--claims`: a JSON object.
fn claims_of(text: &str) -> Result<Value, Error> {
    match serde_json::from_str::<Value>(text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        _ => Err(Error::Usage(format!(
            "--claims must be a JSON object, e.g. '{{\"sub\":\"u1\"}}': {text:?}"
        ))),
    }
}

/// Runs an `opngw db changes` command on the target's application. Questions go to `out`;
/// `listen` prints its events to `out` and what happens to `err`.
///
/// # Errors
///
/// The API refused, a question was declined without a terminal, or the realtime connection
/// ended.
#[allow(clippy::too_many_lines)] // one arm per command
pub(crate) async fn run(
    target: &Target,
    command: Command,
    prompt: &mut Prompt<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Error> {
    let environment = crate::deploy::environment(
        command.scope().environment.as_deref(),
        false,
        &target.app.environments,
    )?;
    let base = environment_base(target, &environment);
    let realtime = format!("{base}/realtime/changes");
    let name = format!("{} ({environment})", target.app.name);
    let client = &target.client;
    let command = match command {
        Command::Listen(args) => {
            let stop = async {
                let _ = tokio::signal::ctrl_c().await;
            };
            return listen(target, &environment, &args, stop, (out, err)).await;
        }
        Command::Realtime(command) => command,
    };
    match command {
        RealtimeCommand::Show { json, .. } => {
            let settings: Value = client.call(Method::GET, &realtime, None::<&()>).await?;
            let streams = match client
                .call::<Value>(Method::GET, &format!("{base}/changes"), None::<&()>)
                .await
            {
                Ok(list) => list["streams"].as_array().cloned().unwrap_or_default(),
                // No live deployment yet.
                Err(Error::Api(StatusCode::NOT_FOUND, _)) => Vec::new(),
                Err(e) => return Err(e),
            };
            let streams: Vec<Value> = streams
                .into_iter()
                .filter(|s| !s["realtime"].is_null())
                .map(|s| {
                    json!({
                        "resource": s["resource"],
                        "engine": s["engine"],
                        "realtime": s["realtime"],
                    })
                })
                .collect();
            if json {
                return pretty(out, &json!({ "settings": settings, "streams": streams }));
            }
            write(out, &show_text(&name, &settings, &streams))
        }
        RealtimeCommand::Key(KeyCommand::Rotate { yes, json, .. }) => {
            let question = format!(
                "Rotate the realtime public key of {name}? Open connections with the old key are \
                 closed and clients need the new key."
            );
            if !confirmed(&question, yes, prompt, out)? {
                return Ok(());
            }
            let settings: Value = client
                .call(Method::POST, &format!("{realtime}/key"), None::<&()>)
                .await?;
            if json {
                return pretty(out, &settings);
            }
            write(
                out,
                &format!(
                    "New public key of {name}: {}\nOpen connections with the old key are being \
                     closed; give clients the new key. Changes tokens stay valid (revoke them \
                     with `opngw db changes realtime tokens revoke`).\n",
                    str_of(&settings, "public_key")
                ),
            )
        }
        RealtimeCommand::Tokens(TokensCommand::Revoke { yes, json, .. })
        | RealtimeCommand::Revoke { yes, json, .. } => {
            let question = format!(
                "Revoke every changes token of {name} issued so far? Connections using one are \
                 closed."
            );
            if !confirmed(&question, yes, prompt, out)? {
                return Ok(());
            }
            let revoked: Value = client
                .call(
                    Method::POST,
                    &format!("{realtime}/tokens/revoke"),
                    None::<&()>,
                )
                .await?;
            if json {
                return pretty(out, &revoked);
            }
            write(
                out,
                &format!(
                    "Changes tokens of {name} revoked: token version {}.\n",
                    revoked["token_version"]
                ),
            )
        }
        RealtimeCommand::Tokens(TokensCommand::Create {
            claims, ttl, json, ..
        }) => {
            let body = json!({ "claims": claims_of(&claims)?, "ttl": ttl });
            let issued: Value = client
                .call(Method::POST, &format!("{realtime}/tokens"), Some(&body))
                .await?;
            if json {
                return write(out, &format!("{issued}\n"));
            }
            write(out, &format!("{}\n", str_of(&issued, "token")))?;
            write(
                err,
                &format!(
                    "Changes token of {name}, valid until {}; the WebSocket's apikey is {}. It \
                     is not shown again.\n",
                    str_of(&issued, "expires_at"),
                    str_of(&issued, "public_key")
                ),
            )
        }
        RealtimeCommand::Connections {
            limit,
            cursor,
            json,
            ..
        } => {
            let mut path = format!("{realtime}/connections?limit={limit}");
            if let Some(cursor) = cursor.filter(|c| !c.is_empty()) {
                let _ = write!(path, "&cursor={}", enc(&cursor));
            }
            let page: Value = client.call(Method::GET, &path, None::<&()>).await?;
            if json {
                return pretty(out, &page);
            }
            write(out, &connections_text(&name, &page))
        }
        RealtimeCommand::Kick { connection, .. } => {
            let path = format!("{realtime}/connections/{}", enc(&connection));
            match client
                .call::<Value>(Method::DELETE, &path, None::<&()>)
                .await
            {
                Ok(_) => write(
                    out,
                    &format!(
                        "Closed connection {connection} of {name}. The client may connect again; \
                         revoke its tokens to keep it out.\n"
                    ),
                ),
                Err(Error::Api(StatusCode::NOT_FOUND, _)) => Err(Error::Usage(format!(
                    "{name} has no open connection {connection} on this control plane"
                ))),
                Err(e) => Err(e),
            }
        }
        RealtimeCommand::Apply { yes, json, .. } => {
            let question = format!(
                "Apply realtime changes to {name} now? The database instances with \
                 `changes.realtime` restart briefly (short restart)."
            );
            if !confirmed(&question, yes, prompt, out)? {
                return Ok(());
            }
            let applied: Value = client
                .call(Method::POST, &format!("{realtime}/apply"), None::<&()>)
                .await?;
            if json {
                return pretty(out, &applied);
            }
            let mut text = format!("{}\n", str_of(&applied, "message"));
            let resources: Vec<&str> = applied["resources"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !resources.is_empty() {
                let _ = writeln!(text, "Restarting: {}", resources.join(", "));
            }
            if let Some(deployment) = applied["deployment"].as_str() {
                let _ = writeln!(
                    text,
                    "Deployment {deployment} (`opngw deployments show {deployment}`)."
                );
            }
            write(out, &text)
        }
    }
}

/// Columns padded to their widest cell, two spaces apart.
fn columns(rows: &[Vec<String>]) -> String {
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..count)
        .map(|i| {
            rows.iter()
                .map(|r| r.get(i).map_or(0, |c| c.chars().count()))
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

fn number(value: &Value) -> String {
    value
        .as_i64()
        .map_or_else(|| "-".to_owned(), |n| n.to_string())
}

#[allow(clippy::too_many_lines)] // one table of settings, one of databases
fn show_text(name: &str, settings: &Value, streams: &[Value]) -> String {
    let limits = &settings["limits"];
    let mut text = format!("Realtime changes of {name}\n");
    let rows = vec![
        vec![
            "Public key".to_owned(),
            str_of(settings, "public_key").to_owned(),
        ],
        vec![
            "URL".to_owned(),
            settings["url"]
                .as_str()
                .unwrap_or("(none: the installation has no [realtime] hosts)")
                .to_owned(),
        ],
        vec![
            "Token version".to_owned(),
            number(&settings["token_version"]),
        ],
        vec![
            "Key rotated".to_owned(),
            settings["rotated_at"]
                .as_str()
                .unwrap_or("never")
                .to_owned(),
        ],
        vec![
            "Connections".to_owned(),
            format!(
                "at most {} per environment, {} per tenant; {} channels each, {} bindings per \
                 channel",
                number(&limits["connections_per_environment"]),
                number(&limits["connections_per_tenant"]),
                number(&limits["channels_per_connection"]),
                number(&limits["bindings_per_channel"]),
            ),
        ],
        vec![
            "Rates".to_owned(),
            format!(
                "{} joins/s, {} events/s per connection",
                number(&limits["joins_per_second"]),
                number(&limits["events_per_second"]),
            ),
        ],
        vec![
            "Tokens".to_owned(),
            format!(
                "changes tokens live at most {} s; a resume replays at most {} events",
                number(&limits["token_ttl_max_seconds"]),
                number(&limits["replay_events"]),
            ),
        ],
    ];
    text.push_str(&columns(&rows));
    text.push('\n');
    if streams.is_empty() {
        text.push_str(
            "No database of the live deployment enables changes.realtime (opngw.yaml: \
             db.changes.realtime).\n",
        );
        return text;
    }
    let mut rows = vec![
        [
            "DATABASE",
            "ENGINE",
            "STATUS",
            "CONNECTIONS",
            "SUBSCRIPTIONS",
            "TABLES",
        ]
        .map(ToOwned::to_owned)
        .to_vec(),
    ];
    for stream in streams {
        let realtime = &stream["realtime"];
        let tables: Vec<&str> = realtime["tables"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut status = str_of(realtime, "status").to_owned();
        if let Some(error) = realtime["error"].as_str() {
            let _ = write!(status, " ({error})");
        }
        rows.push(vec![
            str_of(stream, "resource").to_owned(),
            str_of(stream, "engine").to_owned(),
            status,
            number(&realtime["connections"]),
            number(&realtime["subscriptions"]),
            if tables.is_empty() {
                "(every captured table)".to_owned()
            } else {
                tables.join(",")
            },
        ]);
    }
    text.push_str(&columns(&rows));
    text
}

fn connections_text(name: &str, page: &Value) -> String {
    let connections = page["connections"].as_array().cloned().unwrap_or_default();
    if connections.is_empty() {
        return format!("{name} has no open realtime connections on this control plane.\n");
    }
    let mut rows = vec![
        [
            "ID",
            "SUBJECT",
            "CONNECTED",
            "CHANNELS",
            "SUBSCRIPTIONS",
            "DROPPED",
            "DATABASES",
        ]
        .map(ToOwned::to_owned)
        .to_vec(),
    ];
    for c in &connections {
        let resources: Vec<&str> = c["resources"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        rows.push(vec![
            str_of(c, "id").to_owned(),
            c["subject"].as_str().unwrap_or("(anon)").to_owned(),
            str_of(c, "connected_at").to_owned(),
            number(&c["channels"]),
            number(&c["subscriptions"]),
            number(&c["dropped"]),
            if resources.is_empty() {
                "-".to_owned()
            } else {
                resources.join(",")
            },
        ]);
    }
    let mut text = columns(&rows);
    if let Some(cursor) = page["cursor"].as_str() {
        let _ = writeln!(text, "More: --cursor {cursor}");
    }
    text
}

// --- listen -------------------------------------------------------------------------------

/// The changes token `listen` issued itself, renewed before it expires.
const ISSUED_TTL: u64 = 600;
/// Renew an issued token this long before it expires.
const RENEW_MARGIN: u64 = 60;
/// Phoenix heartbeat interval (the server closes after 60 s without one).
const HEARTBEAT: Duration = Duration::from_secs(25);

/// What a close code of the realtime listener means (opngw ADR-0170 §3).
fn close_message(code: u16, reason: &str) -> String {
    let what = match code {
        4000 => "the server missed the heartbeats",
        4001 => "the connection was closed by an operator",
        4003 => "the environment's realtime public key was rotated; run again to use the new key",
        4008 => "the connection did not read its frames in time (slow consumer)",
        4009 => "the channel was not joined in time",
        1006 => "the connection broke",
        _ => "the server closed the connection",
    };
    if reason.is_empty() {
        format!("{what} (close {code})")
    } else {
        format!("{what} (close {code} {reason})")
    }
}

/// A Phoenix vsn 2.0.0 frame: `[join_ref, ref, topic, event, payload]`.
fn phoenix(
    join_ref: Option<&str>,
    reference: &str,
    topic: &str,
    event: &str,
    payload: &Value,
) -> String {
    json!([join_ref, reference, topic, event, payload]).to_string()
}

/// The `phx_join` payload of `args` with `token`.
fn join_payload(args: &ListenArgs, token: Option<&str>) -> Value {
    let event = args.event.to_uppercase();
    let bindings: Vec<Value> = args
        .tables
        .iter()
        .map(|table| {
            let mut binding = json!({ "event": event, "schema": args.schema, "table": table });
            if let Some(filter) = &args.filter {
                binding["filter"] = json!(filter);
            }
            binding
        })
        .collect();
    let mut opngw = json!({ "database": args.database });
    if let Some(after) = &args.after {
        opngw["after"] = json!(after);
    }
    let mut payload = json!({
        "config": {
            "postgres_changes": bindings,
            "broadcast": { "self": false, "ack": false },
            "presence": { "key": "" },
            "private": false,
            "opngw": opngw,
        },
    });
    if let Some(token) = token {
        payload["access_token"] = json!(token);
    }
    payload
}

/// Issues a changes token for `listen`.
async fn issue(target: &Target, realtime: &str, claims: &Value) -> Result<(String, u64), Error> {
    let body = json!({ "claims": claims, "ttl": ISSUED_TTL });
    match target
        .client
        .call::<Value>(Method::POST, &format!("{realtime}/tokens"), Some(&body))
        .await
    {
        Ok(issued) => Ok((str_of(&issued, "token").to_owned(), ISSUED_TTL)),
        Err(Error::Api(StatusCode::FORBIDDEN, message)) => Err(Error::Usage(format!(
            "{message}: issuing a changes token needs deploy access to the application; pass \
             --access-token with a directory access token or a changes token from the \
             application's backend"
        ))),
        Err(e) => Err(e),
    }
}

fn line(out: &mut dyn Write, text: &str) -> Result<(), Error> {
    writeln!(out, "{text}")
        .and_then(|()| out.flush())
        .map_err(|e| Error::Io("output".into(), e))
}

/// Subscribes as `args` says and prints events to `out` (one JSON object per line: the
/// event's `data`) and what happens to `err` until `stop` completes (Ctrl-C: a clean end) or
/// the server ends the subscription (an error).
#[allow(clippy::too_many_lines)] // one loop over the protocol
pub(crate) async fn listen(
    target: &Target,
    environment: &str,
    args: &ListenArgs,
    stop: impl std::future::Future<Output = ()>,
    (out, err): (&mut dyn Write, &mut dyn Write),
) -> Result<(), Error> {
    let realtime = format!("{}/realtime/changes", environment_base(target, environment));
    let settings: Value = target
        .client
        .call(Method::GET, &realtime, None::<&()>)
        .await?;
    let Some(url) = settings["url"].as_str().filter(|u| !u.is_empty()) else {
        return Err(Error::Usage(
            "the installation serves no realtime WebSocket (no [realtime] hosts)".into(),
        ));
    };
    let public_key = str_of(&settings, "public_key").to_owned();
    let claims = args.claims.as_deref().map(claims_of).transpose()?;
    // Renewed by this command while it runs: only a token it issued.
    let issues = args.access_token.is_none() && !args.anon;
    let (token, mut renew_in) = match (&args.access_token, issues) {
        (Some(token), _) => (Some(token.clone()), None),
        (None, true) => {
            let (token, ttl) =
                issue(target, &realtime, claims.as_ref().unwrap_or(&json!({}))).await?;
            line(
                err,
                &format!(
                    "Issued a changes token for {} ({environment}), claims {}, renewed every {} s.",
                    target.app.name,
                    claims.as_ref().unwrap_or(&json!({})),
                    ttl - RENEW_MARGIN
                ),
            )?;
            (Some(token), Some(Duration::from_secs(ttl - RENEW_MARGIN)))
        }
        (None, false) => (None, None),
    };
    let address = format!(
        "{}/websocket?apikey={}&vsn=2.0.0",
        url.trim_end_matches('/'),
        enc(&public_key)
    );
    let mut socket = websocket::connect(&target.client, &address).await?;
    let topic = format!("realtime:opngw-cli-{}", std::process::id());
    let join_ref = "1";
    let mut reference: u64 = 1;
    socket.send(phoenix(
        Some(join_ref),
        "1",
        &topic,
        "phx_join",
        &join_payload(args, token.as_deref()),
    ));
    let mut heartbeat =
        tokio::time::interval_at(tokio::time::Instant::now() + HEARTBEAT, HEARTBEAT);
    let far = Duration::from_hours(24 * 365);
    let renew = tokio::time::sleep(renew_in.unwrap_or(far));
    tokio::pin!(renew);
    tokio::pin!(stop);
    let mut joined = false;
    let mut last_notice: Option<(String, String)> = None;
    loop {
        let incoming = tokio::select! {
            () = &mut stop => {
                socket.send(phoenix(Some(join_ref), &(reference + 1).to_string(), &topic, "phx_leave", &json!({})));
                socket.close(1000, "");
                line(err, "Stopped.")?;
                return Ok(());
            }
            _ = heartbeat.tick() => {
                reference += 1;
                socket.send(phoenix(None, &reference.to_string(), "phoenix", "heartbeat", &json!({})));
                continue;
            }
            () = &mut renew, if renew_in.is_some() => {
                let (fresh, ttl) =
                    issue(target, &realtime, claims.as_ref().unwrap_or(&json!({}))).await?;
                reference += 1;
                socket.send(phoenix(Some(join_ref), &reference.to_string(), &topic, "access_token", &json!({ "access_token": fresh })));
                renew_in = Some(Duration::from_secs(ttl - RENEW_MARGIN));
                renew.as_mut().reset(tokio::time::Instant::now() + renew_in.unwrap_or(far));
                continue;
            }
            incoming = socket.recv() => incoming,
        };
        let text = match incoming {
            Incoming::Text(text) => text,
            Incoming::Closed(code, reason) => {
                return Err(Error::Realtime(close_message(code, &reason)));
            }
        };
        let Some([_, _, frame_topic, event, payload]) = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.as_array().cloned())
            .and_then(|a| <[Value; 5]>::try_from(a).ok())
        else {
            line(
                err,
                &format!("Skipped a frame that is not vsn 2.0.0: {text}"),
            )?;
            continue;
        };
        if frame_topic.as_str() != Some(topic.as_str()) {
            // Heartbeat replies.
            continue;
        }
        match event.as_str().unwrap_or_default() {
            "phx_reply" if !joined => {
                if payload["status"] == "ok" {
                    joined = true;
                    let tables = args.tables.join(", ");
                    line(
                        err,
                        &format!(
                            "Joined: {} {} of {} ({}, {environment}); events follow as JSON lines. Ctrl-C ends.",
                            args.event.to_uppercase(),
                            tables,
                            args.database,
                            target.app.name
                        ),
                    )?;
                } else {
                    let reason = payload["response"]["reason"]
                        .as_str()
                        .map_or_else(|| payload["response"].to_string(), ToOwned::to_owned);
                    socket.close(1000, "");
                    return Err(Error::Realtime(format!(
                        "the server refused the subscription: {reason}"
                    )));
                }
            }
            "phx_reply" => {
                if payload["status"] != "ok" {
                    line(
                        err,
                        &format!("The server answered an error: {}", payload["response"]),
                    )?;
                }
            }
            "postgres_changes" => {
                let data = &payload["data"];
                line(out, &data.to_string())?;
            }
            "system" => {
                let code = str_of(&payload, "code").to_owned();
                let message = str_of(&payload, "message").to_owned();
                match code.as_str() {
                    "subscribed" => line(err, "Subscribed.")?,
                    "refetch" => line(
                        err,
                        &format!(
                            "Refetch ({}): events were missed; an application reloads its data \
                             now. Listening continues from the head.",
                            payload["reason"].as_str().unwrap_or("unknown")
                        ),
                    )?,
                    "rate_limited" => line(
                        err,
                        &format!(
                            "Rate limited: {} events dropped (more than 100 per second).",
                            number(&payload["dropped"])
                        ),
                    )?,
                    "token_expired" if issues => {
                        let (fresh, ttl) =
                            issue(target, &realtime, claims.as_ref().unwrap_or(&json!({}))).await?;
                        reference += 1;
                        socket.send(phoenix(
                            Some(join_ref),
                            &reference.to_string(),
                            &topic,
                            "access_token",
                            &json!({ "access_token": fresh }),
                        ));
                        renew_in = Some(Duration::from_secs(ttl - RENEW_MARGIN));
                        renew
                            .as_mut()
                            .reset(tokio::time::Instant::now() + renew_in.unwrap_or(far));
                        line(err, "The token expired; sent a new one.")?;
                    }
                    "token_expired" => line(
                        err,
                        "The access token expired: the server closes the channel within 30 s; run \
                         again with a new --access-token.",
                    )?,
                    _ => line(
                        err,
                        &format!(
                            "{}: {}",
                            if code.is_empty() { "system" } else { &code },
                            if message.is_empty() {
                                payload.to_string()
                            } else {
                                message.clone()
                            }
                        ),
                    )?,
                }
                last_notice = Some((code, message));
            }
            "phx_close" => {
                socket.close(1000, "");
                let why = match &last_notice {
                    Some((code, message)) if !matches!(code.as_str(), "subscribed" | "refetch") => {
                        format!("{code}: {message}")
                    }
                    _ => "no reason given".to_owned(),
                };
                return Err(Error::Realtime(format!(
                    "the server closed the subscription ({why})"
                )));
            }
            "phx_error" => {
                return Err(Error::Realtime(
                    "the server's channel failed (phx_error); run again".into(),
                ));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_join_names_bindings_database_and_cursor() {
        let args = ListenArgs {
            database: "app".into(),
            tables: vec!["todos".into(), "lists".into()],
            schema: "public".into(),
            event: "insert".into(),
            filter: Some("owner=eq.u1".into()),
            after: Some("c42".into()),
            access_token: None,
            claims: None,
            anon: false,
            scope: EnvScope {
                app: None,
                environment: None,
            },
        };
        let payload = join_payload(&args, Some("tok"));
        assert_eq!(
            payload["config"]["postgres_changes"],
            json!([
                { "event": "INSERT", "schema": "public", "table": "todos", "filter": "owner=eq.u1" },
                { "event": "INSERT", "schema": "public", "table": "lists", "filter": "owner=eq.u1" },
            ])
        );
        assert_eq!(
            payload["config"]["opngw"],
            json!({ "database": "app", "after": "c42" })
        );
        assert_eq!(payload["access_token"], "tok");
        assert!(join_payload(&args, None).get("access_token").is_none());
    }

    #[test]
    fn close_codes_say_what_happened() {
        assert_eq!(
            close_message(4001, "kicked"),
            "the connection was closed by an operator (close 4001 kicked)"
        );
        assert!(close_message(4003, "key_rotated").contains("rotated"));
        assert!(close_message(4008, "").contains("slow consumer"));
        assert_eq!(
            close_message(1000, ""),
            "the server closed the connection (close 1000)"
        );
    }

    #[test]
    fn claims_must_be_an_object() {
        assert_eq!(
            claims_of(r#"{"sub":"u1"}"#).unwrap(),
            json!({ "sub": "u1" })
        );
        assert!(matches!(claims_of("[1]"), Err(Error::Usage(_))));
        assert!(matches!(claims_of("sub=u1"), Err(Error::Usage(_))));
    }

    // --- against a fake API and a fake realtime listener ----------------------------------

    use crate::Client;
    use crate::project::Application;
    use crate::testing::{Fake, Seen};
    use crate::websocket::tests::{OP_CLOSE, OP_TEXT, client_frame, handshake, server_frame};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;

    const REALTIME: &str = "/tenants/t1/applications/a1/environments/production/realtime/changes";

    fn target(url: &str) -> Target {
        Target {
            client: Client::new(url, "opngw_rt_test", None).unwrap(),
            tenant: "t1".into(),
            app: Application {
                id: "a1".into(),
                name: "shop".into(),
                components: Vec::new(),
                environments: vec!["production".into()],
                manifest: None,
            },
            root: std::env::temp_dir(),
        }
    }

    /// The fake API: realtime settings whose WebSocket is at `ws`, and an issued token.
    fn api(ws: String) -> Fake {
        Fake::start(
            move |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
                ("GET", REALTIME) => (
                    200,
                    json!({
                        "public_key": "rtpk_test", "token_version": 1,
                        "created_at": "2026-12-08T09:00:00Z", "url": ws, "limits": {},
                    })
                    .to_string(),
                ),
                ("POST", path) if path == format!("{REALTIME}/tokens") => (
                    201,
                    json!({
                        "token": "rtct_issued", "expires_at": "2026-12-08T10:10:00Z",
                        "public_key": "rtpk_test",
                    })
                    .to_string(),
                ),
                ("POST", path) if path == format!("{REALTIME}/key") => (
                    200,
                    json!({ "public_key": "rtpk_new", "token_version": 1 }).to_string(),
                ),
                _ => (
                    404,
                    json!({ "error": "not_found", "message": "unexpected" }).to_string(),
                ),
            },
        )
    }

    async fn send(stream: &mut TcpStream, frame: &Value) {
        stream
            .write_all(&server_frame(OP_TEXT, frame.to_string().as_bytes()))
            .await
            .unwrap();
    }

    /// Reads the client's next text frame as JSON (skipping heartbeats).
    async fn receive(stream: &mut TcpStream) -> (u8, Value) {
        loop {
            let (opcode, payload) = client_frame(stream).await;
            if opcode != OP_TEXT {
                return (opcode, Value::Null);
            }
            let frame: Value = serde_json::from_slice(&payload).unwrap();
            if frame[2] != "phoenix" {
                return (opcode, frame);
            }
        }
    }

    fn args(tables: &[&str]) -> ListenArgs {
        ListenArgs {
            database: "app".into(),
            tables: tables.iter().map(|t| (*t).to_owned()).collect(),
            schema: "public".into(),
            event: "*".into(),
            filter: None,
            after: None,
            access_token: None,
            claims: None,
            anon: false,
            scope: EnvScope {
                app: None,
                environment: None,
            },
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one conversation with the listener
    async fn listen_prints_events_refetch_and_fails_on_a_kick() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = format!("ws://{}/realtime/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = handshake(&mut stream).await;
            let (_, join) = receive(&mut stream).await;
            let topic = join[2].clone();
            send(
                &mut stream,
                &json!([join[0], join[1], topic, "phx_reply",
                    { "status": "ok", "response": { "postgres_changes": [{ "id": 1 }] } }]),
            )
            .await;
            send(
                &mut stream,
                &json!([join[0], null, topic, "system", {
                    "status": "ok", "extension": "postgres_changes", "channel": "x",
                    "code": "subscribed", "message": "Subscribed to PostgreSQL",
                }]),
            )
            .await;
            send(
                &mut stream,
                &json!([join[0], null, topic, "postgres_changes", {
                    "ids": [1],
                    "data": {
                        "schema": "public", "table": "todos", "type": "INSERT",
                        "commit_timestamp": "2026-12-08T09:00:00Z",
                        "record": { "id": 1, "title": "milk" }, "old_record": null,
                        "columns": [], "errors": null, "cursor": "c1",
                    },
                }]),
            )
            .await;
            send(
                &mut stream,
                &json!([join[0], null, topic, "system", {
                    "status": "ok", "extension": "postgres_changes", "channel": "x",
                    "code": "refetch", "reason": "cursor_expired",
                    "message": "events were missed; reload the data",
                }]),
            )
            .await;
            let mut close = 4001u16.to_be_bytes().to_vec();
            close.extend_from_slice(b"kicked");
            stream
                .write_all(&server_frame(OP_CLOSE, &close))
                .await
                .unwrap();
            let (opcode, _) = receive(&mut stream).await;
            assert_eq!(opcode, OP_CLOSE);
            (request, join)
        });
        let fake = api(ws);
        let target = target(&fake.url);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = listen(
            &target,
            "production",
            &args(&["todos"]),
            std::future::pending(),
            (&mut out, &mut err),
        )
        .await;
        let message = result.unwrap_err().to_string();
        assert_eq!(
            message,
            "the connection was closed by an operator (close 4001 kicked)"
        );
        let (request, join) = server.await.unwrap();
        // The public key names the environment; the token travels in the join only.
        let first = request.lines().next().unwrap();
        assert_eq!(
            first,
            "GET /realtime/v1/websocket?apikey=rtpk_test&vsn=2.0.0 HTTP/1.1"
        );
        assert!(
            !request.to_lowercase().contains("authorization"),
            "{request}"
        );
        assert_eq!(join[3], "phx_join");
        assert!(join[2].as_str().unwrap().starts_with("realtime:"));
        assert_eq!(join[4]["access_token"], "rtct_issued");
        assert_eq!(
            join[4]["config"]["postgres_changes"],
            json!([{ "event": "*", "schema": "public", "table": "todos" }])
        );
        assert_eq!(join[4]["config"]["opngw"], json!({ "database": "app" }));
        // An operator's token: issued for 600 s with the default claims.
        let body: Value =
            serde_json::from_str(&fake.body(&format!("POST {REALTIME}/tokens")).unwrap()).unwrap();
        assert_eq!(body, json!({ "claims": {}, "ttl": 600 }));
        let out = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1, "{out}");
        let event: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(event["record"], json!({ "id": 1, "title": "milk" }));
        assert_eq!(event["cursor"], "c1");
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("Joined: * todos of app"), "{err}");
        assert!(err.contains("Subscribed."), "{err}");
        assert!(err.contains("Refetch (cursor_expired)"), "{err}");
        // The token is never printed.
        assert!(
            !err.contains("rtct_issued") && !out.contains("rtct_issued"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn listen_with_a_token_reports_a_refused_join_and_ends_on_stop() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws = format!("ws://{}/realtime/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // First connection: the join is refused.
            let (mut stream, _) = listener.accept().await.unwrap();
            handshake(&mut stream).await;
            let (_, join) = receive(&mut stream).await;
            send(
                &mut stream,
                &json!([join[0], join[1], join[2], "phx_reply",
                    { "status": "error", "response": { "reason": "unknown_table: nope" } }]),
            )
            .await;
            let tokens = vec![join[4]["access_token"].clone()];
            // Second connection: joined, then the listener is stopped.
            let (mut stream, _) = listener.accept().await.unwrap();
            handshake(&mut stream).await;
            let (_, join) = receive(&mut stream).await;
            send(
                &mut stream,
                &json!([join[0], join[1], join[2], "phx_reply",
                    { "status": "ok", "response": { "postgres_changes": [] } }]),
            )
            .await;
            let (_, leave) = receive(&mut stream).await;
            let (opcode, _) = receive(&mut stream).await;
            (tokens, join, leave[3].clone(), opcode)
        });
        let fake = api(ws);
        let target = target(&fake.url);
        let mut wanted = args(&["nope"]);
        wanted.access_token = Some("at_given".into());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let result = listen(
            &target,
            "production",
            &wanted,
            std::future::pending(),
            (&mut out, &mut err),
        )
        .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "the server refused the subscription: unknown_table: nope"
        );
        let mut wanted = args(&["todos"]);
        wanted.anon = true;
        wanted.after = Some("c7".into());
        let stop = tokio::time::sleep(Duration::from_millis(300));
        listen(&target, "production", &wanted, stop, (&mut out, &mut err))
            .await
            .unwrap();
        let (tokens, join, leave, opcode) = server.await.unwrap();
        assert_eq!(tokens, vec![json!("at_given")]);
        assert!(join[4].get("access_token").is_none(), "{join}");
        assert_eq!(join[4]["config"]["opngw"]["after"], "c7");
        assert_eq!(leave, "phx_leave");
        assert_eq!(opcode, OP_CLOSE);
        // A given token or anon: nothing is issued.
        assert!(
            !fake.requests().iter().any(|r| r.starts_with("POST")),
            "{:?}",
            fake.requests()
        );
        assert!(String::from_utf8(err).unwrap().ends_with("Stopped.\n"));
    }

    #[tokio::test]
    async fn a_terminal_answer_decides_a_rotation() {
        let fake = api("ws://127.0.0.1:9/realtime/v1".into());
        let target = target(&fake.url);
        let rotate = || {
            Command::Realtime(RealtimeCommand::Key(KeyCommand::Rotate {
                scope: EnvScope {
                    app: None,
                    environment: None,
                },
                yes: false,
                json: false,
            }))
        };
        let mut no = std::io::Cursor::new(b"n\n".to_vec());
        let mut prompt = Prompt {
            input: Some(&mut no),
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        run(&target, rotate(), &mut prompt, &mut out, &mut err)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("[y/N] Nothing changed.\n"), "{text}");
        assert!(fake.requests().is_empty(), "{:?}", fake.requests());
        let mut yes = std::io::Cursor::new(b"y\n".to_vec());
        let mut prompt = Prompt {
            input: Some(&mut yes),
        };
        let mut out = Vec::new();
        run(&target, rotate(), &mut prompt, &mut out, &mut err)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("New public key of shop (production): rtpk_new"),
            "{text}"
        );
        assert_eq!(fake.requests(), vec![format!("POST {REALTIME}/key")]);
    }
}
