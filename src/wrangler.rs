//! Workers projects (opngw ADR-0122): a directory with a Wrangler configuration
//! (`wrangler.json`, `wrangler.jsonc` or `wrangler.toml`) and no `opngw.yaml` is translated by the
//! control plane's dry run, `POST /tenants/{tenant}/applications/translate`. `opngw deploy` and
//! `opngw link` use the translation in memory and write nothing; `opngw translate` shows it and
//! writes `opngw.yaml` only with `--write`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use http::Method;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::login::{self, Options};
use crate::project::MANIFEST;
use crate::{Client, Error, write};

/// Wrangler's configuration files in Wrangler's order: the first one found is read.
pub(crate) const CONFIGS: [&str; 3] = ["wrangler.json", "wrangler.jsonc", "wrangler.toml"];
/// Further files the translator reads when they are there (framework detection, secret names).
const EXTRA: [&str; 2] = ["package.json", ".dev.vars.example"];

/// One finding of the translator (ADR-0122 §8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// `error`, `warning` or `info`.
    pub level: String,
    /// Key path in Wrangler's notation (`d1_databases[0].binding`); empty for the whole file.
    #[serde(default)]
    pub path: String,
    /// Code from the catalog, e.g. `unsupported_binding`.
    pub code: String,
    pub message: String,
    /// Link to the code's entry in the reference.
    #[serde(default)]
    pub docs: Option<String>,
}

/// The framework the translator detected.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Framework {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub adapter: Option<String>,
}

/// The answer of the dry run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Translation {
    /// The Wrangler file read; `None` when there was none.
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub framework: Option<Framework>,
    pub ok: bool,
    /// The `opngw.yaml` text (only when `ok`).
    #[serde(default)]
    pub manifest: Option<String>,
    /// Dockerfiles of the build per component (only when `ok`).
    #[serde(default)]
    pub dockerfiles: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// The Wrangler file of `dir`, if it has one.
pub(crate) fn config(dir: &Path) -> Option<&'static str> {
    CONFIGS.into_iter().find(|name| dir.join(name).is_file())
}

/// The files the translator reads from `dir`, by name; `None` without a Wrangler file.
fn files(dir: &Path) -> Result<Option<BTreeMap<String, String>>, Error> {
    let Some(source) = config(dir) else {
        return Ok(None);
    };
    let mut files = BTreeMap::new();
    for name in std::iter::once(source).chain(EXTRA) {
        let path = dir.join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                files.insert(name.to_owned(), text);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::Io(path.display().to_string(), e)),
        }
    }
    Ok(Some(files))
}

/// Sends the Wrangler files of `dir` to the dry run; `None` when `dir` has no Wrangler file.
pub(crate) async fn translate(
    client: &Client,
    tenant: &str,
    dir: &Path,
    host: Option<&str>,
) -> Result<Option<Translation>, Error> {
    let Some(files) = files(dir)? else {
        return Ok(None);
    };
    let mut body = json!({ "files": files });
    if let Some(host) = host {
        body["host"] = json!(host);
    }
    client
        .call(
            Method::POST,
            &format!("/tenants/{tenant}/applications/translate"),
            Some(&body),
        )
        .await
        .map(Some)
}

/// The application name of a translated manifest. The control plane has checked the manifest
/// with its own (possibly newer) parser, so only the name is read here.
pub(crate) fn name(manifest: &str) -> Result<String, Error> {
    #[derive(Deserialize)]
    struct Named {
        name: String,
    }
    serde_saphyr::from_str::<Named>(manifest)
        .map(|n| n.name)
        .map_err(|e| Error::Document(format!("the translated manifest has no name: {e}")))
}

/// Diagnostics grouped by level (errors, warnings, notes), each with its key path, code and docs
/// link; `file` stands in for an empty path.
pub(crate) fn diagnostics(file: &str, list: &[Diagnostic]) -> String {
    let mut text = String::new();
    for (level, title) in [
        ("error", "Errors"),
        ("warning", "Warnings"),
        ("info", "Notes"),
    ] {
        let found: Vec<&Diagnostic> = list.iter().filter(|d| d.level == level).collect();
        if found.is_empty() {
            continue;
        }
        let _ = writeln!(text, "{title} ({}):", found.len());
        for d in found {
            let path = if d.path.is_empty() { file } else { &d.path };
            let _ = writeln!(text, "  {path}: {} [{}]", d.message, d.code);
            if let Some(docs) = d.docs.as_deref().filter(|l| !l.is_empty()) {
                let _ = writeln!(text, "    {docs}");
            }
        }
    }
    // A level the catalog does not know yet is still shown.
    for d in list
        .iter()
        .filter(|d| !matches!(d.level.as_str(), "error" | "warning" | "info"))
    {
        let _ = writeln!(text, "{}: {}: {} [{}]", d.level, d.path, d.message, d.code);
    }
    text
}

/// `N errors, N warnings, N notes`, leaving out the levels that have none.
fn counts(list: &[Diagnostic]) -> String {
    let parts: Vec<String> = [
        ("error", "error", "errors"),
        ("warning", "warning", "warnings"),
        ("info", "note", "notes"),
    ]
    .into_iter()
    .filter_map(|(level, one, many)| {
        let n = list.iter().filter(|d| d.level == level).count();
        (n > 0).then(|| format!("{n} {}", if n == 1 { one } else { many }))
    })
    .collect();
    parts.join(", ")
}

/// The first line of a report: what was read and what was detected.
fn headline(t: &Translation) -> String {
    let source = t.source.as_deref().unwrap_or("the Wrangler configuration");
    let framework = t.framework.as_ref().map_or_else(String::new, |f| {
        f.adapter.as_deref().map_or_else(
            || format!(" ({})", f.name),
            |adapter| format!(" ({}, adapter {adapter})", f.name),
        )
    });
    let verdict = if t.ok {
        "runs on opngw"
    } else {
        "cannot run on opngw"
    };
    let counts = counts(&t.diagnostics);
    if counts.is_empty() {
        format!("./{source}{framework} {verdict}.\n")
    } else {
        format!("./{source}{framework} {verdict}: {counts}.\n")
    }
}

/// The headline and the grouped diagnostics.
pub(crate) fn report(t: &Translation) -> String {
    let source = t.source.as_deref().unwrap_or("wrangler");
    let mut text = headline(t);
    text.push_str(&diagnostics(source, &t.diagnostics));
    text
}

/// The error of a translation with errors; `outcome` says what did not happen.
pub(crate) fn refused(t: &Translation, outcome: &str) -> Error {
    let source = t.source.as_deref().unwrap_or("the Wrangler configuration");
    Error::Invalid(format!(
        "./{source} cannot run on opngw ({}); {outcome}",
        counts(&t.diagnostics)
    ))
}

/// What a deployment answers with `422 wrangler_unsupported`: the error diagnostics, one per line.
pub(crate) fn rejection(list: &[Diagnostic]) -> String {
    let mut text =
        String::from("the Wrangler configuration cannot run on opngw; nothing was deployed");
    for d in list {
        let _ = write!(text, "\n  {}: {} [{}]", d.path, d.message, d.code);
        if let Some(docs) = d.docs.as_deref().filter(|l| !l.is_empty()) {
            let _ = write!(text, " ({docs})");
        }
    }
    text
}

/// What `opngw translate` was asked for.
#[derive(Debug, Default)]
pub(crate) struct Request<'a> {
    pub host: Option<&'a str>,
    pub write: bool,
    pub force: bool,
    pub json: bool,
}

/// `opngw translate`: shows the `opngw.yaml` a deployment of `cwd` would use and the diagnostics;
/// `--write` stores it as `./opngw.yaml`.
pub(crate) async fn run(
    options: &Options,
    dir: &Path,
    cwd: &Path,
    request: &Request<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    if config(cwd).is_none() {
        return Err(Error::Usage(format!(
            "no Wrangler configuration ({}) in {}",
            CONFIGS.join(", "),
            cwd.display()
        )));
    }
    let target = cwd.join(MANIFEST);
    let exists = target.exists();
    if request.write && exists && !request.force {
        return Err(Error::Usage(format!(
            "{} exists already; pass --force to replace it",
            target.display()
        )));
    }
    let connection = login::connect(options, dir).await?;
    let t = translate(&connection.client, &connection.tenant, cwd, request.host)
        .await?
        .ok_or_else(|| Error::Usage("the Wrangler configuration disappeared".into()))?;
    if request.json {
        let text = serde_json::to_string_pretty(&t).map_err(|e| Error::Usage(e.to_string()))?;
        write(out, &format!("{text}\n"))?;
    } else {
        let mut text = String::new();
        if let Some(manifest) = t.manifest.as_deref() {
            text.push_str(manifest);
            if !manifest.ends_with('\n') {
                text.push('\n');
            }
            text.push('\n');
        }
        text.push_str(&report(&t));
        write(out, &text)?;
    }
    let Some(manifest) = t.manifest.as_deref().filter(|_| t.ok) else {
        return Err(refused(&t, "nothing was written"));
    };
    if request.write {
        std::fs::write(&target, manifest)
            .map_err(|e| Error::Io(target.display().to_string(), e))?;
        if !request.json {
            write(
                out,
                &format!(
                    "Wrote ./{MANIFEST}. It now wins over ./{}: deployments use it as it is \
                     and no longer translate.\n",
                    t.source.as_deref().unwrap_or("wrangler")
                ),
            )?;
        }
    } else if !request.json {
        let note = if exists {
            format!("./{MANIFEST} exists and wins: deployments use it, not this translation.\n")
        } else {
            format!(
                "Nothing written: deployments translate ./{} themselves. Pass --write to keep \
                 the result as ./{MANIFEST}.\n",
                t.source.as_deref().unwrap_or("wrangler")
            )
        };
        write(out, &note)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(level: &str, path: &str, code: &str) -> Diagnostic {
        Diagnostic {
            level: level.into(),
            path: path.into(),
            code: code.into(),
            message: format!("{code} message"),
            docs: Some(format!(
                "https://developers.opngw.com/reference/wrangler#{code}"
            )),
        }
    }

    #[test]
    fn diagnostics_are_grouped_by_level() {
        let list = [
            d("info", "", "secret_names"),
            d("warning", "limits.cpu_ms", "not_enforced"),
            d("error", "ai", "unsupported_binding"),
            d("error", "site", "workers_sites"),
        ];
        let text = diagnostics("wrangler.jsonc", &list);
        assert_eq!(
            text,
            "Errors (2):\n  ai: unsupported_binding message [unsupported_binding]\n    \
             https://developers.opngw.com/reference/wrangler#unsupported_binding\n  site: \
             workers_sites message [workers_sites]\n    \
             https://developers.opngw.com/reference/wrangler#workers_sites\nWarnings (1):\n  \
             limits.cpu_ms: not_enforced message [not_enforced]\n    \
             https://developers.opngw.com/reference/wrangler#not_enforced\nNotes (1):\n  \
             wrangler.jsonc: secret_names message [secret_names]\n    \
             https://developers.opngw.com/reference/wrangler#secret_names\n"
        );
        assert_eq!(counts(&list), "2 errors, 1 warning, 1 note");
        assert_eq!(counts(&[]), "");
    }

    #[test]
    fn the_wrangler_order_decides_the_file() {
        let dir = crate::testing::temp("wrangler-order");
        assert_eq!(config(&dir), None);
        assert!(files(&dir).unwrap().is_none());
        std::fs::write(dir.join("wrangler.toml"), "name = \"a\"").unwrap();
        std::fs::write(dir.join("wrangler.jsonc"), "{}").unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        std::fs::write(dir.join("README.md"), "not sent").unwrap();
        assert_eq!(config(&dir), Some("wrangler.jsonc"));
        let sent = files(&dir).unwrap().unwrap();
        assert_eq!(
            sent.keys().collect::<Vec<_>>(),
            ["package.json", "wrangler.jsonc"]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
