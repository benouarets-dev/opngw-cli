//! Live reload (opngw ADR-0124 §9): file changes in the project restart the components whose
//! build context holds them; a change of the manifest, the Wrangler file or `.dev.vars` reloads
//! the whole project.

use std::path::{Component as PathPart, Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc;

/// Directories that never trigger a reload: state, version control, dependencies and the build
/// outputs of the usual tools.
const IGNORED: [&str; 16] = [
    ".opngw",
    ".git",
    "node_modules",
    "target",
    ".wrangler",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".astro",
    ".turbo",
    ".vercel",
    "dist",
    "build",
    "out",
    "__pycache__",
    ".venv",
];

/// Files whose change reloads the project.
pub(crate) const PROJECT_FILES: [&str; 5] = [
    "opngw.yaml",
    "wrangler.json",
    "wrangler.jsonc",
    "wrangler.toml",
    ".dev.vars",
];

/// Whether a changed path matters.
pub(crate) fn relevant(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let ignored = relative
        .components()
        .any(|part| matches!(part, PathPart::Normal(name) if IGNORED.iter().any(|i| name == *i)));
    let name = relative
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let swap = Path::new(name)
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("swp"));
    !ignored && !name.ends_with('~') && !swap && name != ".DS_Store"
}

/// What a batch of changes means.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Batch {
    pub project: bool,
    pub paths: Vec<PathBuf>,
}

/// Watches `root`; batches of changes (300 ms apart) arrive on the receiver. The watcher stops
/// when the receiver is dropped.
pub(crate) fn watch(root: &Path) -> Result<mpsc::UnboundedReceiver<Batch>, String> {
    use notify::Watcher as _;
    let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<PathBuf>();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Ok(event) = event
            && !matches!(event.kind, notify::EventKind::Access(_))
        {
            for path in event.paths {
                let _ = raw_tx.send(path);
            }
        }
    })
    .map_err(|e| e.to_string())?;
    watcher
        .watch(root, notify::RecursiveMode::Recursive)
        .map_err(|e| e.to_string())?;
    let (tx, rx) = mpsc::unbounded_channel();
    let root = root.to_owned();
    tokio::spawn(async move {
        // The watcher lives as long as this task.
        let _watcher = watcher;
        while let Some(first) = raw_rx.recv().await {
            let mut paths = vec![first];
            let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
            while let Ok(Some(path)) = tokio::time::timeout_at(deadline, raw_rx.recv()).await {
                paths.push(path);
            }
            let mut batch = Batch::default();
            for path in paths {
                if !relevant(&root, &path) {
                    continue;
                }
                if path.parent() == Some(root.as_path())
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| PROJECT_FILES.contains(&n))
                {
                    batch.project = true;
                }
                if !batch.paths.contains(&path) {
                    batch.paths.push(path);
                }
            }
            if (batch.project || !batch.paths.is_empty()) && tx.send(batch).is_err() {
                break;
            }
        }
    });
    Ok(rx)
}
