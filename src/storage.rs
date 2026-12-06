//! `opngw storage`: buckets and their objects through the management API (opngw ADR-0105), for
//! people without an S3 key at hand. Remote paths are `s3://<bucket>/<key>`; `ls` and `rm` also
//! take `<bucket>/<key>`.

use std::io::{Read, Write};
use std::path::Path;

use http::Method;
use hyper::body::Bytes;
use serde::Deserialize;
use serde_json::json;

use crate::{Client, Error};

/// Files up to this size go up in one request; larger ones in parts of [`PART`].
const SINGLE: u64 = 8 * 1024 * 1024;
/// Part size of a multipart upload (the API takes up to 32 MiB per request).
const PART: usize = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct Bucket {
    name: String,
    created_at: String,
}

#[derive(Debug, Deserialize)]
struct BucketPage {
    buckets: Vec<Bucket>,
}

#[derive(Debug, Deserialize)]
struct Entry {
    key: String,
    size: u64,
    last_modified: String,
}

#[derive(Debug, Deserialize)]
struct Listing {
    folders: Vec<String>,
    objects: Vec<Entry>,
    next_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Upload {
    upload_id: String,
}

#[derive(Debug, Deserialize)]
struct Part {
    etag: String,
}

/// `bucket/key` or `s3://bucket/key` as bucket and key.
fn remote(path: &str) -> Result<(String, String), Error> {
    let path = path.strip_prefix("s3://").unwrap_or(path);
    let (bucket, key) = path.split_once('/').unwrap_or((path, ""));
    if bucket.is_empty() {
        return Err(Error::Usage(format!("no bucket in {path:?}")));
    }
    Ok((bucket.to_owned(), key.to_owned()))
}

/// Percent-encodes everything but unreserved characters (RFC 3986).
fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn base(tenant: &str, bucket: &str) -> String {
    format!("/tenants/{tenant}/storage/buckets/{}", enc(bucket))
}

/// Lists the buckets, or the objects and folders below `bucket/prefix`.
///
/// # Errors
///
/// The API refused or is not reachable.
pub(crate) async fn list(
    client: &Client,
    tenant: &str,
    path: Option<&str>,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let write = |out: &mut dyn Write, line: String| {
        writeln!(out, "{line}").map_err(|e| Error::Io("output".into(), e))
    };
    let Some(path) = path else {
        let page: BucketPage = client
            .call(
                Method::GET,
                &format!("/tenants/{tenant}/storage/buckets?limit=200"),
                None::<&()>,
            )
            .await?;
        for bucket in page.buckets {
            write(
                out,
                if json {
                    json!({ "name": bucket.name, "created_at": bucket.created_at }).to_string()
                } else {
                    format!("{}\t{}", bucket.name, bucket.created_at)
                },
            )?;
        }
        return Ok(());
    };
    let (bucket, prefix) = remote(path)?;
    let mut token: Option<String> = None;
    loop {
        let query = match &token {
            Some(token) => format!("prefix={}&limit=1000&token={}", enc(&prefix), enc(token)),
            None => format!("prefix={}&limit=1000", enc(&prefix)),
        };
        let page: Listing = client
            .call(
                Method::GET,
                &format!("{}/objects?{query}", base(tenant, &bucket)),
                None::<&()>,
            )
            .await?;
        for folder in &page.folders {
            write(
                out,
                if json {
                    json!({ "folder": folder }).to_string()
                } else {
                    format!("{:>12}  {:<24}  {folder}", "DIR", "")
                },
            )?;
        }
        for object in &page.objects {
            write(
                out,
                if json {
                    json!({ "key": object.key, "size": object.size, "last_modified": object.last_modified })
                        .to_string()
                } else {
                    format!(
                        "{:>12}  {:<24}  {}",
                        object.size, object.last_modified, object.key
                    )
                },
            )?;
        }
        match page.next_token {
            Some(next) => token = Some(next),
            None => return Ok(()),
        }
    }
}

/// Copies a local file (or `-` for standard input) to `s3://bucket/key`, or an object to a local
/// file (or `-` for standard output). A key ending in `/` takes the file's name.
///
/// # Errors
///
/// Neither or both sides are remote, a file cannot be read or written, or the API refused.
pub(crate) async fn copy(
    client: &Client,
    tenant: &str,
    (from, to): (&str, &str),
    out: &mut dyn Write,
) -> Result<(), Error> {
    match (from.starts_with("s3://"), to.starts_with("s3://")) {
        (false, true) => {
            let (bucket, mut key) = remote(to)?;
            if key.is_empty() || key.ends_with('/') {
                let name = Path::new(from)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|_| from != "-")
                    .ok_or_else(|| Error::Usage(format!("name the object: {to}<key>")))?;
                key.push_str(name);
            }
            let size = upload(client, tenant, (&bucket, &key), from).await?;
            writeln!(out, "{from} → s3://{bucket}/{key} ({size} bytes)")
                .map_err(|e| Error::Io("output".into(), e))
        }
        (true, false) => {
            let (bucket, key) = remote(from)?;
            let path = format!("{}/object/content?key={}", base(tenant, &bucket), enc(&key));
            if to == "-" {
                client.download(&path, out).await?;
                return Ok(());
            }
            let target = if Path::new(to).is_dir() {
                Path::new(to).join(key.rsplit('/').next().unwrap_or(&key))
            } else {
                Path::new(to).to_owned()
            };
            let mut file = std::fs::File::create(&target)
                .map_err(|e| Error::Io(target.display().to_string(), e))?;
            let size = client.download(&path, &mut file).await?;
            writeln!(out, "{from} → {} ({size} bytes)", target.display())
                .map_err(|e| Error::Io("output".into(), e))
        }
        _ => Err(Error::Usage(
            "copy between a local file and s3://<bucket>/<key>".into(),
        )),
    }
}

async fn upload(
    client: &Client,
    tenant: &str,
    (bucket, key): (&str, &str),
    from: &str,
) -> Result<u64, Error> {
    let mut input: Box<dyn Read> = if from == "-" {
        Box::new(std::io::stdin())
    } else {
        Box::new(std::fs::File::open(from).map_err(|e| Error::Io(from.into(), e))?)
    };
    let mut read_part = |limit: usize| -> Result<Vec<u8>, Error> {
        let mut buffer = Vec::with_capacity(limit.min(PART));
        (&mut input)
            .take(limit as u64)
            .read_to_end(&mut buffer)
            .map_err(|e| Error::Io(from.into(), e))?;
        Ok(buffer)
    };
    let base = base(tenant, bucket);
    // One request when the whole input fits in a single part.
    let first = read_part(usize::try_from(SINGLE).unwrap_or(PART) + 1)?;
    if first.len() as u64 <= SINGLE {
        let size = first.len() as u64;
        client
            .upload(
                Method::PUT,
                &format!("{base}/object?key={}", enc(key)),
                Bytes::from(first),
                "application/octet-stream",
            )
            .await?;
        return Ok(size);
    }
    let started: Upload = client
        .call(
            Method::POST,
            &format!("{base}/uploads"),
            Some(&json!({ "key": key })),
        )
        .await?;
    let upload = enc(&started.upload_id);
    let result = async {
        let mut parts = Vec::new();
        let mut size = 0u64;
        let mut pending = first;
        let rest = read_part(PART - pending.len())?;
        pending.extend(rest);
        while !pending.is_empty() {
            let number = parts.len() + 1;
            size += pending.len() as u64;
            let answer = client
                .upload(
                    Method::PUT,
                    &format!("{base}/uploads/{upload}/parts/{number}?key={}", enc(key)),
                    Bytes::from(std::mem::take(&mut pending)),
                    "application/octet-stream",
                )
                .await?;
            let part: Part = serde_json::from_slice(&answer)
                .map_err(|e| Error::Http(format!("unexpected answer from the server: {e}")))?;
            parts.push(json!({ "number": number, "etag": part.etag }));
            pending = read_part(PART)?;
        }
        client
            .call::<serde_json::Value>(
                Method::POST,
                &format!("{base}/uploads/{upload}/complete"),
                Some(&json!({ "key": key, "parts": parts })),
            )
            .await?;
        Ok::<_, Error>(size)
    }
    .await;
    if result.is_err() {
        let _ = client
            .call::<serde_json::Value>(
                Method::DELETE,
                &format!("{base}/uploads/{upload}?key={}", enc(key)),
                None::<&()>,
            )
            .await;
    }
    result
}

/// Removes an object.
///
/// # Errors
///
/// The path names no object or the API refused.
pub(crate) async fn remove(
    client: &Client,
    tenant: &str,
    path: &str,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (bucket, key) = remote(path)?;
    if key.is_empty() {
        return Err(Error::Usage(format!("name an object: {path}/<key>")));
    }
    client
        .call::<serde_json::Value>(
            Method::DELETE,
            &format!("{}/object?key={}", base(tenant, &bucket), enc(&key)),
            None::<&()>,
        )
        .await?;
    writeln!(out, "removed s3://{bucket}/{key}").map_err(|e| Error::Io("output".into(), e))
}

/// Shows a bucket's policy (opngw ADR-0127 addendum), or replaces it with the JSON document in
/// `set` (a file, or `-` for standard input).
///
/// # Errors
///
/// The document cannot be read or is no JSON, or the API refused.
pub(crate) async fn policy(
    client: &Client,
    tenant: &str,
    bucket: &str,
    set: Option<&str>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let path = format!("{}/policy", base(tenant, bucket));
    let answer: serde_json::Value = match set {
        None => client.call(Method::GET, &path, None::<&()>).await?,
        Some(source) => {
            let mut text = String::new();
            if source == "-" {
                std::io::stdin()
                    .read_to_string(&mut text)
                    .map_err(|e| Error::Io("standard input".into(), e))?;
            } else {
                text =
                    std::fs::read_to_string(source).map_err(|e| Error::Io(source.to_owned(), e))?;
            }
            let document: serde_json::Value = serde_json::from_str(&text)
                .map_err(|e| Error::Usage(format!("the policy is no JSON: {e}")))?;
            client.call(Method::PUT, &path, Some(&document)).await?
        }
    };
    let text = serde_json::to_string_pretty(&answer).unwrap_or_default();
    writeln!(out, "{text}").map_err(|e| Error::Io("output".into(), e))
}

#[derive(Debug, Deserialize)]
struct SignedUrl {
    url: String,
    expires_at: String,
}

/// Prints a signed URL for `method` on `s3://bucket/key`, valid for `expires` seconds.
///
/// # Errors
///
/// The path names no object, or the API refused (the bucket's policy decides).
pub(crate) async fn sign(
    client: &Client,
    tenant: &str,
    path: &str,
    (method, expires): (&str, u32),
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (bucket, key) = remote(path)?;
    if key.is_empty() {
        return Err(Error::Usage(format!("name an object: {path}/<key>")));
    }
    let method = method.to_ascii_uppercase();
    let signed: SignedUrl = client
        .call(
            Method::POST,
            &format!("{}/signed-urls", base(tenant, &bucket)),
            Some(&json!({ "method": method, "key": key, "expires_seconds": expires })),
        )
        .await?;
    let line = if json {
        json!({ "url": signed.url, "method": method, "key": key, "expires_at": signed.expires_at })
            .to_string()
    } else {
        signed.url
    };
    writeln!(out, "{line}").map_err(|e| Error::Io("output".into(), e))
}

#[derive(Debug, Deserialize)]
struct SigningKey {
    signing_generation: u32,
}

/// Revokes every signed URL of a bucket (its signing key is replaced).
///
/// # Errors
///
/// The API refused.
pub(crate) async fn revoke(
    client: &Client,
    tenant: &str,
    bucket: &str,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let (bucket, _) = remote(bucket)?;
    let key: SigningKey = client
        .call(
            Method::POST,
            &format!("{}/signed-urls/revoke", base(tenant, &bucket)),
            None::<&()>,
        )
        .await?;
    writeln!(
        out,
        "revoked the signed URLs of {bucket} (signing key generation {})",
        key.signing_generation
    )
    .map_err(|e| Error::Io("output".into(), e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_paths() {
        assert_eq!(
            remote("s3://media/a/b.txt").unwrap(),
            ("media".into(), "a/b.txt".into())
        );
        assert_eq!(remote("media").unwrap(), ("media".into(), String::new()));
        assert!(remote("s3:///x").is_err());
    }
}
