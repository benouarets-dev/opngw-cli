//! Runs the components of `opngw dev` (opngw ADR-0124 §2, §5, §6, §9): processes with their
//! install, build and start steps (and the class hosts of components with Durable Objects),
//! static sites, and the isolates in one workerd process; each restarts when its files change.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use http::{Request, Response, StatusCode};
use hyper::body::Incoming;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};

use super::Context;
use super::http::{Body, listening, respond};
use super::project::{Bundle, Run, Steps, Unit};
use super::registry::State;

/// Resolves once `opngw dev` stops (the guard of `wait_for` is not held across awaits).
async fn until_stop(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|s| *s).await.map(|_| ());
}

/// How long a stopped process may take before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// The ports of one component.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ports {
    pub main: Option<u16>,
    pub class_host: Option<u16>,
}

/// A shell running `command` in `dir`.
fn shell(command: &str, dir: &Path) -> Command {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(command);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// Prints the lines of a child's output as the component's.
fn pipe(
    ctx: &Arc<Context>,
    name: &str,
    stream: &'static str,
    from: Option<impl AsyncRead + Unpin + Send + 'static>,
) {
    let Some(from) = from else { return };
    let (ctx, name) = (Arc::clone(ctx), name.to_owned());
    tokio::spawn(async move {
        let mut lines = BufReader::new(from).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            ctx.output.log(&name, stream, &line);
        }
    });
}

fn spawn_logged(ctx: &Arc<Context>, name: &str, mut cmd: Command) -> Result<Child, String> {
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    if let Some(pid) = child.id() {
        ctx.groups.add(pid);
    }
    pipe(ctx, name, "stdout", child.stdout.take());
    pipe(ctx, name, "stderr", child.stderr.take());
    Ok(child)
}

/// Stops a child and its process group: SIGTERM, then SIGKILL after [`STOP_GRACE`]; what is
/// left of the group is killed either way.
pub(crate) async fn stop(ctx: &Context, child: &mut Child) {
    let Some(pid) = child.id() else { return };
    super::groups::kill_group(pid, "TERM");
    let _ = tokio::time::timeout(STOP_GRACE, child.wait()).await;
    super::groups::kill_group(pid, "KILL");
    let _ = child.kill().await;
    ctx.groups.remove(pid);
}

/// Runs one step to its end; its output is the component's.
async fn step(
    ctx: &Arc<Context>,
    name: &str,
    label: &str,
    command: &str,
    dir: &Path,
    env: &BTreeMap<String, String>,
) -> Result<(), String> {
    ctx.output.event(
        "build",
        serde_json::json!({ "component": name, "step": label, "command": command }),
        &format!("[{name}] {label}: {command}"),
    );
    let mut cmd = shell(command, dir);
    cmd.envs(env);
    let mut child = spawn_logged(ctx, name, cmd)?;
    let mut stopping = ctx.stop.subscribe();
    tokio::select! {
        status = child.wait() => match status {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => Err(format!("{label} failed ({s})")),
            Err(e) => Err(format!("{label}: {e}")),
        },
        () = until_stop(&mut stopping) => {
            stop(ctx, &mut child).await;
            Err("stopped".into())
        }
    }
}

/// The variables of a process: the component's, the preset's, `PORT` and the `OPNGW_` ones.
fn process_env(
    ctx: &Context,
    unit: &Unit,
    steps: &Steps,
    port: Option<u16>,
) -> BTreeMap<String, String> {
    let mut env = steps.env.clone();
    env.extend(unit.env.clone());
    env.extend(ctx.opngw_env(&unit.name));
    env.entry("HOST".into())
        .or_insert_with(|| "127.0.0.1".into());
    if let Some(port) = port {
        env.insert("PORT".into(), port.to_string());
    }
    env.insert(
        "OPNGW_DEV_OUT".into(),
        ctx.state
            .join("build")
            .join(&unit.name)
            .display()
            .to_string(),
    );
    env
}

/// Installs and builds a process component.
async fn prepare(
    ctx: &Arc<Context>,
    unit: &Unit,
    steps: &Steps,
    env: &BTreeMap<String, String>,
) -> Result<(), String> {
    std::fs::create_dir_all(ctx.state.join("build").join(&unit.name)).map_err(|e| e.to_string())?;
    if let Some(install) = &steps.install {
        let marker = ctx.state.join("installed").join(&unit.name);
        let done = match &steps.installed {
            Some(path) => unit.context.join(path).exists(),
            None => marker.exists(),
        };
        if !done {
            step(ctx, &unit.name, "install", install, &unit.context, env).await?;
            if steps.installed.is_none() {
                let _ = std::fs::create_dir_all(ctx.state.join("installed"));
                let _ = std::fs::write(&marker, "");
            }
        }
    }
    if let Some(build) = &steps.build {
        step(ctx, &unit.name, "build", build, &unit.context, env).await?;
    }
    Ok(())
}

/// Waits until `child` listens on `addr`; `Err` when it exits first.
async fn until_listening(child: &mut Child, addr: SocketAddr) -> Result<(), String> {
    loop {
        if listening(addr).await {
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("exited ({status}) before it listened on {addr}"));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Runs a process component until `opngw dev` stops; a change restarts it.
pub(crate) async fn process(
    ctx: Arc<Context>,
    unit: Unit,
    ports: Ports,
    mut changes: watch::Receiver<u64>,
) {
    let Run::Process(steps) = unit.run.clone() else {
        return;
    };
    let mut stopping = ctx.stop.subscribe();
    loop {
        changes.borrow_and_update();
        ctx.registry.set(&unit.name, false, State::Starting);
        if unit.class_host {
            ctx.registry.set(&unit.name, true, State::Starting);
        }
        let env = process_env(&ctx, &unit, &steps, ports.main);
        let outcome = run_once(&ctx, &unit, &steps, ports, &env, &mut changes).await;
        let stopped = *ctx.stop.borrow();
        if stopped {
            return;
        }
        match outcome {
            Outcome::Changed => continue,
            Outcome::Failed(e) => {
                ctx.output.error(Some(&unit.name), &e);
                ctx.registry
                    .set(&unit.name, false, State::Failed(e.clone()));
                if unit.class_host {
                    ctx.registry.set(&unit.name, true, State::Failed(e));
                }
            }
        }
        // Waits for the next change (or the end).
        tokio::select! {
            _ = changes.changed() => {}
            () = until_stop(&mut stopping) => return,
        }
    }
}

enum Outcome {
    Changed,
    Failed(String),
}

#[allow(clippy::too_many_lines)]
async fn run_once(
    ctx: &Arc<Context>,
    unit: &Unit,
    steps: &Steps,
    ports: Ports,
    env: &BTreeMap<String, String>,
    changes: &mut watch::Receiver<u64>,
) -> Outcome {
    let mut stopping = ctx.stop.subscribe();
    if let Err(e) = prepare(ctx, unit, steps, env).await {
        return Outcome::Failed(e);
    }
    let addr = ports.main.map(|p| SocketAddr::from(([127, 0, 0, 1], p)));
    // A static site served by `opngw dev` itself.
    let Some(start) = &steps.start else {
        let Some(dir) = steps
            .serve
            .iter()
            .map(|d| unit.context.join(d))
            .find(|d| d.is_dir())
        else {
            return Outcome::Failed("the build left none of dist, build, out or public".into());
        };
        let Some(addr) = addr else {
            return Outcome::Failed("no port".into());
        };
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => return Outcome::Failed(format!("{addr}: {e}")),
        };
        let root = Arc::new(dir);
        let server = super::http::serve(listener, move |request, _| {
            let root = Arc::clone(&root);
            async move { static_file(&root, &request) }
        });
        ctx.registry.set(&unit.name, false, State::Ready);
        ctx.output.info(
            Some(&unit.name),
            &format!("serving {} on http://{addr}", unit.context.display()),
        );
        let restart = tokio::select! {
            _ = changes.changed() => true,
            () = until_stop(&mut stopping) => false,
        };
        server.abort();
        return if restart {
            Outcome::Changed
        } else {
            Outcome::Failed("stopped".into())
        };
    };
    let mut cmd = shell(start, &unit.context);
    cmd.envs(env);
    let mut child = match spawn_logged(ctx, &unit.name, cmd) {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(format!("{start}: {e}")),
    };
    ctx.output
        .info(Some(&unit.name), &format!("started: {start}"));
    // The class host: the same command once more with OPNGW_OBJECT_HOST=1 (opngw ADR-0121 §2).
    let mut host = None;
    if unit.class_host {
        let mut env = env.clone();
        env.insert("OPNGW_OBJECT_HOST".into(), "1".into());
        env.insert(
            "OPNGW_OBJECTS_DIR".into(),
            ctx.state.join("objects").display().to_string(),
        );
        if let Some(port) = ports.class_host {
            env.insert("PORT".into(), port.to_string());
        }
        let mut cmd = shell(start, &unit.context);
        cmd.envs(&env);
        match spawn_logged(ctx, &format!("{}:objects", unit.name), cmd) {
            Ok(c) => host = Some(c),
            Err(e) => {
                stop(ctx, &mut child).await;
                return Outcome::Failed(format!("class host: {e}"));
            }
        }
    }
    let ready = async {
        if let Some(addr) = addr {
            until_listening(&mut child, addr).await?;
        }
        if let (Some(h), Some(port)) = (host.as_mut(), ports.class_host) {
            until_listening(h, SocketAddr::from(([127, 0, 0, 1], port)))
                .await
                .map_err(|e| format!("class host {e}"))?;
        }
        Ok::<_, String>(())
    };
    let ready = tokio::select! {
        r = ready => Some(r),
        _ = changes.changed() => None,
        () = until_stop(&mut stopping) => None,
    };
    let outcome = match ready {
        None => Outcome::Changed,
        Some(Err(e)) => Outcome::Failed(e),
        Some(Ok(())) => {
            ctx.registry.set(&unit.name, false, State::Ready);
            if host.is_some() {
                ctx.registry.set(&unit.name, true, State::Ready);
                tokio::spawn(super::objects::load_alarms(
                    Arc::clone(ctx),
                    unit.name.clone(),
                ));
            }
            if let Some(addr) = addr {
                ctx.output.event(
                    "ready",
                    serde_json::json!({ "component": unit.name, "address": format!("http://{addr}") }),
                    &format!("[{}] ready on http://{addr}", unit.name),
                );
            }
            let exited = async {
                match host.as_mut() {
                    Some(h) => tokio::select! {
                        s = child.wait() => s,
                        s = h.wait() => s,
                    },
                    None => child.wait().await,
                }
            };
            tokio::select! {
                status = exited => Outcome::Failed(match status {
                    Ok(s) => format!("exited ({s})"),
                    Err(e) => e.to_string(),
                }),
                _ = changes.changed() => Outcome::Changed,
                () = until_stop(&mut stopping) => Outcome::Failed("stopped".into()),
            }
        }
    };
    if matches!(outcome, Outcome::Changed) {
        ctx.output.event(
            "reload",
            serde_json::json!({ "component": unit.name }),
            &format!("[{}] files changed; restarting", unit.name),
        );
    }
    stop(ctx, &mut child).await;
    if let Some(h) = host.as_mut() {
        stop(ctx, h).await;
    }
    outcome
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// A file of a static site (`index.html` for directories, `404.html` when missing).
fn static_file(root: &Path, request: &Request<Incoming>) -> Response<Body> {
    let path = request.uri().path();
    let relative: Vec<&str> = path
        .split('/')
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    let mut file = root.join(relative.join("/"));
    if file.is_dir() {
        file = file.join("index.html");
    }
    if !file.is_file() && file.extension().is_none() {
        file.set_extension("html");
    }
    match std::fs::read(&file) {
        Ok(bytes) => respond(StatusCode::OK, content_type(&file), bytes),
        Err(_) => match std::fs::read(root.join("404.html")) {
            Ok(bytes) => respond(StatusCode::NOT_FOUND, "text/html; charset=utf-8", bytes),
            Err(_) => respond(StatusCode::NOT_FOUND, "text/plain", "not found\n"),
        },
    }
}

/// An isolate as the supervisor runs it.
#[derive(Debug, Clone)]
pub(crate) struct IsolateUnit {
    pub unit: Unit,
    pub port: u16,
}

/// Copies a directory tree (files only, no links).
fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for entry in std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target)
                .map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }
    Ok(())
}

/// Builds an isolate's bundle and puts it (and its assets) where the config embeds it.
async fn build_bundle(ctx: &Arc<Context>, unit: &Unit) -> Result<(), String> {
    let Run::Isolate { bundle, .. } = &unit.run else {
        return Ok(());
    };
    let out = ctx.state.join("build").join(format!("{}.next", unit.name));
    let _ = std::fs::remove_dir_all(&out);
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let mut env = unit.env.clone();
    env.insert("OPNGW_DEV_OUT".into(), out.display().to_string());
    let (modules, extras) = match bundle {
        Bundle::Context => (unit.context.clone(), None),
        Bundle::Command(command) => {
            step(ctx, &unit.name, "build", command, &unit.context, &env).await?;
            (out.clone(), None)
        }
        Bundle::Pack(steps) => {
            env.extend(steps.env.clone());
            if let (Some(install), Some(installed)) = (&steps.install, &steps.installed)
                && !unit.context.join(installed).exists()
            {
                step(ctx, &unit.name, "install", install, &unit.context, &env).await?;
            }
            if let Some(build) = &steps.build {
                step(ctx, &unit.name, "build", build, &unit.context, &env).await?;
            }
            let script = ctx.state.join("opngw-pack.mjs");
            std::fs::write(&script, opngw_core::manifest::wrangler_pack())
                .map_err(|e| e.to_string())?;
            env.insert("OPNGW_PACK_OUT".into(), out.display().to_string());
            let command = format!("node \"{}\"", script.display());
            step(ctx, &unit.name, "pack", &command, &unit.context, &env).await?;
            (out.join("worker"), Some(out.join("opngw")))
        }
    };
    copy_tree(
        &modules,
        &ctx.state.join("workerd").join("w").join(&unit.name),
    )?;
    let extras_dir = ctx.state.join("workerd").join("x").join(&unit.name);
    let _ = std::fs::remove_dir_all(&extras_dir);
    if let Some(extras) = extras.filter(|e| e.is_dir()) {
        copy_tree(&extras, &extras_dir)?;
    }
    Ok(())
}

/// The worker of one isolate in the host's config.
fn worker(
    ctx: &Context,
    iso: &IsolateUnit,
    defined: &BTreeSet<String>,
) -> Result<opngw_workerd::Worker, String> {
    let Run::Isolate { settings, .. } = &iso.unit.run else {
        return Err("not an isolate".into());
    };
    settings.check()?;
    let dir = ctx.state.join("workerd").join("w").join(&iso.unit.name);
    let modules = opngw_workerd::modules(&dir, &settings.main)?;
    let mut env = iso.unit.env.clone();
    env.extend(ctx.opngw_env(&iso.unit.name));
    let mut runtime = opngw_workerd::Runtime::from_env(&env);
    let extras = ctx.state.join("workerd").join("x").join(&iso.unit.name);
    let read_json = |name: &str| {
        std::fs::read(extras.join(name))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    };
    runtime.d1 = read_json("d1.json");
    runtime.assets = read_json("assets.json");
    // An OpenNext cache to populate (opngw ADR-0122 addendum 2026-12-07): its values next to the
    // assets, in the layout's populate directory.
    runtime.populate = read_json("populate.json");
    let assets = ctx.state.join("assets").join(&iso.unit.name);
    let _ = std::fs::remove_dir_all(&assets);
    if runtime.assets.is_some() {
        copy_tree(&extras.join("assets"), &assets)?;
    }
    let populate = ctx.state.join("populate").join(&iso.unit.name);
    let _ = std::fs::remove_dir_all(&populate);
    if runtime.populate.is_some() {
        copy_tree(&extras.join("populate"), &populate)?;
    }
    let (text, bindings) = opngw_workerd::Worker::environment(&env, BTreeMap::new());
    let described = opngw_workerd::described_objects(&env);
    Ok(opngw_workerd::Worker {
        name: iso.unit.name.clone(),
        port: iso.port,
        dir: format!("w/{}", iso.unit.name),
        modules,
        isolate: settings.clone(),
        text,
        bindings,
        network: "dev".into(),
        socket: ctx.bindings.to_string(),
        namespaces: described
            .iter()
            .filter(|o| o.component == iso.unit.name)
            .map(|o| opngw_workerd::Namespace {
                class_name: o.class_name.clone(),
                unique_key: super::project::unique_key(&ctx.environment, &o.class_name),
            })
            .collect(),
        objects: described
            .iter()
            .filter(|o| defined.contains(&o.component))
            .map(|o| opngw_workerd::ObjectBinding {
                name: o.name.clone(),
                class_name: o.class_name.clone(),
                service: o.component.clone(),
            })
            .collect(),
        runtime,
    })
}

/// Writes the host's config for the isolates that built; returns their names and whether workerd
/// needs `--experimental` (Worker Loaders, opngw ADR-0135 §1).
fn write_config(
    ctx: &Context,
    isolates: &[IsolateUnit],
    built: &BTreeSet<String>,
) -> Result<(PathBuf, Vec<String>, bool), String> {
    let mut workers = Vec::new();
    let mut failed = Vec::new();
    for iso in isolates.iter().filter(|i| built.contains(&i.unit.name)) {
        match worker(ctx, iso, built) {
            Ok(w) => workers.push(w),
            Err(e) => failed.push((iso.unit.name.clone(), e)),
        }
    }
    for (name, e) in failed {
        ctx.output.error(Some(&name), &e);
        ctx.registry.set(&name, false, State::Failed(e));
    }
    let names = workers.iter().map(|w| w.name.clone()).collect();
    let host = opngw_workerd::Host {
        objects: workers.iter().any(|w| !w.namespaces.is_empty()),
        workers,
        heap_mib: None,
    };
    let dir = ctx.state.join("workerd");
    std::fs::create_dir_all(ctx.state.join("objects")).map_err(|e| e.to_string())?;
    std::fs::write(
        dir.join(opngw_workerd::BINDINGS_FILE),
        opngw_workerd::BINDINGS_JS,
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(
        dir.join(opngw_workerd::CLOUDFLARE_FILE),
        opngw_workerd::CLOUDFLARE_JS,
    )
    .map_err(|e| e.to_string())?;
    let config = opngw_workerd::render_with(&host, &opngw_workerd::Layout::local(&ctx.state));
    let path = dir.join("config.capnp");
    std::fs::write(&path, config).map_err(|e| e.to_string())?;
    Ok((path, names, host.experimental()))
}

/// Runs the isolates in one workerd process; a change rebuilds the changed bundles and restarts
/// workerd.
#[allow(clippy::too_many_lines)] // one loop: build, render, run, wait
pub(crate) async fn isolates(
    ctx: Arc<Context>,
    isolates: Vec<IsolateUnit>,
    workerd: PathBuf,
    mut changes: mpsc::UnboundedReceiver<String>,
) {
    if isolates.is_empty() {
        return;
    }
    let mut stopping = ctx.stop.subscribe();
    let mut built = BTreeSet::new();
    let mut pending: BTreeSet<String> = isolates.iter().map(|i| i.unit.name.clone()).collect();
    let mut child: Option<Child> = None;
    loop {
        for iso in isolates.iter().filter(|i| pending.contains(&i.unit.name)) {
            ctx.registry.set(&iso.unit.name, false, State::Starting);
            let result = build_bundle(&ctx, &iso.unit).await;
            let stopped = *ctx.stop.borrow();
            match result {
                Ok(()) => {
                    built.insert(iso.unit.name.clone());
                }
                Err(_) if stopped => return,
                Err(e) if built.contains(&iso.unit.name) => {
                    ctx.output.error(
                        Some(&iso.unit.name),
                        &format!("{e}; the last bundle keeps running"),
                    );
                }
                Err(e) => {
                    ctx.output.error(Some(&iso.unit.name), &e);
                    ctx.registry.set(&iso.unit.name, false, State::Failed(e));
                }
            }
        }
        pending.clear();
        if let Some(mut old) = child.take() {
            stop(&ctx, &mut old).await;
        }
        match write_config(&ctx, &isolates, &built) {
            Ok((config, names, experimental)) if !names.is_empty() => {
                let mut cmd = Command::new(&workerd);
                cmd.arg("serve");
                if experimental {
                    cmd.arg("--experimental");
                }
                cmd.arg(&config)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                #[cfg(unix)]
                cmd.process_group(0);
                match cmd.spawn() {
                    Ok(mut c) => {
                        if let Some(pid) = c.id() {
                            ctx.groups.add(pid);
                        }
                        workerd_logs(&ctx, &names, c.stdout.take(), c.stderr.take());
                        let first = isolates
                            .iter()
                            .find(|i| names.contains(&i.unit.name))
                            .map(|i| SocketAddr::from(([127, 0, 0, 1], i.port)));
                        if let Some(addr) = first
                            && let Err(e) = until_listening(&mut c, addr).await
                        {
                            for name in &names {
                                ctx.registry.set(
                                    name,
                                    false,
                                    State::Failed(format!("workerd {e}")),
                                );
                            }
                            ctx.output.error(None, &format!("workerd {e}"));
                        } else {
                            for iso in isolates.iter().filter(|i| names.contains(&i.unit.name)) {
                                ctx.registry.set(&iso.unit.name, false, State::Ready);
                                ctx.output.event(
                                    "ready",
                                    serde_json::json!({ "component": iso.unit.name, "address": format!("http://127.0.0.1:{}", iso.port) }),
                                    &format!("[{}] ready on http://127.0.0.1:{} (workerd)", iso.unit.name, iso.port),
                                );
                            }
                        }
                        child = Some(c);
                    }
                    Err(e) => ctx.output.error(None, &format!("workerd: {e}")),
                }
            }
            Ok(_) => {}
            Err(e) => ctx.output.error(None, &format!("workerd config: {e}")),
        }
        // The next change (debounced), or the end.
        let exited = async {
            match child.as_mut() {
                Some(c) => c.wait().await.ok(),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            name = changes.recv() => {
                let Some(name) = name else { break };
                pending.insert(name);
                tokio::time::sleep(Duration::from_millis(100)).await;
                while let Ok(name) = changes.try_recv() {
                    pending.insert(name);
                }
                for name in &pending {
                    ctx.output.event(
                        "reload",
                        serde_json::json!({ "component": name }),
                        &format!("[{name}] files changed; rebuilding"),
                    );
                }
            }
            status = exited => {
                let message = format!("workerd exited ({})", status.map_or_else(|| "unknown".into(), |s| s.to_string()));
                ctx.output.error(None, &message);
                for iso in &isolates {
                    ctx.registry.set(&iso.unit.name, false, State::Failed(message.clone()));
                }
                child = None;
                let mut again = ctx.stop.subscribe();
                tokio::select! {
                    name = changes.recv() => match name {
                        Some(name) => { pending.insert(name); }
                        None => break,
                    },
                    () = until_stop(&mut again) => break,
                }
            }
            () = until_stop(&mut stopping) => break,
        }
    }
    if let Some(mut c) = child {
        stop(&ctx, &mut c).await;
    }
}

/// workerd's output: the tail worker's lines go to their isolate, the rest to `workerd`.
fn workerd_logs(
    ctx: &Arc<Context>,
    names: &[String],
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
) {
    if let Some(out) = stdout {
        let (ctx, names) = (Arc::clone(ctx), names.to_vec());
        tokio::spawn(async move {
            let mut lines = BufReader::new(out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let attributed = names
                    .iter()
                    .find_map(|n| opngw_workerd::log_line(&line, n).map(|l| (n.clone(), l)));
                if let Some((name, (error, text))) = attributed {
                    ctx.output
                        .log(&name, if error { "stderr" } else { "stdout" }, &text);
                } else {
                    let text = serde_json::from_str::<serde_json::Value>(&line)
                        .ok()
                        .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_owned))
                        .unwrap_or(line);
                    ctx.output.log("workerd", "stdout", &text);
                }
            }
        });
    }
    pipe(ctx, "workerd", "stderr", stderr);
}
