//! `rbx-apikey status [--remote]`: reconcile config + lockfile + (optionally) Roblox.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use colored::Colorize;

use crate::json::StatusDocument;
use crate::scope_builder::ScopeDef;
use crate::{config, lock, secret_store, time_iso};
use rbx_core::output::{emit, OutputFormat};
use rbx_core::GlobalFlags;

use super::make_client;

#[derive(Debug, Clone, Copy)]
enum Status {
    Healthy,
    Pending,
    Expired,
    ExpiringSoon,
    OrphanLock,
    OrphanRemote,
    SecretMissing,
    SecretUnreadable,
    Disabled,
    CreatorDrift,
    CheckFailed,
}

impl Status {
    fn as_str(&self) -> &'static str {
        match self {
            Status::Healthy => "HEALTHY",
            Status::Pending => "PENDING",
            Status::Expired => "EXPIRED",
            Status::ExpiringSoon => "EXPIRING_SOON",
            Status::OrphanLock => "ORPHAN_LOCK",
            Status::OrphanRemote => "ORPHAN_REMOTE",
            Status::SecretMissing => "SECRET_MISSING",
            Status::SecretUnreadable => "SECRET_UNREADABLE",
            Status::Disabled => "DISABLED",
            Status::CreatorDrift => "CREATOR_DRIFT",
            Status::CheckFailed => "CHECK_FAILED",
        }
    }

    fn is_healthy(&self) -> bool {
        matches!(self, Status::Healthy)
    }

    fn symbol(&self) -> (&'static str, fn(&str) -> colored::ColoredString) {
        match self {
            Status::Healthy => ("✓", |s| s.green()),
            Status::Pending => ("?", |s| s.yellow()),
            Status::ExpiringSoon => ("⚠", |s| s.yellow()),
            Status::CheckFailed => ("?", |s| s.yellow()),
            _ => ("✗", |s| s.red()),
        }
    }
}

pub async fn run(global: &GlobalFlags, remote_check: bool, format: OutputFormat) -> Result<()> {
    let cfg = config::load()?;
    let lk = lock::load()?;
    let places = super::load_places(global)?;

    let mut name_set: BTreeSet<String> = BTreeSet::new();
    for n in cfg.keys.keys() {
        name_set.insert(n.clone());
    }
    for n in lk.keys.keys() {
        name_set.insert(n.clone());
    }
    let names: Vec<String> = name_set.into_iter().collect();

    crate::drift::check_all(&lk, places.as_ref())?;

    let mut document = StatusDocument::new(remote_check);

    if names.is_empty() {
        // A project with nothing in either file is a document with an empty
        // `keys` array, the same non-event the human form reports as "nothing
        // to report".
        if format.is_json() {
            return emit(&document);
        }
        println!(
            "{}",
            format!(
                "(nothing to report - both {} and {} are empty)",
                config::FILE,
                lock::FILE
            )
            .yellow()
        );
        return Ok(());
    }

    let client = if remote_check {
        Some(make_client(global))
    } else {
        None
    };
    let mut issues = 0usize;

    for name in &names {
        let key_cfg = config::get(&cfg, name);
        let entry = lock::get(&lk, name);

        // Hoisted out of the arm that used to own it: the document reports the
        // day count for every key that has an expiry, and reading it twice from
        // the same entry is how the two answers start to disagree.
        let days = entry
            .and_then(|e| e.expires_at.as_deref())
            .filter(|iso| !iso.is_empty())
            .and_then(time_iso::days_until);

        let (status, detail) = match (entry, key_cfg) {
            (None, Some(_)) => (
                Status::Pending,
                format!(
                    "in {}, no key created - run `rbx-apikey create {}`",
                    config::FILE,
                    name
                ),
            ),
            (Some(_), None) => (
                Status::OrphanLock,
                format!(
                    "in {} but not in {} - consider `rbx-apikey delete {}`",
                    lock::FILE,
                    config::FILE,
                    name
                ),
            ),
            (None, None) => continue, // shouldn't happen since name_set unions them.
            (Some(entry), Some(key)) => {
                if let Some(verdict) = local_verdict(&cfg, key_cfg, name, entry, days) {
                    verdict
                } else if let Some(c) = &client {
                    remote_verdict(c, &cfg, key, &lk.envs, name, entry, days).await
                } else {
                    let detail = days
                        .map(|d| format!("expires in {}", time_iso::span(d)))
                        .unwrap_or_else(|| "no expiry".to_string());
                    (Status::Healthy, detail)
                }
            }
        };

        if format.is_json() {
            document.push(name, status.as_str(), status.is_healthy(), days);
        } else {
            let (sym, paint) = status.symbol();
            let status_str = paint(&format!("{} {}", sym, status.as_str()));
            println!("  {}  {}  - {}", status_str, name, detail);
        }
        if !status.is_healthy() {
            issues += 1;
        }
    }

    // The summary and the tip are notes about the run rather than the result,
    // so they go through `note`: stdout under the human form, byte for byte
    // where they were, and stderr under `--json`, where stdout belongs to the
    // document.
    format.note("");
    if issues == 0 {
        format.note("All keys healthy.".green());
    } else {
        format.note(format!("{} key(s) need attention.", issues).yellow());
    }
    if !remote_check {
        format.note(
            "Tip: run `rbx-apikey status --remote` to also check the state on Roblox.".cyan(),
        );
    }

    if format.is_json() {
        emit(&document)?;
    }
    Ok(())
}

/// What Roblox says about a key the files find nothing wrong with.
async fn remote_verdict(
    client: &crate::api::RbxApiKeyClient,
    cfg: &config::Config,
    key_cfg: &config::KeyConfig,
    cached: &BTreeMap<String, lock::LockEnv>,
    name: &str,
    entry: &lock::LockEntry,
    days: Option<i64>,
) -> (Status, String) {
    let answer = match client.get_api_key(&entry.cloud_auth_id).await {
        // A network/timeout/5xx error means we couldn't verify the key, not
        // that it expired - don't push the user to regenerate a perfectly
        // valid key.
        Err(e) => {
            return (
                Status::CheckFailed,
                // `{:#}` for the reason given in `create`: `{}` renders only
                // the outermost frame, so a wrapped error reports the
                // operation and drops the cause.
                format!("could not verify on Roblox: {:#}", e),
            );
        }
        Ok(None) => {
            return (
                Status::OrphanRemote,
                format!(
                "404 from Roblox (key deleted there) - `rbx-apikey delete {}` to clean lockfile",
                name
            ),
            )
        }
        Ok(Some(answer)) => answer,
    };
    let expiry = days
        .map(|d| format!("expires in {}", time_iso::span(d)))
        .unwrap_or_else(|| "no expiry".to_string());
    match creator_drift(cfg, key_cfg, cached, &answer) {
        CreatorCheck::Same => (Status::Healthy, expiry),
        CreatorCheck::NotCompared(why) => (
            Status::Healthy,
            format!("{expiry}; creator targets not compared: {why}"),
        ),
        CreatorCheck::Drift(differences) => (
            Status::CreatorDrift,
            format!(
                "Roblox stores other creator targets than {} asks for: {} - \
                 `rbx-apikey update {}` sends them again",
                config::FILE,
                differences.join("; "),
                name
            ),
        ),
    }
}

/// How the creator targets Roblox stores compare with the config's.
#[derive(Debug, PartialEq, Eq)]
enum CreatorCheck {
    /// The same, or the key has no creator scope.
    Same,
    /// Something could not be told: said beside `HEALTHY` rather than
    /// reported as a drift nothing showed.
    NotCompared(String),
    /// One line per scope type whose targets differ.
    Drift(Vec<String>),
}

/// Compare the targets of each creator-targeted scope.
///
/// Only the creator targets. A key that named a user and a group on one
/// creator scope was created and updated without an error, Roblox kept the
/// group alone, and `status --remote` reported HEALTHY for a key that could
/// not do what it was declared for (measured on 2026-11-30). The other
/// targets are left to `create`'s introspect check, which compares them.
///
/// The expected targets are built the way `create` and `update` build them,
/// from the lockfile's cache instead of a request.
fn creator_drift(
    cfg: &config::Config,
    key_cfg: &config::KeyConfig,
    cached: &BTreeMap<String, lock::LockEnv>,
    answer: &serde_json::Value,
) -> CreatorCheck {
    let is_creator = |scope_type: &str| {
        crate::scope_catalog::lookup(scope_type)
            .target_type
            .as_deref()
            == Some("creator")
    };
    if !key_cfg.scopes.iter().any(|s| is_creator(&s.scope_type)) {
        return CreatorCheck::Same;
    }
    let Some((universe_ids, owners)) =
        crate::owner_resolver::cached_build_inputs(cfg, key_cfg, cached)
    else {
        return CreatorCheck::NotCompared(format!(
            "the owners of its universes are not in {}",
            lock::FILE
        ));
    };
    let built = crate::scope_builder::build(key_cfg, &universe_ids, &owners);
    let stored = match stored_scopes(answer) {
        Ok(stored) => stored,
        Err(why) => return CreatorCheck::NotCompared(why),
    };

    let targets = |scopes: &[ScopeDef], scope_type: &str| -> BTreeSet<String> {
        scopes
            .iter()
            .filter(|s| s.scope_type == scope_type)
            .filter_map(|s| s.target_parts.first().cloned())
            .collect()
    };
    let scope_types: BTreeSet<&str> = built
        .scopes
        .iter()
        .map(|s| s.scope_type.as_str())
        .filter(|t| is_creator(t))
        .collect();

    let mut differences = Vec::new();
    for scope_type in scope_types {
        let asked = targets(&built.scopes, scope_type);
        let got = targets(&stored, scope_type);
        if asked == got {
            continue;
        }
        let missing: Vec<&str> = asked.difference(&got).map(String::as_str).collect();
        let extra: Vec<&str> = got.difference(&asked).map(String::as_str).collect();
        let mut line = scope_type.to_string();
        if !missing.is_empty() {
            line.push_str(&format!(" lacks {}", missing.join(", ")));
        }
        if !extra.is_empty() {
            if !missing.is_empty() {
                line.push(',');
            }
            line.push_str(&format!(" has {} unasked", extra.join(", ")));
        }
        differences.push(line);
    }
    if differences.is_empty() {
        CreatorCheck::Same
    } else {
        CreatorCheck::Drift(differences)
    }
}

/// The scopes in Roblox's answer for one key, in the request shape.
///
/// No capture of this route's answer shows where the scopes sit, so both
/// places the other routes use are read: under `cloudAuthInfo`, the create
/// and list routes' wrapper, or at the top. An entry is read in the request
/// shape (`scopeType`, `targetParts`), which the list route answers in, or in
/// introspect's (`name`, `groupIds`, `userIds`), which is where the drop was
/// seen. Anything else is an error, not a scope the key does not have.
fn stored_scopes(answer: &serde_json::Value) -> Result<Vec<ScopeDef>, String> {
    let Some(entries) = answer
        .get("cloudAuthInfo")
        .unwrap_or(answer)
        .get("cloudAuthUserConfiguredProperties")
        .and_then(|p| p.get("scopes"))
        .and_then(|s| s.as_array())
    else {
        return Err("Roblox's answer lists no scopes".to_string());
    };
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.get("scopeType").is_some() {
            let scope = serde_json::from_value::<ScopeDef>(entry.clone())
                .map_err(|e| format!("a scope in Roblox's answer cannot be read: {e}"))?;
            out.push(scope);
        } else {
            let document = serde_json::json!({ "scopes": [entry] });
            match crate::introspect::scopes_from_response(&document) {
                Some(Ok(scopes)) => out.extend(scopes),
                Some(Err(why)) => return Err(why),
                None => return Err("Roblox's answer lists no scopes".to_string()),
            }
        }
    }
    Ok(out)
}

/// What the files alone say about a key both of them have, or `None` when
/// they find nothing wrong and the answer is Roblox's to give.
///
/// A secret file that is there and cannot be read is its own verdict, with
/// the error, and the run goes on to the other keys: it used to stop `status`
/// at the first such file, and before that to call it missing.
fn local_verdict(
    cfg: &config::Config,
    key_cfg: Option<&config::KeyConfig>,
    name: &str,
    entry: &lock::LockEntry,
    days: Option<i64>,
) -> Option<(Status, String)> {
    let resolved = secret_store::stored_backend(cfg, key_cfg, name, Some(entry));
    // Printed with --stdout: held elsewhere on purpose, not missing.
    let held_elsewhere = resolved.backend == secret_store::Backend::External;
    let secret = secret_store::read(&resolved, Some(entry));

    if !entry.is_enabled {
        return Some((
            Status::Disabled,
            format!("key is disabled in Roblox - `rbx-apikey update {}`", name),
        ));
    }
    match secret {
        Err(e) => {
            return Some((
                Status::SecretUnreadable,
                format!("secret cannot be read: {e:#}"),
            ))
        }
        Ok(None) if entry.secret_unsaved => {
            return Some((
                Status::SecretMissing,
                format!(
                    "never stored: Roblox created the key and its secret could not be written - \
                     `rbx-apikey regenerate {}` stores a new one",
                    name
                ),
            ));
        }
        Ok(None) if !held_elsewhere => {
            let detail = match resolved.backend {
                secret_store::Backend::File => {
                    format!("file {} not found or empty", resolved.target)
                }
                secret_store::Backend::Lockfile => format!(
                    "secret missing in lockfile - `rbx-apikey regenerate {}`",
                    name
                ),
                // Excluded by `held_elsewhere` above; spelled out for the match.
                secret_store::Backend::External => resolved.target.clone(),
            };
            return Some((Status::SecretMissing, detail));
        }
        Ok(_) => {}
    }
    match days {
        Some(d) if d < 0 => Some((
            Status::Expired,
            format!(
                "EXPIRED {} ago - `rbx-apikey regenerate {}`",
                time_iso::span(d),
                name
            ),
        )),
        Some(d) if d < 7 => Some((
            Status::ExpiringSoon,
            format!("expires in {} - rotate soon", time_iso::span(d)),
        )),
        _ => None,
    }
}

/// [`local_verdict`] for another command's tests, with no expiry: the status
/// word and its detail.
#[cfg(test)]
pub(crate) fn local_verdict_for_tests(
    cfg: &config::Config,
    key_cfg: Option<&config::KeyConfig>,
    name: &str,
    entry: &lock::LockEntry,
) -> (&'static str, String) {
    let (status, detail) =
        local_verdict(cfg, key_cfg, name, entry, None).unwrap_or((Status::Healthy, String::new()));
    (status.as_str(), detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One unreadable secret file is a verdict on its key, with the error,
    /// and not a stop for the whole run nor a "missing" secret.
    #[test]
    fn an_unreadable_secret_is_its_own_verdict() {
        let dir = tempfile::tempdir().expect("a temp dir");
        // A directory where the file belongs: there, and unreadable as one.
        let secret_file = dir.path().join("deploy.env");
        std::fs::create_dir(&secret_file).expect("a directory");
        let config_path = dir.path().join(config::FILE);
        std::fs::write(
            &config_path,
            format!(
                "[keys.deploy]\nscopes = [\"universe:read\"]\nsecret_file = '{}'\n",
                secret_file.display()
            ),
        )
        .expect("a config");
        let cfg = config::load_from(&config_path).expect("it loads");
        let entry = lock::LockEntry {
            cloud_auth_id: "aaaaBBBBccccDDDD".into(),
            secret: None,
            secret_file: Some(secret_file.to_string_lossy().to_string()),
            secret_external: false,
            secret_unsaved: false,
            creator_id: 1234567890,
            is_enabled: true,
            created_at: "now".into(),
            expires_at: None,
        };

        let (status, detail) =
            local_verdict(&cfg, config::get(&cfg, "deploy"), "deploy", &entry, None)
                .expect("a verdict");

        assert_eq!(status.as_str(), "SECRET_UNREADABLE");
        assert!(detail.contains("deploy.env"), "{detail}");
    }

    /// An expiry passed an hour ago counted as 0 days, and `status` called the
    /// key EXPIRING_SOON, "expires in 0d".
    #[test]
    fn an_expiry_passed_within_the_day_is_expired() {
        let an_hour_ago = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let entry = lock::LockEntry {
            cloud_auth_id: "aaaaBBBBccccDDDD".into(),
            secret: Some("not-a-real-secret".into()),
            secret_file: None,
            secret_external: false,
            secret_unsaved: false,
            creator_id: 1234567890,
            is_enabled: true,
            created_at: "now".into(),
            expires_at: Some(an_hour_ago.clone()),
        };

        let (status, detail) = local_verdict(
            &config::Config::default(),
            None,
            "deploy",
            &entry,
            time_iso::days_until(&an_hour_ago),
        )
        .expect("a verdict");

        assert_eq!(status.as_str(), "EXPIRED");
        assert!(detail.starts_with("EXPIRED under 1d ago"), "{detail}");
    }

    const GROUP_UNIVERSE: u64 = 109876543210987;
    const USER_UNIVERSE: u64 = 109876543210988;
    const GROUP: u64 = 1234567890;
    const USER: u64 = 1234567891;

    fn load(text: &str) -> (tempfile::TempDir, config::Config) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join(config::FILE);
        std::fs::write(&path, text).expect("a config");
        let cfg = config::load_from(&path).expect("it loads");
        (dir, cfg)
    }

    /// One universe owned by a group, one by a user: with no `group_ids` or
    /// `user_ids`, the creator scope is built on both owners, which is the
    /// mix Roblox stores half of.
    fn two_owners() -> BTreeMap<String, lock::LockEnv> {
        let mut cached = BTreeMap::new();
        cached.insert(
            format!("universe:{GROUP_UNIVERSE}"),
            lock::LockEnv {
                universe_id: GROUP_UNIVERSE,
                owner_type: rbx_core::owner::OwnerType::Group,
                owner_id: GROUP,
            },
        );
        cached.insert(
            format!("universe:{USER_UNIVERSE}"),
            lock::LockEnv {
                universe_id: USER_UNIVERSE,
                owner_type: rbx_core::owner::OwnerType::User,
                owner_id: USER,
            },
        );
        cached
    }

    fn assets_config() -> (tempfile::TempDir, config::Config) {
        load(&format!(
            "[keys.assets]\nuniverse_ids = [{GROUP_UNIVERSE}, {USER_UNIVERSE}]\n\
             scopes = [\"asset:read,write\"]\n"
        ))
    }

    /// What was measured on 2026-11-30, in introspect's spelling: the user
    /// target is gone and only the group is left.
    fn group_only_answer() -> serde_json::Value {
        serde_json::json!({
            "cloudAuthInfo": {
                "id": "aaaaBBBBccccDDDD",
                "cloudAuthUserConfiguredProperties": {
                    "scopes": [
                        { "name": "asset", "operations": ["read", "write"], "groupIds": [GROUP.to_string()] }
                    ]
                }
            }
        })
    }

    #[test]
    fn a_creator_target_roblox_dropped_is_a_drift() {
        let (_dir, cfg) = assets_config();
        let key = config::get(&cfg, "assets").expect("the key");

        let check = creator_drift(&cfg, key, &two_owners(), &group_only_answer());

        assert_eq!(
            check,
            CreatorCheck::Drift(vec![format!("asset lacks U{USER}")])
        );
    }

    /// The request shape, which the list route answers in, compares the same
    /// way, and a match is a match whatever the order.
    #[test]
    fn the_same_targets_in_the_request_shape_match() {
        let (_dir, cfg) = assets_config();
        let key = config::get(&cfg, "assets").expect("the key");
        let answer = serde_json::json!({
            "cloudAuthUserConfiguredProperties": {
                "scopes": [
                    { "scopeType": "asset", "targetParts": [format!("U{USER}")], "operations": ["read", "write"] },
                    { "scopeType": "asset", "targetParts": [format!("G{GROUP}")], "operations": ["write", "read"] }
                ]
            }
        });

        assert_eq!(
            creator_drift(&cfg, key, &two_owners(), &answer),
            CreatorCheck::Same
        );
    }

    /// A target Roblox holds that the config does not ask for is a drift too:
    /// the key reaches further than the file says.
    #[test]
    fn an_unasked_creator_target_is_a_drift() {
        let (_dir, cfg) = load(&format!(
            "[keys.assets]\ngroup_ids = [{GROUP}]\nscopes = [\"asset:read\"]\n"
        ));
        let key = config::get(&cfg, "assets").expect("the key");
        let answer = serde_json::json!({
            "cloudAuthInfo": { "cloudAuthUserConfiguredProperties": { "scopes": [
                { "scopeType": "asset", "targetParts": [format!("G{GROUP}")], "operations": ["read"] },
                { "scopeType": "asset", "targetParts": [format!("U{USER}")], "operations": ["read"] }
            ] } }
        });

        assert_eq!(
            creator_drift(&cfg, key, &BTreeMap::new(), &answer),
            CreatorCheck::Drift(vec![format!("asset has U{USER} unasked")])
        );
    }

    /// No scopes in the answer, or no owner in the lockfile, is not a drift:
    /// nothing was compared, and the verdict says so beside HEALTHY.
    #[test]
    fn what_cannot_be_compared_is_not_a_drift() {
        let (_dir, cfg) = assets_config();
        let key = config::get(&cfg, "assets").expect("the key");

        let bare = serde_json::json!({ "cloudAuthInfo": { "id": "aaaaBBBBccccDDDD" } });
        assert!(matches!(
            creator_drift(&cfg, key, &two_owners(), &bare),
            CreatorCheck::NotCompared(_)
        ));
        assert!(matches!(
            creator_drift(&cfg, key, &BTreeMap::new(), &group_only_answer()),
            CreatorCheck::NotCompared(_)
        ));
    }

    /// A key with no creator scope has nothing to compare.
    #[test]
    fn a_key_without_creator_scopes_is_not_compared() {
        let (_dir, cfg) = load(&format!(
            "[keys.shop]\nuniverse_ids = [{GROUP_UNIVERSE}]\nscopes = [\"developer-product:read\"]\n"
        ));
        let key = config::get(&cfg, "shop").expect("the key");
        let bare = serde_json::json!({});

        assert_eq!(
            creator_drift(&cfg, key, &BTreeMap::new(), &bare),
            CreatorCheck::Same
        );
    }

    /// Against a fake Roblox: the key exists, so it used to be HEALTHY.
    #[tokio::test]
    async fn status_remote_reports_a_dropped_creator_target() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/cloud-authentication/v1/apiKey/aaaaBBBBccccDDDD"))
            .respond_with(ResponseTemplate::new(200).set_body_json(group_only_answer()))
            .mount(&server)
            .await;
        let client = crate::api::RbxApiKeyClient::new(Some("status-drift".to_string()))
            .with_base_url(server.uri());
        let (_dir, cfg) = assets_config();
        let key = config::get(&cfg, "assets").expect("the key");
        let entry = lock::LockEntry {
            cloud_auth_id: "aaaaBBBBccccDDDD".into(),
            secret: Some("not-a-real-secret".into()),
            secret_file: None,
            secret_external: false,
            secret_unsaved: false,
            creator_id: 1234567890,
            is_enabled: true,
            created_at: "now".into(),
            expires_at: None,
        };

        let (status, detail) =
            remote_verdict(&client, &cfg, key, &two_owners(), "assets", &entry, None).await;

        assert_eq!(status.as_str(), "CREATOR_DRIFT");
        assert!(!status.is_healthy());
        assert!(detail.contains(&format!("asset lacks U{USER}")), "{detail}");
        assert!(detail.contains("rbx-apikey update assets"), "{detail}");
    }
}
