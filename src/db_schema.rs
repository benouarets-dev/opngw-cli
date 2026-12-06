//! `opngw db schema|index|fk|rls|policy|branch|regions`: the structure of a database and the
//! table editor's generated statements (opngw ADR-0126 addendum), manual database branches
//! (opngw ADR-0120 addendum) and the regions of the database nodes (opngw ADR-0125 addendum).
//! Every change prints its statements; `--dry-run` only shows them.

use std::fmt::Write as _;
use std::io::Write;

use clap::{Args, Subcommand};
use http::Method;
use serde_json::{Value, json};

use crate::db::{database_id, enc, line, str_of};
use crate::{Client, Error};

/// A SQLite database (name or id), or with `--postgres` a PostgreSQL instance (its id).
#[derive(Debug, Args)]
pub(crate) struct Target {
    /// Database name or id; with `--postgres` the instance id (`opngw db ls --postgres`).
    pub database: String,
    #[arg(long)]
    pub postgres: bool,
}

#[derive(Debug, Subcommand)]
pub(crate) enum IndexCommand {
    /// Create an index (`--unique`, partial with `--where`, PostgreSQL `--method`).
    Create {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        table: String,
        /// Key columns, comma separated.
        #[arg(long, value_delimiter = ',', required = true)]
        columns: Vec<String>,
        /// Default `<table>_<columns>_idx` (`_key` when unique).
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        unique: bool,
        /// The partial index's `WHERE` expression.
        #[arg(long = "where")]
        predicate: Option<String>,
        /// PostgreSQL: btree, hash, gin, gist, spgist or brin.
        #[arg(long)]
        method: Option<String>,
        /// PostgreSQL schema (default public).
        #[arg(long)]
        schema: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Rename an index (PostgreSQL).
    Rename {
        /// Instance id.
        instance: String,
        name: String,
        new_name: String,
        #[arg(long, default_value = "public")]
        schema: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Drop an index.
    Drop {
        #[command(flatten)]
        target: Target,
        name: String,
        /// `main` for SQLite; default public for PostgreSQL.
        #[arg(long)]
        schema: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
}

/// A foreign key's definition.
#[derive(Debug, Args)]
pub(crate) struct KeyDefinition {
    /// The key's columns, comma separated.
    #[arg(long, value_delimiter = ',', required = true)]
    columns: Vec<String>,
    /// The referenced table.
    #[arg(long)]
    references: String,
    /// The referenced columns (default: its primary key).
    #[arg(long, value_delimiter = ',')]
    references_columns: Vec<String>,
    /// The referenced table's schema (default: the key's).
    #[arg(long)]
    references_schema: Option<String>,
    /// `no_action`, `restrict`, `cascade`, `set_null` or `set_default`.
    #[arg(long)]
    on_delete: Option<String>,
    #[arg(long)]
    on_update: Option<String>,
}

impl KeyDefinition {
    fn reference(&self) -> Value {
        json!({ "schema": self.references_schema, "table": self.references,
                "columns": self.references_columns })
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum ForeignKeyCommand {
    /// Add a foreign key (PostgreSQL).
    Add {
        /// Instance id.
        instance: String,
        #[arg(long)]
        table: String,
        /// Default `<table>_<columns>_fkey`.
        #[arg(long)]
        name: Option<String>,
        #[command(flatten)]
        key: KeyDefinition,
        #[arg(long, default_value = "public")]
        schema: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Change a foreign key: dropped and added with the new definition in one statement.
    Alter {
        instance: String,
        table: String,
        name: String,
        /// A new name.
        #[arg(long)]
        rename: Option<String>,
        #[command(flatten)]
        key: KeyDefinition,
        #[arg(long, default_value = "public")]
        schema: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Drop a foreign key.
    Drop {
        instance: String,
        table: String,
        name: String,
        #[arg(long, default_value = "public")]
        schema: String,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum PolicyCommand {
    /// Create a row level security policy (PostgreSQL).
    Create {
        instance: String,
        #[arg(long)]
        table: String,
        #[arg(long)]
        name: String,
        /// all (default), select, insert, update or delete.
        #[arg(long)]
        command: Option<String>,
        #[arg(long)]
        restrictive: bool,
        /// Role names, comma separated (default public); `opngw db schema` shows the instance's.
        #[arg(long, value_delimiter = ',')]
        roles: Vec<String>,
        #[arg(long)]
        using: Option<String>,
        #[arg(long)]
        with_check: Option<String>,
        #[arg(long, default_value = "public")]
        schema: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Change a policy's roles, expressions or name.
    Alter {
        instance: String,
        table: String,
        name: String,
        #[arg(long)]
        rename: Option<String>,
        #[arg(long, value_delimiter = ',')]
        roles: Option<Vec<String>>,
        #[arg(long)]
        using: Option<String>,
        #[arg(long)]
        with_check: Option<String>,
        #[arg(long, default_value = "public")]
        schema: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Drop a policy.
    Drop {
        instance: String,
        table: String,
        name: String,
        #[arg(long, default_value = "public")]
        schema: String,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum BranchCommand {
    /// List the manual branches of a database.
    #[command(visible_alias = "list")]
    Ls {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        json: bool,
    },
    /// Branch a database of an application environment: `--mode schema` (default), `copy` or
    /// `empty`.
    Create {
        #[command(flatten)]
        target: Target,
        name: String,
        #[arg(long)]
        mode: Option<String>,
    },
    /// Remove a manual branch with its database.
    #[command(visible_alias = "delete")]
    Rm {
        #[command(flatten)]
        target: Target,
        name: String,
    },
}

/// The API base of a target: `…/databases/{id}` or `…/postgres/{instance}`.
async fn base(client: &Client, tenant: &str, target: &Target) -> Result<String, Error> {
    Ok(if target.postgres {
        format!("/tenants/{tenant}/postgres/{}", enc(&target.database))
    } else {
        let id = database_id(client, tenant, &target.database).await?;
        format!("/tenants/{tenant}/databases/{id}")
    })
}

fn postgres(tenant: &str, instance: &str) -> String {
    format!("/tenants/{tenant}/postgres/{}", enc(instance))
}

/// Prints a change's statements and whether they ran.
fn change(out: &mut dyn Write, answer: &Value) -> Result<(), Error> {
    line(out, str_of(answer, "sql"))?;
    if answer["applied"] == true {
        line(
            out,
            &format!(
                "-- applied ({:.1} ms)",
                answer["duration_ms"].as_f64().unwrap_or(0.0)
            ),
        )
    } else {
        line(out, "-- dry run: nothing applied")
    }
}

fn dry(path: &str, dry_run: bool) -> String {
    if dry_run {
        format!("{path}?dry_run=true")
    } else {
        path.to_owned()
    }
}

fn names(list: &Value) -> String {
    list.as_array()
        .into_iter()
        .flatten()
        .map(|v| v.as_str().unwrap_or("(expression)"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The structure of a schema as text.
fn describe(out: &mut dyn Write, schema: &Value) -> Result<(), Error> {
    if let Some(roles) = schema["roles"].as_object() {
        line(
            out,
            &format!(
                "roles: owner {}, app {}",
                roles["owner"].as_str().unwrap_or(""),
                roles["app"].as_str().unwrap_or("")
            ),
        )?;
    }
    for table in schema["tables"].as_array().into_iter().flatten() {
        let security = match table["row_security"].as_object() {
            Some(rls) if rls["forced"] == true => "  [row level security, forced]",
            Some(rls) if rls["enabled"] == true => "  [row level security]",
            _ => "",
        };
        line(
            out,
            &format!(
                "{}.{} ({}){security}",
                str_of(table, "schema"),
                str_of(table, "name"),
                str_of(table, "kind")
            ),
        )?;
        for column in table["columns"].as_array().into_iter().flatten() {
            let mut text = format!(
                "  {:<24} {}",
                str_of(column, "name"),
                column["type"].as_str().unwrap_or("")
            );
            if column["primary_key"] == true {
                text.push_str(" PRIMARY KEY");
            }
            if column["nullable"] == false {
                text.push_str(" NOT NULL");
            }
            if let Some(default) = column["default"].as_str() {
                let _ = write!(text, " DEFAULT {default}");
            }
            line(out, &text)?;
        }
        for index in table["indexes"].as_array().into_iter().flatten() {
            let mut text = format!(
                "  index {}{} ({})",
                str_of(index, "name"),
                if index["unique"] == true {
                    " unique"
                } else {
                    ""
                },
                names(&index["columns"])
            );
            if let Some(predicate) = index["predicate"].as_str() {
                let _ = write!(text, " WHERE {predicate}");
            }
            line(out, &text)?;
        }
        for key in table["foreign_keys"].as_array().into_iter().flatten() {
            let target = &key["references"];
            line(
                out,
                &format!(
                    "  fk {}({}) -> {}.{}({}) on delete {}, on update {}",
                    key["name"].as_str().unwrap_or(""),
                    names(&key["columns"]),
                    str_of(target, "schema"),
                    str_of(target, "table"),
                    names(&target["columns"]),
                    str_of(key, "on_delete"),
                    str_of(key, "on_update")
                ),
            )?;
        }
        for policy in table["policies"].as_array().into_iter().flatten() {
            let mut text = format!(
                "  policy {:?} {}{} to {}",
                str_of(policy, "name"),
                str_of(policy, "command"),
                if policy["permissive"] == false {
                    " restrictive"
                } else {
                    ""
                },
                names(&policy["roles"])
            );
            if let Some(using) = policy["using"].as_str() {
                let _ = write!(text, " using {using}");
            }
            if let Some(check) = policy["with_check"].as_str() {
                let _ = write!(text, " with check {check}");
            }
            line(out, &text)?;
        }
    }
    if schema["truncated"] == true {
        line(out, "(more than 500 tables: pass --table)")?;
    }
    Ok(())
}

/// `opngw db schema`.
pub(crate) async fn schema(
    client: &Client,
    tenant: &str,
    (target, schema, table, json): (&Target, Option<&str>, Option<&str>, bool),
    out: &mut dyn Write,
) -> Result<(), Error> {
    let mut query = Vec::new();
    if let Some(schema) = schema {
        query.push(format!("schema={}", enc(schema)));
    }
    if let Some(table) = table {
        query.push(format!("table={}", enc(table)));
    }
    let answer: Value = client
        .call(
            Method::GET,
            &format!(
                "{}/editor/schema?{}",
                base(client, tenant, target).await?,
                query.join("&")
            ),
            None::<&()>,
        )
        .await?;
    if json {
        return line(out, &answer.to_string());
    }
    describe(out, &answer)
}

/// `opngw db index`.
pub(crate) async fn index(
    client: &Client,
    tenant: &str,
    command: IndexCommand,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let answer: Value = match command {
        IndexCommand::Create {
            target,
            table,
            columns,
            name,
            unique,
            predicate,
            method,
            schema,
            dry_run,
        } => {
            let body = json!({ "schema": schema, "table": table, "name": name,
                "columns": columns, "unique": unique, "where": predicate, "method": method,
                "dry_run": dry_run });
            client
                .call(
                    Method::POST,
                    &format!("{}/editor/indexes", base(client, tenant, &target).await?),
                    Some(&body),
                )
                .await?
        }
        IndexCommand::Rename {
            instance,
            name,
            new_name,
            schema,
            dry_run,
        } => {
            client
                .call(
                    Method::PATCH,
                    &format!(
                        "{}/editor/indexes/{}/{}",
                        postgres(tenant, &instance),
                        enc(&schema),
                        enc(&name)
                    ),
                    Some(&json!({ "name": new_name, "dry_run": dry_run })),
                )
                .await?
        }
        IndexCommand::Drop {
            target,
            name,
            schema,
            dry_run,
        } => {
            let schema =
                schema.unwrap_or_else(|| if target.postgres { "public" } else { "main" }.into());
            let path = format!(
                "{}/editor/indexes/{}/{}",
                base(client, tenant, &target).await?,
                enc(&schema),
                enc(&name)
            );
            client
                .call(Method::DELETE, &dry(&path, dry_run), None::<&()>)
                .await?
        }
    };
    change(out, &answer)
}

/// `opngw db fk`.
pub(crate) async fn foreign_key(
    client: &Client,
    tenant: &str,
    command: ForeignKeyCommand,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let answer: Value = match command {
        ForeignKeyCommand::Add {
            instance,
            table,
            name,
            key,
            schema,
            dry_run,
        } => {
            let body = json!({ "schema": schema, "table": table, "name": name,
                "columns": key.columns, "references": key.reference(),
                "on_delete": key.on_delete, "on_update": key.on_update, "dry_run": dry_run });
            client
                .call(
                    Method::POST,
                    &format!("{}/editor/foreign-keys", postgres(tenant, &instance)),
                    Some(&body),
                )
                .await?
        }
        ForeignKeyCommand::Alter {
            instance,
            table,
            name,
            rename,
            key,
            schema,
            dry_run,
        } => {
            let body = json!({ "name": rename, "columns": key.columns,
                "references": key.reference(), "on_delete": key.on_delete,
                "on_update": key.on_update, "dry_run": dry_run });
            client
                .call(
                    Method::PATCH,
                    &format!(
                        "{}/editor/foreign-keys/{}/{}/{}",
                        postgres(tenant, &instance),
                        enc(&schema),
                        enc(&table),
                        enc(&name)
                    ),
                    Some(&body),
                )
                .await?
        }
        ForeignKeyCommand::Drop {
            instance,
            table,
            name,
            schema,
            dry_run,
        } => {
            let path = format!(
                "{}/editor/foreign-keys/{}/{}/{}",
                postgres(tenant, &instance),
                enc(&schema),
                enc(&table),
                enc(&name)
            );
            client
                .call(Method::DELETE, &dry(&path, dry_run), None::<&()>)
                .await?
        }
    };
    change(out, &answer)
}

/// `opngw db rls`.
pub(crate) async fn row_security(
    client: &Client,
    tenant: &str,
    (instance, table, schema): (&str, &str, &str),
    (enabled, forced, dry_run): (bool, Option<bool>, bool),
    out: &mut dyn Write,
) -> Result<(), Error> {
    let answer: Value = client
        .call(
            Method::PUT,
            &format!(
                "{}/editor/tables/{}/{}/row-security",
                postgres(tenant, instance),
                enc(schema),
                enc(table)
            ),
            Some(&json!({ "enabled": enabled, "forced": forced, "dry_run": dry_run })),
        )
        .await?;
    change(out, &answer)
}

/// `opngw db policy`.
pub(crate) async fn policy(
    client: &Client,
    tenant: &str,
    command: PolicyCommand,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let answer: Value = match command {
        PolicyCommand::Create {
            instance,
            table,
            name,
            command,
            restrictive,
            roles,
            using,
            with_check,
            schema,
            dry_run,
        } => {
            let body = json!({ "schema": schema, "table": table, "name": name,
                "command": command, "permissive": !restrictive, "roles": roles,
                "using": using, "with_check": with_check, "dry_run": dry_run });
            client
                .call(
                    Method::POST,
                    &format!("{}/editor/policies", postgres(tenant, &instance)),
                    Some(&body),
                )
                .await?
        }
        PolicyCommand::Alter {
            instance,
            table,
            name,
            rename,
            roles,
            using,
            with_check,
            schema,
            dry_run,
        } => {
            let body = json!({ "name": rename, "roles": roles, "using": using,
                "with_check": with_check, "dry_run": dry_run });
            client
                .call(
                    Method::PATCH,
                    &format!(
                        "{}/editor/policies/{}/{}/{}",
                        postgres(tenant, &instance),
                        enc(&schema),
                        enc(&table),
                        enc(&name)
                    ),
                    Some(&body),
                )
                .await?
        }
        PolicyCommand::Drop {
            instance,
            table,
            name,
            schema,
            dry_run,
        } => {
            let path = format!(
                "{}/editor/policies/{}/{}/{}",
                postgres(tenant, &instance),
                enc(&schema),
                enc(&table),
                enc(&name)
            );
            client
                .call(Method::DELETE, &dry(&path, dry_run), None::<&()>)
                .await?
        }
    };
    change(out, &answer)
}

fn branch_line(branch: &Value) -> String {
    let reach = branch["database_id"]
        .as_str()
        .or_else(|| branch["postgres_instance"].as_str())
        .unwrap_or("-");
    let mut text = format!(
        "{}\t{}\t{}\t{}\t{}",
        str_of(branch, "name"),
        str_of(branch, "mode"),
        str_of(branch, "status"),
        reach,
        str_of(branch, "created_at")
    );
    if let Some(message) = branch["message"].as_str() {
        let _ = write!(text, "\t{message}");
    }
    text
}

/// `opngw db branch`.
pub(crate) async fn branch(
    client: &Client,
    tenant: &str,
    command: BranchCommand,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        BranchCommand::Ls { target, json } => {
            let page: Value = client
                .call(
                    Method::GET,
                    &format!("{}/branches", base(client, tenant, &target).await?),
                    None::<&()>,
                )
                .await?;
            for branch in page["branches"].as_array().into_iter().flatten() {
                let text = if json {
                    branch.to_string()
                } else {
                    branch_line(branch)
                };
                line(out, &text)?;
            }
            Ok(())
        }
        BranchCommand::Create { target, name, mode } => {
            let made: Value = client
                .call(
                    Method::POST,
                    &format!("{}/branches", base(client, tenant, &target).await?),
                    Some(&json!({ "name": name, "mode": mode })),
                )
                .await?;
            line(out, &branch_line(&made))?;
            line(
                out,
                "-- the branch is being made; `opngw db branch ls` shows when it is ready",
            )
        }
        BranchCommand::Rm { target, name } => {
            let _: Value = client
                .call(
                    Method::DELETE,
                    &format!(
                        "{}/branches/{}",
                        base(client, tenant, &target).await?,
                        enc(&name)
                    ),
                    None::<&()>,
                )
                .await?;
            line(out, &format!("removed branch {name}"))
        }
    }
}

/// `opngw db regions`.
pub(crate) async fn regions(
    client: &Client,
    tenant: &str,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let answer: Value = client
        .call(
            Method::GET,
            &format!("/tenants/{tenant}/databases/regions"),
            None::<&()>,
        )
        .await?;
    if json {
        return line(out, &answer.to_string());
    }
    let default = answer["default_region"].as_str();
    for region in answer["regions"].as_array().into_iter().flatten() {
        let name = str_of(region, "region");
        line(
            out,
            &format!(
                "{name}\t{} nodes{}",
                region["nodes"].as_u64().unwrap_or(0),
                if Some(name) == default {
                    "\t(default primary)"
                } else {
                    ""
                }
            ),
        )?;
    }
    let without = answer["nodes_without_region"].as_u64().unwrap_or(0);
    if without > 0 {
        line(out, &format!("(no region)\t{without} nodes"))?;
    }
    Ok(())
}
