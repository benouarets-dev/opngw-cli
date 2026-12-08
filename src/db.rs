//! `opngw db`: databases of the tenant (opngw ADR-0065, ADR-0068): SQLite databases with their
//! read replicas by region (opngw ADR-0125 addendum), and the advisors and query logs of SQLite
//! databases and PostgreSQL instances (opngw ADR-0125 addendum); the structure, table editor
//! statements and manual branches in [`crate::db_schema`].

use std::io::Write;

use clap::Subcommand;
use http::Method;
use serde_json::{Value, json};

use crate::db_schema::{BranchCommand, ForeignKeyCommand, IndexCommand, PolicyCommand, Target};
use crate::{Client, Error};

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// List the SQLite databases, or with `--postgres` the PostgreSQL instances (their ids).
    #[command(visible_alias = "list")]
    Ls {
        #[arg(long)]
        postgres: bool,
        /// One JSON object per line.
        #[arg(long)]
        json: bool,
    },
    /// Show a SQLite database's read replication, or change it: `--mode auto|disabled` and the
    /// regions with replicas (`--regions eu,us`; `--regions ''` for every region).
    Replication {
        /// Database name or id.
        database: String,
        #[arg(long)]
        mode: Option<String>,
        #[arg(long, value_delimiter = ',')]
        regions: Option<Vec<String>>,
    },
    /// Where a SQLite database lives: its primary and replicas with region and lag.
    Replicas {
        /// Database name or id.
        database: String,
        #[arg(long)]
        json: bool,
    },
    /// Security and performance findings of a SQLite database, or with `--postgres` of a
    /// PostgreSQL instance (missing indexes, unused and duplicate indexes, row level security).
    Advisors {
        /// Database name or id; with `--postgres` the instance id.
        database: String,
        #[arg(long)]
        postgres: bool,
        /// `security` or `performance`.
        #[arg(long)]
        category: Option<String>,
        /// `error`, `warn` or `info`.
        #[arg(long)]
        level: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// The statements a PostgreSQL instance spends its time on (`pg_stat_statements`).
    QueryStats {
        /// Instance id (`opngw db ls --postgres`).
        instance: String,
        /// `total` (default), `mean`, `calls` or `max`.
        #[arg(long, default_value = "total")]
        order: String,
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// The slow-query log of a PostgreSQL instance: five-minute windows whose mean time reached
    /// 100 ms (or `--min-mean-ms`), newest first, kept seven days.
    QueryLogs {
        /// Instance id (`opngw db ls --postgres`).
        instance: String,
        #[arg(long)]
        min_mean_ms: Option<f64>,
        /// Only windows after this time (RFC 3339).
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
        #[arg(long)]
        json: bool,
    },
    /// The structure of a SQLite database, or with `--postgres` of a PostgreSQL schema: tables,
    /// columns, indexes, foreign keys, row level security and policies.
    Schema {
        #[command(flatten)]
        target: Target,
        /// PostgreSQL schema (default public).
        #[arg(long)]
        schema: Option<String>,
        /// Only this table.
        #[arg(long)]
        table: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Create, rename (PostgreSQL) and drop indexes; `--dry-run` only shows the statement.
    #[command(subcommand)]
    Index(IndexCommand),
    /// Add, change and drop foreign keys of a PostgreSQL instance.
    #[command(subcommand)]
    Fk(ForeignKeyCommand),
    /// Turn row level security of a PostgreSQL table on or off (`--force` also for its owner).
    #[command(group(clap::ArgGroup::new("state").required(true).args(["enable", "disable"])))]
    Rls {
        /// Instance id.
        instance: String,
        table: String,
        #[arg(long)]
        enable: bool,
        #[arg(long)]
        disable: bool,
        #[arg(long, conflicts_with = "no_force")]
        force: bool,
        #[arg(long)]
        no_force: bool,
        #[arg(long, default_value = "public")]
        schema: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Create, change and drop row level security policies of a PostgreSQL instance.
    #[command(subcommand)]
    Policy(PolicyCommand),
    /// Manual branches of an application's database, without a preview.
    #[command(subcommand)]
    Branch(BranchCommand),
    /// Change streams of an application environment (opngw ADR-0128): realtime changes
    /// pushed to browsers (ADR-0170) and a debugging listener.
    #[command(subcommand)]
    Changes(crate::db_changes::Command),
    /// The regions of the database nodes (for `replication --regions`).
    Regions {
        #[arg(long)]
        json: bool,
    },
}

/// Percent-encodes everything but unreserved characters (RFC 3986).
pub(crate) fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub(crate) fn line(out: &mut dyn Write, text: &str) -> Result<(), Error> {
    writeln!(out, "{text}").map_err(|e| Error::Io("output".into(), e))
}

pub(crate) fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

/// Whether `text` is a UUID in its hyphenated form (database ids are; names have no 8-4-4-4-12
/// hex groups).
fn is_uuid(text: &str) -> bool {
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The id of the SQLite database `database` (a name or an id).
pub(crate) async fn database_id(
    client: &Client,
    tenant: &str,
    database: &str,
) -> Result<String, Error> {
    if is_uuid(database) {
        return Ok(database.to_owned());
    }
    let page: Value = client
        .call(
            Method::GET,
            &format!("/tenants/{tenant}/databases?q={}&limit=200", enc(database)),
            None::<&()>,
        )
        .await?;
    page["databases"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["name"] == database)
        .and_then(|d| d["id"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| Error::Usage(format!("no database {database:?}")))
}

fn advisor_query(category: Option<&str>, level: Option<&str>) -> String {
    let mut query = vec!["limit=500".to_owned()];
    if let Some(category) = category {
        query.push(format!("category={}", enc(category)));
    }
    if let Some(level) = level {
        query.push(format!("level={}", enc(level)));
    }
    query.join("&")
}

/// Runs an `opngw db` command.
///
/// # Errors
///
/// A database is unknown, or the API refused or is not reachable.
#[allow(clippy::too_many_lines)]
pub(crate) async fn run(
    client: &Client,
    tenant: &str,
    command: Command,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        Command::Schema {
            target,
            schema,
            table,
            json,
        } => {
            crate::db_schema::schema(
                client,
                tenant,
                (&target, schema.as_deref(), table.as_deref(), json),
                out,
            )
            .await
        }
        Command::Index(command) => crate::db_schema::index(client, tenant, command, out).await,
        Command::Fk(command) => crate::db_schema::foreign_key(client, tenant, command, out).await,
        Command::Rls {
            instance,
            table,
            enable,
            disable: _,
            force,
            no_force,
            schema,
            dry_run,
        } => {
            let forced = match (force, no_force) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            };
            crate::db_schema::row_security(
                client,
                tenant,
                (&instance, &table, &schema),
                (enable, forced, dry_run),
                out,
            )
            .await
        }
        Command::Policy(command) => crate::db_schema::policy(client, tenant, command, out).await,
        Command::Branch(command) => crate::db_schema::branch(client, tenant, command, out).await,
        Command::Regions { json } => crate::db_schema::regions(client, tenant, json, out).await,
        // An application's environment: dispatched with the project commands.
        Command::Changes(_) => Err(Error::Usage(
            "`opngw db changes` acts on an application (--app or the link)".into(),
        )),
        Command::Ls { postgres, json } => {
            let (path, key) = if postgres {
                (format!("/tenants/{tenant}/postgres?limit=200"), "instances")
            } else {
                (
                    format!("/tenants/{tenant}/databases?limit=200"),
                    "databases",
                )
            };
            let page: Value = client.call(Method::GET, &path, None::<&()>).await?;
            for item in page[key].as_array().into_iter().flatten() {
                let text = if json {
                    item.to_string()
                } else if postgres {
                    format!(
                        "{}\t{}\t{}\t{}",
                        str_of(item, "id"),
                        str_of(item, "resource"),
                        item["environment"].as_str().unwrap_or("-"),
                        item["state"].as_str().unwrap_or("-")
                    )
                } else {
                    format!(
                        "{}\t{}\t{}\t{}",
                        str_of(item, "name"),
                        str_of(item, "id"),
                        str_of(item, "kind"),
                        item["read_replication"]["mode"].as_str().unwrap_or("")
                    )
                };
                line(out, &text)?;
            }
            Ok(())
        }
        Command::Replication {
            database,
            mode,
            regions,
        } => {
            let id = database_id(client, tenant, &database).await?;
            let path = format!("/tenants/{tenant}/databases/{id}");
            let current: Value = client.call(Method::GET, &path, None::<&()>).await?;
            let answer: Value = if mode.is_none() && regions.is_none() {
                current
            } else {
                let mut replication = current["read_replication"].clone();
                if let Some(mode) = mode {
                    replication["mode"] = json!(mode);
                }
                if let Some(regions) = regions {
                    let regions: Vec<String> =
                        regions.into_iter().filter(|r| !r.is_empty()).collect();
                    replication["regions"] = json!(regions);
                }
                client
                    .call(
                        Method::PATCH,
                        &path,
                        Some(&json!({ "read_replication": replication })),
                    )
                    .await?
            };
            let replication = &answer["read_replication"];
            let regions: Vec<&str> = replication["regions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            line(
                out,
                &format!(
                    "{}: mode {}, primary region {}, replica regions {}",
                    str_of(&answer, "name"),
                    str_of(replication, "mode"),
                    replication["primary_region"]
                        .as_str()
                        .unwrap_or("(oldest node)"),
                    if regions.is_empty() {
                        "(every region)".to_owned()
                    } else {
                        regions.join(", ")
                    }
                ),
            )
        }
        Command::Replicas { database, json } => {
            let id = database_id(client, tenant, &database).await?;
            let page: Value = client
                .call(
                    Method::GET,
                    &format!("/tenants/{tenant}/databases/{id}/replicas?limit=200"),
                    None::<&()>,
                )
                .await?;
            for replica in page["replicas"].as_array().into_iter().flatten() {
                let text = if json {
                    replica.to_string()
                } else {
                    let status = &replica["status"];
                    format!(
                        "{}\t{}\t{}\tbookmark {}\tlag {} commits, {} ms",
                        str_of(replica, "role"),
                        str_of(replica, "node"),
                        replica["region"].as_str().unwrap_or("-"),
                        status["bookmark"].as_str().unwrap_or("-"),
                        status["lag_commits"].as_u64().unwrap_or(0),
                        status["lag_ms"].as_u64().unwrap_or(0)
                    )
                };
                line(out, &text)?;
            }
            Ok(())
        }
        Command::Advisors {
            database,
            postgres,
            category,
            level,
            json,
        } => {
            let base = if postgres {
                format!("/tenants/{tenant}/postgres/{}", enc(&database))
            } else {
                let id = database_id(client, tenant, &database).await?;
                format!("/tenants/{tenant}/databases/{id}")
            };
            let report: Value = client
                .call(
                    Method::GET,
                    &format!(
                        "{base}/advisors?{}",
                        advisor_query(category.as_deref(), level.as_deref())
                    ),
                    None::<&()>,
                )
                .await?;
            let findings = report["findings"].as_array().cloned().unwrap_or_default();
            if findings.is_empty() && !json {
                return line(out, "no findings");
            }
            for finding in findings {
                let text = if json {
                    finding.to_string()
                } else {
                    format!(
                        "{:<5}  {:<11}  {}\n       {}\n       {}",
                        str_of(&finding, "level").to_uppercase(),
                        str_of(&finding, "category"),
                        str_of(&finding, "name"),
                        str_of(&finding, "detail"),
                        str_of(&finding, "remediation")
                    )
                };
                line(out, &text)?;
            }
            Ok(())
        }
        Command::QueryStats {
            instance,
            order,
            limit,
            json,
        } => {
            let page: Value = client
                .call(
                    Method::GET,
                    &format!(
                        "/tenants/{tenant}/postgres/{}/query-stats?order={}&limit={limit}",
                        enc(&instance),
                        enc(&order)
                    ),
                    None::<&()>,
                )
                .await?;
            for statement in page["statements"].as_array().into_iter().flatten() {
                let text = if json {
                    statement.to_string()
                } else {
                    format!(
                        "{:>10.1} ms total  {:>9.1} ms mean  {:>8} calls  {}",
                        statement["total_ms"].as_f64().unwrap_or(0.0),
                        statement["mean_ms"].as_f64().unwrap_or(0.0),
                        statement["calls"].as_i64().unwrap_or(0),
                        str_of(statement, "query")
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                };
                line(out, &text)?;
            }
            Ok(())
        }
        Command::QueryLogs {
            instance,
            min_mean_ms,
            since,
            limit,
            json,
        } => {
            let mut query = vec![format!("limit={limit}")];
            if let Some(min) = min_mean_ms {
                query.push(format!("min_mean_ms={min}"));
            }
            if let Some(since) = since {
                query.push(format!("since={}", enc(&since)));
            }
            let query = query.join("&");
            let page: Value = client
                .call(
                    Method::GET,
                    &format!(
                        "/tenants/{tenant}/postgres/{}/query-logs?{query}",
                        enc(&instance)
                    ),
                    None::<&()>,
                )
                .await?;
            for entry in page["entries"].as_array().into_iter().flatten() {
                let text = if json {
                    entry.to_string()
                } else {
                    format!(
                        "{}  {:>9.1} ms mean  {:>6} calls  {}",
                        str_of(entry, "window_end"),
                        entry["mean_ms"].as_f64().unwrap_or(0.0),
                        entry["calls"].as_i64().unwrap_or(0),
                        str_of(entry, "query")
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                    )
                };
                line(out, &text)?;
            }
            Ok(())
        }
    }
}
