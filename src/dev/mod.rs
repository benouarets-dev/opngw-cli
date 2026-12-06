//! `opngw dev` (opngw ADR-0124): runs the application of the current directory locally, like
//! `wrangler dev`, without Docker: isolates in workerd with the runners' configuration
//! (`opngw-workerd`), container components as processes with their presets' steps, the bindings
//! of opngw-sdk's Rust dev runtime, Durable Objects, a local gateway on :8787, triggers, captured
//! email and live reload.

mod binary;
mod bindings;
mod gateway;
mod groups;
mod http;
mod objects;
mod output;
mod project;
mod registry;
mod remote;
mod supervisor;
#[cfg(test)]
mod tests;
mod watch;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use opngw_core::manifest::Manifest;
use serde_json::json;
use tokio::sync::{mpsc, watch as tokio_watch};

use crate::Error;
use output::Output;
use project::{Namespace, Run};
use registry::{Entry, Registry, State};

/// `opngw dev`'s options (opngw ADR-0124).
#[derive(Debug, Clone, clap::Args)]
#[allow(clippy::struct_excessive_bools)] // flags
pub(crate) struct Args {
    /// Port of the local gateway.
    #[arg(long, default_value_t = 8787, env = "OPNGW_DEV_PORT")]
    pub port: u16,
    /// Address the local gateway listens on.
    #[arg(long, default_value = "127.0.0.1")]
    pub ip: IpAddr,
    /// Environment of the manifest whose overrides apply; also `OPNGW_ENVIRONMENT` (default
    /// `dev`).
    #[arg(long = "env", short = 'e')]
    pub environment: Option<String>,
    /// A variable or secret value as KEY=VALUE (repeatable); wins over `.dev.vars`.
    #[arg(long = "var", value_name = "KEY=VALUE")]
    pub vars: Vec<String>,
    /// Directory of the local state: bindings, Durable Objects, builds, captured email.
    #[arg(long, default_value = ".opngw/dev", value_name = "DIR")]
    pub persist_to: PathBuf,
    /// workerd binary to run instead of the pinned release.
    #[arg(long, env = "OPNGW_WORKERD", value_name = "PATH")]
    pub workerd: Option<PathBuf>,
    /// Cache directory of the downloaded workerd (default: the user's cache directory).
    #[arg(long, env = "OPNGW_WORKERD_CACHE", value_name = "DIR")]
    pub workerd_cache: Option<PathBuf>,
    /// npm registry workerd is downloaded from (default `npm_config_registry`, else
    /// <https://registry.npmjs.org>).
    #[arg(long, env = "OPNGW_NPM_REGISTRY", value_name = "URL")]
    pub npm_registry: Option<String>,
    /// Never download: workerd must be in the cache or given with --workerd.
    #[arg(long, env = "OPNGW_OFFLINE", value_parser = clap::builder::BoolishValueParser::new(), default_value_t = false, num_args = 0..=1, default_missing_value = "true")]
    pub offline: bool,
    /// Do not restart components when files change.
    #[arg(long)]
    pub no_watch: bool,
    /// Use the bindings of a real environment (through the installation) instead of local ones.
    #[arg(long)]
    pub remote: bool,
    /// The environment --remote uses (default: --env, else the manifest's first environment
    /// other than production); production only when named here.
    #[arg(long, requires = "remote", value_name = "ENV")]
    pub remote_env: Option<String>,
    /// Application name or id for --remote instead of the link.
    #[arg(long, requires = "remote")]
    pub app: Option<String>,
    /// Print one JSON object per line.
    #[arg(long)]
    pub json: bool,
}

/// What every part of a running `opngw dev` shares.
#[derive(Debug)]
pub(crate) struct Context {
    pub manifest: Manifest,
    pub environment: String,
    /// The state directory (absolute).
    pub state: PathBuf,
    /// The invocation token of every component.
    pub token: String,
    pub registry: Registry,
    pub output: Output,
    pub namespaces: BTreeMap<String, Namespace>,
    pub consumers: BTreeMap<String, String>,
    pub crons: BTreeMap<String, BTreeSet<String>>,
    pub routes: Vec<gateway::Route>,
    /// The dev bindings endpoint.
    pub bindings: SocketAddr,
    /// The SDK runtime's bindings RPC.
    pub runtime: SocketAddr,
    pub remote: Option<Arc<remote::Remote>>,
    pub objects: objects::Objects,
    /// `true` once `opngw dev` stops (or reloads).
    pub stop: tokio_watch::Sender<bool>,
    /// `OPNGW_BINDINGS` of the components.
    pub described: Option<String>,
    /// The process groups of the components' commands and workerd.
    pub groups: groups::Groups,
}

impl Context {
    /// The `OPNGW_` variables of a component.
    pub(crate) fn opngw_env(&self, component: &str) -> BTreeMap<String, String> {
        let mut env = BTreeMap::from([
            (
                "OPNGW_BINDINGS_URL".to_owned(),
                format!("http://{}", self.bindings),
            ),
            ("OPNGW_INVOCATION_TOKEN".to_owned(), self.token.clone()),
            ("OPNGW_APPLICATION".to_owned(), self.manifest.name.clone()),
            ("OPNGW_ENVIRONMENT".to_owned(), self.environment.clone()),
            ("OPNGW_COMPONENT".to_owned(), component.to_owned()),
        ]);
        if let Some(described) = &self.described {
            env.insert("OPNGW_BINDINGS".to_owned(), described.clone());
        }
        env
    }
}

fn random_token() -> String {
    use ring::rand::SecureRandom as _;
    let mut bytes = [0u8; 24];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    http::hex(&bytes)
}

/// How a session ended.
enum End {
    Stop,
    Reload,
}

/// Runs `opngw dev` until Ctrl-C.
pub(crate) async fn run(
    args: Args,
    options: &crate::login::Options,
    config_dir: &Path,
    cwd: &Path,
) -> Result<(), Error> {
    let output = Output::new(args.json);
    let remote = if args.remote {
        Some(Arc::new(
            connect_remote(&args, options, config_dir, cwd).await?,
        ))
    } else {
        None
    };
    let mut first = true;
    loop {
        match session(&args, cwd, &output, remote.clone()).await {
            Ok(End::Stop) => {
                output.event("stopped", json!({}), "opngw dev: stopped");
                return Ok(());
            }
            Ok(End::Reload) => {
                output.event(
                    "reload",
                    json!({ "project": true }),
                    "opngw dev: the project changed; reloading",
                );
            }
            Err(e) if first => return Err(e),
            Err(e) => {
                output.error(None, &format!("{e}; waiting for the next change"));
                if matches!(wait_for_project(cwd).await, End::Stop) {
                    output.event("stopped", json!({}), "opngw dev: stopped");
                    return Ok(());
                }
            }
        }
        first = false;
    }
}

/// Waits for a project file to change (or Ctrl-C).
async fn wait_for_project(root: &Path) -> End {
    let Ok(mut changes) = watch::watch(root) else {
        return End::Stop;
    };
    loop {
        tokio::select! {
            batch = changes.recv() => match batch {
                Some(b) if b.project => return End::Reload,
                Some(_) => {}
                None => return End::Stop,
            },
            () = signal() => return End::Stop,
        }
    }
}

/// Ctrl-C, or SIGTERM on Unix.
async fn signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// The environment `--remote` uses and its connection.
async fn connect_remote(
    args: &Args,
    options: &crate::login::Options,
    config_dir: &Path,
    cwd: &Path,
) -> Result<remote::Remote, Error> {
    let target = crate::project::target(options, config_dir, cwd, args.app.as_deref()).await?;
    let project = project::load(cwd)?;
    let environment = args
        .remote_env
        .clone()
        .or_else(|| args.environment.clone())
        .or_else(|| {
            project
                .manifest
                .environments
                .iter()
                .map(|e| e.name.clone())
                .find(|n| n != "production")
        })
        .ok_or_else(|| {
            Error::Usage(
                "--remote: the manifest has no environment other than production; pass \
                 --remote-env production to use it"
                    .into(),
            )
        })?;
    // production only when --remote-env names it (never through --env or a default).
    let allow_production = args.remote_env.as_deref() == Some("production");
    if environment == "production" && !allow_production {
        return Err(Error::Usage(
            "--remote uses production only when --remote-env production names it".into(),
        ));
    }
    let base = format!("{}/environments/{environment}/bindings", target.base());
    Ok(remote::Remote {
        client: target.client,
        base,
        environment,
        allow_production,
    })
}

fn absolute(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_owned()
    } else {
        root.join(path)
    }
}

/// One run of the project until it stops or changes.
#[allow(clippy::too_many_lines)]
async fn session(
    args: &Args,
    root: &Path,
    output: &Output,
    remote: Option<Arc<remote::Remote>>,
) -> Result<End, Error> {
    let project = project::load(root)?;
    for warning in &project.warnings {
        output.info(None, warning);
    }
    let values = project::Values::read(root, &args.vars)?;
    let plan = project::plan(&project, args.environment.as_deref(), &values)?;
    for warning in &plan.warnings {
        output.info(None, warning);
    }
    let state = absolute(root, &args.persist_to);
    std::fs::create_dir_all(&state).map_err(|e| Error::Io(state.display().to_string(), e))?;
    let reaped = groups::reap(&state);
    if reaped > 0 {
        output.info(
            None,
            &format!("stopped {reaped} process group(s) an earlier opngw dev left running"),
        );
    }
    let io = |what: &str| {
        let what = what.to_owned();
        move |e: std::io::Error| Error::Io(what.clone(), e)
    };
    let gateway_addr = SocketAddr::new(args.ip, args.port);
    let gateway_listener = tokio::net::TcpListener::bind(gateway_addr)
        .await
        .map_err(|e| {
            Error::Usage(format!(
                "{gateway_addr}: {e} (another `opngw dev` or `wrangler dev`? pass --port)"
            ))
        })?;
    let front_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(io("bindings endpoint"))?;
    let front = front_listener
        .local_addr()
        .map_err(io("bindings endpoint"))?;
    let token = random_token();

    // Ports: a process keeps its manifest port when it is free.
    let mut ports = BTreeMap::new();
    let mut addresses = BTreeMap::new();
    let mut in_use = BTreeSet::new();
    for unit in &plan.units {
        let main = match &unit.run {
            Run::Isolate { .. } => Some(http::free_port().map_err(io("port"))?),
            Run::Process(_) if unit.port.is_some() => {
                let wanted = unit.port.filter(|p| !in_use.contains(p));
                let (port, kept) = http::port_or_free(wanted).map_err(io("port"))?;
                if !kept {
                    output.info(
                        Some(&unit.name),
                        &format!(
                            "port {} is taken; PORT={port}",
                            unit.port.unwrap_or_default()
                        ),
                    );
                }
                Some(port)
            }
            Run::Process(steps) if steps.start.is_none() => {
                Some(http::free_port().map_err(io("port"))?)
            }
            _ => None,
        };
        let class_host = if unit.class_host {
            Some(http::free_port().map_err(io("port"))?)
        } else {
            None
        };
        in_use.extend(main);
        if let Some(port) = main {
            addresses.insert(unit.name.clone(), SocketAddr::from(([127, 0, 0, 1], port)));
        }
        ports.insert(unit.name.clone(), supervisor::Ports { main, class_host });
    }

    // Bindings: the SDK runtime, behind the dev bindings endpoint.
    let (runtime_bindings, binding_warnings) =
        bindings::runtime_bindings(&project.manifest, &addresses, &values.vars);
    for warning in &binding_warnings {
        output.info(None, warning);
    }
    let crons = project::crons(&project.manifest);
    let runtime = bindings::start_runtime(
        &state,
        runtime_bindings,
        crons.keys().cloned().collect(),
        format!("http://{front}{}", bindings::INVOKE),
        token.clone(),
    )?;
    let runtime_addr: SocketAddr = runtime
        .url()
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .parse()
        .map_err(|_| Error::Usage(format!("the bindings runtime listens at {}", runtime.url())))?;
    let ticker = runtime.spawn();

    let environment = plan.environment.clone();
    let unique = |class: &str| project::unique_key(&environment, class);
    let described = project
        .manifest
        .bindings_description(&BTreeMap::new(), Some(&unique as &dyn Fn(&str) -> String));
    let (stop, _) = tokio_watch::channel(false);
    let ctx = Arc::new(Context {
        namespaces: project::namespaces(&project.manifest, &plan.environment),
        consumers: project::consumers(&project.manifest),
        crons,
        routes: gateway::routes(&project.manifest),
        manifest: project.manifest.clone(),
        environment: plan.environment.clone(),
        state: state.clone(),
        token,
        registry: Registry::default(),
        output: output.clone(),
        bindings: front,
        runtime: runtime_addr,
        remote,
        objects: objects::Objects::default(),
        stop,
        described,
        groups: groups::Groups::new(&state),
    });
    for unit in &plan.units {
        let p = ports.get(&unit.name).copied().unwrap_or(supervisor::Ports {
            main: None,
            class_host: None,
        });
        let (runtime_kind, state) = match &unit.run {
            Run::Isolate { .. } => ("isolate", State::Starting),
            Run::Process(steps) if steps.start.is_none() => ("static", State::Starting),
            Run::Process(_) => ("process", State::Starting),
            Run::Skipped(reason) => ("skipped", State::Skipped(reason.clone())),
        };
        if let Run::Skipped(reason) = &unit.run {
            output.info(Some(&unit.name), &format!("skipped: {reason}"));
        }
        ctx.registry.insert(
            &unit.name,
            Entry {
                runtime: runtime_kind,
                addr: p.main.map(|port| SocketAddr::from(([127, 0, 0, 1], port))),
                class_host: p
                    .class_host
                    .map(|port| SocketAddr::from(([127, 0, 0, 1], port))),
                class_host_state: if unit.class_host {
                    State::Starting
                } else {
                    State::Skipped("no classes".into())
                },
                state,
            },
        );
    }

    let front_ctx = Arc::clone(&ctx);
    let front_server = http::serve(front_listener, move |request, _| {
        bindings::serve(Arc::clone(&front_ctx), request)
    });
    let gateway_ctx = Arc::clone(&ctx);
    let gateway_server = http::serve(gateway_listener, move |request, peer| {
        gateway::serve(Arc::clone(&gateway_ctx), request, peer)
    });

    // The components.
    let mut tasks = Vec::new();
    let mut process_changes = BTreeMap::new();
    let mut isolates = Vec::new();
    for unit in &plan.units {
        let p = ports.get(&unit.name).copied().unwrap_or(supervisor::Ports {
            main: None,
            class_host: None,
        });
        match &unit.run {
            Run::Isolate { .. } => isolates.push(supervisor::IsolateUnit {
                unit: unit.clone(),
                port: p.main.unwrap_or_default(),
            }),
            Run::Process(steps) => {
                let (tx, rx) = tokio_watch::channel(0u64);
                process_changes.insert(unit.name.clone(), (tx, steps.watch, unit.context.clone()));
                tasks.push(tokio::spawn(supervisor::process(
                    Arc::clone(&ctx),
                    unit.clone(),
                    p,
                    rx,
                )));
            }
            Run::Skipped(_) => {}
        }
    }
    let (isolate_tx, isolate_rx) = mpsc::unbounded_channel();
    if !isolates.is_empty() {
        let source = binary::Source {
            binary: args.workerd.clone(),
            cache: args.workerd_cache.clone(),
            registry: args.npm_registry.clone().or_else(|| {
                std::env::var("npm_config_registry")
                    .ok()
                    .filter(|r| !r.is_empty())
            }),
            offline: args.offline,
        };
        let workerd = match binary::resolve(&source, output).await {
            Ok(path) => path,
            Err(e) => {
                let _ = ctx.stop.send(true);
                front_server.abort();
                gateway_server.abort();
                ticker.abort();
                let _ = runtime.close();
                ctx.groups.kill_all();
                return Err(e);
            }
        };
        let contexts: Vec<(String, PathBuf)> = isolates
            .iter()
            .map(|i| (i.unit.name.clone(), i.unit.context.clone()))
            .collect();
        tasks.push(tokio::spawn(supervisor::isolates(
            Arc::clone(&ctx),
            isolates,
            workerd,
            isolate_rx,
        )));
        for (name, context) in contexts {
            process_changes.insert(name, (tokio_watch::channel(0).0, true, context));
        }
    }

    output.event(
        "ready",
        json!({
            "url": format!("http://{gateway_addr}"),
            "bindings": format!("http://{front}"),
            "state": state.display().to_string(),
            "source": project.source,
            "environment": ctx.environment,
            "remote": ctx.remote.as_ref().map(|r| r.environment.clone()),
            "components": ctx.registry.snapshot(),
        }),
        &format!(
            "opngw dev: {} on http://{gateway_addr} (bindings http://{front}, state {}){}",
            ctx.manifest.name,
            state.display(),
            ctx.remote.as_ref().map_or_else(String::new, |r| format!(
                ", remote bindings of {}",
                r.environment
            ))
        ),
    );

    let mut changes = if args.no_watch {
        None
    } else {
        match watch::watch(root) {
            Ok(rx) => Some(rx),
            Err(e) => {
                output.error(None, &format!("file watching is off: {e}"));
                None
            }
        }
    };
    let isolate_names: BTreeSet<String> = plan
        .units
        .iter()
        .filter(|u| matches!(u.run, Run::Isolate { .. }))
        .map(|u| u.name.clone())
        .collect();
    let end = loop {
        let batch = async {
            match changes.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = signal() => break End::Stop,
            batch = batch => {
                let Some(batch) = batch else { break End::Stop };
                if batch.project {
                    break End::Reload;
                }
                for (name, (tx, watch, context)) in &process_changes {
                    if !batch.paths.iter().any(|p| p.starts_with(context)) {
                        continue;
                    }
                    if isolate_names.contains(name) {
                        let _ = isolate_tx.send(name.clone());
                    } else if *watch {
                        tx.send_modify(|n| *n += 1);
                    }
                }
            }
        }
    };
    let _ = ctx.stop.send(true);
    for task in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    }
    ctx.groups.kill_all();
    front_server.abort();
    gateway_server.abort();
    ticker.abort();
    let _ = runtime.close();
    Ok(end)
}
