use rusty_directories_core::{
    scan_path, ArenaTree, ExtensionStats, NodeId, NodeKind, ScanError, ScanEvent,
};
use rusty_directories_treemap::{squarify, Rect as LayoutRect, WeightedItem};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct ActiveScan {
    cancellation: Arc<AtomicBool>,
    events: Receiver<ScanEvent>,
    worker: JoinHandle<Result<ArenaTree, ScanError>>,
    terminal: Option<ScanEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveFilter {
    All,
    LargestFiles,
    DevCaches,
}

impl ActiveFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::LargestFiles => "Largest Files",
            Self::DevCaches => "Dev Caches",
        }
    }
}

#[derive(Default)]
struct FilteredView {
    visible: Vec<NodeId>,
    content: HashSet<NodeId>,
    cache_roots: Vec<NodeId>,
}

pub struct RustyDirectoriesApp {
    path: String,
    active_scan: Option<ActiveScan>,
    tree: Option<ArenaTree>,
    status: String,
    entries_scanned: u64,
    error_count: u64,
    filter: ActiveFilter,
    filtered_view: FilteredView,
    selected: Option<NodeId>,
    zoom_root: Option<NodeId>,
}

impl Default for RustyDirectoriesApp {
    fn default() -> Self {
        Self {
            path: std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .display()
                .to_string(),
            active_scan: None,
            tree: None,
            status: "Enter a path and start a scan.".to_owned(),
            entries_scanned: 0,
            error_count: 0,
            filter: ActiveFilter::All,
            filtered_view: FilteredView::default(),
            selected: None,
            zoom_root: None,
        }
    }
}

impl RustyDirectoriesApp {
    fn start_scan(&mut self) {
        let path = self.path.trim();
        if path.is_empty() {
            self.status = "Enter a filesystem path.".to_owned();
            return;
        }
        let (sender, events) = mpsc::sync_channel(64);
        let cancellation = Arc::new(AtomicBool::new(false));
        let worker_cancellation = Arc::clone(&cancellation);
        let path = PathBuf::from(path);
        let worker = match thread::Builder::new()
            .name("filesystem-scan".to_owned())
            .spawn(move || scan_path(path, &worker_cancellation, &sender))
        {
            Ok(worker) => worker,
            Err(error) => {
                self.status = format!("Could not start scan: {error}");
                return;
            }
        };
        self.tree = None;
        self.entries_scanned = 0;
        self.error_count = 0;
        self.status = "Scanning…".to_owned();
        self.active_scan = Some(ActiveScan {
            cancellation,
            events,
            worker,
            terminal: None,
        });
    }

    fn cancel_scan(&mut self) {
        if let Some(scan) = &self.active_scan {
            scan.cancellation.store(true, Ordering::Relaxed);
            self.status = "Cancelling scan…".to_owned();
        }
    }

    fn refresh_view(&mut self) {
        let Some(tree) = &self.tree else {
            self.filtered_view = FilteredView::default();
            self.selected = None;
            self.zoom_root = None;
            return;
        };
        self.filtered_view = build_filtered_view(tree, self.filter);
        if self
            .selected
            .is_some_and(|selected| !self.filtered_view.content.contains(&selected))
        {
            self.selected = None;
        }
        if self.zoom_root.is_none_or(|zoom| tree.node(zoom).is_none()) {
            self.zoom_root = Some(tree.root());
        }
    }

    fn set_filter(&mut self, filter: ActiveFilter) {
        if self.filter != filter {
            self.filter = filter;
            self.refresh_view();
        }
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        let Some(scan) = &mut self.active_scan else {
            return;
        };
        loop {
            match scan.events.try_recv() {
                Ok(ScanEvent::Progress {
                    entries_scanned,
                    error_count,
                }) => {
                    self.entries_scanned = entries_scanned;
                    self.error_count = error_count;
                }
                Ok(terminal @ ScanEvent::Finished { error_count }) => {
                    self.error_count = error_count;
                    scan.terminal = Some(terminal);
                }
                Ok(terminal @ ScanEvent::Cancelled) | Ok(terminal @ ScanEvent::Failed { .. }) => {
                    scan.terminal = Some(terminal);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if scan.terminal.is_none() {
                        self.status =
                            "Scan worker disconnected before reporting a result.".to_owned();
                        scan.terminal = Some(ScanEvent::Failed {
                            message: self.status.clone(),
                        });
                    }
                    break;
                }
            }
        }

        if scan.terminal.is_some() && scan.worker.is_finished() {
            let scan = self.active_scan.take().expect("active scan exists");
            let terminal = scan.terminal.expect("terminal event was received");
            match (terminal, scan.worker.join()) {
                (ScanEvent::Finished { .. }, Ok(Ok(tree))) => {
                    self.status = format!(
                        "Scan complete: {} entries, {} recoverable errors.",
                        tree.nodes().len(),
                        tree.error_count()
                    );
                    self.zoom_root = Some(tree.root());
                    self.tree = Some(tree);
                    self.refresh_view();
                }
                (ScanEvent::Cancelled, Ok(Err(ScanError::Cancelled))) => {
                    self.status = "Scan cancelled; partial results were discarded.".to_owned();
                }
                (ScanEvent::Failed { message }, Ok(Err(_))) => {
                    self.status = format!("Scan failed: {message}");
                }
                (_, Ok(Ok(_))) => {
                    self.status =
                        "Scan worker returned results without a completion event.".to_owned();
                    self.tree = None;
                }
                (_, Ok(Err(error))) => {
                    self.status = format!("Scan failed: {error}");
                }
                (_, Err(_)) => {
                    self.status = "Scan worker panicked; no results were retained.".to_owned();
                    self.tree = None;
                }
            }
        } else if self.active_scan.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }
}

impl eframe::App for RustyDirectoriesApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_scan(ctx);
        let selected_path = self.selected.and_then(|id| {
            let tree = self.tree.as_ref()?;
            Some((tree.path(id)?, tree.node(id)?.kind()))
        });
        egui::TopBottomPanel::top("scan-controls").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Scan path:");
                ui.add_enabled(
                    self.active_scan.is_none(),
                    egui::TextEdit::singleline(&mut self.path).desired_width(420.0),
                );
                if ui
                    .add_enabled(self.active_scan.is_none(), egui::Button::new("Scan"))
                    .clicked()
                {
                    self.start_scan();
                }
                if ui
                    .add_enabled(self.active_scan.is_some(), egui::Button::new("Cancel"))
                    .clicked()
                {
                    self.cancel_scan();
                }
            });
            ui.horizontal(|ui| {
                ui.label(&self.status);
                if self.active_scan.is_some() {
                    ui.spinner();
                    ui.label(format!(
                        "{} entries scanned · {} recoverable errors",
                        self.entries_scanned, self.error_count
                    ));
                }
            });
            ui.horizontal(|ui| {
                let mut selected_filter = self.filter;
                for filter in [
                    ActiveFilter::All,
                    ActiveFilter::LargestFiles,
                    ActiveFilter::DevCaches,
                ] {
                    ui.selectable_value(&mut selected_filter, filter, filter.label());
                }
                if selected_filter != self.filter {
                    self.set_filter(selected_filter);
                }
                if let (Some(tree), Some(zoom)) = (&self.tree, self.zoom_root) {
                    let at_root = zoom == tree.root();
                    if ui.add_enabled(!at_root, egui::Button::new("Up")).clicked() {
                        self.zoom_root = tree.node(zoom).and_then(|node| node.parent());
                    }
                    if ui
                        .add_enabled(!at_root, egui::Button::new("Root"))
                        .clicked()
                    {
                        self.zoom_root = Some(tree.root());
                    }
                    if let Some(path) = tree.path(zoom) {
                        ui.label(path.display().to_string());
                    }
                }
            });
            if let Some((path, kind)) = &selected_path {
                ui.horizontal(|ui| {
                    if ui.button("Copy Path").clicked() {
                        ctx.copy_text(path.to_string_lossy().into_owned());
                        self.status = format!("Copied {}", path.display());
                    }
                    if ui.button("Open in Explorer").clicked() {
                        match open_in_file_manager(path, *kind) {
                            Ok(()) => self.status = format!("Opened {}", path.display()),
                            Err(error) => {
                                self.status =
                                    format!("Could not open {}: {error:#}", path.display())
                            }
                        }
                    }
                });
            }
        });
        if self.tree.is_some() {
            egui::SidePanel::left("directory-table")
                .resizable(true)
                .default_width(510.0)
                .show(ctx, |ui| self.draw_directory_table(ui));
            egui::CentralPanel::default().show(ctx, |ui| self.draw_details(ui));
        } else {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("Scan a directory to explore its contents");
            });
        }
    }
}

impl RustyDirectoriesApp {
    fn draw_directory_table(&mut self, ui: &mut egui::Ui) {
        let Some(tree) = &self.tree else { return };
        ui.heading("Directory contents");
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.set_min_width(900.0);
            ui.horizontal(|ui| {
                ui.strong("Entry");
                ui.add_space(115.0);
                ui.strong("Share (%)");
                ui.strong("Logical");
                ui.strong("Physical");
                ui.strong("Files");
                ui.strong("Flags");
            });
            let visible = &self.filtered_view.visible;
            let total_size = tree.node(tree.root()).map_or(0, |root| root.logical_size());
            egui::ScrollArea::vertical().show_rows(ui, 26.0, visible.len(), |ui, rows| {
                for row in rows {
                    let id = visible[row];
                    let Some(node) = tree.node(id) else { continue };
                    let path = tree.path(id).unwrap_or_default();
                    let is_selected = self.selected == Some(id);
                    let ratio = if total_size > 0 {
                        (node.logical_size() as f64 / total_size as f64).clamp(0.0, 1.0) as f32
                    } else {
                        0.0
                    };
                    ui.horizontal(|ui| {
                        let label = format!(
                            "{} {}",
                            if node.kind() == NodeKind::Directory {
                                "▸"
                            } else {
                                " "
                            },
                            node.name().to_string_lossy()
                        );
                        if ui.selectable_label(is_selected, label).clicked() {
                            self.selected = Some(id);
                            self.zoom_root = Some(node.parent().unwrap_or(tree.root()));
                        }
                        ui.add(
                            egui::ProgressBar::new(ratio)
                                .desired_width(62.0)
                                .show_percentage(),
                        );
                        ui.label(format_size(node.logical_size()));
                        ui.label(format_size(node.physical_size()));
                        ui.label(format!("{} files", node.file_count()));
                        let flags = node.flags();
                        let marker = [
                            flags.sparse.then_some("sparse"),
                            flags.cloud_placeholder.then_some("cloud"),
                            flags.wsl_virtual_disk.then_some("vhdx"),
                            flags.dev_cache.then_some("cache"),
                        ]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(", ");
                        ui.label(marker);
                    })
                    .response
                    .on_hover_text(path.display().to_string());
                }
            });
        });
    }

    fn draw_details(&mut self, ui: &mut egui::Ui) {
        let Some(tree) = &self.tree else { return };
        ui.horizontal_wrapped(|ui| {
            for (extension, stats) in filtered_extension_stats(tree, &self.filtered_view) {
                let color = extension_color(&extension);
                ui.horizontal(|ui| {
                    let (swatch, _) =
                        ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                    ui.painter().rect_filled(swatch, 2.0, color);
                    ui.label(format!(
                        "{} · {} files · {}",
                        extension,
                        stats.file_count,
                        format_size(stats.logical_size)
                    ));
                });
            }
        });
        ui.separator();
        self.draw_treemap(ui);
    }

    fn draw_treemap(&mut self, ui: &mut egui::Ui) {
        let Some(tree) = &self.tree else { return };
        let Some(zoom_root) = self.zoom_root else {
            return;
        };
        let available = ui.available_size().max(egui::vec2(1.0, 1.0));
        let (canvas, _) = ui.allocate_exact_size(available, egui::Sense::hover());
        ui.painter()
            .rect_filled(canvas, 0.0, ui.visuals().extreme_bg_color);
        if self.selected == Some(zoom_root) {
            ui.painter().rect_stroke(
                canvas,
                0.0,
                egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
                egui::StrokeKind::Inside,
            );
        }

        let candidates = treemap_candidates(tree, &self.filtered_view, self.filter, zoom_root);
        let layout = squarify(
            &candidates,
            LayoutRect {
                x: 0.0,
                y: 0.0,
                width: f64::from(canvas.width()),
                height: f64::from(canvas.height()),
            },
        );
        for item in layout {
            let id = NodeId(item.id);
            let Some(node) = tree.node(id) else { continue };
            let rect = egui::Rect::from_min_size(
                canvas.min + egui::vec2(item.rect.x as f32, item.rect.y as f32),
                egui::vec2(item.rect.width as f32, item.rect.height as f32),
            );
            let response = ui.interact(
                rect,
                ui.make_persistent_id(("treemap-entry", id.0)),
                egui::Sense::click(),
            );
            let color = node_color(tree, node);
            ui.painter().rect_filled(rect.shrink(1.0), 2.0, color);
            if self.selected == Some(id) {
                ui.painter().rect_stroke(
                    rect.shrink(1.0),
                    2.0,
                    egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
                    egui::StrokeKind::Inside,
                );
            }
            if rect.width() > 52.0 && rect.height() > 24.0 {
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    node.name().to_string_lossy(),
                    egui::FontId::proportional(12.0),
                    egui::Color32::WHITE,
                );
            }
            if response.clicked() {
                self.selected = Some(id);
            }
            if response.double_clicked() && node.kind() == NodeKind::Directory {
                self.selected = Some(id);
                self.zoom_root = Some(id);
            }
            response.on_hover_ui(|ui| {
                ui.strong(node.name().to_string_lossy());
                if let Some(path) = tree.path(id) {
                    ui.label(path.display().to_string());
                }
                ui.label(format!(
                    "Logical: {} · Physical: {}",
                    format_size(node.logical_size()),
                    format_size(node.physical_size())
                ));
            });
        }
    }
}

fn manager_target(path: &std::path::Path, kind: NodeKind) -> PathBuf {
    if kind == NodeKind::Directory {
        path.to_path_buf()
    } else {
        path.parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| path.to_path_buf())
    }
}

fn open_in_file_manager(path: &std::path::Path, kind: NodeKind) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::process::Command;

    let target = manager_target(path, kind);
    #[cfg(target_os = "windows")]
    let mut command = Command::new("explorer.exe");
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = Command::new("xdg-open");
    #[cfg(not(any(target_os = "windows", target_os = "macos", unix)))]
    return Err(anyhow::anyhow!(
        "file-manager launching is unsupported on this platform"
    ));

    #[cfg(any(target_os = "windows", target_os = "macos", unix))]
    {
        command.arg(&target);
        command
            .spawn()
            .with_context(|| format!("failed to launch file manager for {}", target.display()))?;
        Ok(())
    }
}

fn build_filtered_view(tree: &ArenaTree, filter: ActiveFilter) -> FilteredView {
    let mut view = FilteredView::default();
    match filter {
        ActiveFilter::All => {
            view.visible = tree.nodes().iter().map(|node| node.id()).collect();
            view.content.extend(view.visible.iter().copied());
        }
        ActiveFilter::LargestFiles => {
            let mut files = tree
                .nodes()
                .iter()
                .filter(|node| node.kind() == NodeKind::File)
                .map(|node| node.id())
                .collect::<Vec<_>>();
            files.sort_by(|a, b| {
                let a_node = tree.node(*a).expect("id came from tree");
                let b_node = tree.node(*b).expect("id came from tree");
                b_node
                    .logical_size()
                    .cmp(&a_node.logical_size())
                    .then_with(|| tree.path(*a).cmp(&tree.path(*b)))
            });
            files.truncate(100);
            view.visible = files;
            view.content.extend(view.visible.iter().copied());
        }
        ActiveFilter::DevCaches => {
            view.cache_roots = tree
                .nodes()
                .iter()
                .filter(|node| node.kind() == NodeKind::Directory && node.flags().dev_cache)
                .map(|node| node.id())
                .collect();
            for node in tree.nodes() {
                if view
                    .cache_roots
                    .iter()
                    .any(|root| is_descendant_or_self(tree, node.id(), *root))
                {
                    view.content.insert(node.id());
                }
            }
            view.visible = view.content.iter().copied().collect();
            let mut visible_set = view.content.clone();
            let included = view.visible.clone();
            for id in included {
                let mut parent = tree.node(id).and_then(|node| node.parent());
                while let Some(parent_id) = parent {
                    if visible_set.insert(parent_id) {
                        view.visible.push(parent_id);
                    }
                    parent = tree.node(parent_id).and_then(|node| node.parent());
                }
            }
            view.visible.sort_by_key(|id| id.0);
        }
    }
    view
}

fn is_descendant_or_self(tree: &ArenaTree, mut id: NodeId, ancestor: NodeId) -> bool {
    loop {
        if id == ancestor {
            return true;
        }
        let Some(parent) = tree.node(id).and_then(|node| node.parent()) else {
            return false;
        };
        id = parent;
    }
}

fn treemap_candidates(
    tree: &ArenaTree,
    view: &FilteredView,
    filter: ActiveFilter,
    zoom_root: NodeId,
) -> Vec<WeightedItem> {
    let Some(zoom_node) = tree.node(zoom_root) else {
        return Vec::new();
    };
    match filter {
        ActiveFilter::LargestFiles => view
            .content
            .iter()
            .copied()
            .filter(|id| {
                is_descendant_or_self(tree, *id, zoom_root)
                    && tree
                        .node(*id)
                        .is_some_and(|node| node.kind() == NodeKind::File)
            })
            .filter_map(|id| {
                tree.node(id).map(|node| WeightedItem {
                    id: id.0,
                    value: node.logical_size() as f64,
                })
            })
            .collect(),
        ActiveFilter::All => zoom_node
            .children()
            .iter()
            .copied()
            .filter(|id| view.content.contains(id))
            .filter_map(|id| {
                tree.node(id).map(|node| WeightedItem {
                    id: id.0,
                    value: node.logical_size() as f64,
                })
            })
            .collect(),
        ActiveFilter::DevCaches => zoom_node
            .children()
            .iter()
            .copied()
            .filter(|id| view.visible.contains(id))
            .filter_map(|id| {
                let weight = if view.content.contains(&id) {
                    tree.node(id)?.logical_size()
                } else {
                    view.cache_roots
                        .iter()
                        .copied()
                        .filter(|root| is_descendant_or_self(tree, *root, id))
                        .filter(|root| {
                            !view.cache_roots.iter().any(|other| {
                                other != root
                                    && is_descendant_or_self(tree, *root, *other)
                                    && is_descendant_or_self(tree, *other, id)
                            })
                        })
                        .filter_map(|root| tree.node(root).map(|node| node.logical_size()))
                        .sum()
                };
                Some(WeightedItem {
                    id: id.0,
                    value: weight as f64,
                })
            })
            .collect(),
    }
}

fn filtered_extension_stats(
    tree: &ArenaTree,
    view: &FilteredView,
) -> Vec<(String, ExtensionStats)> {
    let mut stats = BTreeMap::<String, ExtensionStats>::new();
    for node in tree
        .nodes()
        .iter()
        .filter(|node| node.kind() == NodeKind::File && view.content.contains(&node.id()))
    {
        let extension = extension_key(node.name());
        let entry = stats
            .entry(extension.clone())
            .or_insert_with(|| ExtensionStats {
                extension,
                file_count: 0,
                logical_size: 0,
                physical_size: 0,
            });
        entry.file_count += 1;
        entry.logical_size += node.logical_size();
        entry.physical_size += node.physical_size();
    }
    stats.into_iter().collect()
}

fn extension_key(name: &OsStr) -> String {
    std::path::Path::new(name)
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .filter(|extension| !extension.is_empty())
        .unwrap_or_else(|| "(no extension)".to_owned())
}

fn extension_color(extension: &str) -> egui::Color32 {
    let mut hash = 2_166_136_261_u32;
    for byte in extension.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    egui::Color32::from_rgb(
        72 + (hash as u8 % 150),
        72 + ((hash >> 8) as u8 % 150),
        72 + ((hash >> 16) as u8 % 150),
    )
}

fn node_color(tree: &ArenaTree, node: &rusty_directories_core::Node) -> egui::Color32 {
    if node.kind() == NodeKind::File {
        extension_color(&extension_key(node.name()))
    } else {
        let path_hash = tree
            .path(node.id())
            .map(|path| {
                path.to_string_lossy().bytes().fold(0_u32, |hash, byte| {
                    hash.wrapping_mul(31).wrapping_add(u32::from(byte))
                })
            })
            .unwrap_or_default();
        egui::Color32::from_rgb(
            55 + (path_hash as u8 % 75),
            70 + ((path_hash >> 8) as u8 % 75),
            85 + ((path_hash >> 16) as u8 % 75),
        )
    }
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{create_dir_all, write};

    fn scan_temp_tree(path: &std::path::Path) -> ArenaTree {
        let (sender, _receiver) = mpsc::sync_channel(64);
        scan_path(path, &AtomicBool::new(false), &sender).unwrap()
    }

    #[test]
    fn cancelled_event_never_installs_a_partial_result() {
        let mut app = RustyDirectoriesApp::default();
        app.tree = None;
        let (sender, events) = mpsc::sync_channel(2);
        sender.send(ScanEvent::Cancelled).unwrap();
        drop(sender);
        let cancellation = Arc::new(AtomicBool::new(true));
        let worker = thread::spawn(|| Err(ScanError::Cancelled));
        app.active_scan = Some(ActiveScan {
            cancellation,
            events,
            worker,
            terminal: None,
        });
        let context = egui::Context::default();
        for _ in 0..10 {
            app.poll_scan(&context);
            if app.active_scan.is_none() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(app.tree.is_none());
        assert!(app.status.contains("cancelled"));
    }

    #[test]
    fn largest_files_are_capped_and_sorted_with_stable_path_ties() {
        let temp = tempfile::tempdir().unwrap();
        for size in 0..105 {
            write(
                temp.path().join(format!("file-{size:03}.dat")),
                vec![b'x'; size],
            )
            .unwrap();
        }
        write(temp.path().join("tie-a.dat"), vec![b'x'; 50]).unwrap();
        write(temp.path().join("tie-z.dat"), vec![b'x'; 50]).unwrap();
        let tree = scan_temp_tree(temp.path());
        let view = build_filtered_view(&tree, ActiveFilter::LargestFiles);
        assert_eq!(view.visible.len(), 100);
        let sizes = view
            .visible
            .iter()
            .map(|id| tree.node(*id).unwrap().logical_size())
            .collect::<Vec<_>>();
        assert!(sizes.windows(2).all(|pair| pair[0] >= pair[1]));
        assert_eq!(sizes.first(), Some(&104));
        assert_eq!(sizes.last(), Some(&7));
        let tie_a = view
            .visible
            .iter()
            .position(|id| tree.path(*id).unwrap().ends_with("tie-a.dat"))
            .unwrap();
        let tie_z = view
            .visible
            .iter()
            .position(|id| tree.path(*id).unwrap().ends_with("tie-z.dat"))
            .unwrap();
        assert!(tie_a < tie_z);
    }

    #[test]
    fn dev_cache_filter_includes_descendants_and_keeps_context_out_of_totals() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("project").join("target");
        create_dir_all(cache.join("debug")).unwrap();
        write(cache.join("debug/artifact.o"), b"cache-data").unwrap();
        write(temp.path().join("project/source.rs"), b"source").unwrap();
        let tree = scan_temp_tree(temp.path());
        let view = build_filtered_view(&tree, ActiveFilter::DevCaches);
        let artifact = tree
            .nodes()
            .iter()
            .find(|node| node.name() == OsStr::new("artifact.o"))
            .unwrap()
            .id();
        let source = tree
            .nodes()
            .iter()
            .find(|node| node.name() == OsStr::new("source.rs"))
            .unwrap()
            .id();
        let root = tree.root();
        assert!(view.content.contains(&artifact));
        assert!(!view.content.contains(&source));
        assert!(view.visible.contains(&root));
        assert!(!view.content.contains(&root));
        let stats = filtered_extension_stats(&tree, &view);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].0, "o");
    }

    #[test]
    fn file_manager_opens_a_files_parent_and_directories_themselves() {
        let file = std::path::Path::new("/scan/sub/file.txt");
        let directory = std::path::Path::new("/scan/sub");
        assert_eq!(
            manager_target(file, NodeKind::File),
            PathBuf::from("/scan/sub")
        );
        assert_eq!(
            manager_target(directory, NodeKind::Directory),
            PathBuf::from("/scan/sub")
        );
    }
}
