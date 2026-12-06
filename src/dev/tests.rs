use std::collections::BTreeMap;
use std::path::Path;

use super::gateway::{Route, resolve};
use super::project::{self, Bundle, Run};

fn route(host: &str, prefix: &str, component: &str) -> Route {
    Route {
        host: host.into(),
        prefix: prefix.into(),
        component: component.into(),
    }
}

#[test]
fn the_gateway_routes_by_host_and_longest_prefix() {
    let routes = vec![
        route("shop.example.com", "/", "web"),
        route("shop.example.com", "/api", "api"),
        route("admin.example.com", "/", "admin"),
    ];
    let components = vec![
        "web".to_owned(),
        "api".to_owned(),
        "admin".to_owned(),
        "jobs".to_owned(),
    ];
    let at = |host: &str, path: &str| resolve(&routes, &components, host, path);
    assert_eq!(at("shop.example.com", "/"), Some("web".into()));
    assert_eq!(at("shop.example.com", "/api/orders"), Some("api".into()));
    assert_eq!(at("shop.example.com", "/apiary"), Some("web".into()));
    assert_eq!(at("admin.example.com:8787", "/x"), Some("admin".into()));
    // localhost: the first host's routes.
    assert_eq!(at("localhost:8787", "/api"), Some("api".into()));
    assert_eq!(at("127.0.0.1:8787", "/"), Some("web".into()));
    // <component>.localhost reaches one component, also without routes.
    assert_eq!(at("jobs.localhost:8787", "/anything"), Some("jobs".into()));
    assert_eq!(resolve(&[], &components, "localhost", "/"), None);
}

#[test]
fn dev_vars_are_dotenv() {
    let vars = project::dotenv(
        "# comment\nAPI_KEY=abc\nexport TOKEN=\"two\\nlines\"\nSINGLE='a b'\nTRAIL=x # note\n\nBROKEN\n",
    );
    assert_eq!(vars["API_KEY"], "abc");
    assert_eq!(vars["TOKEN"], "two\nlines");
    assert_eq!(vars["SINGLE"], "a b");
    assert_eq!(vars["TRAIL"], "x");
    assert!(!vars.contains_key("BROKEN"));
}

#[test]
fn ids_are_made_and_checked_like_workerd() {
    let key = project::unique_key("dev", "Counter");
    assert_eq!(key, "dev-dev-Counter");
    let id = super::objects::id_from_name(&key, "room-1");
    assert_eq!(id.len(), 64);
    assert!(super::objects::valid_id(&key, &id));
    assert!(!super::objects::valid_id("dev-dev-Other", &id));
    assert!(!super::objects::valid_id(&key, &"0".repeat(64)));
    // The vector of opngw-agent's tests (workerd 1.20261006.1, unique key app1-production-C).
    assert_eq!(
        super::objects::id_from_name("app1-production-C", "a").len(),
        64
    );
}

fn temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("opngw-dev-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    dir
}

#[test]
fn components_run_with_their_presets_steps_or_dev() {
    let dir = temp("plan");
    std::fs::write(
        dir.join("opngw.yaml"),
        "version: 1\nname: shop\ncomponents:\n  api:\n    kind: api\n    preset: go\n    build: { context: api }\n    env: { GREETING: \"hi ${OPNGW_COMPONENT}\" }\n    secrets: { API_KEY: api-key }\n    routes: [{ host: shop.example.com, prefix: /api, access: { public: true } }]\n  web:\n    kind: application\n    preset: nextjs\n    dev: { command: next dev, watch: false }\n  edge:\n    kind: isolate\n    build: { context: edge, dockerfile: Dockerfile }\n    isolate: { compatibility_date: 2026-11-01 }\n  legacy:\n    kind: api\n    image: nginx:1\n    port: 80\n",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(dir.join(".dev.vars"), "API_KEY=secret\n").unwrap_or_else(|e| panic!("{e}"));
    let loaded = project::load(&dir).unwrap_or_else(|e| panic!("{e}"));
    let values =
        project::Values::read(&dir, &["EXTRA=1".to_owned()]).unwrap_or_else(|e| panic!("{e}"));
    let plan = project::plan(&loaded, None, &values).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(plan.environment, "dev");
    let unit = |name: &str| {
        plan.units
            .iter()
            .find(|u| u.name == name)
            .unwrap_or_else(|| panic!("no {name}"))
    };
    let api = unit("api");
    assert_eq!(api.context, dir.join("api"));
    assert_eq!(api.env["GREETING"], "hi api");
    assert_eq!(api.env["API_KEY"], "secret");
    let Run::Process(steps) = &api.run else {
        panic!("{:?}", api.run)
    };
    assert!(
        steps
            .build
            .as_deref()
            .is_some_and(|b| b.contains("go build"))
    );
    assert!(steps.watch);
    let Run::Process(web) = &unit("web").run else {
        panic!()
    };
    assert_eq!(web.start.as_deref(), Some("next dev"));
    assert!(!web.watch);
    // A Dockerfile-built isolate bundles its context; an image cannot run.
    assert!(matches!(
        &unit("edge").run,
        Run::Isolate {
            bundle: Bundle::Context,
            ..
        }
    ));
    assert!(matches!(&unit("legacy").run, Run::Skipped(r) if r.contains("dev:")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn management_access_comes_from_dev_vars() {
    let dir = temp("management");
    std::fs::write(
        dir.join("opngw.yaml"),
        "version: 1\nname: crm\ncomponents:\n  api:\n    kind: api\n    preset: go\n    build: { context: api }\n    env:\n      CONTROL: \"${mgmt-url}\"\n    secrets:\n      TOKEN: mgmt-token\n    routes:\n      - { host: crm.example.com, access: { public: true } }\nresources:\n  auth: { kind: oidc, directory: Crm }\n  mgmt: { kind: management_access, scopes: [people:read], directory: auth }\n",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(
        dir.join(".dev.vars"),
        "mgmt-url=https://console.example.com\n",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let loaded = project::load(&dir).unwrap_or_else(|e| panic!("{e}"));
    let values = project::Values::read(&dir, &[]).unwrap_or_else(|e| panic!("{e}"));
    let plan = project::plan(&loaded, None, &values).unwrap_or_else(|e| panic!("{e}"));
    let api = plan
        .units
        .iter()
        .find(|u| u.name == "api")
        .unwrap_or_else(|| panic!("no api"));
    assert_eq!(api.env["CONTROL"], "https://console.example.com");
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.starts_with("management access mgmt")
                && w.contains("add mgmt-tenant-id=…, mgmt-token=… to .dev.vars")),
        "{:?}",
        plan.warnings
    );
    // With every value given, nothing is said.
    let values = project::Values::read(
        &dir,
        &[
            "mgmt-tenant-id=t1".to_owned(),
            "mgmt-token=opngw_mgmt_x".to_owned(),
        ],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let plan = project::plan(&loaded, None, &values).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        !plan
            .warnings
            .iter()
            .any(|w| w.contains("management access")),
        "{:?}",
        plan.warnings
    );
    let api = plan
        .units
        .iter()
        .find(|u| u.name == "api")
        .unwrap_or_else(|| panic!("no api"));
    assert_eq!(api.env["TOKEN"], "opngw_mgmt_x");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workers_projects_are_translated_locally() {
    let dir = temp("wrangler");
    std::fs::write(
        dir.join("wrangler.jsonc"),
        "{ // a Worker\n \"name\": \"hello\", \"main\": \"src/index.js\", \"compatibility_date\": \"2026-10-01\",\n \"kv_namespaces\": [{ \"binding\": \"CACHE\", \"id\": \"x\" }],\n \"triggers\": { \"crons\": [\"*/5 * * * *\"] } }\n",
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let loaded = project::load(&dir).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(loaded.source, "wrangler.jsonc");
    let plan =
        project::plan(&loaded, None, &project::Values::default()).unwrap_or_else(|e| panic!("{e}"));
    let worker = plan.units.first().unwrap_or_else(|| panic!("no unit"));
    assert!(
        matches!(&worker.run, Run::Isolate { bundle: Bundle::Pack(s), .. } if s.env.contains_key("WRANGLER_MAIN"))
    );
    assert_eq!(project::crons(&loaded.manifest).len(), 1);
    let (bindings, _) =
        super::bindings::runtime_bindings(&loaded.manifest, &BTreeMap::new(), &BTreeMap::new());
    assert!(bindings.values().any(|b| b.kind == "kv"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn file_changes_in_outputs_and_state_are_ignored() {
    let root = Path::new("/p");
    assert!(super::watch::relevant(root, Path::new("/p/api/main.go")));
    assert!(!super::watch::relevant(
        root,
        Path::new("/p/.opngw/dev/state.sqlite")
    ));
    assert!(!super::watch::relevant(
        root,
        Path::new("/p/web/node_modules/x/index.js")
    ));
    assert!(!super::watch::relevant(
        root,
        Path::new("/p/web/.next/server/app.js")
    ));
    assert!(!super::watch::relevant(root, Path::new("/elsewhere/a.js")));
}

#[test]
fn workerd_comes_from_npm_checked_by_its_sum() {
    assert_eq!(
        super::binary::tarball_url("https://registry.npmjs.org/", "linux-64"),
        format!(
            "https://registry.npmjs.org/@cloudflare/workerd-linux-64/-/workerd-linux-64-{}.tgz",
            super::binary::VERSION
        )
    );
    let refused = super::binary::unpack(b"not a tarball", "linux-64");
    assert!(matches!(refused, Err(crate::Error::Invalid(m)) if m.contains("SHA-256")));
    assert!(super::binary::cached(Path::new("/c")).starts_with("/c/workerd"));
}

#[test]
fn only_orphaned_process_groups_are_reaped() {
    let listed = std::collections::BTreeSet::from([100, 200, 300, 400]);
    // pid ppid pgid: 100 is an orphaned tree (sh → node), 200 has a living parent outside its
    // group (a reused number), 300 is gone, 400 is a lone orphan.
    let table = "100 1 100\n101 100 100\n200 50 200\n201 200 200\n400 1 400\n50 1 50\n";
    assert_eq!(super::groups::orphaned(&listed, table), vec![100, 400]);
}
