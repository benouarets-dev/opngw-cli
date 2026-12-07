//! `opngw org create`: a new organization owned by the person signed in, where the installation
//! lets people create them (`[organizations] self_service`, ADR-0165).
//!
//! `opngw org delete`: an organization goes with everything in it. The control plane lists
//! what still stands in the way (`GET /organizations/{org}/deletion`); `--cascade` removes it,
//! else the organization has to be empty. The person confirms by typing the organization's slug.

use std::fmt::Write as _;
use std::io::Write;

use clap::Subcommand;
use http::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::project::Prompt;
use crate::{Error, login, write};

/// `opngw org …`.
#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Create an organization; you become its owner. The installation must allow people to
    /// create organizations (platform administrators create them in the platform console).
    #[command(visible_alias = "new")]
    Create {
        /// Display name, e.g. "Acme GmbH".
        name: String,
        /// URL-safe identifier (a-z, 0-9, -); derived from the name when left out.
        #[arg(long)]
        slug: Option<String>,
        /// Print the created organization as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Delete an organization with its tenants, members, invitations, tokens and billing
    /// account. Only an owner of the organization or a platform administrator may. Applications,
    /// databases, buckets, managed DNS records, registry repositories, GitHub installations and
    /// verified domains stand in the way unless `--cascade` removes them too. Users stay.
    #[command(visible_alias = "rm")]
    Delete {
        /// Organization id or slug.
        org: String,
        /// Remove the organization's resources too (applications are stopped first); running it
        /// again continues a cascade that stopped midway.
        #[arg(long)]
        cascade: bool,
        /// Do not ask to type the organization's slug (needed without a terminal).
        #[arg(long, short)]
        yes: bool,
    },
}

/// What a deletion of the organization would remove (`GET /organizations/{org}/deletion`).
#[derive(Debug, Deserialize)]
struct Deletion {
    slug: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    blockers: Vec<Blocker>,
}

/// Resources of one kind that stand in the way.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Blocker {
    pub kind: String,
    pub count: u64,
}

#[derive(Debug, Serialize)]
struct NewOrganization<'a> {
    name: &'a str,
    slug: &'a str,
}

#[derive(Debug, Serialize)]
struct Confirmation<'a> {
    confirm: &'a str,
    cascade: bool,
}

/// Runs `opngw org …`.
pub(crate) async fn run(
    command: Command,
    options: &login::Options,
    dir: &std::path::Path,
    prompt: &mut Prompt<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (org, cascade, yes) = match command {
        Command::Create { name, slug, json } => {
            return create(options, dir, &name, slug.as_deref(), json, out).await;
        }
        Command::Delete { org, cascade, yes } => (org, cascade, yes),
    };
    let (client, id) = login::organization(options, dir, &org).await?;
    let path = format!("/organizations/{id}");
    let deletion: Deletion = client
        .call(Method::GET, &format!("{path}/deletion"), None::<&()>)
        .await
        .map_err(|e| explain(e, &org))?;
    let title = if deletion.name.is_empty() || deletion.name == deletion.slug {
        deletion.slug.clone()
    } else {
        format!("{} ({})", deletion.name, deletion.slug)
    };
    if deletion.blockers.is_empty() {
        write(out, &format!("Organization {title} is empty.\n"))?;
    } else {
        write(
            out,
            &format!(
                "Organization {title} still has:\n{}",
                listing(&deletion.blockers)
            ),
        )?;
        if !cascade {
            return Err(not_empty(&deletion.slug));
        }
    }
    if !yes {
        if !prompt.interactive() {
            return Err(Error::Usage(
                "pass --yes to delete without typing the organization's slug".into(),
            ));
        }
        let what = if deletion.blockers.is_empty() {
            "its tenants, members, invitations, tokens and billing account"
        } else {
            "everything listed above, its tenants, members, invitations, tokens and billing account"
        };
        write(
            out,
            &format!("This deletes {title} with {what}. It cannot be undone.\n"),
        )?;
        let answer = prompt.ask(
            &format!(
                "Type the organization's slug ({}) to confirm: ",
                deletion.slug
            ),
            out,
        )?;
        if answer != deletion.slug {
            return write(out, "Nothing deleted.\n");
        }
    }
    let body = Confirmation {
        confirm: &deletion.slug,
        cascade,
    };
    let _: Value = client
        .call(Method::DELETE, &path, Some(&body))
        .await
        .map_err(|e| explain(e, &deletion.slug))?;
    write(out, &format!("Deleted organization {title}.\n"))
}

/// `opngw org create`.
async fn create(
    options: &login::Options,
    dir: &std::path::Path,
    name: &str,
    slug: Option<&str>,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::Usage("name the organization".into()));
    }
    let slug = slug.map_or_else(|| slug_of(name), |s| s.trim().to_owned());
    if slug.is_empty() {
        return Err(Error::Usage(
            "the name gives no slug; pass --slug (a-z, 0-9, -)".into(),
        ));
    }
    let client = login::interactive(options, dir, "create organizations")?;
    let created: Value = client
        .call(
            Method::POST,
            "/organizations",
            Some(&NewOrganization { name, slug: &slug }),
        )
        .await
        .map_err(|e| refused(e, &slug))?;
    if json {
        let text =
            serde_json::to_string_pretty(&created).map_err(|e| Error::Document(e.to_string()))?;
        return write(out, &format!("{text}\n"));
    }
    let id = created["id"].as_str().unwrap_or_default();
    write(
        out,
        &format!("Created organization {name} ({slug}), id {id}. You are its owner.\n"),
    )
}

/// A slug from a display name: lower case, runs of anything but a-z and 0-9 become one `-`.
fn slug_of(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_end_matches('-')
        .chars()
        .take(63)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

/// Why the control plane did not create the organization, and what to do.
fn refused(error: Error, slug: &str) -> Error {
    let Error::Api(status, message) = error else {
        return error;
    };
    let hint = match status {
        StatusCode::FORBIDDEN
            if message.contains("organization_limit") || message.contains("per person") =>
        {
            "you own as many organizations as this installation allows".to_owned()
        }
        StatusCode::FORBIDDEN => "this installation does not let people create organizations; \
             a platform administrator creates them in the platform console"
            .to_owned(),
        StatusCode::CONFLICT => format!("the slug {slug} is taken; choose another with --slug"),
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_FOUND => {
            "this server cannot create organizations from the command line yet".to_owned()
        }
        _ => return Error::Api(status, message),
    };
    Error::Api(status, format!("{hint}: {message}"))
}

/// One line per kind: `  2 applications`.
pub(crate) fn listing(blockers: &[Blocker]) -> String {
    let mut text = String::new();
    for b in blockers {
        let _ = writeln!(text, "  {} {}", b.count, label(&b.kind, b.count));
    }
    text
}

/// A kind of resource in words; unknown kinds as they come.
fn label(kind: &str, count: u64) -> String {
    let (one, many) = match kind {
        "applications" => ("application", "applications"),
        "postgres" => ("PostgreSQL database", "PostgreSQL databases"),
        "databases" => ("SQLite database", "SQLite databases"),
        "buckets" => ("bucket", "buckets"),
        "managed_dns_records" => ("managed DNS record", "managed DNS records"),
        "registry_repositories" => ("registry repository", "registry repositories"),
        "github_installations" => ("GitHub installation", "GitHub installations"),
        "domains" => ("verified domain", "verified domains"),
        other => return other.replace('_', " "),
    };
    (if count == 1 { one } else { many }).to_owned()
}

fn not_empty(slug: &str) -> Error {
    Error::Usage(format!(
        "the organization is not empty; delete these first, or run `opngw org delete {slug} \
         --cascade` to remove them with it"
    ))
}

/// The server's refusals in terms of what to do next.
fn explain(error: Error, org: &str) -> Error {
    let Error::Api(status, message) = error else {
        return error;
    };
    let hint = match status {
        StatusCode::BAD_REQUEST => format!("the confirmation does not match the slug of {org}"),
        StatusCode::PAYMENT_REQUIRED => format!(
            "{org} is read-only for unpaid invoices; only a platform administrator can delete it \
             (from the platform console)"
        ),
        StatusCode::FORBIDDEN => format!(
            "only an owner of {org} or a platform administrator may delete the organization"
        ),
        StatusCode::NOT_FOUND => {
            format!("no organization {org:?} you can see; `opngw whoami` shows yours")
        }
        StatusCode::CONFLICT => return not_empty(org),
        _ => return Error::Api(status, message),
    };
    Error::Api(status, format!("{hint}: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blockers_read_as_words() {
        let blockers = [
            Blocker {
                kind: "applications".into(),
                count: 2,
            },
            Blocker {
                kind: "postgres".into(),
                count: 1,
            },
            Blocker {
                kind: "queue_consumers".into(),
                count: 3,
            },
        ];
        assert_eq!(
            listing(&blockers),
            "  2 applications\n  1 PostgreSQL database\n  3 queue consumers\n"
        );
    }

    #[test]
    fn slugs_come_from_names() {
        assert_eq!(slug_of("Acme GmbH"), "acme-gmbh");
        assert_eq!(slug_of("  Über -- Labs 2026! "), "ber-labs-2026");
        assert_eq!(slug_of("!!!"), "");
    }

    #[test]
    fn refusals_name_the_next_step() {
        let e = explain(Error::Api(StatusCode::CONFLICT, "not empty".into()), "acme");
        assert!(e.to_string().contains("--cascade"), "{e}");
        let e = explain(
            Error::Api(StatusCode::PAYMENT_REQUIRED, "billing read-only".into()),
            "acme",
        );
        assert!(e.to_string().contains("platform administrator"), "{e}");
        assert!(e.to_string().ends_with("(HTTP 402)"), "{e}");
    }
}
