use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Directory,
    File,
    Link,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NodeFlags {
    pub sparse: bool,
    pub cloud_placeholder: bool,
    pub wsl_virtual_disk: bool,
    pub dev_cache: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    id: NodeId,
    parent: Option<NodeId>,
    name: OsString,
    kind: NodeKind,
    flags: NodeFlags,
    logical_size: u64,
    physical_size: u64,
    file_count: u64,
    children: Vec<NodeId>,
}

impl Node {
    pub fn id(&self) -> NodeId {
        self.id
    }

    pub fn parent(&self) -> Option<NodeId> {
        self.parent
    }

    pub fn name(&self) -> &OsStr {
        &self.name
    }

    pub fn kind(&self) -> NodeKind {
        self.kind
    }

    pub fn flags(&self) -> NodeFlags {
        self.flags
    }

    pub fn logical_size(&self) -> u64 {
        self.logical_size
    }

    pub fn physical_size(&self) -> u64 {
        self.physical_size
    }

    pub fn file_count(&self) -> u64 {
        self.file_count
    }

    pub fn children(&self) -> &[NodeId] {
        &self.children
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionStats {
    pub extension: String,
    pub file_count: u64,
    pub logical_size: u64,
    pub physical_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScanError {
    #[error("size or file-count aggregation overflowed")]
    AggregateOverflow,
    #[error("cannot scan root {path}: {message}")]
    Root { path: PathBuf, message: String },
    #[error("scan was cancelled")]
    Cancelled,
    #[error("scan progress receiver was disconnected")]
    EventReceiverDisconnected,
}

#[derive(Debug, Clone)]
pub struct ArenaTree {
    root: NodeId,
    root_path: PathBuf,
    nodes: Vec<Node>,
    error_count: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct EntryRecord {
    pub path: PathBuf,
    pub parent_path: Option<PathBuf>,
    pub kind: NodeKind,
    pub flags: NodeFlags,
    pub logical_size: u64,
    pub physical_size: u64,
}

impl ArenaTree {
    pub(crate) fn from_records_cancellable(
        mut records: Vec<EntryRecord>,
        error_count: u64,
        cancellation: Option<&AtomicBool>,
    ) -> Result<Self, ScanError> {
        if records.is_empty() {
            return Err(ScanError::AggregateOverflow);
        }
        records.sort_by(|a, b| {
            path_depth(&a.path)
                .cmp(&path_depth(&b.path))
                .then_with(|| a.path.cmp(&b.path))
        });
        let mut nodes = Vec::with_capacity(records.len());
        let mut path_ids = BTreeMap::<PathBuf, NodeId>::new();
        for record in records {
            let id = NodeId(nodes.len());
            let parent = record
                .parent_path
                .as_ref()
                .and_then(|path| path_ids.get(path).copied());
            let name = record
                .path
                .file_name()
                .map(OsStr::to_os_string)
                .unwrap_or_else(|| record.path.as_os_str().to_os_string());
            let file_count = u64::from(record.kind == NodeKind::File);
            nodes.push(Node {
                id,
                parent,
                name,
                kind: record.kind,
                flags: record.flags,
                logical_size: record.logical_size,
                physical_size: record.physical_size,
                file_count,
                children: Vec::new(),
            });
            path_ids.insert(record.path, id);
            if let Some(parent_id) = parent {
                nodes[parent_id.0].children.push(id);
            }
        }
        let root = nodes
            .iter()
            .find(|node| node.parent.is_none())
            .map(Node::id)
            .ok_or(ScanError::AggregateOverflow)?;
        let root_path = path_ids
            .iter()
            .find_map(|(path, id)| (*id == root).then(|| path.clone()))
            .ok_or(ScanError::AggregateOverflow)?;
        for index in (0..nodes.len()).rev() {
            if cancellation.is_some_and(|token| token.load(Ordering::Relaxed)) {
                return Err(ScanError::Cancelled);
            }
            let child_ids = nodes[index].children.clone();
            for child_id in child_ids {
                let child = &nodes[child_id.0];
                let logical_size = nodes[index]
                    .logical_size
                    .checked_add(child.logical_size)
                    .ok_or(ScanError::AggregateOverflow)?;
                let physical_size = nodes[index]
                    .physical_size
                    .checked_add(child.physical_size)
                    .ok_or(ScanError::AggregateOverflow)?;
                let file_count = nodes[index]
                    .file_count
                    .checked_add(child.file_count)
                    .ok_or(ScanError::AggregateOverflow)?;
                nodes[index].logical_size = logical_size;
                nodes[index].physical_size = physical_size;
                nodes[index].file_count = file_count;
            }
        }
        Ok(Self {
            root,
            root_path,
            nodes,
            error_count,
        })
    }

    pub fn root(&self) -> NodeId {
        self.root
    }

    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.0)
    }

    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }

    pub fn error_count(&self) -> u64 {
        self.error_count
    }

    pub fn path(&self, id: NodeId) -> Option<PathBuf> {
        let mut components = Vec::new();
        let mut current = self.node(id)?;
        while let Some(parent_id) = current.parent {
            components.push(current.name.clone());
            current = self.node(parent_id)?;
        }
        components.reverse();
        let mut path = self.root_path.clone();
        for component in components {
            path.push(component);
        }
        Some(path)
    }

    pub fn extension_stats(&self) -> Result<Vec<ExtensionStats>, ScanError> {
        let mut stats = BTreeMap::<String, ExtensionStats>::new();
        for node in self.nodes.iter().filter(|n| n.kind == NodeKind::File) {
            let extension = Path::new(&node.name)
                .extension()
                .map(|value| value.to_string_lossy().to_lowercase())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "(no extension)".to_owned());
            let entry = stats.entry(extension.clone()).or_insert(ExtensionStats {
                extension,
                file_count: 0,
                logical_size: 0,
                physical_size: 0,
            });
            entry.file_count = entry
                .file_count
                .checked_add(1)
                .ok_or(ScanError::AggregateOverflow)?;
            entry.logical_size = entry
                .logical_size
                .checked_add(node.logical_size)
                .ok_or(ScanError::AggregateOverflow)?;
            entry.physical_size = entry
                .physical_size
                .checked_add(node.physical_size)
                .ok_or(ScanError::AggregateOverflow)?;
        }
        Ok(stats.into_values().collect())
    }
}

fn path_depth(path: &Path) -> usize {
    path.components().count()
}

pub(crate) fn flags_for_name(name: &OsStr, kind: NodeKind) -> NodeFlags {
    let normalized = name.to_string_lossy().to_lowercase();
    NodeFlags {
        wsl_virtual_disk: kind == NodeKind::File && normalized.ends_with(".vhdx"),
        dev_cache: kind == NodeKind::Directory
            && matches!(
                normalized.as_str(),
                "target" | "node_modules" | ".venv" | ".next" | "dist"
            ),
        ..NodeFlags::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        path: &str,
        parent: Option<&str>,
        kind: NodeKind,
        size: u64,
        physical: u64,
    ) -> EntryRecord {
        EntryRecord {
            path: PathBuf::from(path),
            parent_path: parent.map(PathBuf::from),
            kind,
            flags: flags_for_name(
                Path::new(path)
                    .file_name()
                    .unwrap_or_else(|| OsStr::new(path)),
                kind,
            ),
            logical_size: size,
            physical_size: physical,
        }
    }

    #[test]
    fn aggregates_parent_child_totals_and_paths() {
        let tree = ArenaTree::from_records_cancellable(
            vec![
                record("/scan", None, NodeKind::Directory, 0, 0),
                record("/scan/sub", Some("/scan"), NodeKind::Directory, 0, 0),
                record("/scan/sub/a.txt", Some("/scan/sub"), NodeKind::File, 12, 8),
            ],
            0,
            None,
        )
        .unwrap();
        let root = tree.node(tree.root()).unwrap();
        assert_eq!(
            (root.logical_size(), root.physical_size(), root.file_count()),
            (12, 8, 1)
        );
        let sub = root.children()[0];
        assert_eq!(tree.node(sub).unwrap().parent(), Some(root.id()));
        assert_eq!(
            tree.path(NodeId(2)).unwrap(),
            PathBuf::from("/scan/sub/a.txt")
        );
    }

    #[test]
    fn extension_stats_include_extensionless_files_case_insensitively() {
        let tree = ArenaTree::from_records_cancellable(
            vec![
                record("/scan", None, NodeKind::Directory, 0, 0),
                record("/scan/a.TXT", Some("/scan"), NodeKind::File, 3, 2),
                record("/scan/README", Some("/scan"), NodeKind::File, 4, 4),
            ],
            0,
            None,
        )
        .unwrap();
        let stats = tree.extension_stats().unwrap();
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].extension, "(no extension)");
        assert_eq!(stats[1].extension, "txt");
        assert_eq!(stats[1].logical_size, 3);
    }

    #[test]
    fn identifies_name_based_flags() {
        let cache = flags_for_name(OsStr::new("NODE_MODULES"), NodeKind::Directory);
        let disk = flags_for_name(OsStr::new("IMAGE.VHDX"), NodeKind::File);
        assert!(cache.dev_cache);
        assert!(disk.wsl_virtual_disk);
    }

    #[test]
    fn aggregation_overflow_is_reported() {
        let result = ArenaTree::from_records_cancellable(
            vec![
                record("/scan", None, NodeKind::Directory, 0, 0),
                record("/scan/a", Some("/scan"), NodeKind::File, u64::MAX, 1),
                record("/scan/b", Some("/scan"), NodeKind::File, 1, 1),
            ],
            0,
            None,
        );
        assert_eq!(result.unwrap_err(), ScanError::AggregateOverflow);
    }
}
