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
    #[error("only flake.lock format version 7 is supported")]
    UnsupportedVersion,
    #[error("local path inputs are outside the supported snapshot model")]
    MutableInput,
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
        if value.get("version").and_then(Value::as_u64) != Some(7) {
            return Err(LockfileError::UnsupportedVersion);
        }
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
        let graph = Self { root, nodes };
        graph.normalized()?;
        Ok(graph)
    }

    pub fn validate_snapshot_inputs(&self) -> Result<(), LockfileError> {
        for node in self.nodes.values() {
            for key in ["original", "locked"] {
                if let Some(input) = node.get(key) {
                    let local_url = input.get("url").and_then(Value::as_str).is_some_and(|url| {
                        !["https://", "http://", "ssh://", "git://"]
                            .iter()
                            .any(|scheme| url.starts_with(scheme))
                    });
                    let local_path = input.get("type").and_then(Value::as_str) == Some("path");
                    let store_input =
                        input
                            .get("path")
                            .and_then(Value::as_str)
                            .is_some_and(|path| {
                                Path::new(path).parent() == Some(Path::new("/nix/store"))
                            })
                            && node
                                .get("locked")
                                .and_then(|locked| locked.get("narHash"))
                                .is_some();
                    if local_url || (local_path && !store_input) {
                        return Err(LockfileError::MutableInput);
                    }
                }
            }
        }
        Ok(())
    }

    pub fn has_selector(&self, selector: &str) -> bool {
        let mut node = self.root.as_str();
        for name in selector.split('/') {
            let Ok(target) = self.resolve_edge(node, name, 0) else {
                return false;
            };
            node = target;
        }
        true
    }

    fn resolve_edge<'a>(
        &'a self,
        node: &str,
        name: &str,
        depth: usize,
    ) -> Result<&'a str, LockfileError> {
        if depth >= 128 {
            return Err(LockfileError::InvalidGraph);
        }
        let edge = self
            .inputs(node)?
            .and_then(|inputs| inputs.get(name))
            .ok_or(LockfileError::InvalidGraph)?;
        if let Some(target) = edge.as_str() {
            return self
                .nodes
                .contains_key(target)
                .then_some(target)
                .ok_or(LockfileError::InvalidGraph);
        }
        let path = edge.as_array().ok_or(LockfileError::InvalidGraph)?;
        let mut target = self.root.as_str();
        for step in path {
            target = self.resolve_edge(
                target,
                step.as_str().ok_or(LockfileError::InvalidGraph)?,
                depth + 1,
            )?;
        }
        Ok(target)
    }

    fn inputs(&self, node: &str) -> Result<Option<&serde_json::Map<String, Value>>, LockfileError> {
        let value = self
            .nodes
            .get(node)
            .and_then(Value::as_object)
            .ok_or(LockfileError::InvalidGraph)?;
        value
            .get("inputs")
            .map(|inputs| inputs.as_object().ok_or(LockfileError::InvalidGraph))
            .transpose()
    }

    fn normalized(&self) -> Result<BTreeMap<String, Value>, LockfileError> {
        let mut labels = BTreeMap::new();
        let mut queue = BTreeSet::from([(0usize, String::new(), self.root.as_str())]);
        // Direct paths provide stable names even when Nix renumbers node IDs.
        while let Some((depth, path, node)) = queue.pop_first() {
            if labels.contains_key(node) {
                continue;
            }
            if let Some(inputs) = self.inputs(node)? {
                for (name, edge) in inputs {
                    if name.is_empty() || name.contains('/') {
                        return Err(LockfileError::InvalidGraph);
                    }
                    if let Some(target) = edge.as_str() {
                        let child = if path.is_empty() {
                            name.clone()
                        } else {
                            format!("{path}/{name}")
                        };
                        queue.insert((depth + 1, child, target));
                    }
                }
            }
            labels.insert(node, path);
        }

        labels
            .iter()
            .map(|(node, label)| {
                let mut data = self.nodes[*node].clone();
                if let Some(inputs) = self.inputs(node)? {
                    let normalized = inputs
                        .keys()
                        .map(|name| {
                            let target = self.resolve_edge(node, name, 0)?;
                            let target = labels.get(target).ok_or(LockfileError::InvalidGraph)?;
                            Ok((name.clone(), Value::String(target.clone())))
                        })
                        .collect::<Result<serde_json::Map<_, _>, LockfileError>>()?;
                    data["inputs"] = Value::Object(normalized);
                }
                Ok((label.clone(), data))
            })
            .collect()
    }

    pub fn diff(&self, other: &Self) -> Vec<NodeChange> {
        let before = self.normalized().expect("validated at parse");
        let after = other.normalized().expect("validated at parse");
        before
            .keys()
            .chain(after.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|label| {
                let old = before.get(label);
                let new = after.get(label);
                (old != new).then(|| NodeChange {
                    label: if label.is_empty() {
                        "root".into()
                    } else {
                        label.clone()
                    },
                    node_id: label.clone(),
                    old: old.cloned(),
                    new: new.cloned(),
                })
            })
            .collect()
    }
}

impl NodeChange {
    pub fn compact(&self) -> String {
        let (old, new) = (describe(&self.old), describe(&self.new));
        let label = safe_label(&self.label);
        if old == new {
            format!("{label}: input metadata changed")
        } else {
            format!("{label}: {old} -> {new}")
        }
    }

    pub fn summary(&self) -> String {
        let old = describe(&self.old);
        let new = describe(&self.new);
        let changed = ["locked", "original", "inputs"]
            .into_iter()
            .flat_map(|section| {
                let before = self
                    .old
                    .as_ref()
                    .and_then(|node| node.get(section))
                    .and_then(Value::as_object);
                let after = self
                    .new
                    .as_ref()
                    .and_then(|node| node.get(section))
                    .and_then(Value::as_object);
                before
                    .into_iter()
                    .chain(after)
                    .flat_map(|value| value.keys())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .filter(move |key| {
                        before.and_then(|value| value.get(*key))
                            != after.and_then(|value| value.get(*key))
                    })
                    .filter(move |key| !(section == "locked" && key.as_str() == "rev"))
                    .map(move |key| format!("{section}.{}", safe_label(key)))
            })
            .collect::<Vec<_>>();
        let suffix = if changed.is_empty() {
            String::new()
        } else {
            format!(" (changed {})", changed.join(", "))
        };
        format!("{}: {} -> {}{}", safe_label(&self.label), old, new, suffix)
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

fn safe_label(label: &str) -> &str {
    if label.len() <= 256
        && label.split('/').all(crate::cli::valid_host_name)
        && !label.contains("ghp_")
        && !label.contains("github_pat_")
    {
        label
    } else {
        "[withheld]"
    }
}
fn abbreviate(rev: &str) -> String {
    if rev
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"+/-=".contains(&b))
        && !rev.starts_with("gh")
    {
        rev.chars().take(8).collect()
    } else {
        "[withheld]".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(nodes: &str) -> LockGraph {
        LockGraph::parse(format!(r#"{{"version":7,"root":"root","nodes":{{{nodes}}}}}"#).as_bytes())
            .unwrap()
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
    #[test]
    fn node_renumbering_is_ignored_and_retargeted_follows_is_reported() {
        let before = graph(
            r#""root":{"inputs":{"a":"a","b":"b","alias":["a"]}},
            "a":{"locked":{"rev":"aaaaaaaa"}},"b":{"locked":{"rev":"bbbbbbbb"}}"#,
        );
        let renumbered = graph(
            r#""root":{"inputs":{"a":"n1","b":"n2","alias":["a"]}},
            "n1":{"locked":{"rev":"aaaaaaaa"}},"n2":{"locked":{"rev":"bbbbbbbb"}}"#,
        );
        let retargeted = graph(
            r#""root":{"inputs":{"a":"n1","b":"n2","alias":["b"]}},
            "n1":{"locked":{"rev":"aaaaaaaa"}},"n2":{"locked":{"rev":"bbbbbbbb"}}"#,
        );
        assert!(before.diff(&renumbered).is_empty());
        assert!(retargeted.has_selector("alias"));
        assert!(!retargeted.has_selector("missing"));
        let changes = before.diff(&retargeted);
        assert_eq!(changes.len(), 1);
        assert!(changes[0].summary().contains("inputs.alias"));
        assert!(matches!(
            LockGraph::parse(br#"{"version":6}"#),
            Err(LockfileError::UnsupportedVersion)
        ));
    }
}
