use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LockfileError {
    #[error("cannot read lock file {path}: {source}")]
    Read { path: String, source: io::Error },
    #[error("invalid flake.lock JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("flake.lock has no valid nodes graph or root node")]
    InvalidGraph,
}

#[derive(Debug, Clone)]
pub struct LockGraph {
    root: String,
    nodes: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeChange {
    pub node_id: String,
    pub label: String,
    pub old: Option<Value>,
    pub new: Option<Value>,
}

impl LockGraph {
    pub fn read(path: &Path) -> Result<Self, LockfileError> {
        let bytes = fs::read(path).map_err(|source| LockfileError::Read {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(&bytes)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, LockfileError> {
        let value: Value = serde_json::from_slice(bytes)?;
        let root = value
            .get("root")
            .and_then(Value::as_str)
            .ok_or(LockfileError::InvalidGraph)?
            .to_owned();
        let nodes: BTreeMap<String, Value> = value
            .get("nodes")
            .and_then(Value::as_object)
            .ok_or(LockfileError::InvalidGraph)?
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !nodes.contains_key(&root) {
            return Err(LockfileError::InvalidGraph);
        }
        Ok(Self { root, nodes })
    }

    pub fn diff(&self, other: &Self) -> Vec<NodeChange> {
        let labels = self.labels().into_iter().chain(other.labels()).fold(
            BTreeMap::<String, String>::new(),
            |mut acc, (id, label)| {
                acc.entry(id)
                    .and_modify(|existing| {
                        if label < *existing {
                            *existing = label.clone();
                        }
                    })
                    .or_insert(label);
                acc
            },
        );
        let ids: BTreeSet<_> = self
            .nodes
            .keys()
            .chain(other.nodes.keys())
            .cloned()
            .collect();
        ids.into_iter()
            .filter_map(|id| {
                let old = self.nodes.get(&id);
                let new = other.nodes.get(&id);
                (old != new).then(|| NodeChange {
                    label: labels
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| format!("node {id}")),
                    node_id: id,
                    old: old.cloned(),
                    new: new.cloned(),
                })
            })
            .collect()
    }

    fn labels(&self) -> BTreeMap<String, String> {
        let mut labels = BTreeMap::new();
        let mut pending = vec![(self.root.clone(), String::new())];
        while let Some((id, prefix)) = pending.pop() {
            if labels.contains_key(&id) {
                continue;
            }
            labels.insert(
                id.clone(),
                if prefix.is_empty() {
                    "root".into()
                } else {
                    prefix.clone()
                },
            );
            let Some(inputs) = self
                .nodes
                .get(&id)
                .and_then(|node| node.get("inputs"))
                .and_then(Value::as_object)
            else {
                continue;
            };
            for (name, target) in inputs {
                if let Some(target_id) = target.as_str() {
                    let path = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{prefix}/{name}")
                    };
                    pending.push((target_id.to_owned(), path));
                }
                // `follows` edges are arrays; retain the node ID as a label when
                // resolving the path would be ambiguous.
            }
        }
        labels
    }
}

impl NodeChange {
    pub fn summary(&self) -> String {
        let old = describe(&self.old);
        let new = describe(&self.new);
        let suffix = if old == new {
            " (metadata or graph changed)"
        } else {
            ""
        };
        format!("{}: {} -> {}{}", self.label, old, new, suffix)
    }
}

fn describe(node: &Option<Value>) -> String {
    let Some(node) = node else {
        return "(absent)".into();
    };
    let locked = node.get("locked");
    if let Some(rev) = locked.and_then(|v| v.get("rev")).and_then(Value::as_str) {
        return abbreviate(rev);
    }
    if let Some(hash) = locked
        .and_then(|v| v.get("narHash"))
        .and_then(Value::as_str)
    {
        return format!("narHash:{}", abbreviate(hash));
    }
    if locked.is_none() {
        "input graph".into()
    } else {
        "locked metadata".into()
    }
}

fn abbreviate(rev: &str) -> String {
    rev.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(nodes: &str) -> LockGraph {
        LockGraph::parse(format!(r#"{{"root":"root","nodes":{{{nodes}}}}}"#).as_bytes()).unwrap()
    }

    #[test]
    fn diff_includes_additions_removals_transitive_and_non_git_attributes() {
        let before = graph(
            r#""root":{"inputs":{"flake":"flake","gone":"gone"}},"flake":{"inputs":{"dep":"dep"}},"dep":{"locked":{"type":"path","path":"/old","narHash":"sha256-a"}},"gone":{"locked":{"type":"tarball","narHash":"sha256-x"}}"#,
        );
        let after = graph(
            r#""root":{"inputs":{"flake":"flake","new":"new"}},"flake":{"inputs":{"dep":"dep"}},"dep":{"locked":{"type":"path","path":"/new","narHash":"sha256-b"}},"new":{"locked":{"type":"git","rev":"1234567890abcdef"}}"#,
        );
        let changes = before.diff(&after);
        assert_eq!(changes.len(), 4);
        assert!(changes.iter().any(|c| c.label == "flake/dep"));
        assert!(changes.iter().any(|c| c.old.is_none()));
        assert!(changes.iter().any(|c| c.new.is_none()));
        assert!(
            changes
                .iter()
                .any(|c| c.old.is_some() && c.new.is_some() && c.label == "root")
        );
    }

    #[test]
    fn follows_edges_and_revisions_are_handled() {
        let before = graph(
            r#""root":{"inputs":{"upstream":"upstream","alias":["upstream"]}},"upstream":{"locked":{"rev":"abcdef012345"}}"#,
        );
        let after = graph(
            r#""root":{"inputs":{"upstream":"upstream","alias":["upstream"]}},"upstream":{"locked":{"rev":"123456789abc"}}"#,
        );
        let changes = before.diff(&after);
        assert_eq!(changes[0].summary(), "upstream: abcdef01 -> 12345678");
    }
}
