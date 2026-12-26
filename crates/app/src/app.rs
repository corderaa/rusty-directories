use rusty_directories_core::{
    scan_path, ArenaTree, ExtensionStats, NodeId, NodeKind, ScanError, ScanEvent,
};
use rusty_directories_treemap::{squarify, LayoutItem, Rect as LayoutRect, WeightedItem};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const MIN_TREEMAP_HEIGHT: f32 = 100.0;
const MAX_EXTENSION_LEGEND_HEIGHT: f32 = 180.0;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortColumn {
    Name,
    LogicalSize,
    PhysicalSize,
    FileCount,
}

impl SortColumn {
    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::LogicalSize => "Logical size",
            Self::PhysicalSize => "Physical size",
            Self::FileCount => "File count",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortDirection {
    Ascending,
    Descending,
}

impl SortDirection {
    fn label(self) -> &'static str {
        match self {
            Self::Ascending => "Ascending",
            Self::Descending => "Descending",
        }
    }
}

#[derive(Clone, Default)]
struct FilteredView {
    visible: Vec<NodeId>,
    content: HashSet<NodeId>,
    cache_roots: Vec<NodeId>,
}

struct FilterPreparationRequest {
    generation: u64,
    tree_generation: u64,
    filter: ActiveFilter,
    query: String,
    sort_column: SortColumn,
    sort_direction: SortDirection,
    zoom_root: NodeId,
    canvas_size_bits: [u32; 2],
    tree: Arc<ArenaTree>,
    reusable_rows: Option<Arc<PreparedRows>>,
    reusable_geometry: Option<Arc<PreparedGeometry>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FilteredCacheKey {
    tree_generation: u64,
    filter: ActiveFilter,
}

#[derive(Clone, PartialEq, Eq)]
struct TableCacheKey {
    filtered: FilteredCacheKey,
    query: String,
    sort_column: SortColumn,
    sort_direction: SortDirection,
}

struct PreparedRows {
    filtered_key: FilteredCacheKey,
    table_key: TableCacheKey,
    filtered_view: Arc<FilteredView>,
    table_entries: Arc<Vec<NodeId>>,
    extension_stats: Arc<Vec<(String, ExtensionStats)>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct GeometryCacheKey {
    filtered: FilteredCacheKey,
    scope: NodeId,
    canvas_size_bits: [u32; 2],
}

struct PreparedGeometry {
    key: GeometryCacheKey,
    candidates: Vec<WeightedItem>,
    layout: Vec<LayoutItem>,
    hit_index: TreemapHitIndex,
}

struct TreemapHitIndex {
    nodes: Vec<HitNode>,
    root: Option<usize>,
}

struct HitNode {
    bounds: LayoutRect,
    kind: HitNodeKind,
}

enum HitNodeKind {
    Leaf(Vec<usize>),
    Branch { left: usize, right: usize },
}

impl TreemapHitIndex {
    fn new(layout: &[LayoutItem]) -> Self {
        let mut nodes = Vec::new();
        let indices = (0..layout.len()).collect::<Vec<_>>();
        let root = (!indices.is_empty()).then(|| Self::build(&mut nodes, layout, indices));
        Self { nodes, root }
    }

    fn build(nodes: &mut Vec<HitNode>, layout: &[LayoutItem], mut indices: Vec<usize>) -> usize {
        let bounds = indices
            .iter()
            .map(|&index| layout[index].rect)
            .reduce(union_rect)
            .expect("hit index nodes contain at least one rectangle");
        if indices.len() <= 16 {
            let index = nodes.len();
            nodes.push(HitNode {
                bounds,
                kind: HitNodeKind::Leaf(indices),
            });
            return index;
        }
        let split_x = bounds.width >= bounds.height;
        indices.sort_by(|&a, &b| {
            let a_rect = layout[a].rect;
            let b_rect = layout[b].rect;
            let a_center = if split_x {
                a_rect.x + a_rect.width / 2.0
            } else {
                a_rect.y + a_rect.height / 2.0
            };
            let b_center = if split_x {
                b_rect.x + b_rect.width / 2.0
            } else {
                b_rect.y + b_rect.height / 2.0
            };
            a_center.total_cmp(&b_center)
        });
        let right_indices = indices.split_off(indices.len() / 2);
        let left = Self::build(nodes, layout, indices);
        let right = Self::build(nodes, layout, right_indices);
        let index = nodes.len();
        nodes.push(HitNode {
            bounds,
            kind: HitNodeKind::Branch { left, right },
        });
        index
    }

    fn hit_test(&self, layout: &[LayoutItem], x: f64, y: f64) -> Option<usize> {
        let mut pending = self.root.into_iter().collect::<Vec<_>>();
        let mut hit: Option<usize> = None;
        while let Some(index) = pending.pop() {
            let node = &self.nodes[index];
            if !contains_point(node.bounds, x, y) {
                continue;
            }
            match &node.kind {
                HitNodeKind::Leaf(indices) => {
                    for &item_index in indices {
                        if contains_point(layout[item_index].rect, x, y) {
                            let area = rect_area(layout[item_index].rect);
                            let current_area = hit.map(|current| rect_area(layout[current].rect));
                            if current_area.is_none_or(|current| area.total_cmp(&current).is_lt())
                                || (current_area == Some(area)
                                    && hit.is_some_and(|current| item_index < current))
                            {
                                hit = Some(item_index);
                            }
                        }
                    }
                }
                HitNodeKind::Branch { left, right } => {
                    pending.push(*left);
                    pending.push(*right);
                }
            }
        }
        hit
    }
}

fn rect_area(rect: LayoutRect) -> f64 {
    rect.width * rect.height
}

fn union_rect(a: LayoutRect, b: LayoutRect) -> LayoutRect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    LayoutRect {
        x,
        y,
        width: right - x,
        height: bottom - y,
    }
}

fn contains_point(rect: LayoutRect, x: f64, y: f64) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

struct PreparedFilterView {
    generation: u64,
    table_key: TableCacheKey,
    geometry_key: GeometryCacheKey,
    rows: Arc<PreparedRows>,
    geometry: Arc<PreparedGeometry>,
}

#[derive(Default)]
struct FilterPreparationQueue {
    request: Option<FilterPreparationRequest>,
    stopped: bool,
}

struct ViewPreparationWorker {
    queue: Arc<(Mutex<FilterPreparationQueue>, Condvar)>,
    result: Arc<Mutex<Option<PreparedFilterView>>>,
    worker: Option<JoinHandle<()>>,
}

impl ViewPreparationWorker {
    fn new() -> std::io::Result<Self> {
        let queue = Arc::new((
            Mutex::new(FilterPreparationQueue::default()),
            Condvar::new(),
        ));
        let result: Arc<Mutex<Option<PreparedFilterView>>> = Arc::new(Mutex::new(None));
        let worker_queue = Arc::clone(&queue);
        let worker_result = Arc::clone(&result);
        let worker = thread::Builder::new()
            .name("result-view-preparation".to_owned())
            .spawn(move || loop {
                let request = {
                    let (lock, ready) = &*worker_queue;
                    let mut state = lock.lock().expect("view preparation queue poisoned");
                    while state.request.is_none() && !state.stopped {
                        state = ready.wait(state).expect("view preparation queue poisoned");
                    }
                    if state.stopped {
                        return;
                    }
                    state.request.take().expect("request was checked")
                };
                let prepared = prepare_view(request);
                let (lock, _) = &*worker_queue;
                let state = lock.lock().expect("view preparation queue poisoned");
                if state.stopped
                    || state
                        .request
                        .as_ref()
                        .is_some_and(|newer| newer.generation > prepared.generation)
                {
                    continue;
                }
                drop(state);
                let mut result = worker_result
                    .lock()
                    .expect("view preparation result poisoned");
                if result
                    .as_ref()
                    .is_none_or(|current| current.generation < prepared.generation)
                {
                    *result = Some(prepared);
                }
            })?;
        Ok(Self {
            queue,
            result,
            worker: Some(worker),
        })
    }

    fn submit(&self, request: FilterPreparationRequest) {
        let (lock, ready) = &*self.queue;
        let mut state = lock.lock().expect("view preparation queue poisoned");
        state.request = Some(request);
        ready.notify_one();
    }

    fn take_result(&self) -> Option<PreparedFilterView> {
        self.result
            .lock()
            .expect("view preparation result poisoned")
            .take()
    }
}

impl Drop for ViewPreparationWorker {
    fn drop(&mut self) {
        let (lock, ready) = &*self.queue;
        let mut state = lock.lock().expect("view preparation queue poisoned");
        state.stopped = true;
        state.request = None;
        ready.notify_one();
        drop(state);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub struct RustyDirectoriesApp {
    path: String,
    active_scan: Option<ActiveScan>,
    tree: Option<Arc<ArenaTree>>,
    tree_generation: u64,
    status: String,
    entries_scanned: u64,
    error_count: u64,
    filter: ActiveFilter,
    filtered_view: Arc<FilteredView>,
    search_query: String,
    sort_column: SortColumn,
    sort_direction: SortDirection,
    selected: Option<NodeId>,
    zoom_root: Option<NodeId>,
    treemap_zoom: f32,
    treemap_pan: egui::Vec2,
    view_worker: Option<ViewPreparationWorker>,
    preparation_generation: u64,
    preparation_pending: bool,
    requested_table_key: Option<TableCacheKey>,
    prepared_rows: Option<Arc<PreparedRows>>,
    requested_geometry_key: Option<GeometryCacheKey>,
    prepared_geometry: Option<Arc<PreparedGeometry>>,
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
            tree_generation: 0,
            status: "Enter a path and start a scan.".to_owned(),
            entries_scanned: 0,
            error_count: 0,
            filter: ActiveFilter::All,
            filtered_view: Arc::new(FilteredView::default()),
            search_query: String::new(),
            sort_column: SortColumn::Name,
            sort_direction: SortDirection::Ascending,
            selected: None,
            zoom_root: None,
            treemap_zoom: 1.0,
            treemap_pan: egui::Vec2::ZERO,
            view_worker: None,
            preparation_generation: 0,
            preparation_pending: false,
            requested_table_key: None,
            prepared_rows: None,
            requested_geometry_key: None,
            prepared_geometry: None,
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
        self.tree_generation = next_generation(self.tree_generation);
        self.preparation_generation = next_generation(self.preparation_generation);
        self.tree = None;
        self.filtered_view = Arc::new(FilteredView::default());
        self.requested_table_key = None;
        self.prepared_rows = None;
        self.requested_geometry_key = None;
        self.prepared_geometry = None;
        self.preparation_pending = false;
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

    fn choose_folder(&mut self) {
        let result = Ok(rfd::FileDialog::new().pick_folder());
        self.handle_folder_picker_result(result);
    }

    fn handle_folder_picker_result(&mut self, result: Result<Option<PathBuf>, String>) {
        match result {
            Ok(Some(path)) => {
                self.path = path.display().to_string();
                self.status = format!("Selected {}. Ready to scan.", path.display());
            }
            Ok(None) => {}
            Err(error) => self.status = format!("Could not open folder picker: {error}"),
        }
    }

    fn refresh_view(&mut self) {
        self.requested_table_key = None;
        self.requested_geometry_key = None;
    }

    fn request_view_preparation(&mut self, zoom_root: NodeId, canvas_size: egui::Vec2) {
        let Some(tree) = self.tree.as_ref().map(Arc::clone) else {
            self.filtered_view = Arc::new(FilteredView::default());
            self.selected = None;
            self.zoom_root = None;
            self.prepared_rows = None;
            self.prepared_geometry = None;
            self.requested_table_key = None;
            self.requested_geometry_key = None;
            self.preparation_generation = next_generation(self.preparation_generation);
            self.preparation_pending = false;
            return;
        };
        let table_key = TableCacheKey {
            filtered: FilteredCacheKey {
                tree_generation: self.tree_generation,
                filter: self.filter,
            },
            query: self.search_query.clone(),
            sort_column: self.sort_column,
            sort_direction: self.sort_direction,
        };
        let geometry_key = GeometryCacheKey {
            filtered: table_key.filtered,
            scope: zoom_root,
            canvas_size_bits: [canvas_size.x.to_bits(), canvas_size.y.to_bits()],
        };
        if self.requested_table_key.as_ref() == Some(&table_key)
            && self.requested_geometry_key == Some(geometry_key)
        {
            return;
        }
        self.preparation_generation = next_generation(self.preparation_generation);
        self.requested_table_key = Some(table_key.clone());
        self.requested_geometry_key = Some(geometry_key);
        let worker = match self.view_worker.take() {
            Some(worker) => worker,
            None => match ViewPreparationWorker::new() {
                Ok(worker) => worker,
                Err(error) => {
                    self.status = format!("Could not start view preparation: {error}");
                    self.preparation_pending = false;
                    self.requested_table_key = None;
                    self.requested_geometry_key = None;
                    return;
                }
            },
        };
        worker.submit(FilterPreparationRequest {
            generation: self.preparation_generation,
            tree_generation: table_key.filtered.tree_generation,
            filter: self.filter,
            tree: Arc::clone(&tree),
            query: self.search_query.clone(),
            sort_column: self.sort_column,
            sort_direction: self.sort_direction,
            zoom_root,
            canvas_size_bits: geometry_key.canvas_size_bits,
            reusable_rows: self.prepared_rows.as_ref().map(Arc::clone),
            reusable_geometry: self.prepared_geometry.as_ref().map(Arc::clone),
        });
        self.view_worker = Some(worker);
        self.preparation_pending = true;
    }

    fn install_prepared_filter(&mut self, prepared: PreparedFilterView) -> bool {
        if prepared.generation != self.preparation_generation
            || prepared.table_key.filtered.tree_generation != self.tree_generation
            || prepared.table_key.filtered.filter != self.filter
            || prepared.table_key.query != self.search_query
            || prepared.table_key.sort_column != self.sort_column
            || prepared.table_key.sort_direction != self.sort_direction
            || self.requested_geometry_key != Some(prepared.geometry_key)
        {
            return false;
        }
        debug_assert_eq!(
            prepared.geometry.candidates.len(),
            prepared.geometry.layout.len()
        );
        if self
            .selected
            .is_some_and(|selected| !prepared.rows.filtered_view.content.contains(&selected))
        {
            self.selected = None;
        }
        self.filtered_view = Arc::clone(&prepared.rows.filtered_view);
        self.prepared_rows = Some(prepared.rows);
        self.prepared_geometry = Some(prepared.geometry);
        self.preparation_pending = false;
        true
    }

    fn poll_view_preparation(&mut self, ctx: &egui::Context) {
        if let Some(prepared) = self
            .view_worker
            .as_ref()
            .and_then(ViewPreparationWorker::take_result)
        {
            self.install_prepared_filter(prepared);
        }
        if self.preparation_pending {
            ctx.request_repaint_after(Duration::from_millis(20));
        }
    }

    fn set_filter(&mut self, filter: ActiveFilter) {
        if self.filter != filter {
            self.filter = filter;
            self.refresh_view();
        }
    }

    fn navigate_to_breadcrumb(&mut self, ancestor: NodeId) {
        let Some(current_zoom) = self.zoom_root else {
            return;
        };
        let is_ancestor = self
            .tree
            .as_ref()
            .is_some_and(|tree| breadcrumb_nodes(tree, current_zoom).contains(&ancestor));
        if is_ancestor {
            self.set_zoom_root(Some(ancestor));
        }
    }

    fn set_zoom_root(&mut self, zoom_root: Option<NodeId>) {
        if self.zoom_root != zoom_root {
            self.zoom_root = zoom_root;
            self.fit_treemap();
            self.requested_geometry_key = None;
        }
    }

    fn fit_treemap(&mut self) {
        self.treemap_zoom = 1.0;
        self.treemap_pan = egui::Vec2::ZERO;
    }

    fn activate_treemap_entry(&mut self, id: NodeId, double_clicked: bool) {
        let kind = self
            .tree
            .as_ref()
            .and_then(|tree| tree.node(id))
            .map(|node| node.kind());
        if let Some(kind) = kind {
            self.selected = Some(id);
            if double_clicked && kind == NodeKind::Directory {
                self.set_zoom_root(Some(id));
            }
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
                    self.set_zoom_root(Some(tree.root()));
                    self.tree = Some(Arc::new(tree));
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
        self.poll_view_preparation(ctx);
        let filtered_key = FilteredCacheKey {
            tree_generation: self.tree_generation,
            filter: self.filter,
        };
        let selected_path = self.selected.and_then(|id| {
            let tree = self.tree.as_ref()?;
            let prepared = self.prepared_rows.as_ref()?;
            if prepared.filtered_key != filtered_key
                || !prepared.filtered_view.content.contains(&id)
            {
                return None;
            }
            Some((tree.path(id)?, tree.node(id)?.kind()))
        });
        egui::TopBottomPanel::top("scan-controls").show(ctx, |ui| {
            ui.vertical(|ui| {
                let mut requested_zoom_root = None;
                ui.horizontal_wrapped(|ui| {
                    ui.label("Scan path:");
                    ui.add_enabled(
                        self.active_scan.is_none(),
                        egui::TextEdit::singleline(&mut self.path)
                            .desired_width((ui.available_width() - 300.0).max(120.0)),
                    );
                    if ui
                        .add_enabled(
                            self.active_scan.is_none(),
                            egui::Button::new("Choose folder…"),
                        )
                        .clicked()
                    {
                        self.choose_folder();
                    }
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
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(&self.status);
                        if self.active_scan.is_some() {
                            ui.spinner();
                            ui.label(format!(
                                "{} entries scanned · {} recoverable errors",
                                self.entries_scanned, self.error_count
                            ));
                        }
                    });
                });
                ui.horizontal_wrapped(|ui| {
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
                            requested_zoom_root = tree.node(zoom).and_then(|node| node.parent());
                        }
                        if ui
                            .add_enabled(!at_root, egui::Button::new("Root"))
                            .clicked()
                        {
                            requested_zoom_root = Some(tree.root());
                        }
                        for (index, ancestor) in breadcrumb_nodes(tree, zoom).iter().enumerate() {
                            if index > 0 {
                                ui.label("›");
                            }
                            let Some(node) = tree.node(*ancestor) else {
                                continue;
                            };
                            let label = if *ancestor == tree.root() {
                                tree.path(*ancestor)
                                    .map(|path| path.display().to_string())
                                    .unwrap_or_else(|| node.name().to_string_lossy().into_owned())
                            } else {
                                node.name().to_string_lossy().into_owned()
                            };
                            if ui.button(label).clicked() {
                                requested_zoom_root = Some(*ancestor);
                            }
                        }
                    }
                });
                if let Some(zoom_root) = requested_zoom_root {
                    self.set_zoom_root(Some(zoom_root));
                }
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
        });
        if self.tree.is_some() {
            egui::SidePanel::left("directory-table")
                .resizable(true)
                .default_width((ctx.available_rect().width() * 0.42).clamp(320.0, 520.0))
                .width_range(250.0..=650.0)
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
        let Some(tree) = self.tree.as_ref().map(Arc::clone) else {
            return;
        };
        ui.heading("Directory contents");
        ui.horizontal(|ui| {
            ui.label("Search table:");
            ui.add(
                egui::TextEdit::singleline(&mut self.search_query).hint_text("Name or full path"),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Sort by:");
            egui::ComboBox::from_id_salt("directory-sort-column")
                .selected_text(self.sort_column.label())
                .show_ui(ui, |ui| {
                    for column in [
                        SortColumn::Name,
                        SortColumn::LogicalSize,
                        SortColumn::PhysicalSize,
                        SortColumn::FileCount,
                    ] {
                        ui.selectable_value(&mut self.sort_column, column, column.label());
                    }
                });
            egui::ComboBox::from_id_salt("directory-sort-direction")
                .selected_text(self.sort_direction.label())
                .show_ui(ui, |ui| {
                    for direction in [SortDirection::Ascending, SortDirection::Descending] {
                        ui.selectable_value(&mut self.sort_direction, direction, direction.label());
                    }
                });
        });
        let current_table_key = TableCacheKey {
            filtered: FilteredCacheKey {
                tree_generation: self.tree_generation,
                filter: self.filter,
            },
            query: self.search_query.clone(),
            sort_column: self.sort_column,
            sort_direction: self.sort_direction,
        };
        let prepared = self
            .prepared_rows
            .as_ref()
            .filter(|prepared| prepared.table_key == current_table_key)
            .map(Arc::clone);
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Entry");
                ui.add_space(115.0);
                ui.strong("Share (%)");
                ui.strong("Logical");
                ui.strong("Physical");
                ui.strong("Files");
                ui.strong("Flags");
            });
            let Some(prepared) = prepared else {
                ui.label("Updating results…");
                return;
            };
            let visible = &prepared.table_entries;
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
                            self.set_zoom_root(Some(node.parent().unwrap_or(tree.root())));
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
        if self.tree.is_none() {
            return;
        }
        let filtered_key = FilteredCacheKey {
            tree_generation: self.tree_generation,
            filter: self.filter,
        };
        if let Some(prepared) = self
            .prepared_rows
            .as_ref()
            .filter(|prepared| prepared.filtered_key == filtered_key)
        {
            draw_extension_legend(ui, &prepared.extension_stats);
        } else {
            ui.label("Updating results…");
        }
        ui.separator();
        self.draw_treemap(ui);
    }

    fn draw_treemap(&mut self, ui: &mut egui::Ui) {
        let Some(tree) = self.tree.as_ref().map(Arc::clone) else {
            return;
        };
        let Some(mut zoom_root) = self.zoom_root else {
            return;
        };
        let filtered_key = FilteredCacheKey {
            tree_generation: self.tree_generation,
            filter: self.filter,
        };
        let focus_target = self.selected.filter(|id| {
            *id != zoom_root
                && tree
                    .node(*id)
                    .is_some_and(|node| node.kind() == NodeKind::Directory)
        });
        let mut requested_focus = None;
        ui.horizontal(|ui| {
            ui.add(egui::Slider::new(&mut self.treemap_zoom, 1.0..=32.0).text("Zoom"));
            if let Some(id) = focus_target {
                if ui.button("Focus directory").clicked() {
                    requested_focus = Some(id);
                }
            }
            if ui.button("Fit").clicked() {
                self.fit_treemap();
            }
            if let Some(prepared) = self.prepared_geometry.as_ref().filter(|prepared| {
                prepared.key.filtered == filtered_key && prepared.key.scope == zoom_root
            }) {
                ui.label(format!("{} blocks", prepared.candidates.len()));
            }
        });
        if let Some(id) = requested_focus {
            self.set_zoom_root(Some(id));
            zoom_root = id;
        }
        let available = ui.available_size().max(egui::vec2(1.0, 1.0));
        let (canvas, _) = ui.allocate_exact_size(available, egui::Sense::hover());
        ui.painter()
            .rect_filled(canvas, 0.0, ui.visuals().extreme_bg_color);
        let geometry_key = GeometryCacheKey {
            filtered: FilteredCacheKey {
                tree_generation: self.tree_generation,
                filter: self.filter,
            },
            scope: zoom_root,
            canvas_size_bits: [canvas.width().to_bits(), canvas.height().to_bits()],
        };
        self.request_view_preparation(zoom_root, canvas.size());
        let geometry = self
            .prepared_geometry
            .as_ref()
            .filter(|prepared| prepared.key == geometry_key)
            .map(Arc::clone);
        let Some(geometry) = geometry else {
            ui.ctx().request_repaint_after(Duration::from_millis(20));
            ui.painter().text(
                canvas.center(),
                egui::Align2::CENTER_CENTER,
                "Updating treemap…",
                egui::FontId::proportional(14.0),
                ui.visuals().text_color(),
            );
            return;
        };
        let response = ui.interact(
            canvas,
            ui.make_persistent_id("treemap-canvas"),
            egui::Sense::click_and_drag(),
        );
        if response.dragged() {
            self.treemap_pan += response.drag_delta();
        }
        let scale = self.treemap_zoom;
        let painter = ui.painter().with_clip_rect(canvas);
        if self.selected == Some(zoom_root) {
            painter.rect_stroke(
                canvas,
                0.0,
                egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
                egui::StrokeKind::Inside,
            );
        }

        for item in &geometry.layout {
            let id = NodeId(item.id);
            let Some(node) = tree.node(id) else { continue };
            let rect = layout_to_canvas_rect(canvas, item.rect, scale, self.treemap_pan);
            let color = node_color(&tree, node);
            painter.rect_filled(rect.shrink(1.0), 2.0, color);
            if self.selected == Some(id) {
                painter.rect_stroke(
                    rect.shrink(1.0),
                    2.0,
                    egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
                    egui::StrokeKind::Inside,
                );
            }
            let show_label = if node.kind() == NodeKind::Directory {
                rect.width() > 80.0 && rect.height() > 100.0
            } else {
                rect.width() > 52.0 && rect.height() > 24.0
            };
            if show_label {
                let label = if node.kind() == NodeKind::Directory {
                    format!(
                        "{} · {}",
                        node.name().to_string_lossy(),
                        exact_size_label(node.logical_size())
                    )
                } else {
                    format!(
                        "{}\n{}",
                        node.name().to_string_lossy(),
                        exact_size_label(node.logical_size())
                    )
                };
                painter.text(
                    if node.kind() == NodeKind::Directory {
                        rect.left_top() + egui::vec2(4.0, 2.0)
                    } else {
                        rect.center()
                    },
                    if node.kind() == NodeKind::Directory {
                        egui::Align2::LEFT_TOP
                    } else {
                        egui::Align2::CENTER_CENTER
                    },
                    label,
                    egui::FontId::proportional(12.0),
                    egui::Color32::WHITE,
                );
            }
        }
        let hovered = response.hover_pos().and_then(|position| {
            let [x, y] = canvas_to_treemap_point(canvas, position, scale, self.treemap_pan);
            geometry
                .hit_index
                .hit_test(&geometry.layout, x, y)
                .map(|index| NodeId(geometry.layout[index].id))
        });
        if response.clicked() {
            if let Some(id) = hovered {
                self.activate_treemap_entry(id, false);
            }
        }
        if response.double_clicked() {
            if let Some(id) = hovered {
                self.activate_treemap_entry(id, true);
            }
        }
        if let Some(id) = hovered {
            if let Some(node) = tree.node(id) {
                response.on_hover_ui(|ui| {
                    ui.strong(node.name().to_string_lossy());
                    if let Some(path) = tree.path(id) {
                        ui.label(path.display().to_string());
                    }
                    ui.label(format!(
                        "Logical: {} ({} bytes) · Physical: {} ({} bytes)",
                        format_size(node.logical_size()),
                        node.logical_size(),
                        format_size(node.physical_size()),
                        node.physical_size()
                    ));
                });
            }
        }
    }
}

fn next_generation(generation: u64) -> u64 {
    generation
        .checked_add(1)
        .expect("generation counter exhausted")
}

fn layout_to_canvas_rect(
    canvas: egui::Rect,
    layout_rect: LayoutRect,
    scale: f32,
    pan: egui::Vec2,
) -> egui::Rect {
    let origin = canvas.center() + pan - canvas.size() * (scale * 0.5);
    egui::Rect::from_min_size(
        origin + egui::vec2(layout_rect.x as f32, layout_rect.y as f32) * scale,
        egui::vec2(layout_rect.width as f32, layout_rect.height as f32) * scale,
    )
}

fn canvas_to_treemap_point(
    canvas: egui::Rect,
    pointer: egui::Pos2,
    scale: f32,
    pan: egui::Vec2,
) -> [f64; 2] {
    let point = (pointer - canvas.center() - pan) / scale + canvas.size() * 0.5;
    [f64::from(point.x), f64::from(point.y)]
}

fn extension_legend_max_height(available_height: f32) -> f32 {
    (available_height - MIN_TREEMAP_HEIGHT).clamp(0.0, MAX_EXTENSION_LEGEND_HEIGHT)
}

fn draw_extension_legend(ui: &mut egui::Ui, stats: &[(String, ExtensionStats)]) {
    egui::ScrollArea::vertical()
        .id_salt("extension-legend")
        .max_height(extension_legend_max_height(ui.available_height()))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (extension, stats) in stats {
                    let color = extension_color(extension);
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
        });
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

fn table_entries(
    tree: &ArenaTree,
    view: &FilteredView,
    query: &str,
    column: SortColumn,
    direction: SortDirection,
) -> Vec<NodeId> {
    let query = query.to_lowercase();
    struct SortEntry {
        id: NodeId,
        name: String,
        path: PathBuf,
        logical_size: u64,
        physical_size: u64,
        file_count: u64,
    }

    let mut entries = view
        .visible
        .iter()
        .filter_map(|id| {
            let node = tree.node(*id)?;
            let name = node.name().to_string_lossy().to_lowercase();
            let path = tree.path(*id)?;
            let path_lowercase = (!query.is_empty()).then(|| path.to_string_lossy().to_lowercase());
            if !query.is_empty()
                && !name.contains(&query)
                && !path_lowercase
                    .as_ref()
                    .is_some_and(|path| path.contains(&query))
            {
                return None;
            }
            Some(SortEntry {
                id: *id,
                name,
                path,
                logical_size: node.logical_size(),
                physical_size: node.physical_size(),
                file_count: node.file_count(),
            })
        })
        .collect::<Vec<_>>();

    entries.sort_by(|a, b| {
        let ordering = match column {
            SortColumn::Name => a.name.cmp(&b.name),
            SortColumn::LogicalSize => a.logical_size.cmp(&b.logical_size),
            SortColumn::PhysicalSize => a.physical_size.cmp(&b.physical_size),
            SortColumn::FileCount => a.file_count.cmp(&b.file_count),
        };
        let ordering = match direction {
            SortDirection::Ascending => ordering,
            SortDirection::Descending => ordering.reverse(),
        };
        ordering.then_with(|| a.path.cmp(&b.path))
    });
    entries.into_iter().map(|entry| entry.id).collect()
}

fn prepare_view(request: FilterPreparationRequest) -> PreparedFilterView {
    let filtered_key = FilteredCacheKey {
        tree_generation: request.tree_generation,
        filter: request.filter,
    };
    let geometry_key = GeometryCacheKey {
        filtered: filtered_key,
        scope: request.zoom_root,
        canvas_size_bits: request.canvas_size_bits,
    };
    let table_key = TableCacheKey {
        filtered: filtered_key,
        query: request.query.clone(),
        sort_column: request.sort_column,
        sort_direction: request.sort_direction,
    };
    let reusable_filter = request
        .reusable_rows
        .as_ref()
        .filter(|prepared| prepared.filtered_key == filtered_key);
    let filtered_view = reusable_filter.map_or_else(
        || Arc::new(build_filtered_view(&request.tree, request.filter)),
        |prepared| Arc::clone(&prepared.filtered_view),
    );
    let extension_stats = reusable_filter.map_or_else(
        || Arc::new(filtered_extension_stats(&request.tree, &filtered_view)),
        |prepared| Arc::clone(&prepared.extension_stats),
    );
    let table_entries = request
        .reusable_rows
        .as_ref()
        .filter(|prepared| prepared.table_key == table_key)
        .map_or_else(
            || {
                Arc::new(table_entries(
                    &request.tree,
                    &filtered_view,
                    &table_key.query,
                    table_key.sort_column,
                    table_key.sort_direction,
                ))
            },
            |prepared| Arc::clone(&prepared.table_entries),
        );
    let geometry = request
        .reusable_geometry
        .as_ref()
        .filter(|prepared| prepared.key == geometry_key)
        .map_or_else(
            || {
                let candidates = treemap_candidates(
                    &request.tree,
                    &filtered_view,
                    request.filter,
                    request.zoom_root,
                );
                let bounds = LayoutRect {
                    x: 0.0,
                    y: 0.0,
                    width: f64::from(f32::from_bits(request.canvas_size_bits[0])),
                    height: f64::from(f32::from_bits(request.canvas_size_bits[1])),
                };
                let layout = layout_treemap(&request.tree, &candidates, request.zoom_root, bounds);
                debug_assert_eq!(candidates.len(), layout.len());
                let hit_index = TreemapHitIndex::new(&layout);
                Arc::new(PreparedGeometry {
                    key: geometry_key,
                    layout,
                    candidates,
                    hit_index,
                })
            },
            Arc::clone,
        );
    let generation = request.generation;
    PreparedFilterView {
        generation,
        table_key: table_key.clone(),
        geometry_key,
        rows: Arc::new(PreparedRows {
            filtered_key,
            table_key,
            filtered_view,
            table_entries,
            extension_stats,
        }),
        geometry,
    }
}

fn breadcrumb_nodes(tree: &ArenaTree, mut node_id: NodeId) -> Vec<NodeId> {
    let mut ancestors = Vec::new();
    loop {
        ancestors.push(node_id);
        let Some(parent) = tree.node(node_id).and_then(|node| node.parent()) else {
            break;
        };
        node_id = parent;
    }
    ancestors.reverse();
    ancestors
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
    if tree.node(zoom_root).is_none() {
        return Vec::new();
    }

    let mut included = HashSet::new();
    let selected_nodes = match filter {
        ActiveFilter::All => view.content.iter().copied().collect::<Vec<_>>(),
        ActiveFilter::LargestFiles => view.content.iter().copied().collect::<Vec<_>>(),
        ActiveFilter::DevCaches => view.visible.iter().copied().collect::<Vec<_>>(),
    };
    for id in selected_nodes {
        let Some(node) = tree.node(id) else { continue };
        if filter == ActiveFilter::LargestFiles && node.kind() != NodeKind::File {
            continue;
        }
        if !is_descendant_or_self(tree, id, zoom_root) || id == zoom_root {
            continue;
        }
        included.insert(id);
        if filter == ActiveFilter::LargestFiles {
            let mut parent = node.parent();
            while let Some(parent_id) = parent {
                if parent_id == zoom_root {
                    break;
                }
                included.insert(parent_id);
                parent = tree.node(parent_id).and_then(|node| node.parent());
            }
        }
    }

    let mut weights = vec![0_u64; tree.nodes().len()];
    for node in tree.nodes().iter().rev() {
        if included.contains(&node.id()) {
            weights[node.id().0] = if node.kind() == NodeKind::Directory {
                node.children()
                    .iter()
                    .filter(|child| included.contains(child))
                    .map(|child| weights[child.0])
                    .sum()
            } else {
                node.logical_size()
            };
        }
    }

    tree.nodes()
        .iter()
        .filter(|node| included.contains(&node.id()))
        .map(|node| WeightedItem {
            id: node.id().0,
            value: treemap_weight(weights[node.id().0]),
        })
        .collect()
}

fn layout_treemap(
    tree: &ArenaTree,
    candidates: &[WeightedItem],
    zoom_root: NodeId,
    bounds: LayoutRect,
) -> Vec<LayoutItem> {
    let candidate_ids = candidates
        .iter()
        .map(|candidate| NodeId(candidate.id))
        .collect::<HashSet<_>>();
    let mut layout = Vec::with_capacity(candidates.len());
    append_treemap_region(tree, zoom_root, bounds, &candidate_ids, &mut layout);
    layout
}

fn append_treemap_region(
    tree: &ArenaTree,
    parent_id: NodeId,
    bounds: LayoutRect,
    candidate_ids: &HashSet<NodeId>,
    layout: &mut Vec<LayoutItem>,
) {
    let Some(parent) = tree.node(parent_id) else {
        return;
    };
    let children = parent
        .children()
        .iter()
        .copied()
        .filter(|id| candidate_ids.contains(id))
        .filter_map(|id| {
            tree.node(id).map(|node| WeightedItem {
                id: id.0,
                value: treemap_weight(node.logical_size()),
            })
        })
        .collect::<Vec<_>>();
    let capped_children = cap_sibling_areas(&children);
    for region in squarify(&capped_children, bounds) {
        layout.push(region);
        let child_id = NodeId(region.id);
        if tree
            .node(child_id)
            .is_some_and(|node| node.kind() == NodeKind::Directory)
        {
            append_treemap_region(
                tree,
                child_id,
                directory_content_rect(region.rect),
                candidate_ids,
                layout,
            );
        }
    }
}

fn cap_sibling_areas(items: &[WeightedItem]) -> Vec<WeightedItem> {
    if items.len() < 2 {
        return items.to_vec();
    }
    let cap = if items.len() == 2 { 0.5 } else { 1.0 / 3.0 };
    let max_value = items.iter().map(|item| item.value).fold(0.0_f64, f64::max);
    let normalized = items
        .iter()
        .map(|item| item.value / max_value)
        .collect::<Vec<_>>();
    let mut areas = vec![0.0; items.len()];
    let mut active = vec![true; items.len()];
    let mut remaining_area = 1.0;

    loop {
        let remaining_weight = normalized
            .iter()
            .zip(&active)
            .filter_map(|(weight, active)| active.then_some(*weight))
            .sum::<f64>();
        let mut capped_any = false;
        for index in 0..items.len() {
            if active[index] && remaining_area * normalized[index] / remaining_weight > cap {
                areas[index] = cap;
                active[index] = false;
                remaining_area -= cap;
                capped_any = true;
            }
        }
        if !capped_any {
            for index in 0..items.len() {
                if active[index] {
                    areas[index] = remaining_area * normalized[index] / remaining_weight;
                }
            }
            break;
        }
    }

    items
        .iter()
        .zip(areas)
        .map(|(item, value)| WeightedItem { id: item.id, value })
        .collect()
}

fn directory_content_rect(rect: LayoutRect) -> LayoutRect {
    let inset = rect.width.min(rect.height).mul_add(0.05, 0.0).min(2.0);
    let header = (rect.height * 0.15).min(14.0);
    LayoutRect {
        x: rect.x + inset,
        y: rect.y + inset + header,
        width: (rect.width - inset * 2.0).max(f64::MIN_POSITIVE),
        height: (rect.height - inset * 2.0 - header).max(f64::MIN_POSITIVE),
    }
}

fn treemap_weight(bytes: u64) -> f64 {
    bytes.max(1) as f64
}

fn exact_size_label(bytes: u64) -> String {
    format!("{bytes} B")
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
        let (sender, _receiver) = mpsc::sync_channel(4096);
        scan_path(path, &AtomicBool::new(false), &sender).unwrap()
    }

    #[test]
    fn stale_filter_preparation_cannot_replace_the_current_view() {
        let mut app = RustyDirectoriesApp::default();
        app.tree_generation = 7;
        app.preparation_generation = 11;
        app.filter = ActiveFilter::DevCaches;
        app.requested_geometry_key = Some(GeometryCacheKey {
            filtered: FilteredCacheKey {
                tree_generation: 7,
                filter: ActiveFilter::DevCaches,
            },
            scope: NodeId(0),
            canvas_size_bits: [100.0_f32.to_bits(), 80.0_f32.to_bits()],
        });
        let make_prepared = |generation, filter, id| {
            let filtered_key = FilteredCacheKey {
                tree_generation: 7,
                filter,
            };
            let table_key = TableCacheKey {
                filtered: filtered_key,
                query: String::new(),
                sort_column: SortColumn::Name,
                sort_direction: SortDirection::Ascending,
            };
            let geometry_key = GeometryCacheKey {
                filtered: filtered_key,
                scope: NodeId(0),
                canvas_size_bits: [100.0_f32.to_bits(), 80.0_f32.to_bits()],
            };
            PreparedFilterView {
                generation,
                table_key: table_key.clone(),
                geometry_key,
                rows: Arc::new(PreparedRows {
                    filtered_key,
                    table_key,
                    filtered_view: Arc::new(FilteredView {
                        visible: vec![id],
                        content: HashSet::from([id]),
                        cache_roots: Vec::new(),
                    }),
                    table_entries: Arc::new(vec![id]),
                    extension_stats: Arc::new(Vec::new()),
                }),
                geometry: Arc::new(PreparedGeometry {
                    key: geometry_key,
                    candidates: Vec::new(),
                    layout: Vec::new(),
                    hit_index: TreemapHitIndex::new(&[]),
                }),
            }
        };
        let stale = PreparedFilterView {
            ..make_prepared(10, ActiveFilter::All, NodeId(1))
        };
        assert!(!app.install_prepared_filter(stale));
        assert!(app.filtered_view.visible.is_empty());

        let current = make_prepared(11, ActiveFilter::DevCaches, NodeId(2));
        assert!(app.install_prepared_filter(current));
        assert_eq!(app.filtered_view.visible, [NodeId(2)]);
    }

    #[test]
    fn row_preparation_reuses_filter_and_extension_caches_across_searches() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path().join("alpha.txt"), b"alpha").unwrap();
        write(temp.path().join("beta.bin"), b"beta").unwrap();
        write(temp.path().join("empty.log"), b"").unwrap();
        let tree = Arc::new(scan_temp_tree(temp.path()));
        let canvas_size_bits = [100.0_f32.to_bits(), 80.0_f32.to_bits()];
        let zoom_root = tree.root();
        let first = prepare_view(FilterPreparationRequest {
            generation: 1,
            tree_generation: 4,
            filter: ActiveFilter::All,
            query: String::new(),
            sort_column: SortColumn::Name,
            sort_direction: SortDirection::Ascending,
            zoom_root,
            canvas_size_bits,
            tree: Arc::clone(&tree),
            reusable_rows: None,
            reusable_geometry: None,
        });
        let searched = prepare_view(FilterPreparationRequest {
            generation: 2,
            tree_generation: 4,
            filter: ActiveFilter::All,
            query: "alpha".to_owned(),
            sort_column: SortColumn::Name,
            sort_direction: SortDirection::Ascending,
            zoom_root,
            canvas_size_bits,
            tree: Arc::clone(&tree),
            reusable_rows: Some(Arc::clone(&first.rows)),
            reusable_geometry: Some(Arc::clone(&first.geometry)),
        });

        assert!(Arc::ptr_eq(
            &first.rows.filtered_view,
            &searched.rows.filtered_view
        ));
        assert!(Arc::ptr_eq(
            &first.rows.extension_stats,
            &searched.rows.extension_stats
        ));
        assert!(Arc::ptr_eq(&first.geometry, &searched.geometry));
        assert_eq!(first.geometry.candidates.len(), 3);
        assert_eq!(first.geometry.layout.len(), 3);
        assert!(!Arc::ptr_eq(
            &first.rows.table_entries,
            &searched.rows.table_entries
        ));
        assert_eq!(searched.rows.table_entries.len(), 1);

        let unchanged = prepare_view(FilterPreparationRequest {
            generation: 3,
            tree_generation: 4,
            filter: ActiveFilter::All,
            query: "alpha".to_owned(),
            sort_column: SortColumn::Name,
            sort_direction: SortDirection::Ascending,
            zoom_root,
            canvas_size_bits,
            tree: Arc::clone(&tree),
            reusable_rows: Some(Arc::clone(&searched.rows)),
            reusable_geometry: Some(Arc::clone(&searched.geometry)),
        });
        assert!(Arc::ptr_eq(
            &searched.rows.table_entries,
            &unchanged.rows.table_entries
        ));

        let resized = prepare_view(FilterPreparationRequest {
            generation: 4,
            tree_generation: 4,
            filter: ActiveFilter::All,
            query: "alpha".to_owned(),
            sort_column: SortColumn::Name,
            sort_direction: SortDirection::Ascending,
            zoom_root,
            canvas_size_bits: [200.0_f32.to_bits(), 80.0_f32.to_bits()],
            tree: Arc::clone(&tree),
            reusable_rows: Some(Arc::clone(&unchanged.rows)),
            reusable_geometry: Some(Arc::clone(&unchanged.geometry)),
        });
        assert!(!Arc::ptr_eq(&unchanged.geometry, &resized.geometry));
        let layout_area = resized
            .geometry
            .layout
            .iter()
            .map(|item| item.rect.width * item.rect.height)
            .sum::<f64>();
        assert!((layout_area - 16_000.0).abs() < 1e-6);

        let scoped = prepare_view(FilterPreparationRequest {
            generation: 5,
            tree_generation: 4,
            filter: ActiveFilter::All,
            query: "alpha".to_owned(),
            sort_column: SortColumn::Name,
            sort_direction: SortDirection::Ascending,
            zoom_root: NodeId(1),
            canvas_size_bits: [200.0_f32.to_bits(), 80.0_f32.to_bits()],
            tree,
            reusable_rows: Some(Arc::clone(&resized.rows)),
            reusable_geometry: Some(Arc::clone(&resized.geometry)),
        });
        assert!(!Arc::ptr_eq(&resized.geometry, &scoped.geometry));
        assert!(scoped.geometry.layout.is_empty());
    }

    #[test]
    fn viewport_changes_reuse_geometry_requests_but_resize_and_scope_do_not() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path().join("one.txt"), b"one").unwrap();
        write(temp.path().join("two.txt"), b"two").unwrap();
        let tree = Arc::new(scan_temp_tree(temp.path()));
        let root = tree.root();
        let nested_scope = tree.node(root).unwrap().children()[0];
        let mut app = RustyDirectoriesApp {
            tree: Some(tree),
            tree_generation: 1,
            zoom_root: Some(root),
            ..RustyDirectoriesApp::default()
        };

        app.request_view_preparation(root, egui::vec2(100.0, 80.0));
        let initial_generation = app.preparation_generation;
        let initial_key = app.requested_geometry_key;
        app.treemap_zoom = 8.0;
        app.treemap_pan = egui::vec2(45.0, -30.0);
        app.request_view_preparation(root, egui::vec2(100.0, 80.0));
        assert_eq!(app.preparation_generation, initial_generation);
        assert!(app.requested_geometry_key == initial_key);

        app.request_view_preparation(root, egui::vec2(200.0, 80.0));
        assert!(app.preparation_generation > initial_generation);
        let resized_generation = app.preparation_generation;
        app.request_view_preparation(nested_scope, egui::vec2(200.0, 80.0));
        assert!(app.preparation_generation > resized_generation);
    }

    #[test]
    #[ignore = "repeatable 100,000-entry result-view benchmark"]
    fn large_result_view_benchmark_100k() {
        use std::time::Instant;

        const FILE_COUNT: usize = 100_000;
        const GROUP_COUNT: usize = 100;
        const SUBGROUP_COUNT: usize = 10;
        let temp = tempfile::tempdir().unwrap();
        let fixture_started = Instant::now();
        for group in 0..GROUP_COUNT {
            for subgroup in 0..SUBGROUP_COUNT {
                create_dir_all(
                    temp.path()
                        .join(format!("group-{group:03}/subgroup-{subgroup:02}")),
                )
                .unwrap();
            }
        }
        for index in 0..FILE_COUNT {
            let extension = index % 32;
            write(
                temp.path().join(format!(
                    "group-{:03}/subgroup-{:02}/entry-{index:06}.t{extension:02}",
                    index % GROUP_COUNT,
                    (index / GROUP_COUNT) % SUBGROUP_COUNT
                )),
                b"x",
            )
            .unwrap();
        }
        let fixture_elapsed = fixture_started.elapsed();

        let scan_started = Instant::now();
        let tree = Arc::new(scan_temp_tree(temp.path()));
        let scan_elapsed = scan_started.elapsed();
        let expected_directory_count = GROUP_COUNT + GROUP_COUNT * SUBGROUP_COUNT;
        assert_eq!(
            tree.nodes().len(),
            FILE_COUNT + expected_directory_count + 1
        );

        let canvas_size_bits = [800.0_f32.to_bits(), 600.0_f32.to_bits()];
        let preparation_started = Instant::now();
        let prepared = prepare_view(FilterPreparationRequest {
            generation: 1,
            tree_generation: 1,
            filter: ActiveFilter::All,
            query: String::new(),
            sort_column: SortColumn::Name,
            sort_direction: SortDirection::Ascending,
            zoom_root: tree.root(),
            canvas_size_bits,
            tree: Arc::clone(&tree),
            reusable_rows: None,
            reusable_geometry: None,
        });
        let preparation_elapsed = preparation_started.elapsed();
        assert_eq!(prepared.rows.table_entries.len(), tree.nodes().len());
        assert_eq!(prepared.rows.extension_stats.len(), 32);
        assert_eq!(prepared.geometry.candidates.len(), tree.nodes().len() - 1);
        assert_eq!(
            prepared
                .geometry
                .candidates
                .iter()
                .filter(|candidate| {
                    tree.node(NodeId(candidate.id))
                        .is_some_and(|node| node.kind() == NodeKind::File)
                })
                .count(),
            FILE_COUNT
        );
        assert_eq!(
            prepared
                .geometry
                .candidates
                .iter()
                .filter(|candidate| {
                    tree.node(NodeId(candidate.id))
                        .is_some_and(|node| node.kind() == NodeKind::Directory)
                })
                .count(),
            expected_directory_count
        );
        assert_eq!(
            prepared.geometry.layout.len(),
            prepared.geometry.candidates.len()
        );
        assert_eq!(exact_size_label(1), "1 B");

        let mut layout_by_id = vec![None; tree.nodes().len()];
        for item in &prepared.geometry.layout {
            layout_by_id[item.id] = Some(item.rect);
        }
        let root_bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        };
        let mut capped_parent_count = 0;
        for parent in tree
            .nodes()
            .iter()
            .filter(|node| node.kind() == NodeKind::Directory)
        {
            let children = parent
                .children()
                .iter()
                .filter_map(|id| layout_by_id[id.0])
                .collect::<Vec<_>>();
            if children.len() < 2 {
                continue;
            }
            let parent_bounds = if parent.id() == tree.root() {
                root_bounds
            } else {
                directory_content_rect(layout_by_id[parent.id().0].unwrap())
            };
            let max_area = if children.len() == 2 { 0.5 } else { 1.0 / 3.0 };
            for child in children {
                assert!(
                    rect_area(child)
                        <= rect_area(parent_bounds) * max_area + rect_area(parent_bounds) * 1e-9
                );
            }
            capped_parent_count += 1;
        }
        assert_eq!(capped_parent_count, expected_directory_count + 1);

        let focus_directory = tree.node(tree.root()).unwrap().children()[0];
        let focus_candidates = treemap_candidates(
            &tree,
            &prepared.rows.filtered_view,
            ActiveFilter::All,
            focus_directory,
        );
        assert_eq!(
            focus_candidates.len(),
            SUBGROUP_COUNT + FILE_COUNT / GROUP_COUNT
        );
        let focus_layout = layout_treemap(&tree, &focus_candidates, focus_directory, root_bounds);
        assert_eq!(focus_layout.len(), focus_candidates.len());

        let cached_started = Instant::now();
        let unchanged = prepare_view(FilterPreparationRequest {
            generation: 2,
            tree_generation: 1,
            filter: ActiveFilter::All,
            query: String::new(),
            sort_column: SortColumn::Name,
            sort_direction: SortDirection::Ascending,
            zoom_root: tree.root(),
            canvas_size_bits,
            tree: Arc::clone(&tree),
            reusable_rows: Some(Arc::clone(&prepared.rows)),
            reusable_geometry: Some(Arc::clone(&prepared.geometry)),
        });
        let cached_elapsed = cached_started.elapsed();
        assert!(Arc::ptr_eq(
            &prepared.rows.table_entries,
            &unchanged.rows.table_entries
        ));
        assert!(Arc::ptr_eq(&prepared.geometry, &unchanged.geometry));

        let canvas = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let zoom = 512.0;
        let redraw_started = Instant::now();
        let mut reachable_files = 0;
        let mut reachable_directories = 0;
        for item in &prepared.geometry.layout {
            let node = tree.node(NodeId(item.id)).unwrap();
            let local_x = item.rect.x + item.rect.width / 2.0;
            let local_y = if node.kind() == NodeKind::Directory {
                let inset = item
                    .rect
                    .width
                    .min(item.rect.height)
                    .mul_add(0.05, 0.0)
                    .min(2.0);
                let header = (item.rect.height * 0.15).min(14.0);
                item.rect.y + inset + header / 2.0
            } else {
                item.rect.y + item.rect.height / 2.0
            };
            let pan = egui::vec2(
                (f64::from(canvas.width()) / 2.0 - local_x) as f32 * zoom,
                (f64::from(canvas.height()) / 2.0 - local_y) as f32 * zoom,
            );
            let screen = layout_to_canvas_rect(
                canvas,
                LayoutRect {
                    x: local_x,
                    y: local_y,
                    width: 0.0,
                    height: 0.0,
                },
                zoom,
                pan,
            )
            .center();
            let [x, y] = canvas_to_treemap_point(canvas, screen, zoom, pan);
            if prepared
                .geometry
                .hit_index
                .hit_test(&prepared.geometry.layout, x, y)
                .is_some_and(|hit| prepared.geometry.layout[hit].id == item.id)
            {
                match node.kind() {
                    NodeKind::File => reachable_files += 1,
                    NodeKind::Directory => reachable_directories += 1,
                    NodeKind::Link => {}
                }
            }
        }
        let redraw_elapsed = redraw_started.elapsed();
        assert_eq!(reachable_files, FILE_COUNT);
        assert_eq!(reachable_directories, expected_directory_count);

        println!(
            "100k result view: fixture={fixture_elapsed:?}, scan={scan_elapsed:?}, \
             full_prepare={preparation_elapsed:?}, unchanged_cache={cached_elapsed:?}, \
             canvas_hit_test={redraw_elapsed:?}, reachable_files={reachable_files}/{FILE_COUNT}, \
             reachable_directories={reachable_directories}/{expected_directory_count}, \
             capped_parents={capped_parent_count}, focused_scope={}",
            focus_candidates.len()
        );
    }

    #[test]
    fn treemap_hit_testing_uses_half_open_rectangle_edges() {
        let layout = [
            LayoutItem {
                id: 10,
                rect: LayoutRect {
                    x: 0.0,
                    y: 0.0,
                    width: 5.0,
                    height: 10.0,
                },
            },
            LayoutItem {
                id: 20,
                rect: LayoutRect {
                    x: 5.0,
                    y: 0.0,
                    width: 5.0,
                    height: 10.0,
                },
            },
        ];
        let index = TreemapHitIndex::new(&layout);
        assert_eq!(index.hit_test(&layout, 0.0, 5.0), Some(0));
        assert_eq!(index.hit_test(&layout, 5.0, 5.0), Some(1));
        assert_eq!(index.hit_test(&layout, 10.0, 5.0), None);
        assert_eq!(index.hit_test(&layout, 5.0, 10.0), None);
    }

    #[test]
    fn nested_hit_testing_prefers_files_and_keeps_directory_headers_selectable() {
        let layout = [
            LayoutItem {
                id: 10,
                rect: LayoutRect {
                    x: 0.0,
                    y: 0.0,
                    width: 10.0,
                    height: 10.0,
                },
            },
            LayoutItem {
                id: 11,
                rect: LayoutRect {
                    x: 1.0,
                    y: 3.0,
                    width: 4.0,
                    height: 5.0,
                },
            },
            LayoutItem {
                id: 12,
                rect: LayoutRect {
                    x: 5.0,
                    y: 3.0,
                    width: 4.0,
                    height: 5.0,
                },
            },
        ];
        let index = TreemapHitIndex::new(&layout);
        assert_eq!(layout[index.hit_test(&layout, 2.0, 4.0).unwrap()].id, 11);
        assert_eq!(layout[index.hit_test(&layout, 5.0, 4.0).unwrap()].id, 12);
        assert_eq!(layout[index.hit_test(&layout, 2.0, 1.0).unwrap()].id, 10);
        assert_eq!(exact_size_label(12_345), "12345 B");
    }

    #[test]
    fn zoom_and_pan_transform_can_reach_every_treemap_block() {
        let candidates = (0..100)
            .map(|id| WeightedItem {
                id,
                value: (id + 1) as f64,
            })
            .collect::<Vec<_>>();
        let bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 240.0,
        };
        let layout = squarify(&candidates, bounds);
        let hit_index = TreemapHitIndex::new(&layout);
        let canvas = egui::Rect::from_min_size(
            egui::pos2(50.0, 70.0),
            egui::vec2(bounds.width as f32, bounds.height as f32),
        );
        assert_eq!(layout.len(), candidates.len());
        for (scale, pan) in [
            (1.0, egui::Vec2::ZERO),
            (4.0, egui::vec2(35.0, -27.0)),
            (16.0, egui::vec2(-110.0, 95.0)),
        ] {
            for item in &layout {
                let screen = layout_to_canvas_rect(canvas, item.rect, scale, pan).center();
                let [x, y] = canvas_to_treemap_point(canvas, screen, scale, pan);
                let hit = hit_index
                    .hit_test(&layout, x, y)
                    .map(|index| layout[index].id);
                assert_eq!(hit, Some(item.id));
            }
        }
    }

    #[test]
    fn treemap_selection_and_directory_double_click_preserve_navigation() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("sub");
        create_dir_all(&directory).unwrap();
        write(directory.join("file.txt"), b"data").unwrap();
        let tree = Arc::new(scan_temp_tree(temp.path()));
        let root = tree.root();
        let dir_id = tree
            .nodes()
            .iter()
            .find(|node| node.name() == OsStr::new("sub"))
            .unwrap()
            .id();
        let file_id = tree
            .nodes()
            .iter()
            .find(|node| node.name() == OsStr::new("file.txt"))
            .unwrap()
            .id();
        let mut app = RustyDirectoriesApp {
            tree: Some(tree),
            zoom_root: Some(root),
            treemap_zoom: 4.0,
            treemap_pan: egui::vec2(30.0, -20.0),
            ..RustyDirectoriesApp::default()
        };

        app.activate_treemap_entry(file_id, false);
        assert_eq!(app.selected, Some(file_id));
        assert_eq!(app.zoom_root, Some(root));

        app.activate_treemap_entry(dir_id, true);
        assert_eq!(app.selected, Some(dir_id));
        assert_eq!(app.zoom_root, Some(dir_id));
        assert_eq!(app.treemap_zoom, 1.0);
        assert_eq!(app.treemap_pan, egui::Vec2::ZERO);
    }

    #[test]
    fn focusing_a_directory_lays_out_all_descendants_for_inspection() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("sub");
        create_dir_all(directory.join("deep")).unwrap();
        write(directory.join("root.txt"), b"root").unwrap();
        write(directory.join("deep/nested.txt"), b"nested").unwrap();
        write(temp.path().join("sibling.txt"), b"sibling").unwrap();
        let tree = Arc::new(scan_temp_tree(temp.path()));
        let root = tree.root();
        let subdirectory = tree
            .nodes()
            .iter()
            .find(|node| node.name() == OsStr::new("sub"))
            .unwrap()
            .id();
        let view = build_filtered_view(&tree, ActiveFilter::All);
        let mut app = RustyDirectoriesApp {
            tree: Some(Arc::clone(&tree)),
            zoom_root: Some(root),
            treemap_zoom: 12.0,
            treemap_pan: egui::vec2(90.0, -40.0),
            ..RustyDirectoriesApp::default()
        };

        app.activate_treemap_entry(subdirectory, true);
        assert_eq!(app.zoom_root, Some(subdirectory));
        assert_eq!(app.treemap_zoom, 1.0);
        assert_eq!(app.treemap_pan, egui::Vec2::ZERO);

        let candidates = treemap_candidates(&tree, &view, ActiveFilter::All, subdirectory);
        let layout = layout_treemap(
            &tree,
            &candidates,
            subdirectory,
            LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 600.0,
                height: 400.0,
            },
        );
        let file_ids = tree
            .nodes()
            .iter()
            .filter(|node| {
                node.kind() == NodeKind::File
                    && is_descendant_or_self(&tree, node.id(), subdirectory)
                    && node.id() != subdirectory
            })
            .map(|node| node.id())
            .collect::<HashSet<_>>();
        assert_eq!(file_ids.len(), 2);
        assert_eq!(layout.len(), candidates.len());
        let hit_index = TreemapHitIndex::new(&layout);
        for file_id in file_ids {
            let file = layout.iter().find(|item| item.id == file_id.0).unwrap();
            let hit = hit_index
                .hit_test(
                    &layout,
                    file.rect.x + file.rect.width / 2.0,
                    file.rect.y + file.rect.height / 2.0,
                )
                .map(|index| NodeId(layout[index].id));
            assert_eq!(hit, Some(file_id));
        }
    }

    #[test]
    fn long_extension_legends_leave_a_usable_treemap_at_multiple_heights() {
        let stats = (0..100)
            .map(|index| {
                let extension = format!("extension-{index:03}");
                (
                    extension.clone(),
                    ExtensionStats {
                        extension,
                        file_count: 1,
                        logical_size: 1024,
                        physical_size: 1024,
                    },
                )
            })
            .collect::<Vec<_>>();

        for height in [160.0, 240.0, 500.0] {
            let context = egui::Context::default();
            let mut map_rect = None;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, height),
                )),
                ..egui::RawInput::default()
            };
            let _ = context.run(input, |context| {
                egui::CentralPanel::default().show(context, |ui| {
                    draw_extension_legend(ui, &stats);
                    ui.separator();
                    let available = ui.available_size().max(egui::vec2(1.0, 1.0));
                    map_rect = Some(ui.allocate_exact_size(available, egui::Sense::hover()).0);
                });
            });
            assert!(
                map_rect.unwrap().height() >= 80.0,
                "treemap area was starved at panel height {height}"
            );
            assert!(extension_legend_max_height(height) <= MAX_EXTENSION_LEGEND_HEIGHT);
        }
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
    fn hierarchical_treemap_caps_siblings_without_dropping_files() {
        let temp = tempfile::tempdir().unwrap();
        for directory in ["two", "three", "other"] {
            create_dir_all(temp.path().join(directory)).unwrap();
        }
        write(temp.path().join("two/large.bin"), vec![b'x'; 10_000]).unwrap();
        write(temp.path().join("two/small.bin"), b"x").unwrap();
        write(temp.path().join("three/large.bin"), vec![b'x'; 10_000]).unwrap();
        write(temp.path().join("three/small-a.bin"), b"x").unwrap();
        write(temp.path().join("three/small-b.bin"), b"x").unwrap();
        write(temp.path().join("other/only.bin"), b"x").unwrap();
        let tree = scan_temp_tree(temp.path());
        let view = build_filtered_view(&tree, ActiveFilter::All);
        let root = tree.root();
        let candidates = treemap_candidates(&tree, &view, ActiveFilter::All, root);
        let bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 600.0,
            height: 400.0,
        };
        let layout = layout_treemap(&tree, &candidates, root, bounds);

        assert_eq!(layout.len(), candidates.len());
        let candidate_ids = candidates
            .iter()
            .map(|candidate| NodeId(candidate.id))
            .collect::<HashSet<_>>();
        let eligible_files = tree
            .nodes()
            .iter()
            .filter(|node| node.kind() == NodeKind::File)
            .map(|node| node.id())
            .collect::<HashSet<_>>();
        assert!(eligible_files.is_subset(&candidate_ids));
        assert!(eligible_files.is_subset(
            &layout
                .iter()
                .map(|item| NodeId(item.id))
                .collect::<HashSet<_>>()
        ));

        let rect_for = |id: NodeId| layout.iter().find(|item| item.id == id.0).unwrap().rect;
        for child in tree.node(root).unwrap().children() {
            assert!(
                rect_for(*child).width * rect_for(*child).height
                    <= bounds.width * bounds.height / 3.0 + 1e-6
            );
        }
        let directory_id = |name: &str| {
            tree.nodes()
                .iter()
                .find(|node| node.name() == OsStr::new(name))
                .unwrap()
                .id()
        };
        let two_id = directory_id("two");
        let two_bounds = directory_content_rect(rect_for(two_id));
        for child in tree.node(two_id).unwrap().children() {
            let rect = rect_for(*child);
            assert!(rect.width * rect.height <= two_bounds.width * two_bounds.height / 2.0 + 1e-6);
        }
        let three_id = directory_id("three");
        let three_bounds = directory_content_rect(rect_for(three_id));
        for child in tree.node(three_id).unwrap().children() {
            let rect = rect_for(*child);
            assert!(
                rect.width * rect.height <= three_bounds.width * three_bounds.height / 3.0 + 1e-6
            );
        }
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

    #[test]
    fn folder_picker_updates_path_without_starting_a_scan() {
        let mut app = RustyDirectoriesApp::default();
        app.path = "old/path".to_owned();
        app.handle_folder_picker_result(Ok(Some(PathBuf::from("/chosen/folder"))));
        assert_eq!(app.path, "/chosen/folder");
        assert!(app.active_scan.is_none());
    }

    #[test]
    fn cancelling_folder_picker_preserves_path_and_status() {
        let mut app = RustyDirectoriesApp::default();
        app.path = "old/path".to_owned();
        app.status = "unchanged".to_owned();
        app.handle_folder_picker_result(Ok(None));
        assert_eq!(app.path, "old/path");
        assert_eq!(app.status, "unchanged");
        assert!(app.active_scan.is_none());
    }

    #[test]
    fn folder_picker_errors_are_reported_in_status() {
        let mut app = RustyDirectoriesApp::default();
        app.handle_folder_picker_result(Err("dialog unavailable".to_owned()));
        assert!(app.status.contains("dialog unavailable"));
        assert!(app.active_scan.is_none());
    }

    #[test]
    fn table_search_is_case_insensitive_path_aware_and_does_not_filter_other_views() {
        let temp = tempfile::tempdir().unwrap();
        create_dir_all(temp.path().join("Nested")).unwrap();
        write(temp.path().join("Nested/report.TXT"), b"report").unwrap();
        write(temp.path().join("elsewhere.bin"), b"other").unwrap();
        let tree = scan_temp_tree(temp.path());
        let view = build_filtered_view(&tree, ActiveFilter::All);
        let stats_before = filtered_extension_stats(&tree, &view);
        let treemap_before = treemap_candidates(&tree, &view, ActiveFilter::All, tree.root());
        let results = table_entries(
            &tree,
            &view,
            "REPORT.TXT",
            SortColumn::Name,
            SortDirection::Ascending,
        );
        assert_eq!(results.len(), 1);
        assert!(tree.path(results[0]).unwrap().ends_with("report.TXT"));
        assert_eq!(filtered_extension_stats(&tree, &view), stats_before);
        assert_eq!(
            treemap_candidates(&tree, &view, ActiveFilter::All, tree.root()),
            treemap_before
        );
        let by_path = table_entries(
            &tree,
            &view,
            "nested",
            SortColumn::Name,
            SortDirection::Ascending,
        );
        assert!(by_path
            .iter()
            .any(|id| tree.path(*id).unwrap().ends_with("report.TXT")));
    }

    #[test]
    fn table_sorting_supports_each_column_and_stable_path_ties() {
        let temp = tempfile::tempdir().unwrap();
        create_dir_all(temp.path().join("z-dir")).unwrap();
        create_dir_all(temp.path().join("a-dir")).unwrap();
        write(temp.path().join("z-dir/same.bin"), b"1234").unwrap();
        write(temp.path().join("a-dir/same.bin"), b"1234").unwrap();
        write(temp.path().join("small.bin"), b"x").unwrap();
        let tree = scan_temp_tree(temp.path());
        let view = build_filtered_view(&tree, ActiveFilter::All);

        for column in [
            SortColumn::Name,
            SortColumn::LogicalSize,
            SortColumn::PhysicalSize,
            SortColumn::FileCount,
        ] {
            let ascending = table_entries(&tree, &view, "", column, SortDirection::Ascending);
            let descending = table_entries(&tree, &view, "", column, SortDirection::Descending);
            let key = |id: &NodeId| {
                let node = tree.node(*id).unwrap();
                match column {
                    SortColumn::Name => node.name().to_string_lossy().to_lowercase(),
                    SortColumn::LogicalSize => node.logical_size().to_string(),
                    SortColumn::PhysicalSize => node.physical_size().to_string(),
                    SortColumn::FileCount => node.file_count().to_string(),
                }
            };
            match column {
                SortColumn::Name => {
                    let names = ascending
                        .iter()
                        .map(|id| {
                            tree.node(*id)
                                .unwrap()
                                .name()
                                .to_string_lossy()
                                .to_lowercase()
                        })
                        .collect::<Vec<_>>();
                    assert!(names.windows(2).all(|pair| pair[0] <= pair[1]));
                }
                SortColumn::LogicalSize => {
                    let values = ascending
                        .iter()
                        .map(|id| tree.node(*id).unwrap().logical_size())
                        .collect::<Vec<_>>();
                    assert!(values.windows(2).all(|pair| pair[0] <= pair[1]));
                }
                SortColumn::PhysicalSize => {
                    let values = ascending
                        .iter()
                        .map(|id| tree.node(*id).unwrap().physical_size())
                        .collect::<Vec<_>>();
                    assert!(values.windows(2).all(|pair| pair[0] <= pair[1]));
                }
                SortColumn::FileCount => {
                    let values = ascending
                        .iter()
                        .map(|id| tree.node(*id).unwrap().file_count())
                        .collect::<Vec<_>>();
                    assert!(values.windows(2).all(|pair| pair[0] <= pair[1]));
                }
            }
            match column {
                SortColumn::Name => {
                    let names = descending
                        .iter()
                        .map(|id| {
                            tree.node(*id)
                                .unwrap()
                                .name()
                                .to_string_lossy()
                                .to_lowercase()
                        })
                        .collect::<Vec<_>>();
                    assert!(names.windows(2).all(|pair| pair[0] >= pair[1]));
                }
                SortColumn::LogicalSize => {
                    let values = descending
                        .iter()
                        .map(|id| tree.node(*id).unwrap().logical_size())
                        .collect::<Vec<_>>();
                    assert!(values.windows(2).all(|pair| pair[0] >= pair[1]));
                }
                SortColumn::PhysicalSize => {
                    let values = descending
                        .iter()
                        .map(|id| tree.node(*id).unwrap().physical_size())
                        .collect::<Vec<_>>();
                    assert!(values.windows(2).all(|pair| pair[0] >= pair[1]));
                }
                SortColumn::FileCount => {
                    let values = descending
                        .iter()
                        .map(|id| tree.node(*id).unwrap().file_count())
                        .collect::<Vec<_>>();
                    assert!(values.windows(2).all(|pair| pair[0] >= pair[1]));
                }
            }
            assert!(ascending.windows(2).all(|pair| {
                let a_node = tree.node(pair[0]).unwrap();
                let b_node = tree.node(pair[1]).unwrap();
                if key(&pair[0]) == key(&pair[1]) {
                    tree.path(pair[0]) <= tree.path(pair[1])
                } else {
                    match column {
                        SortColumn::Name => {
                            a_node.name().to_string_lossy().to_lowercase()
                                <= b_node.name().to_string_lossy().to_lowercase()
                        }
                        SortColumn::LogicalSize => a_node.logical_size() <= b_node.logical_size(),
                        SortColumn::PhysicalSize => {
                            a_node.physical_size() <= b_node.physical_size()
                        }
                        SortColumn::FileCount => a_node.file_count() <= b_node.file_count(),
                    }
                }
            }));
            assert_eq!(descending.len(), ascending.len());
        }
        let tied = table_entries(
            &tree,
            &view,
            "same.bin",
            SortColumn::LogicalSize,
            SortDirection::Descending,
        );
        assert_eq!(tied.len(), 2);
        assert!(tree.path(tied[0]) < tree.path(tied[1]));
    }

    #[test]
    fn table_search_composes_with_the_active_result_filter() {
        let temp = tempfile::tempdir().unwrap();
        create_dir_all(temp.path().join("project/target")).unwrap();
        write(temp.path().join("project/target/cache.bin"), b"cached").unwrap();
        write(temp.path().join("project/source.bin"), b"source").unwrap();
        let tree = scan_temp_tree(temp.path());
        let view = build_filtered_view(&tree, ActiveFilter::DevCaches);
        let visible = table_entries(
            &tree,
            &view,
            "source.bin",
            SortColumn::Name,
            SortDirection::Ascending,
        );
        assert!(visible.is_empty());
        let cached = table_entries(
            &tree,
            &view,
            "CACHE.BIN",
            SortColumn::Name,
            SortDirection::Ascending,
        );
        assert_eq!(cached.len(), 1);
        assert!(view.content.contains(&cached[0]));
    }

    #[test]
    fn breadcrumbs_list_ancestors_from_root_to_zoom_node() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("one").join("two");
        create_dir_all(&nested).unwrap();
        write(nested.join("file"), b"x").unwrap();
        let tree = scan_temp_tree(temp.path());
        let zoom = tree
            .nodes()
            .iter()
            .find(|node| node.name() == OsStr::new("two"))
            .unwrap()
            .id();
        let crumbs = breadcrumb_nodes(&tree, zoom);
        assert_eq!(crumbs.first(), Some(&tree.root()));
        assert_eq!(crumbs.last(), Some(&zoom));
        assert!(crumbs
            .windows(2)
            .all(|pair| { tree.node(pair[1]).and_then(|node| node.parent()) == Some(pair[0]) }));
    }

    #[test]
    fn breadcrumb_navigation_changes_the_zoom_root_to_the_selected_ancestor() {
        let temp = tempfile::tempdir().unwrap();
        let nested = temp.path().join("one").join("two");
        create_dir_all(&nested).unwrap();
        write(nested.join("file"), b"x").unwrap();
        let tree = scan_temp_tree(temp.path());
        let root = tree.root();
        let zoom = tree
            .nodes()
            .iter()
            .find(|node| node.name() == OsStr::new("two"))
            .unwrap()
            .id();
        let mut app = RustyDirectoriesApp {
            zoom_root: Some(zoom),
            tree: Some(Arc::new(tree)),
            ..RustyDirectoriesApp::default()
        };
        app.navigate_to_breadcrumb(root);
        assert_eq!(app.zoom_root, Some(root));
    }
}
