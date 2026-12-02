//! The key service's scope list, read at run time by `create` and `update`.
//!
//! Roblox changes that list every few days (three times between 2026-11-22 and
//! 2026-12-02), and the bundled catalog only moves with a release. A key built
//! from a stale target fails at creation with a 500 that names nothing, so the
//! commands that build keys ask the service itself.
//!
//! The answer is kept on disk for a day, one copy per machine rather than per
//! repository: the list belongs to Roblox, not to a project. When the service
//! cannot be read, an older copy is used, and without one the bundled catalog,
//! each time with a warning that says which.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Result};
use colored::Colorize;

use crate::scope_catalog::{self, ServiceScope};

/// How long a saved copy is used without asking the service again.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Long enough for a slow network, short enough that an offline run is not
/// held up: the fallback is always there.
const TIMEOUT: Duration = Duration::from_secs(10);

const FILE: &str = "scopes.json";

type Scopes = std::collections::BTreeMap<String, ServiceScope>;

/// Load the key service's list for the rest of the process, or say why the
/// bundled catalog is used instead. Never fails: a key can still be built from
/// the bundled catalog, which is what every version before this one did.
pub async fn load(refresh: bool) {
    let path = cache_dir().map(|d| d.join(FILE));
    let outcome = resolve(path.as_deref(), refresh, SystemTime::now(), fetch).await;
    if let Some(scopes) = &outcome.scopes {
        scope_catalog::use_service_scopes(scopes);
    }
    if let Some(warning) = outcome.warning {
        eprintln!("{}", format!("  ⚠ {warning}").yellow());
    }
}

#[derive(Debug)]
struct Outcome {
    scopes: Option<Scopes>,
    warning: Option<String>,
}

async fn resolve<F, Fut>(path: Option<&Path>, refresh: bool, now: SystemTime, fetch: F) -> Outcome
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    let saved = path.and_then(read_saved);

    if !refresh {
        if let Some((scopes, modified)) = &saved {
            if age(*modified, now) < MAX_AGE {
                return Outcome {
                    scopes: Some(scopes.clone()),
                    warning: None,
                };
            }
        }
    }

    let error = match fetch().await {
        Ok(body) => match scope_catalog::parse_service_scopes(&body) {
            Ok(scopes) => {
                if let Some(path) = path {
                    // Best effort: without a saved copy the next run asks again.
                    let _ = save(path, &body);
                }
                return Outcome {
                    scopes: Some(scopes),
                    warning: None,
                };
            }
            Err(e) => e,
        },
        Err(e) => e,
    };

    match saved {
        Some((scopes, modified)) => Outcome {
            scopes: Some(scopes),
            warning: Some(format!(
                "could not read Roblox's scope list ({error:#}), using the copy saved {} ago",
                describe_age(age(modified, now))
            )),
        },
        None => Outcome {
            scopes: None,
            warning: Some(format!(
                "could not read Roblox's scope list ({error:#}), using the list built into \
                 this binary ({})",
                scope_catalog::version()
            )),
        },
    }
}

async fn fetch() -> Result<String> {
    let client = reqwest::Client::builder().timeout(TIMEOUT).build()?;
    let resp = client.get(scope_catalog::SERVICE_URL).send().await?;
    let status = resp.status();
    if !status.is_success() {
        bail!("HTTP {status}");
    }
    Ok(resp.text().await?)
}

/// A saved copy that still parses, with the time it was written. A copy that
/// does not parse is treated as absent, so the service is asked again.
fn read_saved(path: &Path) -> Option<(Scopes, SystemTime)> {
    let body = std::fs::read_to_string(path).ok()?;
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let scopes = scope_catalog::parse_service_scopes(&body).ok()?;
    Some((scopes, modified))
}

fn save(path: &Path, body: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, body)
}

/// A clock moved back reads as a fresh copy rather than an error.
fn age(modified: SystemTime, now: SystemTime) -> Duration {
    now.duration_since(modified).unwrap_or_default()
}

fn describe_age(age: Duration) -> String {
    let hours = age.as_secs() / 3600;
    if hours < 48 {
        format!("{hours} h")
    } else {
        format!("{} days", hours / 24)
    }
}

/// The per-user cache directory: `%LOCALAPPDATA%` on Windows,
/// `~/Library/Caches` on macOS, `$XDG_CACHE_HOME` or `~/.cache` elsewhere.
fn cache_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Caches"))
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
    };
    base.map(|b| b.join("rbx-apikey"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = r#"{"scopes": [
        {"scopeType": "group", "operation": "read", "targetType": ""},
        {"scopeType": "asset", "operation": "read", "targetType": "creator"}
    ]}"#;

    const OTHER: &str = r#"{"scopes": [
        {"scopeType": "universe", "operation": "write", "targetType": "universe"}
    ]}"#;

    fn hours(h: u64) -> Duration {
        Duration::from_secs(h * 3600)
    }

    /// Writes `body` as the saved copy and returns the time it reads as written.
    fn saved(dir: &Path, body: &str) -> (PathBuf, SystemTime) {
        let path = dir.join(FILE);
        std::fs::write(&path, body).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        (path, modified)
    }

    async fn unreachable() -> Result<String> {
        bail!("offline")
    }

    #[tokio::test]
    async fn a_fresh_copy_is_used_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let (path, written) = saved(dir.path(), LIST);

        let out = resolve(Some(&path), false, written + hours(23), || async {
            panic!("the service was asked")
        })
        .await;

        assert!(out.scopes.unwrap().contains_key("group"));
        assert!(out.warning.is_none());
    }

    #[tokio::test]
    async fn an_old_copy_is_replaced_by_the_service() {
        let dir = tempfile::tempdir().unwrap();
        let (path, written) = saved(dir.path(), LIST);

        let out = resolve(Some(&path), false, written + hours(25), || async {
            Ok(OTHER.to_string())
        })
        .await;

        assert!(out.scopes.unwrap().contains_key("universe"));
        assert!(out.warning.is_none());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), OTHER);
    }

    #[tokio::test]
    async fn refresh_asks_even_with_a_fresh_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (path, written) = saved(dir.path(), LIST);

        let out = resolve(Some(&path), true, written, || async {
            Ok(OTHER.to_string())
        })
        .await;

        assert!(out.scopes.unwrap().contains_key("universe"));
    }

    #[tokio::test]
    async fn an_unreachable_service_falls_back_on_the_old_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (path, written) = saved(dir.path(), LIST);

        let out = resolve(Some(&path), false, written + hours(72), unreachable).await;

        assert!(out.scopes.unwrap().contains_key("group"));
        let warning = out.warning.unwrap();
        assert!(warning.contains("offline"), "{warning}");
        assert!(warning.contains("3 days"), "{warning}");
    }

    #[tokio::test]
    async fn with_no_copy_the_bundled_catalog_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);

        let out = resolve(Some(&path), false, SystemTime::now(), unreachable).await;

        assert!(out.scopes.is_none());
        assert!(out.warning.unwrap().contains("built into this binary"));
        assert!(!path.exists());
    }

    /// A list that changed shape is not saved: the copy on disk stays usable.
    #[tokio::test]
    async fn an_unparsable_answer_keeps_the_old_copy() {
        let dir = tempfile::tempdir().unwrap();
        let (path, written) = saved(dir.path(), LIST);

        let out = resolve(Some(&path), true, written, || async {
            Ok(r#"{"scopes": []}"#.to_string())
        })
        .await;

        assert!(out.scopes.unwrap().contains_key("group"));
        assert!(out.warning.unwrap().contains("no scopes"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), LIST);
    }

    #[tokio::test]
    async fn a_corrupt_copy_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (path, written) = saved(dir.path(), "not json");

        let out = resolve(Some(&path), false, written, || async {
            Ok(LIST.to_string())
        })
        .await;

        assert!(out.scopes.unwrap().contains_key("group"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), LIST);
    }

    #[tokio::test]
    async fn the_copy_is_saved_where_the_directory_does_not_exist_yet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rbx-apikey").join(FILE);

        resolve(Some(&path), false, SystemTime::now(), || async {
            Ok(LIST.to_string())
        })
        .await;

        assert_eq!(std::fs::read_to_string(&path).unwrap(), LIST);
    }
}
