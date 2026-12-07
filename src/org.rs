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
    let Command::Delete { org, cascade, yes } = command;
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
