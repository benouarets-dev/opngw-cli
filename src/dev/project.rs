//! The project `opngw dev` runs (opngw ADR-0124 §1, §6): `opngw.yaml` or the local translation
//! of a Wrangler file, the variables and secrets of `.dev.vars` and `--var`, and per component
//! what runs it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use opngw_core::manifest::{Component, Manifest, ObjectRuntime, ResourceKind, Source};

use crate::Error;

/// The manifest's file name.
pub(crate) const MANIFEST: &str = "opngw.yaml";
/// Wrangler's file of local secrets (dotenv syntax).
pub(crate) const DEV_VARS: &str = ".dev.vars";

/// A loaded project.
#[derive(Debug, Clone)]
pub(crate) struct Project {
    pub root: PathBuf,
    pub manifest: Manifest,
    /// `opngw.yaml`, or the Wrangler file it was translated from.
    pub source: String,
    /// Warnings of the translation.
    pub warnings: Vec<String>,
}

/// Reads `opngw.yaml`, else translates the Wrangler file (opngw ADR-0122) without the server.
pub(crate) fn load(root: &Path) -> Result<Project, Error> {
    let manifest_path = root.join(MANIFEST);
    if manifest_path.is_file() {
        let text = std::fs::read_to_string(&manifest_path)
            .map_err(|e| Error::Io(manifest_path.display().to_string(), e))?;
        let manifest = parse(&text, MANIFEST)?;
        return Ok(Project {
            root: root.to_owned(),
            manifest,
            source: MANIFEST.to_owned(),
            warnings: Vec::new(),
        });
    }
    let mut files = BTreeMap::new();
    for name in opngw_wrangler::READ_FILES {
        if let Ok(text) = std::fs::read_to_string(root.join(name)) {
            files.insert(name.to_owned(), text);
        }
    }
    let translation = opngw_wrangler::translate(&opngw_wrangler::Input {
        files,
        host: Some("app.localhost".to_owned()),
    });
    let source = translation
        .source
        .clone()
        .unwrap_or_else(|| MANIFEST.to_owned());
    let line = |d: &opngw_wrangler::Diagnostic| {
        let level = match d.level {
            opngw_wrangler::Level::Error => "error",
            opngw_wrangler::Level::Warning => "warning",
            opngw_wrangler::Level::Info => "info",
        };
        format!("{source}: {level}: {d}")
    };
    if !translation.ok {
        if translation.source.is_none()
            && translation
                .diagnostics
                .iter()
                .any(|d| d.code == "no_wrangler_config")
        {
            return Err(Error::Usage(format!(
                "{} has no {MANIFEST} and no wrangler.json, wrangler.jsonc or wrangler.toml",
                root.display()
            )));
        }
        let lines: Vec<String> = translation.diagnostics.iter().map(line).collect();
        return Err(Error::Document(lines.join("\n")));
    }
    let text = translation.manifest.clone().unwrap_or_default();
    let manifest = parse(&text, &source)?;
    Ok(Project {
        root: root.to_owned(),
        manifest,
        source: source.clone(),
        warnings: translation
            .diagnostics
            .iter()
            .filter(|d| d.level != opngw_wrangler::Level::Info)
            .map(line)
            .collect(),
    })
}

fn parse(text: &str, source: &str) -> Result<Manifest, Error> {
    opngw_core::manifest::parse(text).map_err(|problems| {
        Error::Document(
            problems
                .iter()
                .map(|p| format!("{source}:{p}"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    })
}

/// `KEY=VALUE` lines (dotenv: `#` comments, optional `export`, quoted values).
pub(crate) fn dotenv(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            let inner = &value[1..value.len() - 1];
            if value.starts_with('"') {
                inner.replace("\\n", "\n").replace("\\\"", "\"")
            } else {
                inner.to_owned()
            }
        } else {
            value
                .split_once(" #")
                .map_or(value, |(v, _)| v)
                .trim()
                .to_owned()
        };
        out.insert(key.trim().to_owned(), value);
    }
    out
}

/// What runs a component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Run {
    /// An isolate in workerd; its bundle comes from `bundle`.
    Isolate {
        settings: opngw_workerd::Isolate,
        bundle: Bundle,
    },
    /// A process (and a static site served by `opngw dev`).
    Process(Steps),
    /// Cannot run without Docker.
    Skipped(String),
}

/// Where an isolate's bundle comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Bundle {
    /// The build context is the bundle (plain JavaScript).
    Context,
    /// The component's `dev` command writes it to `OPNGW_DEV_OUT`.
    Command(String),
    /// The `wrangler` preset's steps (install, build, pack into `OPNGW_DEV_OUT`).
    Pack(Steps),
}

/// Shell steps in the build context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Steps {
    pub install: Option<String>,
    pub installed: Option<String>,
    pub build: Option<String>,
    pub start: Option<String>,
    /// Directories of a static site served by `opngw dev` (the first that exists).
    pub serve: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Restart on changes (`dev.watch`).
    pub watch: bool,
}

/// One component as `opngw dev` runs it.
#[derive(Debug, Clone)]
pub(crate) struct Unit {
    pub name: String,
    pub run: Run,
    /// The build context, absolute.
    pub context: PathBuf,
    /// The component's own variables and secrets (expanded; `opngw dev` adds `PORT` and the
    /// `OPNGW_` variables).
    pub env: BTreeMap<String, String>,
    /// The manifest's port (a process gets it when it is free).
    pub port: Option<u16>,
    /// It hosts Durable Object classes in a class host (opngw ADR-0121).
    pub class_host: bool,
}

/// What `opngw dev` needs of a manifest besides the components.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub units: Vec<Unit>,
    /// The environment's name (`OPNGW_ENVIRONMENT`).
    pub environment: String,
    /// Problems that do not stop `opngw dev`.
    pub warnings: Vec<String>,
}

/// The values of `.dev.vars` and `--var`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Values {
    pub vars: BTreeMap<String, String>,
}

impl Values {
    /// `.dev.vars` of `root`, then `--var` (which win).
    pub(crate) fn read(root: &Path, extra: &[String]) -> Result<Self, Error> {
        let mut vars = match std::fs::read_to_string(root.join(DEV_VARS)) {
            Ok(text) => dotenv(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(Error::Io(DEV_VARS.into(), e)),
        };
        for pair in extra {
            let Some((key, value)) = pair.split_once('=') else {
                return Err(Error::Usage(format!("--var {pair}: expected KEY=VALUE")));
            };
            vars.insert(key.to_owned(), value.to_owned());
        }
        Ok(Self { vars })
    }
}

/// The steps of a component: `dev`, else its preset's local steps.
fn steps(component: &Component) -> Result<Steps, String> {
    if let Some(dev) = &component.dev {
        return Ok(Steps {
            start: Some(dev.command.clone()),
            watch: dev.watch,
            ..Steps::default()
        });
    }
    let build = match &component.source {
        Source::Build(build) => build,
        Source::Image(image) => {
            return Err(format!(
                "runs the image {image}, which needs a container runtime; add `dev: <command>`"
            ));
        }
    };
    let Some(preset) = component.preset.filter(|_| build.dockerfile.is_none()) else {
        return Err(
            "is built from a Dockerfile, which needs Docker; add `dev: <command>`".to_owned(),
        );
    };
    let Some(local) = preset.local(build.command.as_deref(), component.start.as_deref()) else {
        return Err(format!(
            "the preset {} has no local steps; add `dev: <command>`",
            preset.as_str()
        ));
    };
    Ok(Steps {
        install: local.install,
        installed: local.installed.map(str::to_owned),
        build: local.build,
        start: local.start,
        serve: local.serve.iter().map(|s| (*s).to_owned()).collect(),
        env: local
            .env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        watch: true,
    })
}

/// The build context of a component, absolute.
fn context(root: &Path, component: &Component) -> PathBuf {
    match &component.source {
        Source::Build(build) => root.join(&build.context),
        Source::Image(_) => root.to_owned(),
    }
}

/// Management access (opngw ADR-0138) gets its token only in a deployment, after a person
/// approved it: locally its values come from `.dev.vars` or `--var`, else a warning names them.
fn management_access(manifest: &Manifest, values: &Values) -> Vec<String> {
    use opngw_core::manifest::{MANAGEMENT_SECRET, MANAGEMENT_VARIABLES};
    manifest
        .resources
        .iter()
        .filter(|(_, spec)| spec.kind == ResourceKind::ManagementAccess)
        .filter_map(|(name, _)| {
            let missing: Vec<String> = MANAGEMENT_VARIABLES
                .iter()
                .chain([&MANAGEMENT_SECRET])
                .map(|v| format!("{name}-{v}"))
                .filter(|key| !values.vars.contains_key(key))
                .collect();
            (!missing.is_empty()).then(|| {
                format!(
                    "management access {name} has a token only when deployed; for local runs \
                     add {} to {DEV_VARS} (your console's address, the tenant's id and a token \
                     of your own)",
                    missing
                        .iter()
                        .map(|k| format!("{k}=…"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
        })
        .collect()
}

/// What runs each component, with its variables.
#[allow(clippy::too_many_lines)] // the deployment's variable rules, then the runtime per kind
pub(crate) fn plan(
    project: &Project,
    environment: Option<&str>,
    values: &Values,
) -> Result<Plan, Error> {
    let manifest = &project.manifest;
    let overrides = match environment {
        Some(name) => Some(manifest.environment(name).ok_or_else(|| {
            Error::Usage(format!(
                "--env {name}: the manifest has no such environment ({})",
                manifest
                    .environments
                    .iter()
                    .map(|e| e.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?),
        None => None,
    };
    let environment = environment.unwrap_or("dev").to_owned();
    let class_hosts = manifest.class_host_components();
    let mut warnings = management_access(manifest, values);
    let mut units = Vec::new();
    for component in &manifest.components {
        if component.postgres {
            warnings.push(format!(
                "{}: the PostgreSQL instance of a resource needs a container runtime; pass \
                 --var <BINDING>_DATABASE_URL=… for your own PostgreSQL",
                component.name
            ));
            continue;
        }
        let o = overrides.and_then(|e| e.overrides.get(&component.name));
        let mut vars = component.env.clone();
        let mut refs = component.secrets.clone();
        if let Some(o) = o {
            vars.extend(o.env.clone());
            refs.extend(o.secrets.clone());
            for key in o.env.keys() {
                refs.remove(key);
            }
            for key in o.secrets.keys() {
                vars.remove(key);
            }
        }
        let builtin = |name: &str| match name {
            "OPNGW_APPLICATION" => Some(manifest.name.clone()),
            "OPNGW_ENVIRONMENT" => Some(environment.clone()),
            "OPNGW_COMPONENT" => Some(component.name.clone()),
            _ => None,
        };
        let mut env = BTreeMap::new();
        for (key, value) in &vars {
            let expanded = opngw_core::manifest::expand(value, &|name| {
                values.vars.get(name).cloned().or_else(|| builtin(name))
            });
            match expanded {
                Ok(v) => {
                    env.insert(key.clone(), v);
                }
                Err(e) => {
                    warnings.push(format!("{}.env.{key}: {e}; left out", component.name));
                }
            }
        }
        for (variable, secret) in &refs {
            match values
                .vars
                .get(variable)
                .or_else(|| values.vars.get(secret))
            {
                Some(value) => {
                    env.insert(variable.clone(), value.clone());
                }
                None => warnings.push(format!(
                    "{}: the secret {secret} ({variable}) has no value; add {variable}=… to \
                     {DEV_VARS} or pass --var {variable}=…",
                    component.name
                )),
            }
        }
        let run = if let Some(isolate) = &component.isolate {
            let settings = opngw_workerd::Isolate {
                main: isolate.main.clone(),
                compatibility_date: isolate.compatibility_date.clone(),
                compatibility_flags: isolate.compatibility_flags.clone(),
                asleep: false,
            };
            let bundle = if let Some(dev) = &component.dev {
                Bundle::Command(dev.command.clone())
            } else if component.preset == Some(opngw_core::manifest::Preset::Wrangler) {
                match steps(component) {
                    Ok(mut s) => {
                        if let Source::Build(build) = &component.source {
                            s.env.extend(build.args.clone());
                        }
                        s.env
                            .insert("OPNGW_ENVIRONMENT".to_owned(), environment.clone());
                        Bundle::Pack(s)
                    }
                    Err(e) => {
                        units.push(skipped(project, component, e, env));
                        continue;
                    }
                }
            } else {
                Bundle::Context
            };
            Run::Isolate { settings, bundle }
        } else {
            match steps(component) {
                Ok(s) => Run::Process(s),
                Err(e) => Run::Skipped(e),
            }
        };
        units.push(Unit {
            name: component.name.clone(),
            run,
            context: context(&project.root, component),
            env,
            port: component.port,
            class_host: class_hosts.contains(component.name.as_str()),
        });
    }
    Ok(Plan {
        units,
        environment,
        warnings,
    })
}

fn skipped(
    project: &Project,
    component: &Component,
    reason: String,
    env: BTreeMap<String, String>,
) -> Unit {
    Unit {
        name: component.name.clone(),
        run: Run::Skipped(reason),
        context: context(&project.root, component),
        env,
        port: component.port,
        class_host: false,
    }
}

/// A namespace of the manifest, by its resource name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Namespace {
    pub class_name: String,
    pub component: String,
    pub runtime: ObjectRuntime,
    pub unique_key: String,
}

/// `dev-<environment>-<class>`, the local unique key of a namespace.
pub(crate) fn unique_key(environment: &str, class_name: &str) -> String {
    opngw_workerd::unique_key("dev", environment, class_name)
}

/// The Durable Object namespaces of the manifest.
pub(crate) fn namespaces(manifest: &Manifest, environment: &str) -> BTreeMap<String, Namespace> {
    manifest
        .resources
        .iter()
        .filter(|(_, spec)| spec.kind == ResourceKind::DurableObject)
        .filter_map(|(name, spec)| {
            let object = spec.durable_object.as_ref()?;
            Some((
                name.clone(),
                Namespace {
                    class_name: object.class_name.clone(),
                    component: object.component.clone(),
                    runtime: manifest.object_runtime(spec)?,
                    unique_key: unique_key(environment, &object.class_name),
                },
            ))
        })
        .collect()
}

/// The queues a component consumes, by queue.
pub(crate) fn consumers(manifest: &Manifest) -> BTreeMap<String, String> {
    manifest
        .components
        .iter()
        .flat_map(|c| {
            c.consumers
                .iter()
                .map(|q| (q.queue.clone(), c.name.clone()))
        })
        .collect()
}

/// The components that fire on each cron expression.
pub(crate) fn crons(manifest: &Manifest) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for component in &manifest.components {
        for cron in &component.cron {
            out.entry(cron.clone())
                .or_default()
                .insert(component.name.clone());
        }
    }
    out
}
