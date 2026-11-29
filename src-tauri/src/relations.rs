//! Ported from src/main/relations.ts
//!
//! Work out who provides what, who needs whom, and whether a hard dependency is
//! missing or merely disabled. Platform ids (`minecraft`, `fabricloader`,
//! `paper`, …) are always treated as present.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// Ids supplied by the platform itself. Without these every mod would report a
/// missing `minecraft` dependency.
const PLATFORM_IDS: &[&str] = &[
    "minecraft",
    "java",
    "forge",
    "neoforge",
    "fml",
    "fabricloader",
    "fabric",
    "quilt_loader",
    "bukkit",
    "craftbukkit",
    "spigot",
    "paper",
    "purpur",
    "folia",
    "velocity",
    "bungeecord",
    "waterfall",
    "mcdreforged",
    // MCDR plugin dependencies occasionally name the Python runtime.
    "python",
    "python3",
    "sponge",
    "server",
];

#[derive(Clone, Debug)]
pub struct RelationEdge {
    /// The id as written by the dependent (not lower-cased).
    pub id: String,
    pub hard: bool,
    /// Version requirement declared by the dependent, if any.
    pub range: String,
    /// `ok` | `disabled` | `missing` | `platform`.
    pub state: String,
    /// Path of the extension that provides it, for navigation in the UI.
    pub provider: Option<String>,
    pub provider_name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DependentRef {
    pub path: String,
    pub name: String,
    pub soft: bool,
}

#[derive(Clone, Debug)]
pub struct RelationIssue {
    pub kind: String,
    pub id: String,
    pub needed_by: Vec<String>,
    pub provider: Option<String>,
}

/// The subset of an extension that relation building needs.
///
/// The full `PluginInfo` shape lives in `plugins.rs` (it has to serialize to a
/// different schema than `model::PluginInfo`); this keeps `relations.rs`
/// focused and callable from tests without constructing a whole server layout.
#[derive(Clone, Debug, Default)]
pub struct ExtItem {
    pub id: String,
    pub name: String,
    pub path: String,
    pub enabled: bool,
    pub loader_mismatch: bool,
    pub depends: Vec<String>,
    pub soft_depends: Vec<String>,
    pub provides: Vec<String>,
    pub ranges: HashMap<String, String>,
    pub requires: Vec<RelationEdge>,
    pub used_by: Vec<DependentRef>,
}

/// Normalise an id: descriptors are hand-written and vary in case/spacing.
pub fn norm_id(id: &str) -> String {
    id.trim().to_lowercase()
}

pub fn is_platform_id(normalized: &str) -> bool {
    PLATFORM_IDS.contains(&normalized)
}

fn add_issue(
    issues: &mut Vec<RelationIssue>,
    issue_index: &mut HashMap<String, usize>,
    kind: &str,
    id: &str,
    needed_by: &str,
    provider: Option<&str>,
) {
    let key = format!("{}:{}", kind, norm_id(id));
    if let Some(&index) = issue_index.get(&key) {
        let issue = &mut issues[index];
        if !issue.needed_by.iter().any(|who| who == needed_by) {
            issue.needed_by.push(needed_by.to_string());
        }
        return;
    }
    issue_index.insert(key, issues.len());
    issues.push(RelationIssue {
        kind: kind.to_string(),
        id: id.to_string(),
        needed_by: vec![needed_by.to_string()],
        provider: provider.map(str::to_string),
    });
}

#[allow(clippy::too_many_arguments)]
fn add_edges(
    raw_ids: &[String],
    hard: bool,
    ranges: &HashMap<String, String>,
    item_path: &str,
    offers: &HashMap<String, Vec<usize>>,
    items: &[ExtItem],
    edges: &mut Vec<RelationEdge>,
    seen: &mut HashSet<String>,
    issues: &mut Vec<RelationIssue>,
    issue_index: &mut HashMap<String, usize>,
) {
    for raw_id in raw_ids {
        let id = raw_id.trim().to_string();
        if id.is_empty() {
            continue;
        }
        let key = norm_id(&id);
        if !seen.insert(key.clone()) {
            continue;
        }

        let range = ranges.get(&id).cloned().unwrap_or_default();

        if is_platform_id(&key) {
            edges.push(RelationEdge {
                id,
                hard,
                range,
                state: "platform".into(),
                provider: None,
                provider_name: None,
            });
            continue;
        }

        let candidates = offers.get(&key);
        let pick = candidates.and_then(|candidates| {
            candidates
                .iter()
                .copied()
                .find(|&index| items[index].enabled)
                .or_else(|| candidates.first().copied())
        });

        match pick {
            None => {
                edges.push(RelationEdge {
                    id: id.clone(),
                    hard,
                    range,
                    state: "missing".into(),
                    provider: None,
                    provider_name: None,
                });
                // A missing soft dependency is not a problem: it still runs.
                if hard {
                    add_issue(issues, issue_index, "missing", &id, item_path, None);
                }
            }
            Some(index) => {
                let provider = &items[index];
                edges.push(RelationEdge {
                    id,
                    hard,
                    range,
                    state: if provider.enabled { "ok" } else { "disabled" }.into(),
                    provider: Some(provider.path.clone()),
                    provider_name: Some(provider.name.clone()),
                });
                if !provider.enabled && hard {
                    add_issue(
                        issues,
                        issue_index,
                        "disabled",
                        &edges.last().expect("just pushed").id,
                        item_path,
                        Some(&provider.path),
                    );
                }
            }
        }
    }
}

/// Fill `requires` / `used_by` on every item and return the overall issues.
pub fn build_relations(items: &mut [ExtItem]) -> Vec<RelationIssue> {
    // What each id is offered by. A disabled duplicate must not shadow an
    // enabled provider, so `add_edges` prefers an enabled candidate.
    let mut offers: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        // Loader-mismatched jars are never loaded, so they cannot provide
        // anything either.
        if item.loader_mismatch {
            continue;
        }
        let mut ids: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        if !item.id.is_empty() {
            let id = norm_id(&item.id);
            if seen.insert(id.clone()) {
                ids.push(id);
            }
        }
        for provided in &item.provides {
            let id = norm_id(provided);
            if seen.insert(id.clone()) {
                ids.push(id);
            }
        }
        for id in ids {
            offers.entry(id).or_default().push(index);
        }
    }

    let mut issues: Vec<RelationIssue> = Vec::new();
    let mut issue_index: HashMap<String, usize> = HashMap::new();

    for index in 0..items.len() {
        if items[index].loader_mismatch {
            items[index].requires.clear();
            items[index].used_by.clear();
            continue;
        }

        let depends = items[index].depends.clone();
        let soft_depends = items[index].soft_depends.clone();
        let ranges = items[index].ranges.clone();
        let item_path = items[index].path.clone();

        let mut edges = Vec::new();
        let mut seen = HashSet::new();

        add_edges(
            &depends,
            true,
            &ranges,
            &item_path,
            &offers,
            items,
            &mut edges,
            &mut seen,
            &mut issues,
            &mut issue_index,
        );
        add_edges(
            &soft_depends,
            false,
            &ranges,
            &item_path,
            &offers,
            items,
            &mut edges,
            &mut seen,
            &mut issues,
            &mut issue_index,
        );

        // Replacing the whole list also clears stale data from a previous run.
        items[index].requires = edges;
    }

    // Reverse index: who depends on this path.
    let mut used_by: HashMap<String, Vec<DependentRef>> = HashMap::new();
    for item in items.iter() {
        if item.loader_mismatch {
            continue;
        }
        for edge in &item.requires {
            let Some(provider) = &edge.provider else {
                continue;
            };
            if edge.id == item.id {
                continue;
            }
            used_by
                .entry(provider.clone())
                .or_default()
                .push(DependentRef {
                    path: item.path.clone(),
                    name: item.name.clone(),
                    soft: !edge.hard,
                });
        }
    }
    for item in items.iter_mut() {
        item.used_by = used_by.get(&item.path).cloned().unwrap_or_default();
    }

    // Missing dependencies first: they are the common reason a server will not
    // start. Disabled ones are usually still runnable.
    issues.sort_by(|a, b| {
        if a.kind == b.kind {
            a.id.to_lowercase().cmp(&b.id.to_lowercase())
        } else if a.kind == "missing" {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    });
    issues
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, name: &str, path: &str) -> ExtItem {
        ExtItem {
            id: id.into(),
            name: name.into(),
            path: path.into(),
            enabled: true,
            ..ExtItem::default()
        }
    }

    fn edge<'a>(item: &'a ExtItem, id: &str) -> &'a RelationEdge {
        item.requires
            .iter()
            .find(|edge| edge.id == id)
            .unwrap_or_else(|| panic!("edge {id} not found"))
    }

    #[test]
    fn platform_missing_disabled_and_provides() {
        let mut items = vec![
            item("fabric-api", "Fabric API", "mods/fabric-api.jar"),
            item("fabric-api-base", "Fabric API Base", "mods/fabric-api.jar"),
            ExtItem {
                provides: vec!["cloth-config2".into()],
                ..item("cloth-config", "Cloth Config", "mods/cloth.jar")
            },
            ExtItem {
                enabled: false,
                ..item("sodium", "Sodium", "mods/sodium.jar")
            },
            ExtItem {
                depends: vec![
                    "minecraft".into(),
                    "fabricloader".into(),
                    "fabric-api-base".into(),
                    "sodium".into(),
                ],
                soft_depends: vec!["modmenu".into(), "cloth-config2".into()],
                ranges: HashMap::from([("fabric-api-base".into(), ">=1.0".into())]),
                ..item("examplemod", "Example", "mods/example.jar")
            },
        ];

        let issues = build_relations(&mut items);
        let example = &items[4];

        assert_eq!(edge(example, "minecraft").state, "platform");
        assert_eq!(edge(example, "fabricloader").state, "platform");
        assert_eq!(edge(example, "fabric-api-base").state, "ok");
        assert_eq!(edge(example, "sodium").state, "disabled");
        assert_eq!(
            edge(example, "sodium").provider.as_deref(),
            Some("mods/sodium.jar")
        );
        assert_eq!(edge(example, "cloth-config2").state, "ok");
        assert_eq!(edge(example, "modmenu").state, "missing");
        assert!(!edge(example, "modmenu").hard);
        assert_eq!(edge(example, "fabric-api-base").range, ">=1.0");

        let cloth = &items[2];
        assert_eq!(cloth.used_by.len(), 1);
        assert_eq!(cloth.used_by[0].name, "Example");
        assert!(cloth.used_by[0].soft);

        assert_eq!(issues.len(), 1, "only the disabled hard dep is an issue");
        assert_eq!(issues[0].kind, "disabled");
        assert_eq!(issues[0].id, "sodium");
        assert_eq!(
            issues[0].provider.as_deref(),
            Some("mods/sodium.jar")
        );
    }

    #[test]
    fn truly_missing_and_id_normalisation() {
        let mut items = vec![ExtItem {
            depends: vec!["nowhere".into()],
            ..item("a", "A", "mods/a.jar")
        }];
        let issues = build_relations(&mut items);
        assert_eq!(items[0].requires[0].state, "missing");
        assert_eq!(issues.len(), 1);
        assert_eq!(norm_id("  Fabric-API "), "fabric-api");
    }

    #[test]
    fn loader_mismatch_ignores_dependencies_and_provides() {
        let mut items = vec![
            ExtItem {
                loader_mismatch: true,
                depends: vec!["fabric-api".into(), "creativecore".into()],
                provides: vec!["some-lib".into()],
                ..item("fabric-only", "Fabric Only", "mods/fabric-only.jar")
            },
            ExtItem {
                depends: vec!["some-lib".into()],
                ..item("consumer", "Consumer", "mods/consumer.jar")
            },
        ];

        build_relations(&mut items);
        assert!(items[0].requires.is_empty());
        assert_eq!(items[1].requires[0].state, "missing");
        assert!(items[0].used_by.is_empty());
    }

    #[test]
    fn disabled_duplicate_does_not_shadow_enabled_provider() {
        let mut items = vec![
            ExtItem {
                enabled: false,
                ..item("lib", "Old Lib", "mods/lib-old.jar")
            },
            item("lib", "New Lib", "mods/lib-new.jar"),
            ExtItem {
                depends: vec!["lib".into()],
                ..item("consumer", "Consumer", "mods/consumer.jar")
            },
        ];
        build_relations(&mut items);
        let consumer = &items[2];
        assert_eq!(edge(consumer, "lib").state, "ok");
        assert_eq!(
            edge(consumer, "lib").provider.as_deref(),
            Some("mods/lib-new.jar")
        );
    }
}
