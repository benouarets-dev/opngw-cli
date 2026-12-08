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
                    // Live, but its routes are withheld by the gateways.
                    _ if outcome == "withheld" => ("succeeded", "step 1\nstep 2\n", "succeeded"),
                    _ => (outcome, "step 1\nstep 2\n", "succeeded"),
                };
                ok(json!({
                    "id": "d1",
                    "environment": "production",
                    "status": status,
                    "message": if outcome == "failed" { Some("health check failed") } else { None },
                    "builds": [{ "component": "web", "status": build, "log": log }],
                    "containers": [{ "component": "web", "replica": 0, "state": "healthy", "current": n > 0 }],
                    "warnings": if outcome == "withheld" { json!([{
                        "code": "routes_withheld",
                        "reason": "directory_unverified",
                        "directory": "auth",
                        "hosts": ["shop.example.com"],
                        "routes": ["shop.example.com/account"],
                        "message": "the domain of the user directory \"auth\" is not verified",
                    }]) } else { json!([]) },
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
async fn withheld_routes_are_not_reported_as_ready() {
    let fake = api("withheld");
    let dir = temp("withheld");
    let config = logged_in(&dir, &fake.url);
    let args = ["deploy", "--app", "shop", "--env", "production", "--wait"];
    let (result, text) = opngw(&config, &dir, &args).await;
    result.unwrap();
    assert!(!text.contains("Ready."), "{text}");
    assert!(
        text.contains(
            "Live, but not every route is served:\n  warning: routes_withheld \
             (directory_unverified): the domain of the user directory \"auth\" is not verified\n    \
             not served: shop.example.com/account\n"
        ),
        "{text}"
    );
    let fake = api("withheld");
    let config = logged_in(&dir, &fake.url);
    let mut json_args = args.to_vec();
    json_args.push("--json");
    let (result, text) = opngw(&config, &dir, &json_args).await;
    result.unwrap();
    let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["status"], "succeeded");
    assert_eq!(answer["warnings"][0]["reason"], "directory_unverified");
    assert_eq!(answer["warnings"][0]["hosts"], json!(["shop.example.com"]));
    assert_eq!(
        answer["warnings"][0]["routes"],
        json!(["shop.example.com/account"])
    );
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

#[tokio::test]
async fn storage_policies_and_signed_urls() {
    let fake = Fake::start(
        |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => (200, me()),
            ("GET" | "PUT", "/tenants/t1/storage/buckets/media/policy") => (
                200,
                json!({ "bucket": "media", "policy": { "public_prefixes": ["public/"] },
                    "signing_generation": 0, "updated_at": null })
                .to_string(),
            ),
            ("POST", "/tenants/t1/storage/buckets/media/signed-urls") => (
                201,
                json!({ "url": "https://s3.example.com/media/up/a.png?X-Amz-Signature=x",
                    "method": "PUT", "key": "up/a.png", "expires_at": "2026-12-06T11:00:00Z" })
                .to_string(),
            ),
            ("POST", "/tenants/t1/storage/buckets/media/signed-urls/revoke") => {
                (200, json!({ "signing_generation": 3 }).to_string())
            }
            _ => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
        },
    );
    let dir = temp("storage-policy");
    let config = logged_in(&dir, &fake.url);
    let (result, text) = opngw(&config, &dir, &["storage", "policy", "media"]).await;
    result.unwrap();
    assert!(text.contains("\"public/\""), "{text}");
    let file = dir.join("policy.json");
    std::fs::write(&file, r#"{ "public_prefixes": ["public/"] }"#).unwrap();
    let (result, _) = opngw(
        &config,
        &dir,
        &[
            "storage",
            "policy",
            "media",
            "--set",
            file.to_str().unwrap(),
        ],
    )
    .await;
    result.unwrap();
    assert_eq!(
        fake.body("PUT /tenants/t1/storage/buckets/media/policy")
            .map(|b| serde_json::from_str::<serde_json::Value>(&b).unwrap()),
        Some(json!({ "public_prefixes": ["public/"] }))
    );
    std::fs::write(&file, "not json").unwrap();
    let (result, _) = opngw(
        &config,
        &dir,
        &[
            "storage",
            "policy",
            "media",
            "--set",
            file.to_str().unwrap(),
        ],
    )
    .await;
    assert!(matches!(result, Err(Error::Usage(_))));
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "storage",
            "sign",
            "s3://media/up/a.png",
            "-X",
            "put",
            "--expires",
            "600",
        ],
    )
    .await;
    result.unwrap();
    assert_eq!(
        text,
        "https://s3.example.com/media/up/a.png?X-Amz-Signature=x\n"
    );
    assert_eq!(
        fake.body("POST /tenants/t1/storage/buckets/media/signed-urls")
            .map(|b| serde_json::from_str::<serde_json::Value>(&b).unwrap()),
        Some(json!({ "method": "PUT", "key": "up/a.png", "expires_seconds": 600 }))
    );
    let (result, _) = opngw(&config, &dir, &["storage", "sign", "media"]).await;
    assert!(matches!(result, Err(Error::Usage(_))));
    let (result, text) = opngw(&config, &dir, &["storage", "revoke-signed", "media"]).await;
    result.unwrap();
    assert!(text.contains("generation 3"), "{text}");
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

/// A sending domain view of the management API (opngw ADR-0117 §7).
fn sending_domain(domain: &str, status: &str, enabled: bool) -> serde_json::Value {
    json!({
        "domain": domain, "zone": "example.com", "subdomain": "", "status": status,
        "enabled": enabled, "drop_suppressed_recipients": false, "selector": "s1",
        "return_path": format!("bounce.{domain}"), "dns_mode": "manual", "dns_provider_id": null,
        "records": [{ "purpose": "dkim", "type": "TXT", "name": format!("s1._domainkey.{domain}"),
                      "value": "v=DKIM1; p=AAA", "required": true, "status": "missing" }],
        "existing": [], "dmarc": null, "checked_at": null, "verified_at": null,
        "created_at": "2026-12-05T10:00:00Z",
    })
}

fn onboarding(status: &str, mode: &str) -> serde_json::Value {
    let active = status == "active";
    let done = |yes: bool| if yes { "done" } else { "pending" };
    let next = if active {
        serde_json::Value::Null
    } else {
        json!("verify once the records are in DNS")
    };
    json!({
        "domain": "example.com", "zone": "example.com", "purpose": "both", "status": status,
        "steps": [
            { "id": "domain", "status": "done" },
            { "id": "dns", "status": "done" },
            { "id": "verification", "status": done(active), "code": "not_checked",
              "detail": "verify once the records are in DNS" },
            { "id": "sending", "status": done(active) },
            { "id": "routing", "status": done(active) },
        ],
        "next": next,
        "records": [{ "purpose": "dkim", "type": "TXT", "name": "s1._domainkey.example.com",
                      "value": "v=DKIM1; p=AAA", "required": true, "status": "unchecked",
                      "managed_id": "r1" }],
        "dns": { "mode": mode, "provider_id": null, "providers": [], "changes": [], "errors": [] },
        "routing_subdomain": "in", "takeover_apex": false,
        "sending": sending_domain("example.com", "pending", true), "routing": null,
    })
}

#[tokio::test]
async fn email_domains_onboard_in_one_flow() {
    let fake = Fake::start(
        |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => (200, me()),
            ("POST", "/tenants/t1/email/onboarding") => {
                (201, onboarding("pending", "automatic").to_string())
            }
            ("POST", "/tenants/t1/email/onboarding/example.com/verify") => {
                (200, onboarding("active", "automatic").to_string())
            }
            ("GET", "/tenants/t1/email/onboarding/example.com") => {
                (200, onboarding("pending", "manual").to_string())
            }
            _ => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
        },
    );
    let dir = temp("email-domains");
    let config = logged_in(&dir, &fake.url);

    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "email",
            "domains",
            "enable",
            "Example.com",
            "--purpose",
            "both",
            "--dns",
            "auto",
            "--routing-subdomain",
            "in",
        ],
    )
    .await;
    result.unwrap();
    assert!(
        text.starts_with("example.com (sending and routing): pending\n\n  domain        done\n"),
        "{text}"
    );
    assert!(
        text.contains("DNS records (created through the DNS provider):"),
        "{text}"
    );
    assert!(
        text.contains("Then verify: opngw email domains verify example.com"),
        "{text}"
    );
    let sent: serde_json::Value =
        serde_json::from_str(&fake.body("POST /tenants/t1/email/onboarding").unwrap()).unwrap();
    assert_eq!(
        sent,
        json!({ "name": "example.com", "purpose": "both", "dns": "auto",
                "routing_subdomain": "in" })
    );

    let (result, text) = opngw(
        &config,
        &dir,
        &["email", "domains", "verify", "example.com"],
    )
    .await;
    result.unwrap();
    assert!(
        text.starts_with("example.com (sending and routing): active\n"),
        "{text}"
    );
    assert!(!text.contains("Then verify"), "{text}");

    let (result, text) = opngw(
        &config,
        &dir,
        &["email", "domains", "status", "example.com"],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("Create these DNS records at the domain's DNS provider:"),
        "{text}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one story: every `email sending` call
async fn email_sending_domains_and_messages() {
    let fake = Fake::start(|seen: &Seen| {
        let ok = |v: serde_json::Value| (200, v.to_string());
        let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap_or_default();
        let sent = json!({ "success": true, "errors": [], "messages": [], "result": {
            "message_id": "<abc@mail.example.com>", "delivered": [], "queued": ["b@y.test"],
            "permanent_bounces": [], "suppressed_recipients": [] } });
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => (200, me()),
            ("GET", "/tenants/t1/email/domains?offset=0&limit=200") => ok(json!({
                "domains": [sending_domain("example.com", "verified", false)], "total": 1,
            })),
            ("GET", "/tenants/t1/email/domains/example.com") => {
                ok(sending_domain("example.com", "verified", false))
            }
            ("POST", "/tenants/t1/email/domains") => (
                201,
                sending_domain("mail.example.com", "pending", true).to_string(),
            ),
            ("PATCH", "/tenants/t1/email/domains/example.com") => {
                let mut view = sending_domain("example.com", "verified", true);
                for (key, value) in body.as_object().unwrap() {
                    view[key] = value.clone();
                }
                ok(view)
            }
            ("POST", "/tenants/t1/email/domains/example.com/verify") => {
                ok(sending_domain("example.com", "verified", true))
            }
            ("POST", "/tenants/t1/email/sending/send") if body["to"] == "blocked@y.test" => (
                400,
                json!({ "success": false, "messages": [], "result": null, "errors": [{
                    "code": 10205, "message": "email.sending.error.email.recipient_suppressed",
                    "detail": "on the suppression list: blocked@y.test" }] })
                .to_string(),
            ),
            ("POST", "/tenants/t1/email/sending/send" | "/tenants/t1/email/sending/send_raw") => {
                ok(sent)
            }
            _ => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
        }
    });
    let dir = temp("email");
    let config = logged_in(&dir, &fake.url);

    let (result, text) = opngw(&config, &dir, &["email", "sending", "list"]).await;
    result.unwrap();
    assert_eq!(
        text,
        "DOMAIN       STATUS    ENABLED\nexample.com  verified  no\n"
    );

    // A new domain is added as a subdomain of its zone; the records follow.
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "email",
            "sending",
            "enable",
            "mail.example.com",
            "--zone",
            "example.com",
        ],
    )
    .await;
    result.unwrap();
    assert!(
        text.starts_with("Email Sending enabled for mail.example.com.\n"),
        "{text}"
    );
    assert!(
        text.contains("TXT record:\n  Name:     s1._domainkey.mail.example.com\n"),
        "{text}"
    );
    assert!(
        text.contains("opngw email sending verify mail.example.com"),
        "{text}"
    );
    let added: serde_json::Value =
        serde_json::from_str(&fake.body("POST /tenants/t1/email/domains").unwrap()).unwrap();
    assert_eq!(added, json!({ "zone": "example.com", "subdomain": "mail" }));

    // An existing, disabled domain is turned on again and checked.
    let (result, text) = opngw(
        &config,
        &dir,
        &["email", "sending", "enable", "Example.com", "--verify"],
    )
    .await;
    result.unwrap();
    assert!(
        text.starts_with("Email Sending enabled again for example.com.\n"),
        "{text}"
    );
    assert!(text.contains("The domain is verified"), "{text}");

    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "email",
            "sending",
            "settings",
            "example.com",
            "--drop-suppressed-recipients",
            "on",
        ],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("  Drop suppressed recipients: true\n"),
        "{text}"
    );

    let (result, text) = opngw(&config, &dir, &["email", "sending", "dns", "example.com"]).await;
    result.unwrap();
    assert!(
        text.contains("  Content:  v=DKIM1; p=AAA\n  Status:   missing\n"),
        "{text}"
    );

    let (result, text) = opngw(
        &config,
        &dir,
        &["email", "sending", "verify", "example.com"],
    )
    .await;
    result.unwrap();
    assert!(text.starts_with("example.com: verified\n"), "{text}");

    let (result, text) = opngw(
        &config,
        &dir,
        &["email", "sending", "disable", "example.com", "--force"],
    )
    .await;
    result.unwrap();
    assert_eq!(text, "Email Sending disabled for example.com\n");
    let patches: Vec<String> = fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.method == "PATCH")
        .map(|s| s.body.clone())
        .collect();
    assert_eq!(
        patches,
        [
            r#"{"enabled":true}"#,
            r#"{"drop_suppressed_recipients":true}"#,
            r#"{"enabled":false}"#
        ]
    );

    // Without --force it asks; "no" changes nothing.
    let client = crate::Client::new(&fake.url, "opngw_pat_test", None).unwrap();
    let mut answer = std::io::Cursor::new(b"n\n".to_vec());
    let mut prompt = crate::project::Prompt {
        input: Some(&mut answer),
    };
    let command = crate::command()
        .try_get_matches_from(["opngw", "email", "sending", "disable", "example.com"])
        .unwrap();
    let crate::Command::Email(command) =
        <crate::Cli as clap::FromArgMatches>::from_arg_matches(&command)
            .unwrap()
            .command
    else {
        panic!("not an email command");
    };
    let mut out = Vec::new();
    crate::email::run(&client, "t1", command, &mut prompt, &mut out)
        .await
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.ends_with("[y/N] Not disabling.\n"), "{text}");
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|r| r.starts_with("PATCH"))
            .count(),
        3
    );

    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "email",
            "sending",
            "send",
            "--from",
            "shop@mail.example.com",
            "--from-name",
            "Shop",
            "--to",
            "b@y.test",
            "--subject",
            "Hi",
            "--html",
            "<p>Hi</p>",
            "--header",
            "X-Tag:a",
        ],
    )
    .await;
    result.unwrap();
    assert_eq!(
        text,
        "Message-ID: <abc@mail.example.com>\nQueued for: b@y.test\n"
    );
    let body: serde_json::Value =
        serde_json::from_str(&fake.body("POST /tenants/t1/email/sending/send").unwrap()).unwrap();
    assert_eq!(
        body["from"],
        json!({ "address": "shop@mail.example.com", "name": "Shop" })
    );
    assert_eq!(body["headers"], json!({ "X-Tag": "a" }));

    let mime = dir.join("message.eml");
    std::fs::write(
        &mime,
        "From: shop@mail.example.com\r\nSubject: Hi\r\n\r\nHi\r\n",
    )
    .unwrap();
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "email",
            "sending",
            "send-raw",
            "--from",
            "shop@mail.example.com",
            "--to",
            "b@y.test",
            "--mime-file",
            mime.to_str().unwrap(),
            "--json",
        ],
    )
    .await;
    result.unwrap();
    let printed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(printed["message_id"], "<abc@mail.example.com>");
    let body: serde_json::Value = serde_json::from_str(
        &fake
            .body("POST /tenants/t1/email/sending/send_raw")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["recipients"], json!(["b@y.test"]));
    assert!(
        body["mime_message"]
            .as_str()
            .unwrap()
            .starts_with("From: shop@")
    );

    // Cloudflare's error envelope: the detail and the numeric code.
    let (result, _) = opngw(
        &config,
        &dir,
        &[
            "email",
            "sending",
            "send",
            "--from",
            "shop@mail.example.com",
            "--to",
            "blocked@y.test",
            "--subject",
            "Hi",
            "--text",
            "Hi",
        ],
    )
    .await;
    let message = result.unwrap_err().to_string();
    assert_eq!(
        message,
        "on the suppression list: blocked@y.test (code 10205) (HTTP 400)"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

const GRANT: &str = "0b0c3c1e-6a43-4c37-9a6e-2f1d1f5e9a10";

/// A grant of management access (opngw ADR-0138): `pending` with a request, `approved` with the
/// deployment `d2` the approval started, or `denied`.
fn grant(status: &str) -> serde_json::Value {
    let request = (status == "pending").then(|| {
        json!({
            "scopes": ["people:manage", "people:read"], "directory": "auth", "realm_id": "r1",
            "realm_name": "Crm", "code": "ABCD-EFGH",
            "approval_url": "https://console.example.com/grants?code=ABCD-EFGH",
            "requested_by": null, "requested_at": "2026-12-05T10:00:00Z", "waiting_deployment": true,
        })
    });
    let approved = status == "approved";
    json!({
        "id": GRANT, "tenant_id": "t1", "application_id": "a1", "application": "shop",
        "environment": "production", "resource": "mgmt",
        "status": if status == "denied" { "denied" } else { status },
        "scopes": if approved { json!(["people:manage", "people:read"]) } else { json!([]) },
        "directory": approved.then_some("auth"), "realm_id": null,
        "realm_name": approved.then_some("Crm"),
        "approved_by": null, "approved_at": approved.then_some("2026-12-05T10:01:00Z"),
        "request": request,
        "denied_by": null, "denied_at": (status == "denied").then_some("2026-12-05T10:01:00Z"),
        "resumed_deployment": approved.then_some("d2"), "resume_error": null,
        "token_created_at": null, "last_used_at": null, "created_at": "2026-12-05T10:00:00Z",
    })
}

/// The fake API of `shop` whose deployment waits for approval; the grant is decided with
/// `decision` after two polls, and the deployment `d2` the approval started succeeds.
fn approval_api(decision: &'static str) -> Fake {
    let polls = Arc::new(AtomicUsize::new(0));
    let deployment = Arc::new(AtomicUsize::new(0));
    Fake::start(move |seen: &Seen| {
        let ok = |body: String| (200, body);
        let grant_path = format!("/tenants/t1/grants/{GRANT}");
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => ok(me()),
            ("GET", "/tenants/t1/applications?q=shop&limit=200") => {
                ok(json!({ "applications": [{ "id": "a1", "name": "shop" }], "total": 1 }).to_string())
            }
            ("GET", "/tenants/t1/applications/a1") => ok(application("version: 1\nname: shop\n")),
            ("POST", "/tenants/t1/applications/a1/deployments") => (
                422,
                json!({
                    "error": "approval_required",
                    "message": "resources.mgmt: shop (production) requests people:manage, people:read in user directory Crm; approve at https://console.example.com/grants?code=ABCD-EFGH (code ABCD-EFGH)\nthe deployment starts once a person of the tenant approves",
                    "diagnostics": { "approvals": [{
                        "grant": GRANT,
                        "code": "ABCD-EFGH",
                        "url": "https://console.example.com/grants?code=ABCD-EFGH",
                        "summary": "resources.mgmt: shop (production) requests people:manage, people:read in user directory Crm; approve at https://console.example.com/grants?code=ABCD-EFGH (code ABCD-EFGH)",
                    }]},
                })
                .to_string(),
            ),
            ("GET", path) if path == grant_path => {
                let n = polls.fetch_add(1, Ordering::SeqCst);
                ok(grant(if n < 2 { "pending" } else { decision }).to_string())
            }
            ("GET", "/grant-codes/ABCD-EFGH") => ok(grant("pending").to_string()),
            ("GET", "/grant-codes/ZZZZ-ZZZZ") => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
            (
                "GET",
                "/tenants/t1/grants?status=pending&offset=0&limit=200"
                | "/tenants/t1/grants?status=pending&application=a1&offset=0&limit=200",
            ) => {
                ok(json!({ "grants": [grant("pending")], "total": 1 }).to_string())
            }
            ("POST", path) if path == format!("{grant_path}/approve") => {
                ok(grant("approved").to_string())
            }
            ("POST", path) if path == format!("{grant_path}/deny") => ok(grant("denied").to_string()),
            ("POST", path) if path == format!("{grant_path}/rotate") => ok(json!({
                "grant": grant("approved"), "deployment": "d3", "deployment_error": null,
            })
            .to_string()),
            ("DELETE", path) if path == grant_path => (204, String::new()),
            ("GET", "/tenants/t1/applications/a1/deployments/d2") => {
                let n = deployment.fetch_add(1, Ordering::SeqCst);
                ok(json!({
                    "id": "d2",
                    "environment": "production",
                    "status": if n < 2 { "building" } else { "succeeded" },
                })
                .to_string())
            }
            ("GET", "/tenants/t1/managed-routes") => ok(json!([
                { "application_id": "a1", "environment": "production", "host": "shop.example.com", "prefix": "/" },
            ])
            .to_string()),
            _ => (
                404,
                json!({ "error": "not_found", "message": format!("unexpected {} {}", seen.method, seen.path) })
                    .to_string(),
            ),
        }
    })
}

#[tokio::test]
async fn a_deployment_waits_for_approval_and_follows_the_one_it_started() {
    let fake = approval_api("approved");
    let dir = temp("approval");
    let config = logged_in(&dir, &fake.url);
    let (result, text) = opngw(
        &config,
        &dir,
        &["deploy", "--app", "shop", "--prod", "--wait"],
    )
    .await;
    result.unwrap();
    assert_eq!(
        text,
        "Deploying shop to production needs approval:\n  resources.mgmt: shop (production) \
         requests people:manage, people:read in user directory Crm\n  Open \
         https://console.example.com/grants?code=ABCD-EFGH\n  and approve the code ABCD-EFGH \
         (or run `opngw grants approve ABCD-EFGH`).\nWaiting for approval…\nApproved.\n\
         Deploying shop to production (deployment d2)…\n  building\n  succeeded\nReady.\n  \
         https://shop.example.com/\n"
    );
    // Only one deployment was asked for: the approval started the one that was followed.
    let posts = fake
        .requests()
        .iter()
        .filter(|r| r.starts_with("POST"))
        .count();
    assert_eq!(posts, 1, "{:?}", fake.requests());

    // With --json nothing waits: the approvals are the answer, and the command fails.
    let (result, text) = opngw(
        &config,
        &dir,
        &["deploy", "--app", "shop", "--prod", "--json"],
    )
    .await;
    assert!(
        matches!(&result, Err(Error::Approval(m, a)) if m.contains("once a person") && a.len() == 1),
        "{result:?}"
    );
    let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer["status"], "approval_required");
    assert_eq!(answer["approvals"][0]["code"], "ABCD-EFGH");
    assert_eq!(answer["approvals"][0]["grant"], GRANT);

    // A denial ends the wait.
    let fake = approval_api("denied");
    let config = logged_in(&dir, &fake.url);
    let (result, text) = opngw(&config, &dir, &["deploy", "--app", "shop", "--prod"]).await;
    assert!(
        matches!(&result, Err(Error::Invalid(m)) if m == "the request of resources.mgmt of shop (production) was denied; nothing was deployed"),
        "{result:?}"
    );
    assert!(text.ends_with("Waiting for approval…\n"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn grants_are_listed_and_approved_by_code() {
    let fake = approval_api("approved");
    let dir = temp("grants");
    let config = logged_in(&dir, &fake.url);

    let (result, text) = opngw(&config, &dir, &["grants", "ls"]).await;
    result.unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines[0].starts_with("ID  ") && lines[0].ends_with("CODE       SCOPES"),
        "{text}"
    );
    assert!(
        lines[1].starts_with(GRANT)
            && lines[1].ends_with(
                "shop         production   mgmt      pending  ABCD-EFGH  people:manage, people:read in user directory Crm"
            ),
        "{text}"
    );
    let (result, text) = opngw(&config, &dir, &["grants", "ls", "--app", "shop", "--json"]).await;
    result.unwrap();
    let page: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(page["grants"][0]["request"]["code"], "ABCD-EFGH");

    let (result, text) = opngw(&config, &dir, &["grants", "approve", "ABCD-EFGH"]).await;
    result.unwrap();
    assert_eq!(
        text,
        "Approved resources.mgmt of shop (production): people:manage, people:read in user \
         directory Crm.\nThe waiting deployment started (deployment d2); follow it with `opngw \
         logs --build --follow --env production --app shop`.\n"
    );
    let (result, _) = opngw(&config, &dir, &["grants", "approve", "ZZZZ-ZZZZ"]).await;
    assert!(
        matches!(&result, Err(Error::Usage(m)) if m.contains("no pending request has the code ZZZZ-ZZZZ")),
        "{result:?}"
    );

    // Revoking asks unless --yes.
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        let (result, _) = opngw(&config, &dir, &["grants", "revoke", GRANT]).await;
        assert!(
            matches!(&result, Err(Error::Usage(m)) if m.contains("--yes")),
            "{result:?}"
        );
    }
    let (result, text) = opngw(&config, &dir, &["grants", "revoke", GRANT, "--yes"]).await;
    result.unwrap();
    assert!(
        text.starts_with("Revoked resources.mgmt of shop (production)"),
        "{text}"
    );
    let (result, text) = opngw(&config, &dir, &["grants", "rotate", GRANT, "-y"]).await;
    result.unwrap();
    assert!(
        text.contains("Deployment d3 injects the new token."),
        "{text}"
    );
    let (result, _) = opngw(&config, &dir, &["grants", "rotate", "ABCD-EFGH", "-y"]).await;
    assert!(
        matches!(&result, Err(Error::Usage(m)) if m.contains("not a grant id")),
        "{result:?}"
    );
    assert!(
        fake.requests()
            .iter()
            .any(|r| r == "GET /grant-codes/ABCD-EFGH"),
        "{:?}",
        fake.requests()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario
async fn databases_replicas_advisors_and_query_logs() {
    const ID: &str = "0192f000-0000-7000-8000-000000000001";
    let fake = Fake::start(
        |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => (200, me()),
            ("GET", "/tenants/t1/databases?q=shop&limit=200") => (
                200,
                json!({ "databases": [
                { "id": "x", "name": "shop-old" },
                { "id": ID, "name": "shop", "kind": "sqlite",
                  "read_replication": { "mode": "disabled", "regions": [] } }
            ], "total": 2 })
                .to_string(),
            ),
            ("GET" | "PATCH", path) if path == format!("/tenants/t1/databases/{ID}") => (
                200,
                json!({ "id": ID, "name": "shop", "read_replication":
                    { "mode": "auto", "primary_region": "eu", "regions": ["us"] } })
                .to_string(),
            ),
            ("GET", path) if path == format!("/tenants/t1/databases/{ID}/replicas?limit=200") => (
                200,
                json!({ "replicas": [
                { "node": "db-eu-1", "region": "eu", "role": "primary", "status": null },
                { "node": "db-us-1", "region": "us", "role": "replica",
                  "status": { "bookmark": "00-01", "lag_commits": 2, "lag_ms": 40 } }
            ], "total": 2 })
                .to_string(),
            ),
            ("GET", "/tenants/t1/postgres/pg-1/advisors?limit=500&category=security") => (
                200,
                json!({ "findings": [{ "name": "rls_disabled_in_public", "category": "security",
                "level": "error", "title": "t", "detail": "public.users is open",
                "remediation": "enable it", "schema": "public", "table": "users" }], "total": 1 })
                .to_string(),
            ),
            ("GET", "/tenants/t1/postgres/pg-1/query-stats?order=mean&limit=20") => (
                200,
                json!({ "statements": [{ "query_id": "1", "query": "SELECT  $1", "calls": 3,
                "total_ms": 300.0, "mean_ms": 100.0, "max_ms": 120.0, "rows": 3 }], "total": 1 })
                .to_string(),
            ),
            ("GET", "/tenants/t1/postgres/pg-1/query-logs?limit=50&min_mean_ms=250") => (
                200,
                json!({ "entries": [{ "query": "UPDATE x", "mean_ms": 300.0, "calls": 2,
                "window_end": "2026-12-06T10:05:00Z" }], "total": 1 })
                .to_string(),
            ),
            _ => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
        },
    );
    let dir = temp("db");
    let config = logged_in(&dir, &fake.url);
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "db",
            "replication",
            "shop",
            "--mode",
            "auto",
            "--regions",
            "us",
        ],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("primary region eu, replica regions us"),
        "{text}"
    );
    let patch = fake
        .body(&format!("PATCH /tenants/t1/databases/{ID}"))
        .map(|b| serde_json::from_str::<serde_json::Value>(&b).unwrap())
        .unwrap();
    assert_eq!(patch["read_replication"]["mode"], "auto");
    assert_eq!(patch["read_replication"]["regions"], json!(["us"]));
    let (result, text) = opngw(&config, &dir, &["db", "replicas", "shop"]).await;
    result.unwrap();
    assert!(
        text.contains("replica\tdb-us-1\tus") && text.contains("lag 2 commits"),
        "{text}"
    );
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "db",
            "advisors",
            "pg-1",
            "--postgres",
            "--category",
            "security",
        ],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("ERROR") && text.contains("public.users is open"),
        "{text}"
    );
    let (result, text) = opngw(
        &config,
        &dir,
        &["db", "query-stats", "pg-1", "--order", "mean"],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("SELECT $1") && text.contains("3 calls"),
        "{text}"
    );
    let (result, text) = opngw(
        &config,
        &dir,
        &["db", "query-logs", "pg-1", "--min-mean-ms", "250"],
    )
    .await;
    result.unwrap();
    assert!(text.contains("UPDATE x"), "{text}");
    let (result, _) = opngw(&config, &dir, &["db", "replicas", "missing"]).await;
    assert!(result.is_err());
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one scenario
async fn database_schema_table_editor_branches_and_regions() {
    const ID: &str = "0192f000-0000-7000-8000-000000000002";
    let change = |sql: &str, applied: bool| {
        json!({ "sql": sql, "statements": [sql.trim_end_matches(';')], "dry_run": !applied,
                "applied": applied, "duration_ms": if applied { json!(1.5) } else { serde_json::Value::Null } })
        .to_string()
    };
    let fake = Fake::start(move |seen: &Seen| {
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => (200, me()),
            ("GET", "/tenants/t1/databases?q=shop&limit=200") => (
                200,
                json!({ "databases": [{ "id": ID, "name": "shop" }], "total": 1 }).to_string(),
            ),
            ("GET", "/tenants/t1/postgres/pg-1/editor/schema?table=posts") => (
                200,
                json!({ "engine": "postgres", "schema": "public", "truncated": false,
                "roles": { "owner": "shop_owner", "app": "shop_app" },
                "tables": [{ "schema": "public", "name": "posts", "kind": "table",
                  "columns": [{ "name": "id", "type": "integer", "nullable": false,
                    "default": null, "primary_key": true }],
                  "indexes": [{ "name": "posts_live", "columns": ["author_id", null],
                    "unique": false, "primary": false, "predicate": "live" }],
                  "foreign_keys": [{ "name": "posts_author", "columns": ["author_id"],
                    "references": { "schema": "public", "table": "users", "columns": ["id"] },
                    "on_delete": "cascade", "on_update": "no_action" }],
                  "row_security": { "enabled": true, "forced": false },
                  "policies": [{ "name": "read", "command": "select", "permissive": true,
                    "roles": ["public"], "using": "live", "with_check": null }] }] })
                .to_string(),
            ),
            ("POST", path) if path == format!("/tenants/t1/databases/{ID}/editor/indexes") => (
                200,
                change(r#"CREATE INDEX "posts_slug_idx" ON "posts" ("slug");"#, false),
            ),
            ("DELETE", "/tenants/t1/postgres/pg-1/editor/indexes/public/old?dry_run=true") => {
                (200, change(r#"DROP INDEX "public"."old";"#, false))
            }
            ("POST", "/tenants/t1/postgres/pg-1/editor/foreign-keys") => {
                (200, change("ALTER TABLE x ADD CONSTRAINT y;", true))
            }
            ("PUT", "/tenants/t1/postgres/pg-1/editor/tables/public/posts/row-security") => {
                (200, change("ALTER TABLE x ENABLE ROW LEVEL SECURITY;", true))
            }
            ("POST", "/tenants/t1/postgres/pg-1/editor/policies") => {
                (200, change("CREATE POLICY p;", true))
            }
            ("PATCH", "/tenants/t1/postgres/pg-1/editor/policies/public/posts/read") => {
                (200, change("ALTER POLICY p;", true))
            }
            ("POST", "/tenants/t1/postgres/pg-1/branches") => (
                201,
                json!({ "name": "feature", "kind": "postgres", "mode": "copy",
                "status": "pending", "postgres_instance": "pg-2", "created_at": "2026-12-06T10:00:00Z" })
                .to_string(),
            ),
            ("GET", path) if path == format!("/tenants/t1/databases/{ID}/branches") => (
                200,
                json!({ "branches": [{ "name": "feature", "kind": "sqlite", "mode": "schema",
                "status": "ready", "database_id": "db-2", "created_at": "2026-12-06T10:00:00Z" }] })
                .to_string(),
            ),
            ("DELETE", path) if path == format!("/tenants/t1/databases/{ID}/branches/feature") => {
                (204, String::new())
            }
            ("GET", "/tenants/t1/databases/regions") => (
                200,
                json!({ "regions": [{ "region": "eu", "nodes": 2 }, { "region": "us", "nodes": 1 }],
                "default_region": "eu", "nodes_without_region": 1 })
                .to_string(),
            ),
            _ => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
        }
    });
    let dir = temp("dbschema");
    let config = logged_in(&dir, &fake.url);
    let body = |key: &str| {
        let text = fake
            .body(key)
            .unwrap_or_else(|| panic!("no {key}: {:?}", fake.requests()));
        serde_json::from_str::<serde_json::Value>(&text).unwrap()
    };

    let (result, text) = opngw(
        &config,
        &dir,
        &["db", "schema", "pg-1", "--postgres", "--table", "posts"],
    )
    .await;
    result.unwrap();
    for part in [
        "roles: owner shop_owner, app shop_app",
        "public.posts (table)  [row level security]",
        "PRIMARY KEY NOT NULL",
        "index posts_live (author_id, (expression)) WHERE live",
        "fk posts_author(author_id) -> public.users(id) on delete cascade",
        "policy \"read\" select to public using live",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }

    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "db",
            "index",
            "create",
            "shop",
            "--table",
            "posts",
            "--columns",
            "slug",
            "--dry-run",
        ],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("CREATE INDEX") && text.contains("dry run"),
        "{text}"
    );
    let index = body(&format!("POST /tenants/t1/databases/{ID}/editor/indexes"));
    assert_eq!(index["columns"], json!(["slug"]));
    assert_eq!(index["dry_run"], true);
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "db",
            "index",
            "drop",
            "pg-1",
            "old",
            "--postgres",
            "--dry-run",
        ],
    )
    .await;
    result.unwrap();
    assert!(text.contains("DROP INDEX"), "{text}");

    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "db",
            "fk",
            "add",
            "pg-1",
            "--table",
            "posts",
            "--columns",
            "author_id",
            "--references",
            "users",
            "--on-delete",
            "cascade",
        ],
    )
    .await;
    result.unwrap();
    assert!(text.contains("-- applied (1.5 ms)"), "{text}");
    let key = body("POST /tenants/t1/postgres/pg-1/editor/foreign-keys");
    assert_eq!(key["references"]["table"], "users");
    assert_eq!(key["references"]["columns"], json!([]));
    assert_eq!(key["on_delete"], "cascade");
    assert_eq!(key["schema"], "public");

    let (result, _) = opngw(&config, &dir, &["db", "rls", "pg-1", "posts"]).await;
    assert!(result.is_err(), "--enable or --disable is required");
    let (result, _) = opngw(
        &config,
        &dir,
        &["db", "rls", "pg-1", "posts", "--enable", "--force"],
    )
    .await;
    result.unwrap();
    let rls = body("PUT /tenants/t1/postgres/pg-1/editor/tables/public/posts/row-security");
    assert_eq!(
        (rls["enabled"].clone(), rls["forced"].clone()),
        (json!(true), json!(true))
    );

    let (result, _) = opngw(
        &config,
        &dir,
        &[
            "db",
            "policy",
            "create",
            "pg-1",
            "--table",
            "posts",
            "--name",
            "read",
            "--command",
            "select",
            "--roles",
            "shop_app",
            "--using",
            "live",
        ],
    )
    .await;
    result.unwrap();
    let created = body("POST /tenants/t1/postgres/pg-1/editor/policies");
    assert_eq!(created["roles"], json!(["shop_app"]));
    assert_eq!(created["permissive"], true);
    assert_eq!(created["using"], "live");
    let (result, _) = opngw(
        &config,
        &dir,
        &[
            "db",
            "policy",
            "alter",
            "pg-1",
            "posts",
            "read",
            "--rename",
            "read-live",
        ],
    )
    .await;
    result.unwrap();
    let altered = body("PATCH /tenants/t1/postgres/pg-1/editor/policies/public/posts/read");
    assert_eq!(altered["name"], "read-live");
    assert_eq!(altered["roles"], serde_json::Value::Null);

    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "db",
            "branch",
            "create",
            "pg-1",
            "feature",
            "--postgres",
            "--mode",
            "copy",
        ],
    )
    .await;
    result.unwrap();
    assert!(text.contains("feature\tcopy\tpending\tpg-2"), "{text}");
    assert_eq!(
        body("POST /tenants/t1/postgres/pg-1/branches"),
        json!({ "name": "feature", "mode": "copy" })
    );
    let (result, text) = opngw(&config, &dir, &["db", "branch", "ls", "shop"]).await;
    result.unwrap();
    assert!(text.contains("feature\tschema\tready\tdb-2"), "{text}");
    let (result, text) = opngw(&config, &dir, &["db", "branch", "rm", "shop", "feature"]).await;
    result.unwrap();
    assert!(text.contains("removed branch feature"), "{text}");

    let (result, text) = opngw(&config, &dir, &["db", "regions"]).await;
    result.unwrap();
    assert!(
        text.contains("eu\t2 nodes\t(default primary)")
            && text.contains("us\t1 nodes")
            && text.contains("(no region)\t1 nodes"),
        "{text}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn app_metrics_print_components_and_busy_steps() {
    let stats = |requests: u64, errors: u64, p50: Option<f64>| {
        json!({
            "requests": requests, "status_2xx": requests - errors, "status_3xx": 0,
            "status_4xx": 0, "status_5xx": errors, "mean_ms": p50,
            "p50_ms": p50, "p95_ms": p50.map(|v| v * 2.0), "p99_ms": p50.map(|v| v * 3.0),
        })
    };
    let answer = json!({
        "environment": "production",
        "deployment": "d1",
        "components": [],
        "scale": null,
        "requests": {
            "from": "2026-12-06T10:00:00Z", "to": "2026-12-06T10:02:00Z", "step": 60,
            "resolution": 60,
            "total": stats(12, 2, Some(4.0)),
            "components": [
                { "component": "api", "requests": 10, "status_2xx": 10, "status_3xx": 0,
                  "status_4xx": 0, "status_5xx": 0, "mean_ms": 3.0, "p50_ms": 3.0, "p95_ms": 6.0, "p99_ms": 9.0 },
                { "component": "web", "requests": 2, "status_2xx": 0, "status_3xx": 0,
                  "status_4xx": 0, "status_5xx": 2, "mean_ms": 40.0, "p50_ms": 40.0, "p95_ms": 48.0, "p99_ms": 49.6 },
            ],
            "points": [
                { "at": "2026-12-06T10:00:00Z", "requests": 0, "status_2xx": 0, "status_3xx": 0,
                  "status_4xx": 0, "status_5xx": 0, "mean_ms": null, "p50_ms": null, "p95_ms": null, "p99_ms": null },
                { "at": "2026-12-06T10:01:00Z", "requests": 12, "status_2xx": 10, "status_3xx": 0,
                  "status_4xx": 0, "status_5xx": 2, "mean_ms": 4.0, "p50_ms": 4.0, "p95_ms": 8.0, "p99_ms": 12.0 },
            ],
        },
    });
    let fake = Fake::start(move |seen: &Seen| {
        match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/me") => (200, me()),
        ("GET", "/tenants/t1/applications?q=shop&limit=200") => (
            200,
            json!({ "applications": [{ "id": "a1", "name": "shop" }], "total": 1 }).to_string(),
        ),
        ("GET", "/tenants/t1/applications/a1/metrics?environment=production&step=1m") => {
            (200, answer.to_string())
        }
        _ => (
            404,
            json!({ "error": "not_found", "message": format!("unexpected {} {}", seen.method, seen.path) })
                .to_string(),
        ),
    }
    });
    let dir = temp("metrics");
    let config = logged_in(&dir, &fake.url);
    let (result, text) = opngw(&config, &dir, &["app", "metrics", "shop", "--step", "1m"]).await;
    result.unwrap();
    assert_eq!(
        text,
        "shop (production), 2026-12-06T10:00:00Z to 2026-12-06T10:02:00Z, step 1m\n\n\
         COMPONENT  REQUESTS  2XX  3XX  4XX  5XX  P50 MS  P95 MS  P99 MS\n\
         api        10        10   0    0    0    3.0     6.0     9.0\n\
         web        2         0    0    0    2    40.0    48.0    49.6\n\
         total      12        10   0    0    2    4.0     8.0     12.0\n\
         \n\
         TIME                  REQUESTS  4XX  5XX  P50 MS  P95 MS  P99 MS\n\
         2026-12-06T10:01:00Z  12        0    2    4.0     8.0     12.0\n"
    );
    let (result, text) = opngw(
        &config,
        &dir,
        &["app", "metrics", "shop", "--step", "1m", "--json"],
    )
    .await;
    result.unwrap();
    let json: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["total"]["requests"], 12);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The dry run as the control plane answers it: the translator itself.
fn translating_api() -> Fake {
    Fake::start(|seen: &Seen| {
        match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/me") => (200, me()),
        ("POST", "/tenants/t1/applications/translate") => {
            let request: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
            let files = request["files"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect();
            let t = opngw_wrangler::translate(&opngw_wrangler::Input {
                files,
                host: Some("example.com".into()),
            });
            (200, serde_json::to_string(&t).unwrap())
        }
        _ => (
            404,
            json!({ "error": "not_found", "message": format!("unexpected {} {}", seen.method, seen.path) })
                .to_string(),
        ),
    }
    })
}

#[tokio::test]
#[allow(clippy::too_many_lines)] // one story: find, preview, write, refuse
async fn monorepos_translate_every_wrangler_directory() {
    let fake = translating_api();
    let dir = temp("workers-monorepo");
    let config = logged_in(&dir, &fake.url);
    let repo = dir.join("repo");
    let put = |path: &str, text: &str| {
        let file = repo.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    put(
        "apps/web/wrangler.jsonc",
        r#"{ "name": "web", "main": "src/index.ts", "compatibility_date": "2026-11-01",
             // A sibling Worker of this repository and one elsewhere.
             "services": [{ "binding": "API", "service": "api" }, { "binding": "PAY", "service": "payments" }],
             "ai": { "binding": "AI" } }"#,
    );
    put(
        "apps/api/wrangler.toml",
        "name = \"api\"\nmain = \"src/index.ts\"\ncompatibility_date = \"2026-11-01\"\n[vars]\nAPI_URL = \"https://api.example.com\"\n",
    );
    put("apps/web/node_modules/dep/wrangler.json", "{}");
    put("apps/web/.wrangler/tmp/wrangler.json", "{}");
    put("apps/web/dist/wrangler.json", "{}");
    put("ignored/wrangler.json", "{}");
    put(".gitignore", "ignored/\n");
    let git = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["init", "-q"])
        .status()
        .is_ok_and(|s| s.success());

    let found = crate::wrangler::projects(&repo);
    let mut expected = vec![
        std::path::PathBuf::from("apps/api"),
        std::path::PathBuf::from("apps/web"),
    ];
    if !git {
        // Without git, .gitignore is not read; the skip list still applies.
        expected.push("ignored".into());
    }
    assert_eq!(found, expected);
    if !git {
        std::fs::remove_dir_all(repo.join("ignored")).unwrap();
    }

    // The preview: one section per directory; the unsupported binding refuses, nothing written.
    let (result, text) = opngw(&config, &repo, &["translate", "--all"]).await;
    assert!(
        matches!(&result, Err(Error::Invalid(m)) if m == "./apps/web cannot run on opngw; nothing was written"),
        "{result:?}"
    );
    assert!(
        text.contains("== ./apps/api (application api) ==\nMapping (wrangler -> opngw.yaml):\n"),
        "{text}"
    );
    assert!(text.contains("-> components.worker.env.API_URL"), "{text}");
    assert!(text.contains("== ./apps/web (application ?) =="), "{text}");
    assert!(text.contains("  ai  "), "{text}");
    assert!(
        text.contains("not imported [unsupported_binding]"),
        "{text}"
    );
    assert!(
        !text.contains("node_modules") && !text.contains("ignored"),
        "{text}"
    );
    assert!(
        text.contains("2 Workers project(s), 1 translate, 1 cannot run on opngw."),
        "{text}"
    );
    assert!(!repo.join("apps/api/opngw.yaml").exists());

    // Fixed: service bindings name the sibling's directory, or say the application must exist.
    put(
        "apps/web/wrangler.jsonc",
        r#"{ "name": "web", "main": "src/index.ts", "compatibility_date": "2026-11-01",
             "services": [{ "binding": "API", "service": "api" }, { "binding": "PAY", "service": "payments" }] }"#,
    );
    let (result, text) = opngw(&config, &repo, &["translate", "--all"]).await;
    result.unwrap();
    assert!(text.contains("-> resources.api  (service binding API to the application api); in this repository at ./apps/api"), "{text}");
    assert!(
        text.contains("not in this repository: payments must exist in the tenant"),
        "{text}"
    );
    let (result, text) = opngw(&config, &repo, &["translate", "--all", "--json"]).await;
    result.unwrap();
    let answer: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answer[0]["path"], "apps/api");
    assert_eq!(answer[1]["name"], "web");
    assert!(
        answer[1]["translation"]["mapping"]
            .as_array()
            .unwrap()
            .len()
            > 3
    );

    // --write writes every directory's opngw.yaml; again only with --force.
    let (result, text) = opngw(&config, &repo, &["translate", "--all", "--write"]).await;
    result.unwrap();
    assert!(
        text.contains("Wrote ./apps/api/opngw.yaml.\nWrote ./apps/web/opngw.yaml.\n"),
        "{text}"
    );
    assert!(
        std::fs::read_to_string(repo.join("apps/web/opngw.yaml"))
            .unwrap()
            .contains("name: web")
    );
    let (result, _) = opngw(&config, &repo, &["translate", "--all", "--write"]).await;
    assert!(
        matches!(&result, Err(Error::Usage(m)) if m.contains("./apps/api, ./apps/web") && m.contains("--force")),
        "{result:?}"
    );
    let (result, _) = opngw(
        &config,
        &repo,
        &["translate", "--all", "--write", "--force"],
    )
    .await;
    result.unwrap();

    // One name in two directories is refused with both paths.
    put(
        "apps/api2/wrangler.json",
        r#"{ "name": "api", "main": "i.js", "compatibility_date": "2026-11-01" }"#,
    );
    let (result, _) = opngw(&config, &repo, &["translate", "--all"]).await;
    assert!(
        matches!(&result, Err(Error::Invalid(m)) if m.contains("api (./apps/api and ./apps/api2)")),
        "{result:?}"
    );
    // From a subdirectory, paths stay relative to the repository's root.
    if git {
        let (result, text) = opngw(&config, &repo.join("apps/web"), &["translate", "--all"]).await;
        result.unwrap();
        assert!(
            text.contains("== ./apps/web (application web) =="),
            "{text}"
        );
    }
    assert!(
        fake.requests().iter().all(|r| !r.contains("unexpected")),
        "{:?}",
        fake.requests()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The fake API of organization `acme` (`o1`) with `blockers`; a DELETE answers `delete`.
fn org_api(blockers: serde_json::Value, delete: (u16, serde_json::Value)) -> Fake {
    Fake::start(
        move |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => (200, me()),
            ("GET", "/organizations/o1/deletion" | "/organizations/other/deletion") => (
                200,
                json!({ "slug": "acme", "name": "Acme", "blockers": blockers }).to_string(),
            ),
            ("DELETE", "/organizations/o1" | "/organizations/other") => {
                (delete.0, delete.1.to_string())
            }
            _ => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
        },
    )
}

/// Runs `opngw org delete …` with `answer` typed on the terminal.
async fn org_delete(fake: &Fake, args: &[&str], answer: &str) -> (Result<(), Error>, String) {
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let dir = temp(&format!(
        "org-delete-{}",
        RUNS.fetch_add(1, Ordering::SeqCst)
    ));
    let config = logged_in(&dir, &fake.url);
    let mut line = vec![
        "opngw",
        "--config-dir",
        config.to_str().unwrap(),
        "org",
        "delete",
    ];
    line.extend_from_slice(args);
    let matches = crate::command().try_get_matches_from(line).unwrap();
    let cli = <crate::Cli as clap::FromArgMatches>::from_arg_matches(&matches).unwrap();
    let crate::Command::Org(command) = cli.command else {
        panic!("not an org command");
    };
    let mut input = std::io::Cursor::new(answer.as_bytes().to_vec());
    let mut prompt = crate::project::Prompt {
        input: Some(&mut input),
    };
    let options = crate::login::Options::default();
    let mut out = Vec::new();
    let result = crate::org::run(command, &options, &config, &mut prompt, &mut out).await;
    std::fs::remove_dir_all(&dir).unwrap();
    (result, String::from_utf8(out).unwrap())
}

#[tokio::test]
async fn org_delete_lists_blockers_and_asks_for_the_slug() {
    let blockers =
        json!([{ "kind": "applications", "count": 2 }, { "kind": "buckets", "count": 1 }]);
    let fake = org_api(blockers, (204, json!(null)));

    // Resources stand in the way without --cascade: nothing is deleted.
    let (result, text) = org_delete(&fake, &["acme"], "acme\n").await;
    let error = result.unwrap_err().to_string();
    assert!(error.contains("opngw org delete acme --cascade"), "{error}");
    assert!(
        text.contains("Organization Acme (acme) still has:\n  2 applications\n  1 bucket\n"),
        "{text}"
    );
    assert!(!fake.requests().iter().any(|r| r.starts_with("DELETE")));

    // A wrong slug deletes nothing.
    let (result, text) = org_delete(&fake, &["acme", "--cascade"], "acme-x\n").await;
    result.unwrap();
    assert!(text.ends_with("Nothing deleted.\n"), "{text}");
    assert!(!fake.requests().iter().any(|r| r.starts_with("DELETE")));

    // The slug confirms; the org was named by slug and is addressed by id.
    let (result, text) = org_delete(&fake, &["acme", "--cascade"], "acme\n").await;
    result.unwrap();
    assert!(
        text.contains("Type the organization's slug (acme) to confirm: "),
        "{text}"
    );
    assert!(
        text.ends_with("Deleted organization Acme (acme).\n"),
        "{text}"
    );
    assert_eq!(
        fake.body("DELETE /organizations/o1").as_deref(),
        Some(r#"{"confirm":"acme","cascade":true}"#)
    );
}

#[tokio::test]
async fn org_delete_without_a_terminal_needs_yes() {
    let fake = org_api(json!([]), (204, json!(null)));
    let dir = temp("org-delete-yes");
    let config = logged_in(&dir, &fake.url);
    // Tests have no terminal on standard input.
    let (result, text) = opngw(&config, &dir, &["org", "delete", "acme"]).await;
    assert!(result.unwrap_err().to_string().contains("--yes"));
    assert!(
        text.contains("Organization Acme (acme) is empty."),
        "{text}"
    );

    // An organization the person is not a member of (a platform administrator's) passes as is.
    let (result, _) = opngw(&config, &dir, &["org", "delete", "other", "--yes"]).await;
    result.unwrap();
    assert_eq!(
        fake.body("DELETE /organizations/other").as_deref(),
        Some(r#"{"confirm":"acme","cascade":false}"#)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn org_delete_explains_refusals() {
    for (status, code, expected) in [
        (402, "billing_read_only", "platform administrator"),
        (403, "forbidden", "only an owner of acme"),
        (409, "organization_not_empty", "--cascade"),
        (400, "confirmation_mismatch", "does not match"),
    ] {
        let fake = org_api(
            json!([]),
            (
                status,
                json!({ "error": code, "message": "refused", "diagnostics": { "blockers": [] } }),
            ),
        );
        let (result, _) = org_delete(&fake, &["acme", "--yes"], "").await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains(expected), "{status}: {error}");
    }
}

#[tokio::test]
async fn app_connect_prints_a_pairing_code() {
    // The pairing is followed: waiting, scanned (the number to pick), then connected.
    let polls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen_polls = std::sync::Arc::clone(&polls);
    let fake = Fake::start(
        move |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me/app-pairings/p1") => {
                let n = seen_polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let status = ["waiting", "scanned", "scanned", "active"][n.min(3)];
                (
                    200,
                    json!({ "status": status, "number": (status != "waiting").then_some(42),
                            "device_name": "Pixel", "expires_at": "2026-12-07T18:05:00Z" })
                    .to_string(),
                )
            }
            ("GET", "/me") => (200, me()),
            ("POST", "/me/app-pairings") => {
                let body: serde_json::Value = serde_json::from_str(&seen.body).unwrap();
                let client = body["client"].as_str().unwrap();
                let path = if client == "app" {
                    "app"
                } else {
                    "authenticator"
                };
                (
                    200,
                    json!({
                        "id": "p1",
                        "code": "c0de",
                        "url": format!("https://console.example.com/{path}/connect?code=c0de"),
                        "expires_at": "2026-12-07T18:05:00Z",
                    })
                    .to_string(),
                )
            }
            _ => (
                404,
                json!({ "error": "not_found", "message": "unexpected" }).to_string(),
            ),
        },
    );
    let dir = temp("connect");
    let config = logged_in(&dir, &fake.url);

    let (result, out) = opngw(
        &config,
        &dir,
        &["app", "connect", "--authenticator", "--json"],
    )
    .await;
    result.unwrap();
    let printed: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        printed,
        json!({
            "id": "p1",
            "url": "https://console.example.com/authenticator/connect?code=c0de",
            "client": "authenticator",
            "expires_at": "2026-12-07T18:05:00Z",
        })
    );

    // Without a terminal the code is printed once, with its QR code, and followed to the end.
    let (result, out) = opngw(&config, &dir, &["app", "connect"]).await;
    result.unwrap();
    assert!(
        out.contains("https://console.example.com/app/connect?code=c0de"),
        "{out}"
    );
    assert!(out.contains('▀') || out.contains('▄'), "{out}");
    assert_eq!(out.matches("Pick this number").count(), 1, "{out}");
    assert!(out.contains("    42\n"), "{out}");
    assert!(out.ends_with("Connected: Pixel.\n"), "{out}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn app_connect_is_refused_to_tokens() {
    let fake = Fake::start(
        |seen: &Seen| match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => (200, me()),
            _ => (
                403,
                json!({ "error": "forbidden", "message": "forbidden" }).to_string(),
            ),
        },
    );
    let dir = temp("connect-token");
    let config = logged_in(&dir, &fake.url);
    let (result, _) = opngw(&config, &dir, &["app", "connect"]).await;
    let Err(Error::Usage(message)) = result else {
        panic!("{result:?}");
    };
    assert!(message.contains("opngw login"), "{message}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn org_create_derives_the_slug_and_explains_refusals() {
    let fake = Fake::start(|seen: &Seen| {
        match (seen.method.as_str(), seen.path.as_str()) {
        ("POST", "/organizations") if seen.body.contains("\"taken\"") => (
            409,
            json!({ "error": "conflict", "message": "already exists" }).to_string(),
        ),
        ("POST", "/organizations") if seen.body.contains("\"closed\"") => (
            403,
            json!({ "error": "self_service_disabled", "message": "this installation does not let people create organizations" }).to_string(),
        ),
        ("POST", "/organizations") => (
            201,
            json!({ "id": "o9", "name": "Acme GmbH", "slug": "acme-gmbh", "created_at": "2026-12-07T00:00:00Z" })
                .to_string(),
        ),
        _ => (
            404,
            json!({ "error": "not_found", "message": "not found" }).to_string(),
        ),
    }
    });
    let dir = temp("org-create");
    let config = logged_in(&dir, &fake.url);

    let (result, text) = opngw(&config, &dir, &["org", "create", "Acme GmbH"]).await;
    result.unwrap();
    assert_eq!(
        fake.body("POST /organizations").as_deref(),
        Some(r#"{"name":"Acme GmbH","slug":"acme-gmbh"}"#)
    );
    assert!(
        text.contains("Created organization Acme GmbH (acme-gmbh), id o9. You are its owner."),
        "{text}"
    );
    let (result, text) = opngw(&config, &dir, &["org", "create", "Acme GmbH", "--json"]).await;
    result.unwrap();
    assert!(text.contains("\"id\": \"o9\""), "{text}");

    let (result, _) = opngw(&config, &dir, &["org", "create", "Acme", "--slug", "taken"]).await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("choose another with --slug")
    );
    let (result, _) = opngw(
        &config,
        &dir,
        &["org", "create", "Acme", "--slug", "closed"],
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("platform console"));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A configuration directory with the tenant login and a platform login at `server`.
fn platform_logged_in(dir: &Path, server: &str) -> std::path::PathBuf {
    let config = logged_in(dir, server);
    let mut profile: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(config.join("config.json")).unwrap())
            .unwrap();
    profile["platform"] = json!({
        "server": server,
        "token": "opngw_pt_test",
        "user": "admin@example.com",
        "max_expires_at": "2026-12-08T20:00:00Z",
    });
    std::fs::write(config.join("config.json"), profile.to_string()).unwrap();
    config
}

/// The fake platform surface: tenant `acme/staging` (`t2`, named `Staging`); deleting it now
/// answers 428 `approvals` times with the same challenge, then `last`.
fn platform_api(approvals: usize, last: (u16, serde_json::Value)) -> Fake {
    let asked = Arc::new(AtomicUsize::new(0));
    Fake::start(move |seen: &Seen| {
        let step_up = || {
            (
                428,
                json!({
                    "error": "mfa_confirmation_required",
                    "message": "confirm in the app",
                    "diagnostics": { "step_up": {
                        "challenge": "c1", "number": 42, "expires_at": "2026-12-08T12:10:00Z",
                    } },
                })
                .to_string(),
            )
        };
        match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", "/cli/device") => (
                200,
                json!({
                    "device_code": "dc", "user_code": "ABCD-EFGH",
                    "verification_uri": "https://platform.example/device",
                    "expires_in": 600, "interval": 1,
                })
                .to_string(),
            ),
            ("POST", "/cli/token") => (
                200,
                json!({
                    "access_token": "opngw_pt_new", "token_type": "Bearer", "expires_in": 3600,
                    "max_expires_at": "2026-12-08T20:00:00Z",
                })
                .to_string(),
            ),
            ("POST", "/cli/revoke") => (200, "{}".into()),
            ("GET", "/me") => (
                200,
                json!({ "user": { "email": "admin@example.com" }, "organizations": [] })
                    .to_string(),
            ),
            ("GET", "/organizations") => (
                200,
                json!([{ "id": "o1", "slug": "acme", "name": "Acme" }]).to_string(),
            ),
            ("GET", "/organizations/o1/tenants") => (
                200,
                json!([
                    { "id": "t1", "slug": "default", "name": "Default" },
                    { "id": "t2", "slug": "staging", "name": "Staging" },
                ])
                .to_string(),
            ),
            ("GET", "/platform/deletions/preview?tenant_id=t2") => (
                200,
                json!({
                    "kind": "tenant", "confirm": "Staging", "organization_id": "o1",
                    "organization_name": "Acme", "tenant_name": "Staging", "tenants": 2,
                    "last_tenant": false, "organization_after": "Acme keeps its other tenant.",
                    "scheduled": null,
                })
                .to_string(),
            ),
            ("POST", "/platform/deletions") if seen.body.contains(r#""now":true"#) => {
                if asked.fetch_add(1, Ordering::SeqCst) < approvals {
                    step_up()
                } else {
                    (last.0, last.1.to_string())
                }
            }
            ("POST", "/platform/deletions") => (
                201,
                json!({
                    "scheduled": {
                        "id": "s1", "kind": "tenant", "organization_id": "o1",
                        "tenant_id": "t2", "run_at": "2026-12-10T12:00:00Z",
                        "suspend": true, "state": "scheduled",
                    },
                    "organization_after": "Acme keeps its other tenant.",
                })
                .to_string(),
            ),
            ("GET", "/platform/deletions") => (
                200,
                json!([{
                    "id": "s1", "kind": "tenant", "organization_id": "o1",
                    "organization_name": "Acme", "tenant_id": "t2", "tenant_name": "Staging",
                    "run_at": "2026-12-10T12:00:00Z", "suspend": true, "state": "scheduled",
                }])
                .to_string(),
            ),
            _ => (
                404,
                json!({ "error": "not_found", "message": "not found" }).to_string(),
            ),
        }
    })
}

#[tokio::test]
async fn platform_login_is_its_own_section_and_never_the_management_token() {
    let fake = platform_api(0, (204, json!(null)));
    let dir = temp("platform-login");
    let config = logged_in(&dir, &fake.url);

    // Platform commands without a platform login fail, even with a management token.
    let (result, _) = opngw(
        &config,
        &dir,
        &["--token", "opngw_pat_x", "platform", "deletions"],
    )
    .await;
    let error = result.unwrap_err().to_string();
    assert!(error.contains("opngw login --platform"), "{error}");
    assert_eq!(fake.requests(), Vec::<String>::new());

    // The device login names this machine and asks to type the code (no link with it).
    let (result, text) = opngw(
        &config,
        &dir,
        &["login", "--platform", "--server", &fake.url, "--no-browser"],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("Open https://platform.example/device\nand type the code ABCD-EFGH"),
        "{text}"
    );
    assert!(
        text.contains("Logged in to the platform at") && text.contains("admin@example.com"),
        "{text}"
    );
    let start = fake.body("POST /cli/device").unwrap();
    assert!(start.contains("client_id=opngw+cli"), "{start}");
    let profile: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(config.join("config.json")).unwrap())
            .unwrap();
    assert_eq!(profile["platform"]["token"], "opngw_pt_new");
    assert_eq!(
        profile["platform"]["max_expires_at"],
        "2026-12-08T20:00:00Z"
    );
    assert_eq!(profile["token"], "opngw_rt_test", "the tenant login stays");

    let (result, text) = opngw(&config, &dir, &["whoami", "--platform"]).await;
    result.unwrap();
    assert!(
        text.starts_with("admin@example.com (platform admin)\n"),
        "{text}"
    );

    // Logging out ends only the platform login.
    let (result, text) = opngw(&config, &dir, &["logout", "--platform"]).await;
    result.unwrap();
    assert!(text.contains("Logged out of the platform"), "{text}");
    assert_eq!(
        fake.body("POST /cli/revoke").as_deref(),
        Some("token=opngw_pt_new")
    );
    let profile: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(config.join("config.json")).unwrap())
            .unwrap();
    assert!(profile["platform"]["token"].is_null());
    assert_eq!(profile["token"], "opngw_rt_test");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn platform_tenant_delete_schedules_cancels_and_lists() {
    let fake = platform_api(0, (204, json!(null)));
    let dir = temp("platform-schedule");
    let config = platform_logged_in(&dir, &fake.url);
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "platform",
            "tenant",
            "delete",
            "acme/staging",
            "--at",
            "2026-12-10T12:00:00Z",
        ],
    )
    .await;
    result.unwrap();
    assert!(
        text.contains("The tenant Staging in Acme will be deleted at 2026-12-10T12:00:00Z.\nIt is suspended until then."),
        "{text}"
    );
    assert_eq!(
        fake.body("POST /platform/deletions").as_deref(),
        Some(r#"{"tenant_id":"t2","at":"2026-12-10T12:00:00Z","suspend":true}"#)
    );

    let (result, text) = opngw(&config, &dir, &["platform", "deletions"]).await;
    result.unwrap();
    assert_eq!(
        text,
        "2026-12-10T12:00:00Z  scheduled  tenant Staging in Acme  (suspended)\n"
    );

    // --yes alone is refused: it needs --confirm-name (and that needs --now).
    let (result, _) = opngw(
        &config,
        &dir,
        &["platform", "tenant", "delete", "t2", "--now", "--yes"],
    )
    .await;
    assert!(matches!(result, Err(Error::Args(_))));
    // Without a terminal, deleting now needs --confirm-name and --yes.
    let (result, _) = opngw(
        &config,
        &dir,
        &["platform", "tenant", "delete", "t2", "--now"],
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("--confirm-name"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn platform_tenant_delete_now_waits_for_the_app() {
    let fake = platform_api(
        2,
        (200, json!({ "scheduled": null, "organization_after": "" })),
    );
    let dir = temp("platform-now");
    let config = platform_logged_in(&dir, &fake.url);
    let now = [
        "platform",
        "tenant",
        "delete",
        "acme/staging",
        "--now",
        "--confirm-name",
        "Staging",
        "--yes",
    ];
    let (result, text) = opngw(&config, &dir, &now).await;
    result.unwrap();
    // The number is shown once; the same challenge is sent until the app approved it.
    assert_eq!(text.matches("Approve the number 42").count(), 1, "{text}");
    assert!(
        text.ends_with("Deleted the tenant Staging in Acme.\n"),
        "{text}"
    );
    let bodies: Vec<String> = fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|s| s.method == "POST" && s.path == "/platform/deletions")
        .map(|s| s.body.clone())
        .collect();
    assert_eq!(bodies.len(), 3);
    assert_eq!(
        bodies[0],
        r#"{"tenant_id":"t2","now":true,"confirm":"Staging"}"#
    );
    assert_eq!(
        bodies[2],
        r#"{"tenant_id":"t2","now":true,"confirm":"Staging","mfa_challenge":"c1"}"#
    );

    // A wrong name sends nothing.
    let wrong = [
        "platform",
        "tenant",
        "delete",
        "t2",
        "--now",
        "--confirm-name",
        "Prod",
        "--yes",
    ];
    let (result, _) = opngw(&config, &dir, &wrong).await;
    assert!(result.unwrap_err().to_string().contains("does not match"));
    assert_eq!(
        fake.requests()
            .iter()
            .filter(|r| *r == "POST /platform/deletions")
            .count(),
        3
    );
    std::fs::remove_dir_all(&dir).unwrap();

    // Denied in the app: nothing deleted.
    let denied = platform_api(
        1,
        (403, json!({ "error": "mfa_denied", "message": "denied" })),
    );
    let dir = temp("platform-denied");
    let config = platform_logged_in(&dir, &denied.url);
    let (result, _) = opngw(&config, &dir, &now).await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("denied in the opngw app")
    );
    std::fs::remove_dir_all(&dir).unwrap();

    // An ended platform login says how to log in again.
    let ended = platform_api(
        0,
        (
            401,
            json!({ "error": "platform_login_expired", "message": "expired" }),
        ),
    );
    let dir = temp("platform-ended");
    let config = platform_logged_in(&dir, &ended.url);
    let (result, _) = opngw(&config, &dir, &now).await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("opngw login --platform")
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The fake API of `shop` with two deployments, one at a commit.
fn deployments_api() -> Fake {
    Fake::start(|seen: &Seen| {
        let ok = |body: String| (200, body);
        let d1 = json!({
            "id": "d1", "environment": "production", "status": "superseded", "images": {},
            "commit_sha": "0123456789abcdef0123456789abcdef01234567",
            "created_at": "2026-12-08T09:00:00Z",
        });
        match (seen.method.as_str(), seen.path.as_str()) {
            ("GET", "/me") => ok(me()),
            ("GET", "/tenants/t1/applications?q=shop&limit=200") => {
                ok(json!({ "applications": [{ "id": "a1", "name": "shop" }], "total": 1 }).to_string())
            }
            ("GET", "/tenants/t1/applications/a1") => ok(application("version: 1\nname: shop\n")),
            ("GET", "/tenants/t1/applications/a1/deployments?offset=2&limit=2") => ok(json!({
                "deployments": [d1.clone()], "total": 3,
            })
            .to_string()),
            ("GET", "/tenants/t1/applications/a1/deployments/d1") => ok(d1.to_string()),
            ("POST", "/tenants/t1/applications/a1/deployments/d1/redeploy") => (
                201,
                json!({
                    "id": "d3", "environment": "production", "status": "pending", "images": {},
                    "commit_sha": "0123456789abcdef0123456789abcdef01234567",
                    "created_at": "2026-12-08T10:00:00Z",
                })
                .to_string(),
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
async fn deployments_list_pages_and_shows_the_commit() {
    let fake = deployments_api();
    let dir = temp("deployments-list");
    let config = logged_in(&dir, &fake.url);
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "deployments",
            "list",
            "--app",
            "shop",
            "--page",
            "2",
            "--per-page",
            "2",
        ],
    )
    .await;
    result.unwrap();
    assert!(text.contains("  0123456  "), "{text}");
    assert!(text.ends_with("Page 2 of 2 (3 deployments)\n"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_rollback_asks_first_and_current_sends_the_source() {
    let fake = deployments_api();
    let dir = temp("deployments-redeploy");
    let config = logged_in(&dir, &fake.url);
    // Without a terminal and without --yes nothing is deployed.
    let (result, _) = opngw(
        &config,
        &dir,
        &["deployments", "redeploy", "d1", "--app", "shop"],
    )
    .await;
    let message = result.unwrap_err().to_string();
    assert!(message.contains("at commit 0123456"), "{message}");
    assert!(message.contains("pass --yes"), "{message}");
    assert!(
        !fake.requests().iter().any(|r| r.starts_with("POST")),
        "{:?}",
        fake.requests()
    );
    // A rollback sends no body.
    let (result, text) = opngw(
        &config,
        &dir,
        &["deployments", "redeploy", "d1", "--app", "shop", "--yes"],
    )
    .await;
    result.unwrap();
    assert_eq!(
        text,
        "Deployment d3 of shop (production) started from d1 (commit 0123456).\n"
    );
    assert_eq!(
        fake.body("POST /tenants/t1/applications/a1/deployments/d1/redeploy")
            .unwrap_or_default(),
        ""
    );
    // --current sends {"source": "current"}.
    let fake = deployments_api();
    let config = logged_in(&dir, &fake.url);
    let (result, _) = opngw(
        &config,
        &dir,
        &[
            "deployments",
            "redeploy",
            "d1",
            "--app",
            "shop",
            "--current",
            "--yes",
        ],
    )
    .await;
    result.unwrap();
    let body: serde_json::Value = serde_json::from_str(
        &fake
            .body("POST /tenants/t1/applications/a1/deployments/d1/redeploy")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body, json!({ "source": "current" }));
    std::fs::remove_dir_all(&dir).unwrap();
}

const REALTIME: &str = "/tenants/t1/applications/a1/environments/production/realtime/changes";

fn realtime_settings(public_key: &str) -> serde_json::Value {
    json!({
        "public_key": public_key,
        "token_version": 3,
        "created_at": "2026-12-08T09:00:00Z",
        "rotated_at": null,
        "url": "wss://api.example.com/realtime/v1",
        "limits": {
            "connections_per_environment": 500, "connections_per_tenant": 2000,
            "channels_per_connection": 100, "bindings_per_channel": 20,
            "joins_per_second": 10, "events_per_second": 100,
            "token_ttl_max_seconds": 3600, "replay_events": 1000,
        },
    })
}

/// The fake API of `shop` with realtime changes on its database `app` in `production`.
fn realtime_api() -> Fake {
    Fake::start(|seen: &Seen| {
        let ok = |body: serde_json::Value| (200, body.to_string());
        let path = seen.path.as_str();
        let below = path.strip_prefix(REALTIME);
        match (seen.method.as_str(), path, below) {
            ("GET", "/me", _) => (200, me()),
            ("GET", "/tenants/t1/applications?q=shop&limit=200", _) => {
                ok(json!({ "applications": [{ "id": "a1", "name": "shop" }], "total": 1 }))
            }
            ("GET", "/tenants/t1/applications/a1", _) => (200, application("version: 1\nname: shop\n")),
            ("GET", "/tenants/t1/applications/a1/environments/production/changes", _) => ok(json!({
                "streams": [
                    {
                        "resource": "app", "engine": "postgres", "tables": ["todos"],
                        "status": "active", "webhooks": [],
                        "realtime": {
                            "tables": ["todos"], "deletes": { "todos": "none" }, "anon": false,
                            "rules": {}, "status": "active", "error": null, "head": "c9",
                            "connections": 2, "subscriptions": 3,
                        },
                    },
                    { "resource": "jobs", "engine": "sqlite", "tables": [], "status": "active",
                      "webhooks": [], "realtime": null },
                ],
            })),
            ("GET", _, Some("")) => ok(realtime_settings("rtpk_old")),
            ("POST", _, Some("/key")) => ok(realtime_settings("rtpk_new")),
            ("POST", _, Some("/tokens")) => (
                201,
                json!({
                    "token": "rtct_fake", "expires_at": "2026-12-08T10:10:00Z",
                    "public_key": "rtpk_old",
                })
                .to_string(),
            ),
            ("POST", _, Some("/tokens/revoke")) => ok(json!({ "token_version": 4 })),
            ("POST", _, Some("/apply")) => (
                202,
                json!({
                    "resources": ["app"], "deployment": "d7", "restart": "short",
                    "message": "app restarts briefly with realtime changes on",
                })
                .to_string(),
            ),
            ("GET", _, Some("/connections?limit=1")) => ok(json!({
                "connections": [{
                    "id": "c1", "subject": "u1", "connected_at": "2026-12-08T09:30:00Z",
                    "channels": 1, "subscriptions": 1, "resources": ["app"], "dropped": 0,
                }],
                "cursor": "YzE",
            })),
            ("GET", _, Some("/connections?limit=1&cursor=YzE")) => ok(json!({
                "connections": [{
                    "id": "c2", "subject": null, "connected_at": "2026-12-08T09:31:00Z",
                    "channels": 2, "subscriptions": 2, "resources": [], "dropped": 7,
                }],
                "cursor": null,
            })),
            ("DELETE", _, Some("/connections/c1")) => (204, String::new()),
            _ => (
                404,
                json!({ "error": "not_found", "message": format!("unexpected {} {}", seen.method, seen.path) })
                    .to_string(),
            ),
        }
    })
}

#[tokio::test]
async fn realtime_show_prints_key_limits_and_databases() {
    let fake = realtime_api();
    let dir = temp("realtime-show");
    let config = logged_in(&dir, &fake.url);
    let args = [
        "db",
        "changes",
        "realtime",
        "show",
        "--app",
        "shop",
        "-e",
        "production",
    ];
    let (result, text) = opngw(&config, &dir, &args).await;
    result.unwrap();
    assert!(
        text.starts_with("Realtime changes of shop (production)\n"),
        "{text}"
    );
    assert!(text.contains("Public key     rtpk_old\n"), "{text}");
    assert!(
        text.contains("URL            wss://api.example.com/realtime/v1\n"),
        "{text}"
    );
    assert!(text.contains("Token version  3\n"), "{text}");
    assert!(
        text.contains("at most 500 per environment, 2000 per tenant"),
        "{text}"
    );
    assert!(
        text.contains("app       postgres  active  2            3              todos\n"),
        "{text}"
    );
    // Databases without realtime are left out.
    assert!(!text.contains("jobs"), "{text}");
    let mut args = args.to_vec();
    args.push("--json");
    let (result, text) = opngw(&config, &dir, &args).await;
    result.unwrap();
    let shown: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(shown["settings"]["public_key"], "rtpk_old");
    assert_eq!(shown["streams"][0]["resource"], "app");
    assert_eq!(shown["streams"][0]["realtime"]["subscriptions"], 3);
    assert_eq!(shown["streams"].as_array().unwrap().len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn realtime_key_rotate_revoke_and_apply_ask_first() {
    let fake = realtime_api();
    let dir = temp("realtime-confirm");
    let config = logged_in(&dir, &fake.url);
    for (args, said) in [
        (
            &["key", "rotate"][..],
            "Open connections with the old key are closed",
        ),
        (
            &["tokens", "revoke"][..],
            "Connections using one are closed",
        ),
        (&["revoke"][..], "Connections using one are closed"),
        (&["apply"][..], "(short restart)"),
    ] {
        let mut line = vec!["db", "changes", "realtime"];
        line.extend_from_slice(args);
        line.extend_from_slice(&["--app", "shop", "-e", "production"]);
        let (result, _) = opngw(&config, &dir, &line).await;
        let message = result.unwrap_err().to_string();
        assert!(message.contains(said), "{message}");
        assert!(message.contains("pass --yes"), "{message}");
    }
    assert!(
        !fake.requests().iter().any(|r| r.starts_with("POST")),
        "{:?}",
        fake.requests()
    );
    let yes = |args: &[&'static str]| {
        let mut line = vec!["db", "changes", "realtime"];
        line.extend_from_slice(args);
        line.extend_from_slice(&["--app", "shop", "-e", "production", "--yes"]);
        line
    };
    let (result, text) = opngw(&config, &dir, &yes(&["key", "rotate"])).await;
    result.unwrap();
    assert!(
        text.starts_with("New public key of shop (production): rtpk_new\n"),
        "{text}"
    );
    let (result, text) = opngw(&config, &dir, &yes(&["tokens", "revoke"])).await;
    result.unwrap();
    assert_eq!(
        text,
        "Changes tokens of shop (production) revoked: token version 4.\n"
    );
    let (result, text) = opngw(&config, &dir, &yes(&["apply"])).await;
    result.unwrap();
    assert_eq!(
        text,
        "app restarts briefly with realtime changes on\nRestarting: app\nDeployment d7 \
         (`opngw deployments show d7`).\n"
    );
    let mut json_line = yes(&["apply"]);
    json_line.push("--json");
    let (result, text) = opngw(&config, &dir, &json_line).await;
    result.unwrap();
    let applied: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(applied["restart"], "short");
    for path in ["/key", "/tokens/revoke", "/apply"] {
        assert!(
            fake.requests().contains(&format!("POST {REALTIME}{path}")),
            "{:?}",
            fake.requests()
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn realtime_tokens_create_sends_claims_and_ttl() {
    let fake = realtime_api();
    let dir = temp("realtime-token");
    let config = logged_in(&dir, &fake.url);
    let base = [
        "db",
        "changes",
        "realtime",
        "tokens",
        "create",
        "--app",
        "shop",
        "-e",
        "production",
        "--claims",
        r#"{"sub":"u1","role":"authenticated"}"#,
    ];
    let mut args = base.to_vec();
    args.extend_from_slice(&["--ttl", "120"]);
    let (result, text) = opngw(&config, &dir, &args).await;
    result.unwrap();
    // Only the token on standard output, for a pipe.
    assert_eq!(text, "rtct_fake\n");
    let body: serde_json::Value =
        serde_json::from_str(&fake.body(&format!("POST {REALTIME}/tokens")).unwrap()).unwrap();
    assert_eq!(
        body,
        json!({ "claims": { "sub": "u1", "role": "authenticated" }, "ttl": 120 })
    );
    let mut args = base.to_vec();
    args.push("--json");
    let (result, text) = opngw(&config, &dir, &args).await;
    result.unwrap();
    let issued: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(issued["expires_at"], "2026-12-08T10:10:00Z");
    // Claims that are not an object and a TTL out of range never reach the API.
    let before = fake.requests().len();
    let (result, _) = opngw(
        &config,
        &dir,
        &[
            "db",
            "changes",
            "realtime",
            "tokens",
            "create",
            "--app",
            "shop",
            "-e",
            "production",
            "--claims",
            "u1",
        ],
    )
    .await;
    assert!(matches!(result, Err(Error::Usage(_))));
    let mut args = base.to_vec();
    args.extend_from_slice(&["--ttl", "5"]);
    let (result, _) = opngw(&config, &dir, &args).await;
    assert!(matches!(result, Err(Error::Args(_))));
    assert!(
        !fake.requests()[before..]
            .iter()
            .any(|r| r.starts_with("POST")),
        "{:?}",
        fake.requests()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn realtime_connections_page_and_kick() {
    let fake = realtime_api();
    let dir = temp("realtime-connections");
    let config = logged_in(&dir, &fake.url);
    let args = [
        "db",
        "changes",
        "realtime",
        "connections",
        "--app",
        "shop",
        "-e",
        "production",
        "--limit",
        "1",
    ];
    let (result, text) = opngw(&config, &dir, &args).await;
    result.unwrap();
    assert_eq!(
        text,
        "ID  SUBJECT  CONNECTED             CHANNELS  SUBSCRIPTIONS  DROPPED  DATABASES\n\
         c1  u1       2026-12-08T09:30:00Z  1         1              0        app\n\
         More: --cursor YzE\n"
    );
    let mut next = args.to_vec();
    next.extend_from_slice(&["--cursor", "YzE", "--json"]);
    let (result, text) = opngw(&config, &dir, &next).await;
    result.unwrap();
    let page: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(page["connections"][0]["id"], "c2");
    assert!(page["cursor"].is_null());
    let (result, text) = opngw(
        &config,
        &dir,
        &[
            "db",
            "changes",
            "realtime",
            "kick",
            "c1",
            "--app",
            "shop",
            "-e",
            "production",
        ],
    )
    .await;
    result.unwrap();
    assert!(
        text.starts_with("Closed connection c1 of shop (production)."),
        "{text}"
    );
    let (result, _) = opngw(
        &config,
        &dir,
        &[
            "db",
            "changes",
            "realtime",
            "kick",
            "c9",
            "--app",
            "shop",
            "-e",
            "production",
        ],
    )
    .await;
    let message = result.unwrap_err().to_string();
    assert_eq!(
        message,
        "shop (production) has no open connection c9 on this control plane"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
