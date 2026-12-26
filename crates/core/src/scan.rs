use crate::model::{flags_for_name, ArenaTree, EntryRecord, NodeKind, ScanError};
use jwalk::WalkDir;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

const PROGRESS_INTERVAL: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanEvent {
    Progress {
        entries_scanned: u64,
        error_count: u64,
    },
    Finished {
        error_count: u64,
    },
    Cancelled,
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanTimings {
    pub traversal: Duration,
    pub tree_build: Duration,
}

trait ScanSource {
    type Entries: Iterator<Item = jwalk::Result<jwalk::DirEntry<((), ())>>>;

    fn entries(&self, root: &Path) -> Self::Entries;
}

struct JwalkSource;

impl ScanSource for JwalkSource {
    type Entries = jwalk::DirEntryIter<((), ())>;

    fn entries(&self, root: &Path) -> Self::Entries {
        WalkDir::new(root)
            .follow_links(false)
            .skip_hidden(false)
            .process_read_dir(|_, _, _, entries| {
                for entry in entries.iter_mut().flatten() {
                    if entry.file_type.is_symlink() || entry_is_reparse_point(&entry.path()) {
                        entry.read_children_path = None;
                    }
                }
            })
            .into_iter()
    }
}

pub fn scan_path(
    root: impl AsRef<Path>,
    cancellation: &AtomicBool,
    events: &SyncSender<ScanEvent>,
) -> Result<ArenaTree, ScanError> {
    scan_path_with_timings(root, cancellation, events).map(|(tree, _)| tree)
}

pub fn scan_path_with_timings(
    root: impl AsRef<Path>,
    cancellation: &AtomicBool,
    events: &SyncSender<ScanEvent>,
) -> Result<(ArenaTree, ScanTimings), ScanError> {
    let traversal_started = Instant::now();
    let root = match absolute_path(root.as_ref()) {
        Ok(root) => root,
        Err(error) => {
            let scan_error = ScanError::Root {
                path: root.as_ref().to_path_buf(),
                message: error.to_string(),
            };
            send_terminal(
                events,
                ScanEvent::Failed {
                    message: scan_error.to_string(),
                },
            )?;
            return Err(scan_error);
        }
    };
    let root_metadata = match fs::symlink_metadata(&root) {
        Ok(metadata) => metadata,
        Err(error) => {
            let scan_error = ScanError::Root {
                path: root.clone(),
                message: error.to_string(),
            };
            send_terminal(
                events,
                ScanEvent::Failed {
                    message: scan_error.to_string(),
                },
            )?;
            return Err(scan_error);
        }
    };

    let mut records = Vec::new();
    let mut error_count = 0u64;
    let mut entries_scanned = 1u64;
    let root_kind = node_kind(&root_metadata);
    let (root_record, root_probe_failed) = record_for(&root, None, root_kind, &root_metadata);
    records.push(root_record);
    if root_probe_failed {
        increment_or_fail(&mut error_count, events)?;
    }
    if root_kind != NodeKind::Directory {
        if cancellation.load(Ordering::Relaxed) {
            send_terminal(events, ScanEvent::Cancelled)?;
            return Err(ScanError::Cancelled);
        }
        send_progress(events, entries_scanned, error_count)?;
        return finish(
            records,
            error_count,
            cancellation,
            events,
            traversal_started.elapsed(),
        );
    }

    for entry_result in JwalkSource.entries(&root) {
        if cancellation.load(Ordering::Relaxed) {
            send_terminal(events, ScanEvent::Cancelled)?;
            return Err(ScanError::Cancelled);
        }
        match entry_result {
            Err(error) if error.depth() == 0 => {
                let scan_error = ScanError::Root {
                    path: error.path().unwrap_or(&root).to_path_buf(),
                    message: error.to_string(),
                };
                send_terminal(
                    events,
                    ScanEvent::Failed {
                        message: scan_error.to_string(),
                    },
                )?;
                return Err(scan_error);
            }
            Err(_) => {
                increment_or_fail(&mut error_count, events)?;
            }
            Ok(entry) => {
                if entry.depth() == 0 {
                    if let Some(error) = entry.read_children_error {
                        let scan_error = ScanError::Root {
                            path: root.clone(),
                            message: error.to_string(),
                        };
                        send_terminal(
                            events,
                            ScanEvent::Failed {
                                message: scan_error.to_string(),
                            },
                        )?;
                        return Err(scan_error);
                    }
                    continue;
                }
                if entry.read_children_error.is_some() {
                    increment_or_fail(&mut error_count, events)?;
                }
                let path = entry.path();
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        increment_or_fail(&mut error_count, events)?;
                        increment_or_fail(&mut entries_scanned, events)?;
                        maybe_send_progress(events, entries_scanned, error_count)?;
                        continue;
                    }
                };
                let kind = if is_reparse_point(&metadata) {
                    NodeKind::Link
                } else {
                    node_kind(&metadata)
                };
                let parent = path.parent().map(Path::to_path_buf);
                let (record, probe_failed) = record_for(&path, parent.as_deref(), kind, &metadata);
                records.push(record);
                if probe_failed {
                    increment_or_fail(&mut error_count, events)?;
                }
                increment_or_fail(&mut entries_scanned, events)?;
                maybe_send_progress(events, entries_scanned, error_count)?;
            }
        }
    }

    if cancellation.load(Ordering::Relaxed) {
        send_terminal(events, ScanEvent::Cancelled)?;
        return Err(ScanError::Cancelled);
    }
    send_progress(events, entries_scanned, error_count)?;
    finish(
        records,
        error_count,
        cancellation,
        events,
        traversal_started.elapsed(),
    )
}

fn finish(
    records: Vec<EntryRecord>,
    error_count: u64,
    cancellation: &AtomicBool,
    events: &SyncSender<ScanEvent>,
    traversal_duration: Duration,
) -> Result<(ArenaTree, ScanTimings), ScanError> {
    let tree_build_started = Instant::now();
    let tree = match ArenaTree::from_records_cancellable(records, error_count, Some(cancellation)) {
        Ok(tree) => tree,
        Err(ScanError::Cancelled) => {
            send_terminal(events, ScanEvent::Cancelled)?;
            return Err(ScanError::Cancelled);
        }
        Err(error) => {
            send_terminal(
                events,
                ScanEvent::Failed {
                    message: error.to_string(),
                },
            )?;
            return Err(error);
        }
    };
    let tree_build = tree_build_started.elapsed();
    send_terminal(events, ScanEvent::Finished { error_count })?;
    Ok((
        tree,
        ScanTimings {
            traversal: traversal_duration,
            tree_build,
        },
    ))
}

fn absolute_path(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn node_kind(metadata: &fs::Metadata) -> NodeKind {
    let kind = metadata.file_type();
    if kind.is_symlink() {
        NodeKind::Link
    } else if kind.is_dir() {
        NodeKind::Directory
    } else {
        NodeKind::File
    }
}

fn record_for(
    path: &Path,
    parent_path: Option<&Path>,
    kind: NodeKind,
    metadata: &fs::Metadata,
) -> (EntryRecord, bool) {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let mut flags = flags_for_name(name, kind);
    let probe = platform_probe(path, metadata, kind);
    flags.sparse = probe.sparse;
    flags.cloud_placeholder = probe.cloud_placeholder;
    let record = if kind == NodeKind::File {
        EntryRecord {
            path: path.to_path_buf(),
            parent_path: parent_path.map(Path::to_path_buf),
            kind,
            flags,
            logical_size: metadata.len(),
            physical_size: probe.physical_size,
        }
    } else {
        EntryRecord {
            path: path.to_path_buf(),
            parent_path: parent_path.map(Path::to_path_buf),
            kind,
            flags,
            logical_size: 0,
            physical_size: 0,
        }
    };
    (record, probe.failed)
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn entry_is_reparse_point(path: &Path) -> bool {
    #[cfg(windows)]
    {
        fs::symlink_metadata(path)
            .map(|metadata| is_reparse_point(&metadata))
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

#[derive(Debug, Clone, Copy)]
struct PlatformProbe {
    physical_size: u64,
    sparse: bool,
    cloud_placeholder: bool,
    failed: bool,
}

#[cfg(not(windows))]
fn platform_probe(_path: &Path, metadata: &fs::Metadata, kind: NodeKind) -> PlatformProbe {
    PlatformProbe {
        physical_size: if kind == NodeKind::File {
            metadata.len()
        } else {
            0
        },
        sparse: false,
        cloud_placeholder: false,
        failed: false,
    }
}

#[cfg(windows)]
fn platform_probe(path: &Path, metadata: &fs::Metadata, kind: NodeKind) -> PlatformProbe {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_SPARSE_FILE,
    };

    let attributes = metadata.file_attributes();
    let mut probe = PlatformProbe {
        physical_size: 0,
        sparse: attributes & FILE_ATTRIBUTE_SPARSE_FILE != 0,
        cloud_placeholder: false,
        failed: false,
    };
    if kind != NodeKind::File {
        return probe;
    }
    match allocated_size(path) {
        Ok(size) => {
            probe.physical_size = size;
            let cloud_marked = attributes
                & (FILE_ATTRIBUTE_OFFLINE
                    | FILE_ATTRIBUTE_RECALL_ON_OPEN
                    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
                != 0;
            probe.cloud_placeholder = cloud_marked && metadata.len() > 0 && size == 0;
        }
        Err(_) => {
            probe.physical_size = metadata.len();
            probe.failed = true;
        }
    }
    probe
}

#[cfg(windows)]
fn allocated_size(path: &Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FileStandardInfo, GetFileInformationByHandleEx, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, OPEN_EXISTING,
    };

    struct Handle(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    let wide_path = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let handle = Handle(handle);
    let mut standard_info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    let success = unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileStandardInfo,
            (&mut standard_info as *mut FILE_STANDARD_INFO).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(std::io::Error::last_os_error());
    }
    u64::try_from(standard_info.AllocationSize).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "negative allocation size")
    })
}
fn maybe_send_progress(
    events: &SyncSender<ScanEvent>,
    entries_scanned: u64,
    error_count: u64,
) -> Result<(), ScanError> {
    if entries_scanned % PROGRESS_INTERVAL as u64 == 0 {
        send_progress(events, entries_scanned, error_count)?;
    }
    Ok(())
}

fn send_progress(
    events: &SyncSender<ScanEvent>,
    entries_scanned: u64,
    error_count: u64,
) -> Result<(), ScanError> {
    events
        .send(ScanEvent::Progress {
            entries_scanned,
            error_count,
        })
        .map_err(|_| ScanError::EventReceiverDisconnected)
}

fn send_terminal(events: &SyncSender<ScanEvent>, event: ScanEvent) -> Result<(), ScanError> {
    events
        .send(event)
        .map_err(|_| ScanError::EventReceiverDisconnected)
}

fn increment_or_fail(count: &mut u64, events: &SyncSender<ScanEvent>) -> Result<(), ScanError> {
    match count.checked_add(1) {
        Some(next) => {
            *count = next;
            Ok(())
        }
        None => {
            let error = ScanError::AggregateOverflow;
            send_terminal(
                events,
                ScanEvent::Failed {
                    message: error.to_string(),
                },
            )?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::fs::{create_dir_all, write};
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;

    fn scan(root: &Path) -> Result<(ArenaTree, Vec<ScanEvent>), ScanError> {
        let (sender, receiver) = mpsc::sync_channel(4);
        let tree = scan_path(root, &AtomicBool::new(false), &sender)?;
        drop(sender);
        Ok((tree, receiver.try_iter().collect()))
    }

    #[test]
    fn scans_directory_and_aggregates_files() {
        let temp = tempfile::tempdir().unwrap();
        create_dir_all(temp.path().join("nested")).unwrap();
        write(temp.path().join("a.txt"), b"12345").unwrap();
        write(temp.path().join("nested/b"), b"123").unwrap();
        let (tree, events) = scan(temp.path()).unwrap();
        let root = tree.node(tree.root()).unwrap();
        assert_eq!(root.file_count(), 2);
        assert_eq!(root.logical_size(), 8);
        assert_eq!(events.last(), Some(&ScanEvent::Finished { error_count: 0 }));
    }

    #[test]
    fn scans_a_single_file_root() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("only.bin");
        write(&path, b"abc").unwrap();
        let (tree, events) = scan(&path).unwrap();
        let node = tree.node(tree.root()).unwrap();
        assert_eq!(node.kind(), NodeKind::File);
        assert_eq!(node.logical_size(), 3);
        assert_eq!(node.file_count(), 1);
        assert_eq!(tree.path(node.id()).unwrap(), path);
        assert_eq!(events.last(), Some(&ScanEvent::Finished { error_count: 0 }));
    }

    #[test]
    fn missing_root_returns_an_error_and_failure_event() {
        let temp = tempfile::tempdir().unwrap();
        let (sender, receiver) = mpsc::sync_channel(2);
        let result = scan_path(
            temp.path().join("missing"),
            &AtomicBool::new(false),
            &sender,
        );
        assert!(matches!(result, Err(ScanError::Root { .. })));
        assert!(matches!(
            receiver.try_iter().last(),
            Some(ScanEvent::Failed { .. })
        ));
    }

    #[test]
    fn cancellation_does_not_report_completion() {
        let temp = tempfile::tempdir().unwrap();
        let (sender, receiver) = mpsc::sync_channel(2);
        let cancel = AtomicBool::new(true);
        let result = scan_path(temp.path(), &cancel, &sender);
        assert_eq!(result.unwrap_err(), ScanError::Cancelled);
        assert_eq!(receiver.try_iter().last(), Some(ScanEvent::Cancelled));
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlink_is_recorded_without_traversing_its_target() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target");
        create_dir_all(&target).unwrap();
        write(target.join("inside.txt"), b"content").unwrap();
        symlink(&target, temp.path().join("alias")).unwrap();
        let (tree, _) = scan(temp.path()).unwrap();

        let alias = tree
            .nodes()
            .iter()
            .find(|node| node.name() == OsStr::new("alias"))
            .unwrap();
        assert_eq!(alias.kind(), NodeKind::Link);
        assert!(alias.children().is_empty());
        assert_eq!(tree.node(tree.root()).unwrap().file_count(), 1);
    }
}
