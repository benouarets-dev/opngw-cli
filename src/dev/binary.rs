//! The workerd binary (opngw ADR-0124 §3): `--workerd`, else the cache, else the npm package
//! `@cloudflare/workerd-<platform>` at the pinned version, checked against compiled-in SHA-256
//! sums. `--offline` never downloads.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;

use super::output::Output;
use crate::Error;

/// The runners' workerd (opngw-agent's Dockerfile pins the same release).
pub(crate) const VERSION: &str = "1.20261113.1";
/// The compatibility date that release reports (`workerd --version`).
const DATE: &str = "2026-11-13";
/// SHA-256 of each platform's npm tarball at [`VERSION`].
const SUMS: [(&str, &str); 5] = [
    (
        "linux-64",
        "754d8e9f3e21e0bae048ed8dc2f9fe3f3ea25326ac7d8ab24436319812502f19",
    ),
    (
        "linux-arm64",
        "4abc6ce84f874005b8fb33017b238f90adbc43093ee65879a8f454e31a53aedc",
    ),
    (
        "darwin-64",
        "0a2f5f7e9c3768c1c86b6ad2cba7828d93322e6a0c9d21e51c997ee7680809ba",
    ),
    (
        "darwin-arm64",
        "b4e484a973092dd6c2d7ebb3642fd2e84a1fa258e8e52c0d3e2c02c26831f541",
    ),
    (
        "windows-64",
        "2787c56d7fe091639b7ffe5dcef341158ce42cbda1aa3b7b7b2d78a755f87305",
    ),
];
/// The registry when none is configured.
pub(crate) const REGISTRY: &str = "https://registry.npmjs.org";
/// Largest tarball accepted.
const MAX_TARBALL: usize = 128 << 20;

/// Where the binary comes from.
#[derive(Debug, Clone, Default)]
pub(crate) struct Source {
    /// `--workerd` / `OPNGW_WORKERD`.
    pub binary: Option<PathBuf>,
    /// `--workerd-cache` / `OPNGW_WORKERD_CACHE`.
    pub cache: Option<PathBuf>,
    /// `--npm-registry` / `OPNGW_NPM_REGISTRY` / `npm_config_registry`.
    pub registry: Option<String>,
    /// `--offline` / `OPNGW_OFFLINE`.
    pub offline: bool,
}

/// The npm platform of this machine.
pub(crate) fn platform() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux-64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "x86_64") => "darwin-64",
        ("macos", "aarch64") => "darwin-arm64",
        ("windows", "x86_64") => "windows-64",
        _ => return None,
    })
}

fn file_name() -> &'static str {
    if cfg!(windows) {
        "workerd.exe"
    } else {
        "workerd"
    }
}

/// The cache directory: `XDG_CACHE_HOME`, the platform's, else `~/.cache`, with `opngw`.
pub(crate) fn default_cache() -> Option<PathBuf> {
    let env = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    if let Some(dir) = env("XDG_CACHE_HOME") {
        return Some(PathBuf::from(dir).join("opngw"));
    }
    if cfg!(windows) {
        return env("LOCALAPPDATA").map(|d| PathBuf::from(d).join("opngw"));
    }
    let home = PathBuf::from(env("HOME")?);
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Caches/opngw")
    } else {
        home.join(".cache/opngw")
    })
}

/// The cached binary's path.
pub(crate) fn cached(cache: &Path) -> PathBuf {
    cache.join("workerd").join(VERSION).join(file_name())
}

/// The binary to run: given, cached or downloaded into the cache.
pub(crate) async fn resolve(source: &Source, output: &Output) -> Result<PathBuf, Error> {
    if let Some(binary) = &source.binary {
        if !binary.is_file() {
            return Err(Error::Usage(format!(
                "--workerd {}: no such file",
                binary.display()
            )));
        }
        if let Ok(out) = tokio::process::Command::new(binary)
            .arg("--version")
            .output()
            .await
        {
            let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !version.contains(DATE) {
                output.info(
                    None,
                    &format!(
                        "{} reports {version:?}; opngw's runners use workerd {VERSION} ({DATE})",
                        binary.display()
                    ),
                );
            }
        }
        return Ok(binary.clone());
    }
    let cache = source.cache.clone().or_else(default_cache).ok_or_else(|| {
        Error::Usage("no cache directory for workerd: pass --workerd-cache or --workerd".into())
    })?;
    let path = cached(&cache);
    if path.is_file() {
        return Ok(path);
    }
    let Some(platform) = platform() else {
        return Err(Error::Usage(format!(
            "workerd has no release for {} {}; pass --workerd <path>",
            std::env::consts::OS,
            std::env::consts::ARCH
        )));
    };
    if source.offline {
        return Err(Error::Usage(format!(
            "workerd {VERSION} is not in the cache and --offline forbids downloading it: put the \
             binary of @cloudflare/workerd-{platform}@{VERSION} at {}, or pass --workerd <path>",
            path.display()
        )));
    }
    let registry = source
        .registry
        .clone()
        .unwrap_or_else(|| REGISTRY.to_owned());
    let url = tarball_url(&registry, platform);
    output.info(None, &format!("downloading workerd {VERSION} from {url}"));
    let tarball = download(&url).await?;
    let binary = unpack(&tarball, platform)?;
    let dir = path
        .parent()
        .ok_or_else(|| Error::Usage("invalid cache path".into()))?;
    std::fs::create_dir_all(dir).map_err(|e| Error::Io(dir.display().to_string(), e))?;
    let partial = dir.join(format!(".{}.{}", file_name(), std::process::id()));
    std::fs::write(&partial, binary).map_err(|e| Error::Io(partial.display().to_string(), e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| Error::Io(partial.display().to_string(), e))?;
    }
    std::fs::rename(&partial, &path).map_err(|e| Error::Io(path.display().to_string(), e))?;
    output.info(
        None,
        &format!("workerd {VERSION} cached at {}", path.display()),
    );
    Ok(path)
}

/// `<registry>/@cloudflare/workerd-<platform>/-/workerd-<platform>-<version>.tgz`.
pub(crate) fn tarball_url(registry: &str, platform: &str) -> String {
    format!(
        "{}/@cloudflare/workerd-{platform}/-/workerd-{platform}-{VERSION}.tgz",
        registry.trim_end_matches('/')
    )
}

async fn download(url: &str) -> Result<Bytes, Error> {
    let http = crate::client::http_client(None)?;
    let mut url = url.to_owned();
    for _ in 0..5 {
        let request = Request::builder()
            .method(Method::GET)
            .uri(&url)
            .header("user-agent", format!("opngw-cli/{}", crate::VERSION))
            .body(Full::new(Bytes::new()))
            .map_err(|e| Error::Http(e.to_string()))?;
        let response = http
            .request(request)
            .await
            .map_err(|e| Error::Http(format!("{url}: {e}")))?;
        let status = response.status();
        if status.is_redirection() {
            let next = response
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| Error::Http(format!("{url}: redirect without a location")))?;
            url = url::Url::parse(&url)
                .and_then(|base| base.join(next))
                .map_err(|e| Error::Http(format!("{url}: {e}")))?
                .to_string();
            continue;
        }
        if status != StatusCode::OK {
            return Err(Error::Http(format!("{url}: HTTP {}", status.as_u16())));
        }
        let body = http_body_util::Limited::new(response.into_body(), MAX_TARBALL)
            .collect()
            .await
            .map_err(|e| Error::Http(format!("{url}: {e}")))?;
        return Ok(body.to_bytes());
    }
    Err(Error::Http(format!("{url}: too many redirects")))
}

/// The binary inside a checked tarball.
pub(crate) fn unpack(tarball: &[u8], platform: &str) -> Result<Vec<u8>, Error> {
    let expected = SUMS
        .iter()
        .find(|(p, _)| *p == platform)
        .map(|(_, sum)| *sum)
        .ok_or_else(|| Error::Usage(format!("no checksum for workerd-{platform}")))?;
    let digest = ring::digest::digest(&ring::digest::SHA256, tarball);
    let actual = super::http::hex(digest.as_ref());
    if actual != expected {
        return Err(Error::Invalid(format!(
            "the workerd-{platform} tarball has SHA-256 {actual}, expected {expected}"
        )));
    }
    let wanted = format!("package/bin/{}", file_name());
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tarball));
    let entries = archive
        .entries()
        .map_err(|e| Error::Invalid(format!("workerd tarball: {e}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| Error::Invalid(format!("workerd tarball: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| Error::Invalid(format!("workerd tarball: {e}")))?
            .to_string_lossy()
            .into_owned();
        if path == wanted {
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .map_err(|e| Error::Invalid(format!("workerd tarball: {e}")))?;
            return Ok(bytes);
        }
    }
    Err(Error::Invalid(format!("the tarball has no {wanted}")))
}
