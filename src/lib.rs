//! opngw command-line tool (PLAN §3.1, ADR-0089): one developer CLI. People sign in through the
//! browser (`opngw login`); pipelines use a management token (ADR-0034, `OPNGW_TOKEN`), which wins
//! over the stored login.
//!
//! ```text
//! opngw login                                  # the managed service at opngw.com
//! opngw login --server https://console.example.com   # a self-hosted installation
//! opngw whoami
//! opngw switch --tenant acme/staging
//! opngw registry setup registry.example.com     # docker push signs in through the browser
//! opngw registry repos
//! opngw registry tags shop/api
//! opngw registry delete shop/api@sha256:…
//! opngw logout
//!
//! opngw dev                                      # run it locally (wrangler dev), :8787
//! opngw link                                     # bind this directory to an application
//! opngw env ls
//! opngw env add SMTP_PASSWORD --env production   # value from stdin or a hidden prompt
//! opngw env pull                                 # variables into .env.local
//! opngw deploy --prod --wait                     # pushes a changed opngw.yaml first
//! opngw grants ls                                # management access waiting for approval
//! opngw grants approve ABCD-EFGH                 # the waiting deployment starts
//! opngw org delete acme --cascade                # asks to type the slug; --yes in scripts
//! opngw db changes realtime show -e production   # realtime changes: public key, limits, counts
//! opngw db changes realtime key rotate           # asks first; also tokens revoke, apply
//! opngw db changes listen app --table todos      # events as JSON lines (ADR-0170 debugging)
//! opngw login --platform --server https://platform.example.com   # platform admin, app-confirmed
//! opngw platform tenant delete acme/staging --at +2d             # suspended until then
//! opngw platform tenant delete acme/staging --cancel
//! opngw platform tenant delete acme/staging --now                # type the name, approve in the app
//! opngw platform deletions
//! opngw translate                                # opngw.yaml of a Workers project (wrangler.jsonc)
//! opngw logs --follow --since 1h
//! opngw logs --build
//! opngw unlink
//!
//! export OPNGW_URL=https://console.example.com OPNGW_TOKEN=opngw_pat_…   # pipelines
//! opngw config export -o opngw.yaml
//! opngw config apply -f opngw.yaml --dry-run
//! opngw config apply -f opngw.yaml --deploy
//! opngw audit export -o audit.jsonl
//! opngw audit verify -f audit.jsonl --public-key <base64>
//! opngw app validate -f opngw.yaml
//! opngw app import https://github.com/acme/shop --token-file token.txt
//! opngw app push -f opngw.yaml
//! printf %s "$DATABASE_URL" | opngw app secret set shop production database-url
//! opngw app deploy shop --environment production --image api=ghcr.io/acme/api@sha256:… --wait
//! opngw registry login registry.example.com
//! opngw storage ls media/photos/
//! opngw storage cp photo.jpg s3://media/photos/
//! opngw storage rm media/photos/photo.jpg
//! opngw email domains enable example.com --purpose both --dns auto --routing-subdomain in
//! opngw email sending enable mail.example.com --zone example.com
//! opngw email sending send --from shop@mail.example.com --to a@example.org --subject Hi --text Hi
//! ```

mod app;
pub mod client;
#[cfg(test)]
mod command_tests;
mod connect;
pub mod credential_helper;
mod db;
mod db_changes;
mod db_schema;
mod deploy;
mod deployments;
mod dev;
mod device;
mod email;
mod env;
mod environments;
mod grants;
mod login;
mod logs;
mod metrics;
pub mod node;
mod org;
mod platform;
mod profile;
mod project;
mod registry;
mod storage;
#[cfg(test)]
mod testing;
mod websocket;
pub mod wrangler;

/// Version of the command line tool; released on its own (benouarets-dev/opngw-cli).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use http::{Method, StatusCode};
use serde::Deserialize;

pub use client::Client;
pub use node::Node;

/// Why a command failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Invalid arguments or help/version output (printed by clap).
    #[error(transparent)]
    Args(#[from] clap::Error),
    /// Missing or invalid settings.
    #[error("{0}")]
    Usage(String),
    /// A file could not be read or written.
    #[error("{0}: {1}")]
    Io(String, std::io::Error),
    /// A configuration file is not valid YAML or JSON.
    #[error("{0}")]
    Document(String),
    /// The server could not be reached.
    #[error("{0}")]
    Http(String),
    /// The server rejected the request.
    #[error("{1} (HTTP {code})", code = .0.as_u16())]
    Api(StatusCode, String),
    /// An audit export does not verify.
    #[error("{0}")]
    Invalid(String),
    /// A deployment refused the Wrangler configuration (`422 wrangler_unsupported`, opngw
    /// ADR-0122): its error diagnostics.
    #[error("{}", wrangler::rejection(.0))]
    Wrangler(Vec<wrangler::Diagnostic>),
    /// A deployment waits for a person to approve what it asks for (`422 approval_required`,
    /// opngw ADR-0138): the server's message and the approvals.
    #[error("{0}")]
    Approval(String, Vec<client::Approval>),
    /// A realtime connection was refused or ended by the server (`opngw db changes listen`).
    #[error("{0}")]
    Realtime(String),
}

#[derive(Debug, Parser)]
#[command(name = "opngw", version = crate::VERSION, about = "opngw command-line tool")]
struct Cli {
    /// Address of the installation (console or management API), e.g.
    /// `https://console.example.com`; with `OPNGW_TOKEN` in pipelines.
    #[arg(long, env = "OPNGW_URL", global = true)]
    url: Option<String>,
    /// Management token (`opngw_pat_…`) for pipelines; wins over `opngw login`. Prefer the
    /// environment variable.
    #[arg(long, env = "OPNGW_TOKEN", hide_env_values = true, global = true)]
    token: Option<String>,
    /// Tenant to act on (id, slug or `<organization>/<tenant>`) instead of the one chosen with
    /// `opngw switch`.
    #[arg(long, env = "OPNGW_TENANT", global = true)]
    tenant: Option<String>,
    /// Additional CA certificates (PEM) for the server certificate.
    #[arg(long, env = "OPNGW_CA_FILE", global = true)]
    ca_file: Option<String>,
    /// Directory of opngw's own configuration (default `~/.config/opngw`).
    #[arg(long, env = "OPNGW_CONFIG_DIR", global = true, hide = true)]
    config_dir: Option<PathBuf>,
    /// Directory to act on instead of the current one (`link`, `deploy`, `translate`, `logs`,
    /// `env`).
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Sign in through the browser: confirm a code in the console; the login is remembered.
    Login {
        /// Address of the console (remembered); default: the managed service,
        /// `https://app.opngw.com`. Self-hosted installations pass their console, e.g.
        /// `https://console.example.com`.
        #[arg(long)]
        server: Option<String>,
        /// Only print the address to open.
        #[arg(long)]
        no_browser: bool,
        /// Sign in as platform admin at the platform console (`--server`): type the code there
        /// and confirm in the opngw app. The login is kept apart from the tenant login and ends
        /// after an hour without use, eight hours at most.
        #[arg(long)]
        platform: bool,
    },
    /// End the login and forget it.
    Logout {
        /// End the platform login instead.
        #[arg(long)]
        platform: bool,
    },
    /// Show who is signed in and the organization and tenant commands act on.
    Whoami {
        /// Show the platform login instead.
        #[arg(long)]
        platform: bool,
    },
    /// Choose the organization and tenant commands act on: `--tenant <id|slug>`, or from a list.
    Switch,
    /// Declarative configuration of the tenant.
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Audit log of the tenant: export and offline verification.
    #[command(subcommand)]
    Audit(AuditCommand),
    /// Applications hosted on opngw (PLAN §6.9).
    #[command(subcommand)]
    App(AppCommand),
    /// Image registry of the organization (ADR-0077): docker sign-in, repositories and tags.
    #[command(subcommand)]
    Registry(RegistryCommand),
    /// Bind this directory to an application (`.opngw/project.json`); `deploy`, `logs` and `env`
    /// then act on it.
    Link {
        /// Application name or id; else the one named in `./opngw.yaml` (or the Wrangler file's
        /// translation), or chosen from a list.
        #[arg(long)]
        app: Option<String>,
        /// Do not ask: link the application of `./opngw.yaml` (or the Wrangler file), creating it
        /// if needed.
        #[arg(long, short)]
        yes: bool,
        /// Print the link as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the application of this directory locally, like `wrangler dev`, without Docker:
    /// isolates in workerd, other components as processes, local bindings, a gateway on :8787
    /// and live reload (opngw ADR-0124).
    Dev(dev::Args),
    /// Remove the link of this directory.
    Unlink,
    /// Deploy the linked application; a changed `./opngw.yaml` is stored first. A Workers
    /// project without `opngw.yaml` is translated from its Wrangler file (nothing is written).
    /// Management access that needs approval prints a link and a code and waits for the
    /// decision (with `--json`: prints the approvals and exits non-zero).
    Deploy {
        /// Application name or id instead of the link.
        #[arg(long)]
        app: Option<String>,
        /// Environment from the manifest (default: its first).
        #[arg(long = "env", short = 'e', visible_alias = "environment")]
        environment: Option<String>,
        /// Deploy to the environment `production`.
        #[arg(long, conflicts_with = "environment")]
        prod: bool,
        /// Image of a component as `component=registry/name@sha256:…`; repeat per component.
        #[arg(long = "image")]
        images: Vec<String>,
        /// Follow the deployment until it is live and print its addresses (exit 1 if it fails).
        #[arg(long)]
        wait: bool,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the `opngw.yaml` a Workers project (`wrangler.jsonc`, `wrangler.json` or
    /// `wrangler.toml`, no `opngw.yaml`) deploys with, and what of it opngw cannot run. A dry
    /// run: `deploy` translates by itself, nothing is written without `--write`.
    Translate {
        /// Host of the Worker when the configuration has no `routes` (stands in for
        /// `workers.dev`).
        #[arg(long)]
        host: Option<String>,
        /// Write the result to `./opngw.yaml`; from then on it wins over the Wrangler file.
        #[arg(long)]
        write: bool,
        /// Replace an existing `./opngw.yaml` with `--write`.
        #[arg(long, requires = "write")]
        force: bool,
        /// Print the API's answer (manifest, Dockerfiles, diagnostics, mapping) as JSON.
        #[arg(long)]
        json: bool,
        /// Every directory of the repository with a Wrangler file (a monorepo): one section per
        /// directory with its path, application name, mapping and diagnostics; with `--write`
        /// each directory's `opngw.yaml`. Skips `.gitignore`d files, `node_modules`,
        /// `.wrangler` and build output.
        #[arg(long, conflicts_with = "host")]
        all: bool,
    },
    /// Output of the linked application's containers, or the build output of its newest
    /// deployment.
    Logs {
        /// Application name or id instead of the link.
        #[arg(long)]
        app: Option<String>,
        /// Environment from the manifest (default: its first).
        #[arg(long = "env", short = 'e', visible_alias = "environment")]
        environment: Option<String>,
        /// Only this component (default: all).
        #[arg(long, short)]
        component: Option<String>,
        /// Keep showing new lines (a running build until it ends).
        #[arg(long, short)]
        follow: bool,
        /// Only lines newer than this, e.g. `30s`, `15m`, `1h`, `2d`.
        #[arg(long)]
        since: Option<String>,
        /// Build output of the environment's newest deployment.
        #[arg(long)]
        build: bool,
        /// Lines per container to read (at most 1000).
        #[arg(long, default_value_t = 200)]
        tail: u32,
        /// One JSON object per line.
        #[arg(long)]
        json: bool,
    },
    /// Environments and pull request previews of the linked application, with branch, newest
    /// deployment and address (opngw ADR-0100).
    #[command(visible_alias = "envs")]
    Environments {
        /// Application name or id instead of the link.
        #[arg(long)]
        app: Option<String>,
        /// The API's answer as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Deployments of the linked application: the list with their commits, one with its builds,
    /// containers and DNS status, a redeployment or rollback, and the DNS sync of a live one
    /// (opngw ADR-0168 §3).
    #[command(subcommand, visible_alias = "deployment")]
    Deployments(deployments::Command),
    /// Secrets and variables of the linked application, per environment.
    #[command(subcommand)]
    Env(EnvCommand),
    /// Buckets of the object storage and their objects (opngw ADR-0105).
    #[command(subcommand)]
    Storage(StorageCommand),
    /// Databases: SQLite read replicas by region, advisors and PostgreSQL query logs (opngw
    /// ADR-0125), the structure and table editor (indexes, foreign keys, row level security,
    /// policies; ADR-0126), manual branches (ADR-0120) and realtime changes (ADR-0170).
    #[command(subcommand, visible_alias = "database")]
    Db(db::Command),
    /// Email Service: domain onboarding (opngw ADR-0133), sending domains and messages, like
    /// `wrangler email` (opngw ADR-0117).
    #[command(subcommand)]
    Email(email::Command),
    /// Management access of applications (opngw ADR-0138): approve or deny what a deployment
    /// asks for, rotate or revoke a grant's token.
    #[command(subcommand, visible_alias = "grant")]
    Grants(grants::Command),
    /// Organizations: delete one with what it holds.
    #[command(subcommand, visible_alias = "organization")]
    Org(org::Command),
    /// The whole installation, as platform admin with `opngw login --platform`: delete tenants
    /// on a date or now, list scheduled deletions.
    #[command(subcommand)]
    Platform(platform::Command),
}

#[derive(Debug, Subcommand)]
enum StorageCommand {
    /// List the buckets, or the objects and folders below `<bucket>[/<prefix>]`.
    #[command(visible_alias = "list")]
    Ls {
        /// `<bucket>[/<prefix>]` or `s3://<bucket>[/<prefix>]`; none: the buckets.
        path: Option<String>,
        /// One JSON object per line.
        #[arg(long)]
        json: bool,
    },
    /// Copy a local file (`-`: standard input) to `s3://<bucket>/<key>`, or an object to a file
    /// (`-`: standard output). Files larger than 8 MiB go up in parts.
    Cp { from: String, to: String },
    /// Remove an object.
    #[command(visible_alias = "remove")]
    Rm {
        /// `<bucket>/<key>` or `s3://<bucket>/<key>`.
        path: String,
    },
    /// Show a bucket's policy (public prefixes, signed URLs, CORS; opngw ADR-0127 addendum), or
    /// replace it with `--set <file>` (`-`: standard input).
    Policy {
        bucket: String,
        /// A JSON policy document to store instead of showing the current one.
        #[arg(long, value_name = "FILE")]
        set: Option<String>,
    },
    /// Print a signed URL for an object: anyone holding it may use it until it expires.
    #[command(visible_alias = "presign")]
    Sign {
        /// `<bucket>/<key>` or `s3://<bucket>/<key>`.
        path: String,
        /// `GET`, `HEAD`, `PUT` or `DELETE`.
        #[arg(long, short = 'X', default_value = "GET")]
        method: String,
        /// Lifetime in seconds (at most the bucket policy's maximum, up to 7 days).
        #[arg(long, default_value_t = 3600)]
        expires: u32,
        /// One JSON object instead of the bare URL.
        #[arg(long)]
        json: bool,
    },
    /// Revoke every signed URL of a bucket by replacing its signing key.
    RevokeSigned { bucket: String },
}

/// Which application and environment `opngw env` acts on.
#[derive(Debug, clap::Args)]
pub(crate) struct EnvScope {
    /// Application name or id instead of the link.
    #[arg(long)]
    app: Option<String>,
    /// Environment from the manifest (default: its first).
    #[arg(long = "env", short = 'e', visible_alias = "environment")]
    environment: Option<String>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum EnvCommand {
    /// List the secrets and variables the environment needs, and which are set (no secret
    /// values).
    #[command(visible_alias = "list")]
    Ls {
        #[command(flatten)]
        scope: EnvScope,
        /// Print the API's answer as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set a secret or variable; the value comes from standard input or a hidden prompt, never
    /// from an argument.
    Add {
        /// Name from the manifest.
        name: String,
        #[command(flatten)]
        scope: EnvScope,
    },
    /// Remove a secret, or a variable's value (its default applies again).
    #[command(visible_alias = "remove")]
    Rm {
        /// Name from the manifest.
        name: String,
        #[command(flatten)]
        scope: EnvScope,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
    /// Write the environment's variables to a dotenv file for local development (secret values
    /// are write-only and not included).
    Pull {
        /// File to write.
        #[arg(default_value = ".env.local")]
        file: PathBuf,
        #[command(flatten)]
        scope: EnvScope,
        /// Replace an existing file without asking.
        #[arg(long, short)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum RegistryCommand {
    /// Make opngw the docker CLI's credential helper for a registry: `docker push` and
    /// `docker pull` then sign in through the browser on first use.
    Setup {
        /// Registry host, e.g. `registry.example.com`.
        #[arg(env = "OPNGW_REGISTRY_HOST")]
        host: String,
        /// Directory for the `docker-credential-opngw` link (default: next to opngw, else
        /// `~/.local/bin`).
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        /// Configuration directory of the docker CLI (default `~/.docker`).
        #[arg(long, env = "DOCKER_CONFIG")]
        docker_config: Option<PathBuf>,
    },
    /// Sign the docker CLI in with a login confirmed in the browser; only a revocable refresh
    /// token is kept (in the docker credential helper, else `~/.docker/config.json`).
    Login {
        /// Registry host, e.g. `registry.example.com`.
        #[arg(env = "OPNGW_REGISTRY_HOST")]
        host: String,
        /// Only print the address to open.
        #[arg(long)]
        no_browser: bool,
        /// Configuration directory of the docker CLI (default `~/.docker`).
        #[arg(long, env = "DOCKER_CONFIG")]
        docker_config: Option<PathBuf>,
    },
    /// Revoke the login and remove it from the docker CLI.
    Logout {
        /// Registry host, e.g. `registry.example.com`.
        #[arg(env = "OPNGW_REGISTRY_HOST")]
        host: String,
        /// Configuration directory of the docker CLI (default `~/.docker`).
        #[arg(long, env = "DOCKER_CONFIG")]
        docker_config: Option<PathBuf>,
    },
    /// Repositories of the organization.
    Repos {
        /// Part of the path.
        #[arg(long, short = 'q', default_value = "")]
        search: String,
        #[arg(long, default_value_t = 0)]
        offset: i64,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// Tags of a repository with digest, size and creation time.
    Tags {
        /// Repository below the organization, e.g. `shop/api`.
        repository: String,
        #[arg(long, default_value_t = 0)]
        offset: i64,
        #[arg(long, default_value_t = 50)]
        limit: i64,
    },
    /// Delete a manifest (and every tag pointing to it): `<repository>@<digest|tag>`.
    Delete {
        /// E.g. `shop/api@sha256:…` or `shop/api@1.0`.
        reference: String,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum AppCommand {
    /// Connect the opngw app (or `--authenticator`) on your phone to your account: prints a
    /// one-time QR code to scan (5 minutes, once), then the number to pick in the app; waits
    /// until the phone is connected. Needs `opngw login`, not a token.
    Connect {
        /// Connect Authenticator instead of the opngw app.
        #[arg(long)]
        authenticator: bool,
        /// Print `{id, url, client, expires_at}` as JSON once, without a QR code or waiting.
        #[arg(long)]
        json: bool,
    },
    /// Check an application manifest (`opngw.yaml`) and report every problem with its line and
    /// column. Needs no server.
    Validate {
        /// Manifest file.
        #[arg(short, long, default_value = "opngw.yaml")]
        file: PathBuf,
    },
    /// Store the manifest: create the application named in it, or replace its manifest.
    Push {
        /// Manifest file.
        #[arg(short, long, default_value = "opngw.yaml")]
        file: PathBuf,
    },
    /// Create an application from a GitHub repository: reads its `opngw.yaml` and connects the
    /// repository, so deployments build the components from source.
    Import {
        /// HTTPS URL, e.g. `https://github.com/acme/shop`.
        repository: String,
        #[arg(long, default_value = "main")]
        branch: String,
        /// Directory of `opngw.yaml` inside the repository.
        #[arg(long, default_value = "")]
        path: String,
        /// File with a token for a private repository (read access to contents).
        #[arg(long)]
        token_file: Option<PathBuf>,
    },
    /// Secrets of an application (write-only).
    #[command(subcommand)]
    Secret(SecretCommand),
    /// Deploy the stored manifest to an environment.
    Deploy {
        /// Application name.
        application: String,
        /// Environment from the manifest.
        #[arg(short, long, default_value = "production")]
        environment: String,
        /// Image of a component as `component=registry/name@sha256:…`; repeat per component.
        #[arg(long = "image")]
        images: Vec<String>,
        /// Follow the deployment until it is live (exit 1 if it fails).
        #[arg(long)]
        wait: bool,
    },
    /// Requests, status classes and latency (p50/p95/p99) of an environment's routed components
    /// as the gateways count them: per component, then per step.
    Metrics {
        /// Application name.
        application: String,
        /// Environment from the manifest, or a preview such as `pr-12`.
        #[arg(short, long, default_value = "production")]
        environment: String,
        /// How far back from now, e.g. `30m`, `6h`, `7d` (default: 1h).
        #[arg(long, conflicts_with = "from")]
        since: Option<String>,
        /// Start as RFC 3339 or Unix seconds.
        #[arg(long)]
        from: Option<String>,
        /// End as RFC 3339 or Unix seconds (default: now).
        #[arg(long)]
        to: Option<String>,
        /// Time per step: seconds or `30s`, `5m`, `1h`, `1d` (rounded up to a minute, or to an
        /// hour for ranges older than 2 days).
        #[arg(long)]
        step: Option<String>,
        /// Only this component.
        #[arg(long)]
        component: Option<String>,
        /// Print the metrics as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum SecretCommand {
    /// Set a secret from standard input or a file.
    Set {
        /// Application name.
        application: String,
        /// Environment from the manifest.
        environment: String,
        /// Secret name the manifest references.
        name: String,
        /// Read the value from this file instead of standard input.
        #[arg(long)]
        from_file: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum AuditCommand {
    /// Write the tenant's audit records with their hashes as JSON Lines (to stdout without
    /// `--output`).
    Export {
        /// File to write.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Verify an audit export offline: record hashes, the chain (whole-log exports) and the signed
    /// checkpoints. Needs no server.
    Verify {
        /// Export file (JSON Lines).
        #[arg(short, long)]
        file: PathBuf,
        /// Public key (base64) of the control plane to trust; defaults to the key in the file.
        #[arg(long)]
        public_key: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Write the tenant's draft as YAML (to stdout without `--output`).
    Export {
        /// File to write.
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Make the draft match a YAML or JSON file; sections the file leaves out stay as they are.
    Apply {
        /// Configuration file.
        #[arg(short, long)]
        file: PathBuf,
        /// Only show what would change.
        #[arg(long)]
        dry_run: bool,
        /// Deploy the draft afterwards (needs the `config:deploy` scope).
        #[arg(long, conflicts_with = "dry_run")]
        deploy: bool,
    },
}

/// Changes of one kind of object.
#[derive(Debug, Deserialize)]
struct Changes {
    added: u64,
    changed: u64,
    removed: u64,
}

/// Changes per kind of object.
#[derive(Debug, Deserialize)]
struct DraftChanges {
    pools: Changes,
    apis: Changes,
    routes: Changes,
    rules: Changes,
    lists: Changes,
    waf: Changes,
}

impl DraftChanges {
    fn kinds(&self) -> [(&'static str, &Changes); 6] {
        [
            ("pools", &self.pools),
            ("apis", &self.apis),
            ("routes", &self.routes),
            ("rules", &self.rules),
            ("lists", &self.lists),
            ("waf", &self.waf),
        ]
    }

    fn any(&self) -> bool {
        self.kinds()
            .iter()
            .any(|(_, c)| c.added + c.changed + c.removed > 0)
    }
}

#[derive(Debug, Deserialize)]
struct ApplyResult {
    changes: DraftChanges,
}

#[derive(Debug, Deserialize)]
struct Pending {
    #[serde(flatten)]
    changes: DraftChanges,
    deployed_revision: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct Deployed {
    deployment: Revision,
}

#[derive(Debug, Deserialize)]
struct Revision {
    revision: i64,
}

/// The command line definition (checks of documented commands).
#[must_use]
pub fn command() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}

/// Runs the command line `args` (including the program name); output goes to `out`.
///
/// # Errors
///
/// Returns why the command failed; [`Error::Args`] also carries help and version output.
#[allow(clippy::too_many_lines)] // one dispatch over every command
pub async fn run<I, T>(args: I, out: &mut dyn Write) -> Result<(), Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::try_parse_from(args)?;
    if let Command::Audit(AuditCommand::Verify { file, public_key }) = &cli.command {
        return verify_audit(file, public_key.as_deref(), out);
    }
    if let Command::App(AppCommand::Validate { file }) = &cli.command {
        return validate_manifest(file, out);
    }
    let cwd = cli.cwd.map_or_else(std::env::current_dir, Ok);
    let cwd = cwd.map_err(|e| Error::Io("current directory".into(), e))?;
    if let Command::Unlink = &cli.command {
        return project::unlink(&cwd, out);
    }
    let dir = profile::dir(cli.config_dir.as_deref())?;
    let options = login::Options {
        url: cli.url,
        token: cli.token,
        tenant: cli.tenant,
        ca_file: cli.ca_file,
    };
    let command = match cli.command {
        Command::Login {
            server,
            no_browser,
            platform: true,
        } => {
            return platform::login(&options, server.as_deref(), !no_browser, &dir, out).await;
        }
        Command::Login {
            server, no_browser, ..
        } => {
            return login::login(&options, server.as_deref(), !no_browser, &dir, out).await;
        }
        Command::Logout { platform: true } => return platform::logout(&options, &dir, out).await,
        Command::Logout { .. } => return login::logout(&options, &dir, out).await,
        Command::Whoami { platform: true } => return platform::whoami(&options, &dir, out).await,
        Command::Whoami { .. } => return login::whoami(&options, &dir, out).await,
        Command::Platform(command) => {
            let stdin = std::io::stdin();
            let mut lock = stdin.is_terminal().then(|| stdin.lock());
            let mut prompt = project::Prompt {
                input: lock.as_mut().map(|l| l as &mut dyn std::io::BufRead),
            };
            return platform::run(command, &options, &dir, &mut prompt, out).await;
        }
        Command::Switch => {
            let stdin = std::io::stdin();
            if options.tenant.is_none() && !stdin.is_terminal() {
                return Err(Error::Usage("pass --tenant <id|slug>".into()));
            }
            return login::switch(&options, &dir, &mut stdin.lock(), out).await;
        }
        Command::Registry(command) => return run_registry(command, &options, &dir, out).await,
        Command::Dev(args) => return dev::run(args, &options, &dir, &cwd).await,
        Command::Grants(command) => {
            let stdin = std::io::stdin();
            let mut lock = stdin.is_terminal().then(|| stdin.lock());
            let mut prompt = project::Prompt {
                input: lock.as_mut().map(|l| l as &mut dyn std::io::BufRead),
            };
            return grants::run(command, &options, &dir, &mut prompt, out).await;
        }
        Command::Org(command) => {
            let stdin = std::io::stdin();
            let mut lock = stdin.is_terminal().then(|| stdin.lock());
            let mut prompt = project::Prompt {
                input: lock.as_mut().map(|l| l as &mut dyn std::io::BufRead),
            };
            return org::run(command, &options, &dir, &mut prompt, out).await;
        }
        project @ (Command::Link { .. }
        | Command::Deploy { .. }
        | Command::Translate { .. }
        | Command::Logs { .. }
        | Command::Environments { .. }
        | Command::Deployments(_)
        | Command::Db(db::Command::Changes(_))
        | Command::Env(_)) => {
            // Locked only on a terminal: `env add` reads a piped value from standard input.
            let stdin = std::io::stdin();
            let mut lock = stdin.is_terminal().then(|| stdin.lock());
            let mut prompt = project::Prompt {
                input: lock.as_mut().map(|l| l as &mut dyn std::io::BufRead),
            };
            return run_project(project, &options, (&dir, &cwd), &mut prompt, out).await;
        }
        other => other,
    };
    let connection = login::connect(&options, &dir).await?;
    let (client, tenant) = (connection.client, connection.tenant);
    let command = match command {
        Command::Config(command) => command,
        Command::Audit(AuditCommand::Export { output }) => {
            let lines = client
                .text(&format!("/tenants/{tenant}/audit/export"))
                .await?;
            return save(output.as_deref(), &lines, out);
        }
        Command::App(AppCommand::Connect {
            authenticator,
            json,
        }) => {
            let stdin = std::io::stdin();
            let mut lock = stdin.is_terminal().then(|| stdin.lock());
            let input = lock.as_mut().map(|l| l as &mut dyn std::io::BufRead);
            return connect::run(&client, authenticator, json, input, out).await;
        }
        Command::App(command) => return app::run(&client, &tenant, command, out).await,
        Command::Storage(command) => {
            return match command {
                StorageCommand::Ls { path, json } => {
                    storage::list(&client, &tenant, path.as_deref(), json, out).await
                }
                StorageCommand::Cp { from, to } => {
                    storage::copy(&client, &tenant, (&from, &to), out).await
                }
                StorageCommand::Rm { path } => storage::remove(&client, &tenant, &path, out).await,
                StorageCommand::Policy { bucket, set } => {
                    storage::policy(&client, &tenant, &bucket, set.as_deref(), out).await
                }
                StorageCommand::Sign {
                    path,
                    method,
                    expires,
                    json,
                } => storage::sign(&client, &tenant, &path, (&method, expires), json, out).await,
                StorageCommand::RevokeSigned { bucket } => {
                    storage::revoke(&client, &tenant, &bucket, out).await
                }
            };
        }
        Command::Email(command) => {
            return email::run_on_terminal(&client, &tenant, command, out).await;
        }
        Command::Db(command) => return db::run(&client, &tenant, command, out).await,
        _ => unreachable!("handled above"),
    };
    let path = format!("/tenants/{tenant}/config");
    match command {
        ConfigCommand::Export { output } => {
            let document: Node = client.call(Method::GET, &path, None::<&()>).await?;
            let yaml =
                serde_saphyr::to_string(&document).map_err(|e| Error::Document(e.to_string()))?;
            save(output.as_deref(), &yaml, out)?;
        }
        ConfigCommand::Apply {
            file,
            dry_run,
            deploy,
        } => {
            let document = read_document(&file)?;
            let query = if dry_run { "?dry_run=true" } else { "" };
            let result: ApplyResult = client
                .call(Method::PUT, &format!("{path}{query}"), Some(&document))
                .await?;
            report(out, &result.changes, dry_run)?;
            if deploy {
                deploy_draft(&client, &tenant, out).await?;
            }
        }
    }
    Ok(())
}

/// `link`, `deploy`, `translate`, `logs` and `env`: commands on one application (directory).
#[allow(clippy::too_many_lines)] // one arm per command
async fn run_project(
    command: Command,
    options: &login::Options,
    (dir, cwd): (&Path, &Path),
    prompt: &mut project::Prompt<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        Command::Link { app, yes, json } => {
            project::link(options, dir, cwd, (app.as_deref(), yes, json), prompt, out).await
        }
        Command::Deploy {
            app,
            environment,
            prod,
            images,
            wait,
            json,
        } => {
            let target = project::target(options, dir, cwd, app.as_deref()).await?;
            let request = deploy::Request {
                environment: environment.as_deref(),
                prod,
                images: &images,
                wait,
                json,
            };
            deploy::deploy(target, &request, out).await
        }
        Command::Translate {
            host,
            write,
            force,
            json,
            all,
        } => {
            let request = wrangler::Request {
                host: host.as_deref(),
                write,
                force,
                json,
                all,
            };
            wrangler::run(options, dir, cwd, &request, out).await
        }
        Command::Logs {
            app,
            environment,
            component,
            follow,
            since,
            build,
            tail,
            json,
        } => {
            let target = project::target(options, dir, cwd, app.as_deref()).await?;
            let request = logs::Request {
                environment: environment.as_deref(),
                component: component.as_deref(),
                follow,
                since: since.as_deref(),
                build,
                tail,
                json,
            };
            logs::logs(&target, &request, out).await
        }
        Command::Environments { app, json } => {
            let target = project::target(options, dir, cwd, app.as_deref()).await?;
            environments::list(&target, json, out).await
        }
        Command::Deployments(command) => {
            let target = project::target(options, dir, cwd, command.app()).await?;
            let stdin = std::io::stdin();
            let mut lock = stdin.is_terminal().then(|| stdin.lock());
            let mut prompt = project::Prompt {
                input: lock.as_mut().map(|l| l as &mut dyn std::io::BufRead),
            };
            deployments::run(&target, command, &mut prompt, out).await
        }
        Command::Db(db::Command::Changes(command)) => {
            let target = project::target(options, dir, cwd, command.scope().app.as_deref()).await?;
            db_changes::run(&target, command, prompt, out, &mut std::io::stderr()).await
        }
        Command::Env(command) => {
            let scope = match &command {
                EnvCommand::Ls { scope, .. }
                | EnvCommand::Add { scope, .. }
                | EnvCommand::Rm { scope, .. }
                | EnvCommand::Pull { scope, .. } => scope,
            };
            let target = project::target(options, dir, cwd, scope.app.as_deref()).await?;
            let environment = scope.environment.as_deref();
            match &command {
                EnvCommand::Ls { json, .. } => env::list(&target, environment, *json, out).await,
                EnvCommand::Add { name, .. } => {
                    let terminal = prompt.interactive();
                    env::add(
                        &target,
                        (name, environment),
                        || env::read_value(name, terminal),
                        out,
                    )
                    .await
                }
                EnvCommand::Rm { name, yes, .. } => {
                    env::remove(&target, (name, environment, *yes), prompt, out).await
                }
                EnvCommand::Pull { file, yes, .. } => {
                    let file = if file.is_absolute() {
                        file.clone()
                    } else {
                        cwd.join(file)
                    };
                    env::pull(&target, (&file, environment, *yes), prompt, out).await
                }
            }
        }
        _ => unreachable!("not a project command"),
    }
}

async fn run_registry(
    command: RegistryCommand,
    options: &login::Options,
    dir: &Path,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let ca_file = options.ca_file.as_deref();
    let dirs = |docker_config: Option<PathBuf>| -> Result<registry::Dirs, Error> {
        Ok(registry::Dirs {
            docker: registry::docker_dir(docker_config)?,
            opngw: dir.to_owned(),
        })
    };
    match command {
        RegistryCommand::Setup {
            host,
            bin_dir,
            docker_config,
        } => registry::setup(
            &registry::Target::parse(&host)?,
            &dirs(docker_config)?,
            bin_dir.as_deref(),
            out,
        ),
        RegistryCommand::Login {
            host,
            no_browser,
            docker_config,
        } => {
            registry::login(
                &registry::Target::parse(&host)?,
                !no_browser,
                &dirs(docker_config)?,
                ca_file,
                out,
            )
            .await
        }
        RegistryCommand::Logout {
            host,
            docker_config,
        } => {
            registry::logout(
                &registry::Target::parse(&host)?,
                &dirs(docker_config)?,
                ca_file,
                out,
            )
            .await
        }
        RegistryCommand::Repos {
            search,
            offset,
            limit,
        } => {
            let (connection, org) = organization(options, dir).await?;
            let page = registry::Page { offset, limit };
            registry::repos(&connection.client, &org, &search, page, out).await
        }
        RegistryCommand::Tags {
            repository,
            offset,
            limit,
        } => {
            let (connection, org) = organization(options, dir).await?;
            let path =
                registry::repository_path(&repository, connection.organization_slug.as_deref());
            let page = registry::Page { offset, limit };
            registry::tags(&connection.client, &org, &path, page, out).await
        }
        RegistryCommand::Delete { reference, yes } => {
            let (connection, org) = organization(options, dir).await?;
            let (repository, reference) = registry::split_reference(&reference)?;
            let path =
                registry::repository_path(repository, connection.organization_slug.as_deref());
            let digest = registry::resolve(&connection.client, &org, &path, reference).await?;
            if !yes {
                let stdin = std::io::stdin();
                if !stdin.is_terminal() {
                    return Err(Error::Usage("pass --yes to delete without asking".into()));
                }
                write(
                    out,
                    &format!("Delete {path}@{digest} and every tag pointing to it? [y/N] "),
                )?;
                let _ = out.flush();
                let mut line = String::new();
                stdin
                    .read_line(&mut line)
                    .map_err(|e| Error::Io("standard input".into(), e))?;
                if !matches!(line.trim(), "y" | "Y" | "yes") {
                    return write(out, "Nothing deleted.\n");
                }
            }
            registry::delete(&connection.client, &org, &path, &digest, out).await
        }
    }
}

/// The connection and the id of the tenant's organization.
async fn organization(
    options: &login::Options,
    dir: &Path,
) -> Result<(login::Connection, String), Error> {
    let connection = login::connect(options, dir).await?;
    let org = connection.organization.clone().ok_or_else(|| {
        Error::Usage("the tenant's organization is unknown; run `opngw switch`".into())
    })?;
    Ok((connection, org))
}

/// Runs `docker-credential-opngw <action>` (the docker CLI's credential helper protocol): input
/// from standard input, the answer (or the error) on standard output.
///
/// # Errors
///
/// Returns why the action failed; the caller prints it on standard output, where the docker CLI
/// reads it.
pub async fn credential_helper<I, T>(args: I, out: &mut dyn Write) -> Result<(), Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let action = args
        .get(1)
        .and_then(|a| a.to_str())
        .ok_or_else(|| Error::Usage("usage: docker-credential-opngw get|store|erase|list".into()))?
        .to_owned();
    let dir = profile::dir(
        std::env::var_os("OPNGW_CONFIG_DIR")
            .map(PathBuf::from)
            .as_deref(),
    )?;
    let ca_file = std::env::var("OPNGW_CA_FILE").ok();
    let mut terminal = credential_helper::terminal();
    credential_helper::run(
        &action,
        &dir,
        ca_file.as_deref(),
        &mut std::io::stdin().lock(),
        out,
        terminal.as_mut().map(|t| t as &mut dyn Write),
    )
    .await
}

/// Writes `text` to `file`, or to `out` without one.
fn save(file: Option<&Path>, text: &str, out: &mut dyn Write) -> Result<(), Error> {
    match file {
        Some(file) => {
            std::fs::write(file, text).map_err(|e| Error::Io(file.display().to_string(), e))
        }
        None => write(out, text),
    }
}

/// Verifies an audit export file and reports the result.
fn verify_audit(file: &Path, public_key: Option<&str>, out: &mut dyn Write) -> Result<(), Error> {
    use opngw_core::audit::ExportScope;
    let text =
        std::fs::read_to_string(file).map_err(|e| Error::Io(file.display().to_string(), e))?;
    let result =
        opngw_core::audit::verify_export(text.lines(), public_key).map_err(Error::Document)?;
    if let Some(problem) = result.problem {
        return Err(Error::Invalid(format!("{}: {problem}", file.display())));
    }
    let covers = match result.scope {
        ExportScope::Platform => "the whole log: chain and checkpoints intact",
        ExportScope::Organization | ExportScope::Tenant => {
            "every record matches its hash (the chain links across tenants; verify a whole-log export for it)"
        }
    };
    let mut text = format!(
        "{} records, {} checkpoints – {covers}.\n",
        result.records, result.checkpoints
    );
    if public_key.is_none() && result.checkpoints > 0 {
        text.push_str(
            "Note: the checkpoint key was taken from the file; pass --public-key to pin it.\n",
        );
    }
    write(out, &text)
}

fn validate_manifest(file: &Path, out: &mut dyn Write) -> Result<(), Error> {
    let text =
        std::fs::read_to_string(file).map_err(|e| Error::Io(file.display().to_string(), e))?;
    match opngw_core::manifest::parse(&text) {
        Ok(manifest) => {
            let components: Vec<String> = manifest
                .components
                .iter()
                .map(|c| format!("{} ({})", c.name, c.kind.as_str()))
                .collect();
            let environments: Vec<&str> = manifest
                .environments
                .iter()
                .map(|e| e.name.as_str())
                .collect();
            write(
                out,
                &format!(
                    "{}: application {} is valid\n  components: {}\n  environments: {}\n",
                    file.display(),
                    manifest.name,
                    components.join(", "),
                    environments.join(", ")
                ),
            )
        }
        Err(problems) => {
            for problem in &problems {
                write(out, &format!("{}:{problem}\n", file.display()))?;
            }
            Err(Error::Invalid(format!(
                "{}: {} problem{}",
                file.display(),
                problems.len(),
                if problems.len() == 1 { "" } else { "s" }
            )))
        }
    }
}

fn write(out: &mut dyn Write, text: &str) -> Result<(), Error> {
    out.write_all(text.as_bytes())
        .map_err(|e| Error::Io("output".into(), e))
}

/// Prints the changes per kind.
fn report(out: &mut dyn Write, changes: &DraftChanges, dry_run: bool) -> Result<(), Error> {
    if !changes.any() {
        return write(out, "The draft already matches the file.\n");
    }
    let mut lines = vec![format!(
        "{:<8}{:>8}{:>8}{:>8}",
        "", "added", "changed", "removed"
    )];
    lines.extend(
        changes
            .kinds()
            .iter()
            .map(|(kind, c)| format!("{kind:<8}{:>8}{:>8}{:>8}", c.added, c.changed, c.removed)),
    );
    lines.push(
        if dry_run {
            "Dry run: nothing was changed."
        } else {
            "Applied to the draft."
        }
        .to_owned(),
    );
    let text = lines.join("\n") + "\n";
    write(out, &text)
}

/// Deploys the draft if it differs from the newest deployment.
async fn deploy_draft(client: &Client, tenant: &str, out: &mut dyn Write) -> Result<(), Error> {
    let pending: Pending = client
        .call(
            Method::GET,
            &format!("/tenants/{tenant}/changes"),
            None::<&()>,
        )
        .await?;
    if !pending.changes.any() {
        return match pending.deployed_revision {
            Some(revision) => write(
                out,
                &format!("Nothing to deploy: revision #{revision} is current.\n"),
            ),
            None => write(out, "Nothing to deploy.\n"),
        };
    }
    let deployed: Deployed = client
        .call(
            Method::POST,
            &format!("/tenants/{tenant}/deployments"),
            None::<&()>,
        )
        .await?;
    write(
        out,
        &format!("Deployed revision #{}.\n", deployed.deployment.revision),
    )
}

/// Parses a YAML or JSON file (by extension; YAML otherwise).
fn parse(path: &Path) -> Result<Node, Error> {
    let text =
        std::fs::read_to_string(path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    let json = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if json {
        serde_json::from_str(&text).map_err(|e| Error::Document(format!("{}: {e}", path.display())))
    } else {
        node::from_yaml(&text).map_err(|e| Error::Document(format!("{}: {e}", path.display())))
    }
}

/// Reads a configuration file. A `schema` with `file` instead of `document` names an OpenAPI
/// document next to the configuration file, which is read and sent in its place.
fn read_document(path: &Path) -> Result<Node, Error> {
    let mut document = parse(path)?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let Some(apis) = document.get_mut("apis") else {
        return Ok(document);
    };
    for api in apis.items_mut() {
        if let Some(schema) = api.get_mut("schema") {
            inline(schema, dir)?;
        }
        if let Some(versions) = api.get_mut("versions") {
            for version in versions.items_mut() {
                if let Some(schema) = version.get_mut("schema") {
                    inline(schema, dir)?;
                }
            }
        }
    }
    Ok(document)
}

/// Replaces `file: <path>` of a schema with the document it names.
fn inline(schema: &mut Node, dir: &Path) -> Result<(), Error> {
    let Node::Map(entries) = schema else {
        return Ok(());
    };
    let Some(index) = entries.iter().position(|(k, _)| k == "file") else {
        return Ok(());
    };
    if entries.iter().any(|(k, _)| k == "document") {
        return Err(Error::Document(
            "a schema has either `file` or `document`".into(),
        ));
    }
    let Node::Str(file) = &entries[index].1 else {
        return Err(Error::Document("schema `file` must be a path".into()));
    };
    let document = parse(&dir.join(file))?;
    entries[index] = ("document".into(), document);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_files_are_inlined() {
        let dir = std::env::temp_dir().join(format!("opngw-cli-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("openapi")).unwrap();
        std::fs::write(
            dir.join("openapi/shop.yaml"),
            "openapi: 3.1.0\npaths:\n  /items:\n    get:\n      responses:\n        200:\n          description: ok\n",
        )
        .unwrap();
        let config = dir.join("opngw.yaml");
        std::fs::write(
            &config,
            "format: 1\napis:\n  - name: Shop\n    versions:\n      - name: 1\n        status: stable\n        schema: { mode: block, file: openapi/shop.yaml }\n",
        )
        .unwrap();
        let document = read_document(&config).unwrap();
        let json = serde_json::to_value(&document).unwrap();
        let schema = &json["apis"][0]["versions"][0]["schema"];
        assert_eq!(schema["mode"], "block");
        assert!(schema.get("file").is_none());
        assert_eq!(
            schema["document"]["paths"]["/items"]["get"]["responses"]["200"]["description"],
            "ok"
        );
        std::fs::write(
            &config,
            "format: 1\napis:\n  - name: Shop\n    schema: { mode: block, file: missing.yaml }\n",
        )
        .unwrap();
        assert!(matches!(read_document(&config), Err(Error::Io(..))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn validates_manifests_offline() {
        let dir = std::env::temp_dir().join(format!("opngw-cli-app-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("opngw.yaml");
        let path = file.to_str().unwrap();
        std::fs::write(
            &file,
            "version: 1\nname: shop\ncomponents:\n  web:\n    kind: application\n    preset: nextjs\n",
        )
        .unwrap();
        let mut out = Vec::new();
        run(["opngw", "app", "validate", "-f", path], &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("application shop is valid"), "{text}");
        assert!(text.contains("web (application)"), "{text}");

        std::fs::write(
            &file,
            "version: 1\nname: shop\ncomponents:\n  web:\n    kind: api\n",
        )
        .unwrap();
        let mut out = Vec::new();
        let result = run(["opngw", "app", "validate", "-f", path], &mut out).await;
        assert!(matches!(result, Err(Error::Invalid(ref m)) if m.ends_with("2 problems")));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(&format!("{path}:5:5: components.web: set build")),
            "{text}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Roles, groups and profile fields of a sign-in resource (opngw ADR-0076 addendum
    /// "directory schema") are checked offline like the rest of the manifest.
    #[tokio::test]
    async fn validates_directory_schema_offline() {
        let dir = std::env::temp_dir().join(format!("opngw-cli-schema-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("opngw.yaml");
        let path = file.to_str().unwrap();
        let manifest = |groups: &str| {
            format!(
                "version: 1\nname: shop\nresources:\n  auth:\n    kind: oidc\n    roles:\n      - {{ name: owner, permissions: [\"projects:write\"], manage_members: true }}\n    groups: [{groups}]\n    attributes:\n      - {{ key: seats, label: Seats, kind: integer }}\ncomponents:\n  web:\n    kind: application\n    preset: nextjs\n    routes:\n      - {{ host: shop.example.com, access: {{ public: true }} }}\n"
            )
        };
        std::fs::write(&file, manifest("staff")).unwrap();
        let mut out = Vec::new();
        run(["opngw", "app", "validate", "-f", path], &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("application shop is valid"), "{text}");

        std::fs::write(&file, manifest("Staff")).unwrap();
        let mut out = Vec::new();
        let result = run(["opngw", "app", "validate", "-f", path], &mut out).await;
        assert!(matches!(result, Err(Error::Invalid(_))));
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains(&format!(
                "{path}:8:14: resources.auth.groups[0]: a group name is a slug"
            )),
            "{text}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
