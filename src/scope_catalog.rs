//! Scope catalog. Lookups are advisory: unknown scopes emit warnings, not errors.
//!
//! Two sources. The bundled one is `src/data/catalog.json`, embedded at compile
//! time, and is all a command sees by default. `create`, `update`, `status`
//! and `doctor` replace its targets and operations with the key service's own
//! list (see [`crate::scope_refresh`]), because Roblox changes that list every
//! few days and a binary cannot keep up: the bundled copy is then the fallback,
//! and the source of the descriptions the service does not publish.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The key service's scope list: the only document that says what a creation
/// request may send for each scope. Public, no authentication.
pub const SERVICE_URL: &str = "https://apis.roblox.com/cloud-authentication/v1/scopes";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ScopeInfo {
    pub operations: Vec<String>,
    pub target_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Catalog {
    pub version: String,
    pub source_url: String,
    /// The key service's scope list, which decides every `target_type` here.
    ///
    /// Separate from `source_url` because the two documents answer different
    /// questions: the spec says which scopes exist and what they are for, the
    /// service says what a creation request may send for them. They disagreed
    /// about fourteen scopes, and only this one is authoritative.
    ///
    /// Optional so a catalog written before the reconciliation still loads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_url: Option<String>,
    pub scopes: BTreeMap<String, ScopeInfo>,
}

const EMBEDDED_CATALOG: &str = include_str!("data/catalog.json");

fn catalog() -> &'static Catalog {
    static C: OnceLock<Catalog> = OnceLock::new();
    C.get_or_init(|| {
        serde_json::from_str(EMBEDDED_CATALOG).expect("embedded src/data/catalog.json is invalid")
    })
}

/// One scope type as the key service describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceScope {
    pub operations: BTreeSet<String>,
    pub target_type: String,
}

/// Parse the key service's scope list.
///
/// Its rows are one per `(scopeType, operation)` pair, so they get folded into
/// one entry per scope type. `targetType` arrives as `""` for a scope that
/// takes no target, which this maps to `"none"`: the spelling the catalog
/// already uses and that `emit_for_scope` turns into `targetParts: ["*"]`.
///
/// Refuses a scope reported with two targets: `catalog regenerate` writes what
/// this returns, and a request can only send one.
pub fn parse_service_scopes(body: &str) -> Result<BTreeMap<String, ServiceScope>> {
    let (scopes, conflicts) = parse_rows(body)?;
    if let Some((scope_type, first, second)) = conflicts.into_iter().next() {
        bail!(
            "The key service reports two different targets for `{scope_type}`: \
             `{first}` and `{second}`. Refusing to guess which one a request should use."
        );
    }
    if scopes.is_empty() {
        bail!("The key service returned no scopes");
    }
    Ok(scopes)
}

/// As [`parse_service_scopes`], for a run that builds keys: a scope reported
/// with two targets is left out, so the bundled catalog answers for it, and its
/// name is returned. One inconsistent row does not throw away the rest.
pub fn parse_service_scopes_lenient(
    body: &str,
) -> Result<(BTreeMap<String, ServiceScope>, Vec<String>)> {
    let (mut scopes, conflicts) = parse_rows(body)?;
    let mut names: Vec<String> = conflicts.into_iter().map(|(name, _, _)| name).collect();
    names.dedup();
    for name in &names {
        scopes.remove(name);
    }
    if scopes.is_empty() {
        bail!("The key service returned no scopes");
    }
    Ok((scopes, names))
}

type Conflict = (String, String, String);

fn parse_rows(body: &str) -> Result<(BTreeMap<String, ServiceScope>, Vec<Conflict>)> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| anyhow::anyhow!("Failed to parse the scope list: {e}"))?;

    let rows = v
        .get("scopes")
        .and_then(|s| s.as_array())
        .ok_or_else(|| anyhow::anyhow!("No `scopes` array in the response"))?;

    let mut out: BTreeMap<String, ServiceScope> = BTreeMap::new();
    let mut conflicts = Vec::new();
    for row in rows {
        let Some(scope_type) = row.get("scopeType").and_then(|s| s.as_str()) else {
            continue;
        };
        let target = match row.get("targetType").and_then(|t| t.as_str()) {
            Some("") | None => "none",
            Some(other) => other,
        };
        let entry = out
            .entry(scope_type.to_string())
            .or_insert_with(|| ServiceScope {
                operations: BTreeSet::new(),
                target_type: target.to_string(),
            });
        if entry.target_type != target {
            conflicts.push((
                scope_type.to_string(),
                entry.target_type.clone(),
                target.to_string(),
            ));
        }
        if let Some(op) = row.get("operation").and_then(|o| o.as_str()) {
            entry.operations.insert(op.to_string());
        }
    }
    Ok((out, conflicts))
}

/// The service's list, once a command has loaded it. Set at most once per
/// process, before the first lookup.
static SERVICE: OnceLock<BTreeMap<String, ScopeInfo>> = OnceLock::new();

/// Answer every later lookup from the key service's list.
///
/// Targets and operations come from the service, and a scope it adds is
/// known from then on. Descriptions come from the bundled catalog, which is
/// the only place that has them. A bundled scope the service does not list is
/// kept as bundled, the way `catalog regenerate` keeps it: seven were in that
/// case on 2026-12-02 (`localization`, `group.payout` among them), and
/// dropping them would turn their bundled target into the universe guess.
pub fn use_service_scopes(service: &BTreeMap<String, ServiceScope>) {
    let _ = SERVICE.set(merge(service, &catalog().scopes));
}

fn merge(
    service: &BTreeMap<String, ServiceScope>,
    bundled: &BTreeMap<String, ScopeInfo>,
) -> BTreeMap<String, ScopeInfo> {
    let mut merged = bundled.clone();
    for (name, svc) in service {
        // A row without an operation names none: keep the bundled ones
        // rather than call every requested operation unknown.
        let operations = if svc.operations.is_empty() {
            bundled
                .get(name)
                .map(|b| b.operations.clone())
                .unwrap_or_default()
        } else {
            svc.operations.iter().cloned().collect()
        };
        let info = ScopeInfo {
            operations,
            target_type: svc.target_type.clone(),
            description: bundled.get(name).and_then(|b| b.description.clone()),
        };
        merged.insert(name.clone(), info);
    }
    merged
}

/// Whether lookups answer from the key service's list rather than the bundled one.
pub fn from_service() -> bool {
    SERVICE.get().is_some()
}

fn scopes() -> &'static BTreeMap<String, ScopeInfo> {
    SERVICE.get().unwrap_or(&catalog().scopes)
}

pub fn version() -> &'static str {
    &catalog().version
}

pub fn source_url() -> &'static str {
    &catalog().source_url
}

/// The key service's scope list, if this catalog was reconciled against it.
pub fn authority_url() -> Option<&'static str> {
    catalog().authority_url.as_deref()
}

#[derive(Debug, Clone)]
pub struct Lookup {
    pub known: bool,
    pub target_type: Option<String>,
    pub known_operations: Option<Vec<String>>,
}

pub fn lookup(scope_type: &str) -> Lookup {
    match scopes().get(scope_type) {
        Some(info) => Lookup {
            known: true,
            target_type: Some(info.target_type.clone()),
            known_operations: Some(info.operations.clone()),
        },
        None => Lookup {
            known: false,
            target_type: None,
            known_operations: None,
        },
    }
}

/// Operations the user asked for that the catalog doesn't list for this scope.
/// Returns an empty Vec for unknown scopes (callers should check `lookup().known`).
pub fn unknown_operations(scope_type: &str, requested: &[String]) -> Vec<String> {
    let info = match scopes().get(scope_type) {
        Some(i) => i,
        None => return Vec::new(),
    };
    let known: std::collections::HashSet<&str> =
        info.operations.iter().map(|s| s.as_str()).collect();
    requested
        .iter()
        .filter(|op| !known.contains(op.as_str()))
        .cloned()
        .collect()
}

pub fn all_scopes() -> Vec<String> {
    let mut v: Vec<String> = scopes().keys().cloned().collect();
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The service decides targets and operations and adds its new scopes;
    /// the bundled catalog keeps the descriptions and the scopes the service
    /// does not list.
    #[test]
    fn the_service_list_wins_and_keeps_bundled_descriptions() {
        let service = parse_service_scopes(
            r#"{"scopes": [
                {"scopeType": "universe", "operation": "read", "targetType": "universe"},
                {"scopeType": "brand-new", "operation": "read", "targetType": ""}
            ]}"#,
        )
        .unwrap();
        let bundled = BTreeMap::from([
            (
                "universe".to_string(),
                ScopeInfo {
                    operations: vec!["read".into(), "write".into()],
                    target_type: "creator".into(),
                    description: Some("Experiences".into()),
                },
            ),
            (
                "dropped".to_string(),
                ScopeInfo {
                    operations: vec!["read".into()],
                    target_type: "none".into(),
                    description: None,
                },
            ),
        ]);

        let merged = merge(&service, &bundled);

        assert_eq!(merged["universe"].target_type, "universe");
        assert_eq!(merged["universe"].operations, vec!["read".to_string()]);
        assert_eq!(
            merged["universe"].description.as_deref(),
            Some("Experiences")
        );
        assert_eq!(merged["brand-new"].target_type, "none");
        assert!(merged["brand-new"].description.is_none());
        assert_eq!(merged["dropped"].target_type, "none");
    }

    #[test]
    fn embedded_catalog_loads() {
        assert!(!version().is_empty());
        assert!(!all_scopes().is_empty());
    }

    #[test]
    fn known_scope_lookup() {
        let l = lookup("universe");
        assert!(l.known);
        assert_eq!(l.target_type.as_deref(), Some("universe"));
        assert!(l.known_operations.unwrap().contains(&"read".to_string()));
    }

    #[test]
    fn unknown_scope_lookup() {
        let l = lookup("definitely-not-a-real-scope");
        assert!(!l.known);
        assert!(l.target_type.is_none());
    }

    #[test]
    fn unknown_ops_for_known_scope() {
        let unk = unknown_operations("universe", &["read".into(), "destroy".into()]);
        assert_eq!(unk, vec!["destroy".to_string()]);
    }

    #[test]
    fn unknown_ops_for_unknown_scope_is_empty() {
        let unk = unknown_operations("not-real", &["x".into()]);
        assert!(unk.is_empty());
    }

    /// Guards the shipped catalog, not the reconciliation logic.
    ///
    /// `group` targeted `creator` here once, and `apikey create` sent a target
    /// part for a scope that takes none, which the service answered with a 500
    /// naming nothing. A `regenerate` run against the endpoint spec alone
    /// would put it back, so the assertion lives on the embedded file.
    #[test]
    fn group_scopes_take_no_target() {
        for scope in ["group", "group-forum"] {
            assert_eq!(
                lookup(scope).target_type.as_deref(),
                Some("none"),
                "{scope} must take no target part"
            );
        }
    }

    /// The counterweight. `asset` really is creator-targeted, so a change that
    /// made every scope targetless would pass the test above and break every
    /// asset key on the account.
    #[test]
    fn asset_is_still_creator_targeted() {
        assert_eq!(lookup("asset").target_type.as_deref(), Some("creator"));
    }
}
