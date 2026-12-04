//! `link`, `deploy`, `logs` and `env` against a fake management API.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use crate::testing::{Fake, Seen, logged_in, temp};
use crate::{Error, run};

const MANIFEST: &str = "version: 1\nname: shop\ncomponents:\n  web:\n    kind: application\n    preset: nextjs\nenvironments:\n  staging: { branch: develop }\n  production: {}\n";

fn application(manifest: &str) -> String {
    json!({
        "id": "a1",
        "name": "shop",
        "components": [{ "name": "web" }, { "name": "jobs" }],
        "environments": ["staging", "production"],
        "manifest": manifest,
    })
    .to_string()
}

fn me() -> String {
    json!({
        "user": { "email": "dev@example.com" },
        "organizations": [{
            "organization": { "id": "o1", "name": "Acme", "slug": "acme" },
            "tenants": [{ "tenant": { "id": "t1", "name": "Default", "slug": "default" } }],
        }],
    })
    .to_string()
}

/// The fake API of one application `shop` (`a1`) in tenant `t1`; a deployment `d1` builds, rolls
/// out and ends with `outcome`.
fn api(outcome: &'static str) -> Fake {
    let polls = Arc::new(AtomicUsize::new(0));
    Fake::start(move |seen: &Seen| {
        let ok = |body: String| (200, body);
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => ok(me()),
            ("GET", "/tenants/t1/applications?q=shop&limit=200") => {
                ok(json!({ "applications": [{ "id": "a1", "name": "shop" }], "total": 1 }).to_string())
            }
            ("GET", "/tenants/t1/applications/a1") => ok(application("version: 1\nname: shop\n")),
            ("PUT", "/tenants/t1/applications/a1") => ok(application(MANIFEST)),
            ("GET", "/tenants/t1/applications/a1/source") => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
            ("POST", "/tenants/t1/applications/a1/deployments") => (
                201,
                json!({ "id": "d1", "environment": "production", "status": "building" })
                    .to_string(),
            ),
            ("GET", "/tenants/t1/applications/a1/deployments/d1") => {
                let n = polls.fetch_add(1, Ordering::SeqCst);
                let (status, log, build) = match n {
                    0 => ("building", "step 1\n", "running"),
                    1 => ("rolling_out", "step 1\nstep 2\n", "succeeded"),
                    _ => (outcome, "step 1\nstep 2\n", "succeeded"),
                };
                ok(json!({
                    "id": "d1",
                    "environment": "production",
                    "status": status,
                    "message": if outcome == "failed" { Some("health check failed") } else { None },
                    "builds": [{ "component": "web", "status": build, "log": log }],
                    "containers": [{ "component": "web", "replica": 0, "state": "healthy", "current": n > 0 }],
                })
                .to_string())
            }
            ("GET", "/tenants/t1/applications/a1/deployments?limit=50") => ok(json!({
                "deployments": [{ "id": "d1", "environment": "production", "status": "succeeded" }],
                "total": 1,
            })
            .to_string()),
            ("GET", "/tenants/t1/managed-routes") => ok(json!([
                { "application_id": "a1", "environment": "production", "host": "shop.example.com", "prefix": "/" },
                { "application_id": "a1", "environment": "staging", "host": "staging.example.com", "prefix": "/" },
                { "application_id": "zz", "environment": "production", "host": "other.example.com", "prefix": "/" },
            ])
            .to_string()),
            ("GET", "/tenants/t1/applications/a1/logs?environment=production&component=web&tail=200") => {
                ok(json!({ "environment": "production", "component": "web", "lines": [
                    { "replica": 0, "stream": "stdout", "time": "2026-12-03T10:00:02Z", "text": "ready" },
                    { "replica": 0, "stream": "stdout", "time": "2026-12-03T10:00:01Z", "text": "starting" },
                ]})
                .to_string())
            }
            ("GET", "/tenants/t1/applications/a1/logs?environment=production&component=jobs&tail=200") => (
                400,
                json!({ "error": "bad_request", "message": "no component \"jobs\"" }).to_string(),
            ),
            ("GET", "/tenants/t1/applications/a1/inputs?environment=production") => ok(json!({
                "environment": "production",
                "secrets": [{ "name": "smtp-password", "source": "input", "set": false }],
                "variables": [{ "name": "PUBLIC_URL", "default": "https://shop.example.com", "value": null }],
                "missing": [],
                "sign_in": [],
            })
            .to_string()),
            ("PUT", "/tenants/t1/applications/a1/secrets/production/smtp-password") => {
                (204, String::new())
            }
            _ => (
                404,
                json!({ "error": "not_found", "message": format!("unexpected {} {}", seen.method, seen.path) })
                    .to_string(),
            ),
        }
    })
}

async fn opngw(config: &Path, cwd: &Path, args: &[&str]) -> (Result<(), Error>, String) {
    let mut line = vec![
        "opngw",
        "--config-dir",
        config.to_str().unwrap(),
        "--cwd",
        cwd.to_str().unwrap(),
    ];
    line.extend_from_slice(args);
    let mut out = Vec::new();
    let result = run(line, &mut out).await;
    (result, String::from_utf8(out).unwrap())
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one story: link, deploy, logs, env, unlink
async fn link_deploy_logs_env_and_unlink() {
    let fake = api("succeeded");
    let dir = temp("project");
    let config = logged_in(&dir, &fake.url);
    let project = dir.join("shop");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(project.join("web")).unwrap();
    std::fs::write(project.join("opngw.yaml"), MANIFEST).unwrap();

    let (result, text) = opngw(&config, &project, &["link", "--app", "shop"]).await;
    result.unwrap();
    assert!(text.contains("Linked"), "{text}");
    assert!(text.contains("Added .opngw/ to .gitignore."), "{text}");
    let link: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(project.join(".opngw/project.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(link["application_id"], "a1");
    assert_eq!(link["tenant_id"], "t1");
    assert_eq!(link["server"], fake.url.as_str());

    // From a subdirectory: the link is found, the manifest stored, the deployment followed.
    let (result, text) = opngw(
        &config,
        &project.join("web"),
        &["deploy", "--prod", "--wait"],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("Stored ./opngw.yaml as the manifest of shop."),
        "{text}"
    );
    assert!(text.contains("  [web] step 1\n"), "{text}");
    assert_eq!(text.matches("[web] step 1").count(), 1, "{text}");
    assert!(text.contains("  [web] step 2\n"), "{text}");
    assert!(text.contains("  [web#0] healthy\n"), "{text}");
    assert!(
        text.contains("Ready.\n  https://shop.example.com/\n"),
        "{text}"
    );
    assert!(!text.contains("staging.example.com"), "{text}");
    let manifest: serde_json::Value =
        serde_json::from_str(&fake.body("PUT /tenants/t1/applications/a1").unwrap()).unwrap();
    assert_eq!(manifest["manifest"], MANIFEST);
    let started: serde_json::Value = serde_json::from_str(
        &fake
            .body("POST /tenants/t1/applications/a1/deployments")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(started["environment"], "production");

    // Logs of every component, oldest first; a component without containers is left out.
    let (result, text) = opngw(&config, &project, &["logs", "--env", "production"]).await;
    result.unwrap();
    assert_eq!(
        text,
        "2026-12-03T10:00:01Z web#0 starting\n2026-12-03T10:00:02Z web#0 ready\n"
    );
    let (result, text) = opngw(
        &config,
        &project,
        &["logs", "-e", "production", "-c", "web", "--json"],
    )
    .await;
    result.unwrap();
    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["text"], "starting");
    assert_eq!(first["component"], "web");
    let (result, text) = opngw(
        &config,
        &project,
        &["logs", "--build", "--env", "production"],
    )
    .await;
    result.unwrap();
    assert!(text.contains("[web] step 2"), "{text}");

    // Variables into .env.local; secrets only by name.
    let (result, text) = opngw(&config, &project, &["env", "ls", "--env", "production"]).await;
    result.unwrap();
    assert!(text.contains("smtp-password  secret    missing"), "{text}");
    let (result, text) = opngw(&config, &project, &["env", "pull", "--env", "production"]).await;
    result.unwrap();
    assert!(text.contains("Wrote 1 variable"), "{text}");
    assert!(text.contains("1 secret is not included"), "{text}");
    let dotenv = std::fs::read_to_string(project.join(".env.local")).unwrap();
    assert!(
        dotenv.contains("PUBLIC_URL=https://shop.example.com\n"),
        "{dotenv}"
    );
    assert!(dotenv.contains("# smtp-password=\n"), "{dotenv}");
    let (result, _) = opngw(&config, &project, &["env", "pull", "--env", "production"]).await;
    // Standard input of the tests may be a terminal; without one the file is not replaced.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        assert!(matches!(result, Err(Error::Usage(m)) if m.contains("--yes")));
    }

    // A secret's value never comes from an argument.
    let target = crate::project::target(
        &crate::login::Options::default(),
        &config,
        &project,
        Some("shop"),
    )
    .await
    .unwrap();
    let mut out = Vec::new();
    crate::env::add(
        &target,
        ("smtp-password", Some("production")),
        || Ok("s3cret".into()),
        &mut out,
    )
    .await
    .unwrap();
    let body = fake
        .body("PUT /tenants/t1/applications/a1/secrets/production/smtp-password")
        .unwrap();
    assert_eq!(body, r#"{"value":"s3cret"}"#);
    let result = crate::env::add(
        &target,
        ("NOPE", Some("production")),
        || panic!("asked for a value of an unknown name"),
        &mut out,
    )
    .await;
    assert!(matches!(result, Err(Error::Usage(m)) if m.contains("env ls")));
    assert!(
        crate::command()
            .try_get_matches_from(["opngw", "env", "add", "smtp-password", "s3cret"])
            .is_err()
    );

    let (result, text) = opngw(&config, &project.join("web"), &["unlink"]).await;
    result.unwrap();
    assert!(text.starts_with("Unlinked"), "{text}");
    let (result, _) = opngw(&config, &project, &["deploy"]).await;
    assert!(matches!(result, Err(Error::Usage(m)) if m.contains("run `opngw link`")));
    assert!(
        fake.requests().iter().all(|r| !r.contains("unexpected")),
        "{:?}",
        fake.requests()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_failed_deployment_exits_non_zero() {
    let fake = api("failed");
    let dir = temp("failed");
    let config = logged_in(&dir, &fake.url);
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "deploy",
            "--app",
            "shop",
            "--env",
            "production",
            "--wait",
            "--json",
        ],
    )
    .await;
    assert!(
        matches!(&result, Err(Error::Invalid(m)) if m.contains("d1 failed: health check failed")),
        "{result:?}"
    );
    let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["status"], "failed");
    assert_eq!(answer["urls"], json!([]));
    // No opngw.yaml in the directory: nothing stored.
    assert!(!fake.requests().iter().any(|r| r.starts_with("PUT")));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn errors_name_the_next_step() {
    let dir = temp("next-step");
    let config = dir.join("config");
    let (result, _) = opngw(&config, &dir, &["deploy", "--app", "shop"]).await;
    assert!(matches!(result, Err(Error::Usage(m)) if m.contains("run `opngw login")));
    let (result, _) = opngw(&config, &dir, &["env", "ls"]).await;
    assert!(matches!(result, Err(Error::Usage(m)) if m.contains("run `opngw link`")));
    let (result, text) = opngw(&config, &dir, &["unlink"]).await;
    result.unwrap();
    assert_eq!(text, "This directory is not linked.\n");
    let parsed = crate::command().try_get_matches_from(["opngw", "deploy", "--prod", "--env", "x"]);
    assert!(parsed.is_err(), "--prod and --env exclude each other");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn storage_lists_copies_and_removes() {
    let fake = Fake::start(|seen: &Seen| {
        match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/me") => (200, me()),
        ("GET", "/tenants/t1/storage/buckets/media/objects?prefix=docs%2F&limit=1000") => (
            200,
            json!({
                "folders": ["docs/old/"],
                "objects": [{ "key": "docs/a.txt", "size": 5, "etag": "e", "last_modified": "2026-12-03T10:00:00Z" }],
                "next_token": null,
            })
            .to_string(),
        ),
        ("PUT", "/tenants/t1/storage/buckets/media/object?key=docs%2Fnote.txt") => (
            201,
            json!({ "key": "docs/note.txt", "etag": "e" }).to_string(),
        ),
        ("DELETE", "/tenants/t1/storage/buckets/media/object?key=docs%2Fa.txt") => {
            (204, String::new())
        }
        _ => (404, json!({ "error": "not_found", "message": "not found" }).to_string()),
    }
    });
    let dir = temp("storage");
    let config = logged_in(&dir, &fake.url);
    let file = dir.join("note.txt");
    std::fs::write(&file, "hello").unwrap();

    let (result, text) = opngw(&config, &dir, &["storage", "ls", "media/docs/"]).await;
    result.unwrap();
    assert!(
        text.contains("docs/old/") && text.contains("docs/a.txt"),
        "{text}"
    );
    let (result, text) = opngw(
        &config,
        &dir,
        &["storage", "cp", file.to_str().unwrap(), "s3://media/docs/"],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("s3://media/docs/note.txt (5 bytes)"),
        "{text}"
    );
    assert_eq!(
        fake.body("PUT /tenants/t1/storage/buckets/media/object?key=docs%2Fnote.txt")
            .as_deref(),
        Some("hello")
    );
    let (result, text) = opngw(&config, &dir, &["storage", "rm", "s3://media/docs/a.txt"]).await;
    result.unwrap();
    assert!(text.contains("removed s3://media/docs/a.txt"), "{text}");
    let (result, _) = opngw(&config, &dir, &["storage", "cp", "a", "b"]).await;
    assert!(matches!(result, Err(Error::Usage(_))));
}

const WRANGLER: &str = r#"{
  // A Workers project (opngw ADR-0122)
  "name": "shop",
  "main": "src/index.ts",
  "compatibility_date": "2026-11-01",
  "d1_databases": [{ "binding": "DB", "database_name": "shop" }],
}"#;

const TRANSLATED: &str = "# Generated from wrangler.jsonc by opngw; edit wrangler.jsonc instead.\nversion: 1\nname: shop\ncomponents:\n  worker:\n    kind: isolate\n    preset: wrangler\nresources:\n  shop: { kind: sqlite, binding: DB }\nenvironments:\n  production: {}\n";

/// The dry run of opngw ADR-0122: a configuration with an `ai` binding is refused.
fn translation(seen: &Seen) -> (u16, String) {
    let request: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
    let config = request["files"]["wrangler.jsonc"]
        .as_str()
        .unwrap_or_default();
    let secret = json!({
        "level": "info", "path": "", "code": "secret_names",
        "message": "set API_KEY with `opngw env add API_KEY`",
        "docs": "https://developers.opngw.com/reference/wrangler#secret_names",
    });
    let answer = if config.contains("\"ai\"") {
        json!({
            "source": "wrangler.jsonc",
            "framework": null,
            "ok": false,
            "manifest": null,
            "dockerfiles": null,
            "diagnostics": [
                {
                    "level": "error", "path": "ai", "code": "unsupported_binding",
                    "message": "Workers AI is not available on opngw",
                    "docs": "https://developers.opngw.com/reference/wrangler#unsupported_binding",
                },
                secret,
            ],
        })
    } else {
        json!({
            "source": "wrangler.jsonc",
            "framework": { "id": "hono", "name": "Hono", "adapter": null },
            "ok": true,
            "manifest": TRANSLATED,
            "dockerfiles": { "worker": "FROM node:22-alpine AS build\n" },
            "diagnostics": [
                {
                    "level": "warning", "path": "limits.cpu_ms", "code": "not_enforced",
                    "message": "workerd has no per-request CPU limit",
                    "docs": "https://developers.opngw.com/reference/wrangler#not_enforced",
                },
                secret,
            ],
        })
    };
    (200, answer.to_string())
}

fn workers_api() -> Fake {
    Fake::start(|seen: &Seen| {
        match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/me") => (200, me()),
        ("POST", "/tenants/t1/applications/translate") => translation(seen),
        ("GET", "/tenants/t1/applications?limit=200") => (
            200,
            json!({ "applications": [], "total": 0 }).to_string(),
        ),
        ("POST", "/tenants/t1/applications") => (201, application(TRANSLATED)),
        ("GET", "/tenants/t1/applications?q=shop&limit=200") => (
            200,
            json!({ "applications": [{ "id": "a1", "name": "shop" }], "total": 1 }).to_string(),
        ),
        ("GET", "/tenants/t1/applications/a1") => (200, application("version: 1\nname: shop\n")),
        ("PUT", "/tenants/t1/applications/a1") => (200, application(TRANSLATED)),
        ("GET", "/tenants/t1/applications/a1/source") => (
            404,
            json!({ "error": "not_found", "message": "not found" }).to_string(),
        ),
        ("POST", "/tenants/t1/applications/a1/deployments") => (
            201,
            json!({ "id": "d1", "environment": "production", "status": "building" }).to_string(),
        ),
        _ => (
            404,
            json!({ "error": "not_found", "message": format!("unexpected {} {}", seen.method, seen.path) })
                .to_string(),
        ),
    }
    })
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one story: translate, write, link, deploy, refuse
async fn workers_projects_translate_without_writing() {
    let fake = workers_api();
    let dir = temp("workers");
    let config = logged_in(&dir, &fake.url);
    let project = dir.join("shop");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("wrangler.jsonc"), WRANGLER).unwrap();
    std::fs::write(
        project.join("package.json"),
        r#"{"dependencies":{"hono":"4"}}"#,
    )
    .unwrap();
    std::fs::write(project.join(".dev.vars.example"), "API_KEY=\n").unwrap();

    // The preview: manifest, then the diagnostics grouped by level; nothing written.
    let (result, text) = opngw(
        &config,
        &project,
        &["translate", "--host", "shop.example.com"],
    )
    .await;
    result.unwrap();
    assert!(text.starts_with(TRANSLATED), "{text}");
    assert!(
        text.contains("./wrangler.jsonc (Hono) runs on opngw: 1 warning, 1 note.\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "Warnings (1):\n  limits.cpu_ms: workerd has no per-request CPU limit [not_enforced]\n    https://developers.opngw.com/reference/wrangler#not_enforced\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("Notes (1):\n  wrangler.jsonc: set API_KEY"),
        "{text}"
    );
    assert!(text.contains("Pass --write"), "{text}");
    assert!(!project.join("opngw.yaml").exists());
    let sent: serde_json::Value = serde_json::from_str(
        &fake
            .body("POST /tenants/t1/applications/translate")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(sent["host"], "shop.example.com");
    assert_eq!(sent["files"]["wrangler.jsonc"], WRANGLER);
    assert_eq!(sent["files"][".dev.vars.example"], "API_KEY=\n");
    assert!(sent["files"]["package.json"].is_string());

    // --json is the API's answer.
    let (result, text) = opngw(&config, &project, &["translate", "--json"]).await;
    result.unwrap();
    let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        answer["dockerfiles"]["worker"],
        "FROM node:22-alpine AS build\n"
    );

    // --write keeps it; a second --write needs --force.
    let (result, text) = opngw(&config, &project, &["translate", "--write"]).await;
    result.unwrap();
    assert!(text.contains("Wrote ./opngw.yaml"), "{text}");
    assert_eq!(
        std::fs::read_to_string(project.join("opngw.yaml")).unwrap(),
        TRANSLATED
    );
    let (result, _) = opngw(&config, &project, &["translate", "--write"]).await;
    assert!(matches!(result, Err(Error::Usage(m)) if m.contains("--force")));
    std::fs::remove_file(project.join("opngw.yaml")).unwrap();

    // link creates the application from the translation, without a file.
    let (result, text) = opngw(&config, &project, &["link", "--yes"]).await;
    result.unwrap();
    assert!(
        text.contains("Created application shop from ./wrangler.jsonc."),
        "{text}"
    );
    let created: serde_json::Value =
        serde_json::from_str(&fake.body("POST /tenants/t1/applications").unwrap()).unwrap();
    assert_eq!(created["manifest"], TRANSLATED);

    // deploy stores the translation and deploys; still no opngw.yaml.
    let (result, text) = opngw(&config, &project, &["deploy", "--prod"]).await;
    result.unwrap();
    assert!(text.contains("Warnings (1):"), "{text}");
    assert!(
        text.contains("Stored the translation of ./wrangler.jsonc as the manifest of shop."),
        "{text}"
    );
    assert!(text.contains("Deploying shop to production"), "{text}");
    let stored: serde_json::Value =
        serde_json::from_str(&fake.body("PUT /tenants/t1/applications/a1").unwrap()).unwrap();
    assert_eq!(stored["manifest"], TRANSLATED);
    assert!(!project.join("opngw.yaml").exists());

    // Errors stop the deployment before anything is stored or started.
    let before = fake.requests().len();
    std::fs::write(
        project.join("wrangler.jsonc"),
        WRANGLER.replace("\"main\"", "\"ai\": { \"binding\": \"AI\" },\n  \"main\""),
    )
    .unwrap();
    let (result, text) = opngw(&config, &project, &["deploy", "--prod"]).await;
    assert!(
        matches!(&result, Err(Error::Invalid(m)) if m == "./wrangler.jsonc cannot run on opngw (1 error, 1 note); nothing was deployed"),
        "{result:?}"
    );
    assert!(
        text.contains("./wrangler.jsonc cannot run on opngw: 1 error, 1 note.\nErrors (1):\n  ai: Workers AI is not available on opngw [unsupported_binding]\n    https://developers.opngw.com/reference/wrangler#unsupported_binding\n"),
        "{text}"
    );
    let after = fake.requests()[before..].to_vec();
    assert!(
        after
            .iter()
            .all(|r| !r.starts_with("PUT") && !r.contains("/deployments")),
        "{after:?}"
    );
    let (result, _) = opngw(&config, &project, &["translate", "--write"]).await;
    assert!(matches!(result, Err(Error::Invalid(m)) if m.ends_with("nothing was written")));
    assert!(!project.join("opngw.yaml").exists());

    // Without a Wrangler file there is nothing to translate.
    let (result, _) = opngw(&config, &dir, &["translate"]).await;
    assert!(matches!(result, Err(Error::Usage(m)) if m.contains("no Wrangler configuration")));
    assert!(
        fake.requests().iter().all(|r| !r.contains("unexpected")),
        "{:?}",
        fake.requests()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_refused_wrangler_deployment_lists_its_errors() {
    let fake = Fake::start(|seen: &Seen| {
        match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/me") => (200, me()),
        ("GET", "/tenants/t1/applications?q=shop&limit=200") => (
            200,
            json!({ "applications": [{ "id": "a1", "name": "shop" }], "total": 1 }).to_string(),
        ),
        ("GET", "/tenants/t1/applications/a1") => (200, application("version: 1\nname: shop\n")),
        ("POST", "/tenants/t1/applications/a1/deployments") => (
            422,
            json!({
                "error": "wrangler_unsupported",
                "message": "site: Workers Sites are not supported (https://developers.opngw.com/reference/wrangler#workers_sites)",
                "diagnostics": [{
                    "level": "error", "path": "site", "code": "workers_sites",
                    "message": "Workers Sites are not supported; use assets",
                    "docs": "https://developers.opngw.com/reference/wrangler#workers_sites",
                }],
            })
            .to_string(),
        ),
        _ => (404, json!({ "error": "not_found", "message": "not found" }).to_string()),
    }
    });
    let dir = temp("refused");
    let config = logged_in(&dir, &fake.url);
    let (result, text) = opngw(&config, &dir, &["deploy", "--app", "shop", "--prod"]).await;
    assert!(
        matches!(&result, Err(Error::Invalid(m)) if m.contains("shop was not deployed")),
        "{result:?}"
    );
    assert!(
        text.contains("Errors (1):\n  site: Workers Sites are not supported; use assets [workers_sites]\n    https://developers.opngw.com/reference/wrangler#workers_sites\n"),
        "{text}"
    );
    // With --json the error itself carries the diagnostics.
    let (result, _) = opngw(
        &config,
        &dir,
        &["deploy", "--app", "shop", "--prod", "--json"],
    )
    .await;
    let message = result.unwrap_err().to_string();
    assert!(
        message.contains("cannot run on opngw")
            && message.contains("site: Workers Sites are not supported; use assets [workers_sites] (https://developers.opngw.com/reference/wrangler#workers_sites)"),
        "{message}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
