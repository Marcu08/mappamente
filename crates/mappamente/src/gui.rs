//! Editing canvas for `.mappa` documents.
//!
//! Double-click a node to edit its label, `Tab` adds a child, `Enter` adds a
//! sibling, `Delete` removes a branch, drag a node to move or reparent it, and
//! drag the background to pan. All changes go through [`Editor`], so undo,
//! redo, coalesced drags and dirty tracking are shared with the core.

use std::collections::{HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Key, Modifiers, RichText, Sense, Stroke,
    StrokeKind,
};
use mappamente_ai::{apply_actions, build_preview};
use mappamente_core::Editor;
use mappamente_core::io;
use mappamente_core::io::recovery::RecoveryCandidate;
use mappamente_core::layout::{Layout, LayoutNode, LayoutOptions, Metrics};
use mappamente_core::model::{LayoutKind, MindMap, Node, NodeId, Source};
use mappamente_core::theme::{Palette, parse_hex};

use crate::ai_panel::{AiMode, AiPanel, AiPanelAction};
use crate::config::ConfigDir;
use crate::export;
use crate::file_watch::{FileEvent, FileWatcher, same_path};
use crate::i18n::{Lang, Text, fill, system_lang};
use crate::icons::{self, Icon};
use crate::recent_docs::RecentDocs;
use crate::style::{self, Tokens};
use crate::ui_prefs::UiPrefs;

const APP_NAME: &str = "Mappamente";

/// Milliseconds of inactivity after an edit before autosave runs.
const AUTOSAVE_DELAY_MS: u64 = 2_000;
/// Minimum interval between autosave attempts.
const AUTOSAVE_INTERVAL_MS: u64 = 5_000;
/// Interval between recovery snapshots while the document is dirty.
const RECOVERY_INTERVAL_MS: u64 = 15_000;
/// Interval between proactive polls of the on-disk revision, so external
/// changes that the watcher misses are still detected.
const REVISION_POLL_INTERVAL_MS: u64 = 2_000;
/// Maximum delay before a Markdown file is re-hashed even when its metadata and
/// watcher events are unchanged. The 5 MiB hash costs about 12 ms on Windows;
/// polling every 30 s keeps the idle I/O cost negligible.
const MARKDOWN_FORCED_HASH_INTERVAL_MS: u64 = 30_000;
/// Maximum width of the centred launcher column.
const LAUNCHER_COLUMN_MAX_WIDTH: f32 = 720.0;
/// Width of the node inspector panel.
const NODE_PANEL_WIDTH: f32 = 300.0;
/// Consecutive note edits within this window coalesce into one undo step.
const NOTE_COALESCE_MS: u64 = 1_200;

/// Opens the editor, optionally loading `initial`.
pub fn run(initial: Option<PathBuf>) -> Result<()> {
    // Make double-clicking a `.mappa` file work without requiring admin rights.
    // The registry entry points at this executable, so it follows portable
    // builds that move around.
    let _ = crate::file_assoc::register_mappa_association();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1000.0, 600.0])
            .with_min_inner_size([720.0, 480.0])
            .with_title(APP_NAME)
            .with_icon(window_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "mappamente",
        options,
        Box::new(move |creation| {
            let system_theme = creation.egui_ctx.system_theme().map(|theme| {
                match theme {
                    egui::Theme::Dark => "dark",
                    egui::Theme::Light => "light",
                }
                .to_owned()
            });
            let mut app = MappamenteApp::new(initial.clone(), system_theme, ConfigDir::system());
            app.apply_visuals(&creation.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| anyhow::anyhow!("cannot open the Mappamente window: {error}"))
}

struct EditingState {
    id: NodeId,
    buffer: String,
    is_new: bool,
    focus: bool,
}

/// Buffer for the node inspector note field, bound to one node at a time.
struct NodeNoteEdit {
    id: NodeId,
    buffer: String,
}

struct DragState {
    id: NodeId,
    start_screen: egui::Pos2,
    moved: bool,
    start_world: mappamente_core::Point,
    /// Whether the dragged node was already selected when the drag began; if
    /// not, the selection collapses to it once the pointer really moves.
    already_selected: bool,
    /// Root-most selected nodes with their starting world top-left positions.
    group: Vec<(NodeId, mappamente_core::Point)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropPosition {
    Before,
    Inside,
    After,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DropPlan {
    target: NodeId,
    position: DropPosition,
}

struct FitAnimation {
    start_time: f64,
    from_zoom: f32,
    to_zoom: f32,
    from_center: mappamente_core::Point,
    to_center: mappamente_core::Point,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportFormat {
    Svg,
    Png,
    Pdf,
    Jpeg,
    Opml,
    Freemind,
}

impl ExportFormat {
    fn label(self) -> &'static str {
        match self {
            Self::Svg => "SVG",
            Self::Png => "PNG",
            Self::Pdf => "PDF",
            Self::Jpeg => "JPEG",
            Self::Opml => "OPML",
            Self::Freemind => "FreeMind",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Png => "png",
            Self::Pdf => "pdf",
            Self::Jpeg => "jpg",
            Self::Opml => "opml",
            Self::Freemind => "mm",
        }
    }
}

/// Result of one background export, delivered back to the UI thread.
struct ExportOutcome {
    /// Document generation the request belonged to. Mismatch means stale.
    epoch: u64,
    label: &'static str,
    /// A format-specific success detail, or the error message.
    result: std::result::Result<Option<String>, String>,
}

/// Only one export may be in flight. The epoch is bumped whenever the document
/// is replaced so an outcome from an older document is ignored.
#[derive(Debug, PartialEq, Eq)]
enum ExportState {
    Idle,
    Running { format: ExportFormat },
}

/// Result of an automatic reload attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadOutcome {
    /// The document was replaced with the on-disk version.
    Reloaded,
    /// The document was not replaced because the revision is busy or changed
    /// again; the caller still owns the conflict UI.
    NotReloaded,
    /// The reload failed and already recorded a specific error.
    Failed,
}

/// Cached Markdown revision. Metadata is the cheap cache key; the revision is
/// a content hash so a metadata-only touch does not create a conflict.
#[derive(Clone, Debug)]
struct MarkdownRevisionCache {
    path: PathBuf,
    modified_ns: u64,
    len: u64,
    revision: u64,
}

fn is_markdown_path(path: &Path) -> bool {
    matches!(
        io::extension(path).as_deref(),
        Some("md" | "markdown" | "opml" | "mm")
    )
}

fn markdown_modified_ns(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos() as u64)
}

fn markdown_revision_uncached(path: &Path) -> std::io::Result<u64> {
    io::content_revision(path).map_err(|error| match error {
        mappamente_core::Error::Io(error) => error,
        other => std::io::Error::new(std::io::ErrorKind::InvalidData, other.to_string()),
    })
}

fn is_not_found_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Runs an export job off the UI thread and reports exactly one outcome.
fn spawn_export<F>(
    label: &'static str,
    epoch: u64,
    context: egui::Context,
    panic_message: &'static str,
    job: F,
) -> Receiver<ExportOutcome>
where
    F: FnOnce() -> std::result::Result<Option<String>, String> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        // A worker panic must still produce an outcome, otherwise the UI can
        // remain in `Running` until the next unrelated input. Memory
        // allocation aborts are not recoverable and remain process-level
        // failures; normal panics are converted to a user-facing error.
        let result = match catch_unwind(AssertUnwindSafe(job)) {
            Ok(result) => result,
            Err(_) => Err(panic_message.to_owned()),
        };
        let _ = sender.send(ExportOutcome {
            epoch,
            label,
            result,
        });
        // Wake the UI so `poll_export` can display success or failure even if
        // the user does not move the mouse.
        context.request_repaint();
    });
    receiver
}

/// Which top-level view the window is showing. The editor stays in memory
/// while the launcher is visible, so unsaved work is never discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Screen {
    Launcher,
    Editor,
}

#[derive(Clone, Copy, Debug)]
enum LauncherAction {
    New,
    Open,
    Guide,
    Back,
    OpenRecent(usize),
    RemoveRecent(usize),
}

struct MappamenteApp {
    /// Explicit configuration directory, resolved once at startup.
    config: Option<ConfigDir>,
    screen: Screen,
    /// Whether the launcher was opened from an existing editor document.
    launcher_can_return: bool,
    recent: RecentDocs,
    editor: Editor,
    path: Option<PathBuf>,
    kind: LayoutKind,
    theme: String,
    tokens: Tokens,
    applied_style: Option<(String, bool)>,
    layout: Layout,
    colors: HashMap<String, Color32>,
    branch_of: HashMap<String, usize>,
    /// Ids of nodes with a non-empty note, for the canvas indicator.
    noted: HashSet<String>,
    /// Ids of nodes with an external link, for the canvas badge.
    linked: HashSet<String>,
    /// Ids of nodes with children, for the canvas fold handle.
    branching: HashSet<String>,
    /// Whether the node inspector panel is visible.
    node_panel_open: bool,
    settings_open: bool,
    note_edit: Option<NodeNoteEdit>,
    link_edit: Option<NodeNoteEdit>,
    /// Cross-link editor state in the node inspector.
    cross_link_target: Option<NodeId>,
    cross_link_label: String,
    cross_link_label_edits: HashMap<(NodeId, NodeId), String>,
    /// Internal subtree clipboard for copy/cut/paste in this session.
    node_clipboard: Option<Vec<Node>>,
    search_open: bool,
    search_focus: bool,
    search_query: String,
    search_matches: Vec<NodeId>,
    search_index: usize,
    search_bar_height: f32,
    zoom: f32,
    view_center: mappamente_core::Point,
    fit_pending: bool,
    fit_animation: Option<FitAnimation>,
    error: Option<String>,
    selected: Option<NodeId>,
    /// Additional selected nodes beyond the primary `selected`.
    extra_selected: Vec<NodeId>,
    hovered: Option<NodeId>,
    editing: Option<EditingState>,
    drag: Option<DragState>,
    window_title: String,
    allow_close: bool,
    export_state: ExportState,
    export_receiver: Option<Receiver<ExportOutcome>>,
    export_epoch: u64,
    notice: Option<String>,
    ai: AiPanel,
    ai_open: bool,
    ai_width: f32,
    sources_open: bool,
    source_title_input: String,
    source_location_input: String,
    prefs: UiPrefs,
    lang: Lang,
    system_lang: Lang,
    system_theme: Option<String>,
    known_nodes: HashSet<String>,
    node_birth: HashMap<String, f64>,
    nodes_initialized: bool,
    file_watcher: FileWatcher,
    last_edit_time_ms: u64,
    last_autosave_time_ms: u64,
    last_recovery_time_ms: u64,
    /// Whether the untitled draft changed since the last snapshot was written.
    draft_dirty: bool,
    pending_recovery: Option<RecoveryCandidate>,
    /// Untitled draft read at startup, offered before any file recovery prompt.
    pending_draft: Option<MindMap>,
    /// Revision of the file we last loaded or saved: JSON `modified_at` for
    /// native maps, content hash for Markdown. Used as the expected value for
    /// atomic compare-and-save and external-change detection.
    base_revision: Option<u64>,
    /// Last revision we observed from disk via the watcher or polling. Used to
    /// suppress repeated prompts and our own save echo events.
    last_seen_revision: Option<u64>,
    /// Set when the user chose "Keep Local" after an external change. The
    /// document intentionally diverged from this disk revision; autosave is
    /// suspended and the next explicit save must re-resolve the conflict.
    diverged_revision: Option<u64>,
    /// Time of the last proactive revision poll.
    last_revision_poll_ms: u64,
    /// Cached metadata/content revision for a Markdown document.
    markdown_revision_cache: Option<MarkdownRevisionCache>,
    /// Last time the Markdown content was actually read and hashed.
    last_markdown_hash_ms: u64,
    /// Test seam: return a conflict choice without opening a native dialog.
    #[cfg(test)]
    conflict_choice: Option<rfd::MessageDialogResult>,
    /// Test seam: answer the unsaved-draft prompt without a native dialog.
    #[cfg(test)]
    draft_choice: Option<rfd::MessageDialogResult>,
    /// Test seam: answer the discard-changes prompt without a native dialog.
    #[cfg(test)]
    discard_choice: Option<bool>,
    /// Test seam: bypass the native Save As dialog in deterministic tests.
    #[cfg(test)]
    save_as_override: Option<PathBuf>,
    /// Test seam: simulate cancelling the Save As dialog.
    #[cfg(test)]
    save_as_cancel: bool,
    /// A document-level AI replacement must not be autosaved before the user
    /// explicitly chooses Save/Save As.
    autosave_suspended: bool,
}

impl MappamenteApp {
    fn new(
        initial: Option<PathBuf>,
        system_theme: Option<String>,
        config: Option<ConfigDir>,
    ) -> Self {
        let prefs = UiPrefs::load_in(config.as_ref());
        let system_lang = system_lang();
        let lang = prefs.lang_or(system_lang);
        let default_theme = prefs.theme_or(system_theme.as_deref());
        let mut recent = RecentDocs::load_in(config.as_ref());
        let mut error = None;
        let now_ms = now_ms();
        // An explicit file (CLI or file association) opens straight into the
        // editor when it loads. If it cannot be opened, fall back to the
        // launcher so the error is shown in the open instead of an empty map.
        let pending_draft = config
            .as_ref()
            .and_then(|dir| io::draft::read_draft(dir.path()).ok().flatten());
        let (map, path, pending_recovery, base_revision) = match initial {
            Some(path) => {
                let recovery = io::recovery::read_recovery(&path).ok().flatten();
                match io::load_path_with_revision(&path) {
                    Ok((map, revision)) => {
                        if recent.remember(&path, &map.title) {
                            recent.save_in(config.as_ref());
                        }
                        (map, Some(path), recovery, Some(revision))
                    }
                    Err(load_error) => {
                        error = Some(fill(
                            lang,
                            Text::ErrorOpen,
                            &[&path.display().to_string(), &load_error.to_string()],
                        ));
                        (blank_map(&default_theme, lang), None, recovery, None)
                    }
                }
            }
            None => (blank_map(&default_theme, lang), None, None, None),
        };
        // Keep the editor screen when a recovery snapshot or an untitled draft
        // exists even if the saved file could not be opened: recovery prompts
        // only run there, and the snapshot may be the user's only copy.
        let screen = if path.is_some() || pending_recovery.is_some() || pending_draft.is_some() {
            Screen::Editor
        } else {
            Screen::Launcher
        };

        let selected = Some(map.root.id.clone());
        let kind = map.layout;
        let theme = Palette::by_name(&map.theme).name.to_owned();
        let tokens = Tokens::for_theme(&theme);
        let layout = compute_layout(&map, kind);
        let colors = collect_colors(&map);
        let branch_of = collect_branches(&map);
        let noted = collect_noted(&map);
        let linked = collect_linked(&map);
        let branching = collect_branching(&map);
        let editor = Editor::new(map);
        let ai = AiPanel::new_with_config(config.as_ref());
        // GUI unit tests exercise revision polling deterministically and avoid
        // creating dozens of native watcher threads in parallel; the watcher
        // backend itself is covered by `file_watch::tests`.
        #[cfg(test)]
        let mut file_watcher = FileWatcher::disabled();
        #[cfg(not(test))]
        let mut file_watcher = FileWatcher::new();
        if let Some(path) = &path {
            file_watcher.watch(path);
        }

        Self {
            config,
            screen,
            launcher_can_return: false,
            recent,
            editor,
            path,
            kind,
            theme,
            tokens,
            applied_style: None,
            layout,
            colors,
            branch_of,
            noted,
            linked,
            branching,
            node_panel_open: false,
            settings_open: false,
            note_edit: None,
            link_edit: None,
            cross_link_target: None,
            cross_link_label: String::new(),
            cross_link_label_edits: HashMap::new(),
            node_clipboard: None,
            search_open: false,
            search_focus: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            search_index: 0,
            search_bar_height: 0.0,
            zoom: 1.0,
            view_center: mappamente_core::Point::ZERO,
            fit_pending: true,
            fit_animation: None,
            error,
            selected,
            extra_selected: Vec::new(),
            hovered: None,
            editing: None,
            drag: None,
            window_title: String::new(),
            allow_close: false,
            export_state: ExportState::Idle,
            export_receiver: None,
            export_epoch: 0,
            notice: None,
            ai,
            ai_open: false,
            ai_width: 380.0,
            sources_open: false,
            source_title_input: String::new(),
            source_location_input: String::new(),
            prefs,
            lang,
            system_lang,
            system_theme,
            known_nodes: HashSet::new(),
            node_birth: HashMap::new(),
            nodes_initialized: false,
            file_watcher,
            last_edit_time_ms: now_ms,
            last_autosave_time_ms: now_ms,
            last_recovery_time_ms: now_ms,
            draft_dirty: false,
            pending_recovery,
            pending_draft,
            base_revision,
            last_seen_revision: base_revision,
            diverged_revision: None,
            last_revision_poll_ms: now_ms,
            markdown_revision_cache: None,
            last_markdown_hash_ms: now_ms,
            #[cfg(test)]
            conflict_choice: None,
            #[cfg(test)]
            draft_choice: None,
            #[cfg(test)]
            discard_choice: None,
            #[cfg(test)]
            save_as_override: None,
            #[cfg(test)]
            save_as_cancel: false,
            autosave_suspended: false,
        }
    }

    fn map(&self) -> &MindMap {
        self.editor.map()
    }

    fn is_selected(&self, id: &str) -> bool {
        self.selected.as_deref() == Some(id)
            || self.extra_selected.iter().any(|selected| selected == id)
    }

    fn select_single(&mut self, id: NodeId) {
        self.selected = Some(id);
        self.extra_selected.clear();
    }

    fn clear_selection(&mut self) {
        self.selected = None;
        self.extra_selected.clear();
    }

    fn select_many(&mut self, ids: Vec<NodeId>) {
        let mut iter = ids.into_iter();
        self.selected = iter.next();
        self.extra_selected = iter.collect();
    }

    fn toggle_selection(&mut self, id: NodeId) {
        if self.selected.as_deref() == Some(id.as_str()) {
            self.selected = if self.extra_selected.is_empty() {
                None
            } else {
                Some(self.extra_selected.remove(0))
            };
        } else if let Some(position) = self.extra_selected.iter().position(|other| other == &id) {
            self.extra_selected.remove(position);
        } else if self.selected.is_none() {
            self.selected = Some(id);
        } else if self.map().find(&id).is_some() {
            self.extra_selected.push(id);
        }
    }

    /// Selected nodes in document order (primary first is not guaranteed).
    fn selected_in_document_order(&self) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![&self.map().root];
        while let Some(node) = stack.pop() {
            if self.is_selected(&node.id) {
                out.push(node.id.clone());
            }
            stack.extend(node.children.iter().rev());
        }
        out
    }

    /// Selected nodes that are not descendants of another selected node, in
    /// document order: the units a copy, cut, delete, move or duplicate acts on.
    fn selected_roots(&self) -> Vec<NodeId> {
        let selected = self.selected_in_document_order();
        selected
            .iter()
            .filter(|id| {
                !selected
                    .iter()
                    .any(|other| other != *id && is_descendant(self.map(), other, id))
            })
            .cloned()
            .collect()
    }

    fn select_all(&mut self) {
        let mut all = Vec::new();
        {
            let mut stack = vec![&self.map().root];
            while let Some(node) = stack.pop() {
                all.push(node.id.clone());
                stack.extend(node.children.iter().rev());
            }
        }
        if !all.is_empty() {
            self.select_many(all);
        }
    }

    fn load(&mut self, path: PathBuf) {
        self.commit_editing();
        if !self.confirm_discard() {
            return;
        }
        let replaced_pathless = self.path.is_none();
        match io::load_path_with_revision(&path) {
            Ok((map, revision)) => {
                if replaced_pathless {
                    self.cleanup_draft();
                }
                self.remember_path(&path, &map.title);
                self.screen = Screen::Editor;
                self.launcher_can_return = false;
                self.kind = map.layout;
                self.theme = Palette::by_name(&map.theme).name.to_owned();
                self.tokens = Tokens::for_theme(&self.theme);
                self.applied_style = None;
                self.layout = compute_layout(&map, self.kind);
                self.colors = collect_colors(&map);
                self.branch_of = collect_branches(&map);
                self.noted = collect_noted(&map);
                self.linked = collect_linked(&map);
                self.branching = collect_branching(&map);
                self.note_edit = None;
                self.link_edit = None;
                self.cross_link_target = None;
                self.cross_link_label.clear();
                self.cross_link_label_edits.clear();
                self.select_single(map.root.id.clone());
                self.editor = Editor::new(map);
                self.cancel_ai_preview();
                self.reset_export_state();
                self.path = Some(path.clone());
                self.error = None;
                self.editing = None;
                self.drag = None;
                self.hovered = None;
                self.fit_animation = None;
                self.known_nodes.clear();
                self.node_birth.clear();
                self.nodes_initialized = false;
                self.fit_pending = true;
                self.file_watcher.watch(&path);
                self.pending_recovery = io::recovery::read_recovery(&path).ok().flatten();
                self.base_revision = Some(revision);
                self.last_seen_revision = Some(revision);
                self.markdown_revision_cache = None;
                self.diverged_revision = None;
                self.autosave_suspended = false;
                let now = now_ms();
                self.last_edit_time_ms = now;
                self.last_autosave_time_ms = now;
                self.last_recovery_time_ms = now;
                self.last_revision_poll_ms = now;
                self.last_markdown_hash_ms = now;
                self.refresh_search_matches();
            }
            Err(error) => {
                self.error = Some(fill(
                    self.lang,
                    Text::ErrorOpen,
                    &[&path.display().to_string(), &error.to_string()],
                ));
            }
        }
    }

    fn pick_file(&mut self) {
        let lang = self.lang;
        if let Some(path) = rfd::FileDialog::new()
            .set_title(Text::DialogOpenTitle.get(lang))
            .add_filter(Text::FilterMaps.get(lang), &["mappa", "json"])
            .add_filter(
                Text::FilterMarkdown.get(lang),
                &["md", "markdown", "opml", "mm"],
            )
            .pick_file()
        {
            self.load(path);
        }
    }

    /// Creates an empty document.
    fn new_map(&mut self) {
        let theme = self.prefs.theme_or(self.system_theme.as_deref());
        let mut map = MindMap::new(
            Text::UntitledMap.get(self.lang),
            Text::CentralIdea.get(self.lang),
        );
        map.theme = theme;
        self.replace_document(map);
    }

    /// Explicitly loads the tutorial map. Nothing loads it automatically.
    fn open_guide(&mut self) {
        let theme = self.prefs.theme_or(self.system_theme.as_deref());
        let map = welcome_map(&theme, self.lang);
        self.replace_document(map);
    }

    /// Swaps in `map` only after the user accepts losing unsaved changes.
    fn replace_document(&mut self, map: MindMap) {
        self.commit_editing();
        if !self.confirm_discard() {
            return;
        }
        let discarded_pathless = self.path.is_none();
        if self.replace_document_confirmed(map, false).is_ok() && discarded_pathless {
            self.cleanup_draft();
        }
    }

    /// Rejects a replacement when the on-disk revision is no longer the one
    /// the current document was based on. This runs before any document state
    /// is changed, so an external edit cannot be silently overwritten.
    fn replacement_path_is_current(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let actual = if is_markdown_path(path) {
            // Markdown revisions are content hashes; there is no advisory lock
            // protocol for the source outline.
            io::content_revision(path).map_err(|error| {
                anyhow::anyhow!("cannot verify the current file revision: {error}")
            })?
        } else if matches!(io::extension(path).as_deref(), Some("mappa" | "json")) {
            io::json::try_modified_at(path)
                .map_err(|error| {
                    anyhow::anyhow!("cannot verify the current file revision: {error}")
                })?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "the file is locked; retry the replacement when it is available"
                    )
                })?
        } else {
            return Err(anyhow::anyhow!(
                "cannot preserve a non-native document path during replacement"
            ));
        };
        if Some(actual) != self.base_revision {
            return Err(anyhow::anyhow!(
                "the file changed on disk while the AI preview was open"
            ));
        }
        Ok(())
    }

    /// Installs an already confirmed document and starts a fresh editor
    /// history. `preserve_path` is used by ReplaceDocument: the in-memory
    /// document is replaced but the path, watcher and disk revision stay
    /// associated with the file. The new content remains dirty and is never
    /// written until the user explicitly saves.
    fn replace_document_confirmed(&mut self, map: MindMap, preserve_path: bool) -> Result<()> {
        if preserve_path {
            self.replacement_path_is_current()?;
        }
        let old_path = self.path.clone();
        let old_base_revision = self.base_revision;
        let old_last_seen_revision = self.last_seen_revision;
        let root = map.root.id.clone();
        self.kind = map.layout;
        self.editor = Editor::new(map);
        self.cancel_ai_preview();
        self.reset_export_state();
        self.editor.mark_dirty();
        self.screen = Screen::Editor;
        self.launcher_can_return = false;
        self.select_single(root);
        self.error = None;
        self.editing = None;
        self.drag = None;
        self.hovered = None;
        self.fit_animation = None;
        self.applied_style = None;
        self.nodes_initialized = false;
        self.known_nodes.clear();
        self.node_birth.clear();
        self.pending_recovery = None;
        self.markdown_revision_cache = None;
        self.last_markdown_hash_ms = now_ms();
        if preserve_path {
            self.path = old_path;
            self.base_revision = old_base_revision;
            self.last_seen_revision = old_last_seen_revision;
            self.diverged_revision = None;
            self.autosave_suspended = true;
            self.file_watcher.clear();
            if let Some(path) = &self.path {
                self.file_watcher.watch(path);
            }
        } else {
            self.path = None;
            self.base_revision = None;
            self.last_seen_revision = None;
            self.diverged_revision = None;
            self.autosave_suspended = false;
            self.file_watcher.clear();
        }
        let now = now_ms();
        self.last_edit_time_ms = now;
        self.last_autosave_time_ms = now;
        self.last_recovery_time_ms = now;
        self.last_revision_poll_ms = now;
        self.after_change();
        self.fit_pending = true;
        Ok(())
    }

    /// Records an opened/saved document in the local recent list.
    fn remember_path(&mut self, path: &Path, title: &str) {
        if self.recent.remember(path, title) {
            self.recent.save_in(self.config.as_ref());
        }
    }

    /// On Save As, drop the old path so the same document cannot appear twice.
    fn replace_recent_path(&mut self, old: Option<&Path>, path: &Path, title: &str) {
        let mut changed = false;
        if let Some(old) = old
            && !same_path(old, path)
        {
            changed |= self.recent.forget(old);
        }
        changed |= self.recent.remember(path, title);
        if changed {
            self.recent.save_in(self.config.as_ref());
        }
    }

    /// Shows the launcher without discarding the document in the editor.
    fn show_launcher(&mut self) {
        self.commit_editing();
        self.launcher_can_return = self.screen == Screen::Editor;
        self.screen = Screen::Launcher;
    }

    fn save(&mut self) {
        self.commit_editing();
        let Some(path) = self.path.clone() else {
            self.save_as();
            return;
        };
        if matches!(io::extension(&path).as_deref(), Some("mappa" | "json")) {
            self.save_to(path);
        } else {
            // Markdown and other imports are lossy: force a native save.
            self.save_as();
        }
    }

    /// Returns whether the document is clean after the operation. Save As
    /// cancellation and write failures leave it dirty and return `false`.
    fn save_as(&mut self) -> bool {
        self.commit_editing();
        #[cfg(test)]
        if self.save_as_cancel {
            return false;
        }
        #[cfg(test)]
        let override_path = self.save_as_override.take();
        #[cfg(not(test))]
        let override_path = None;

        let lang = self.lang;
        let title = sanitize_file_name(&self.map().title);
        let Some(mut path) = override_path.or_else(|| {
            rfd::FileDialog::new()
                .set_title(Text::DialogSaveTitle.get(lang))
                .set_file_name(format!("{title}.mappa"))
                .add_filter(Text::FilterMapSingle.get(lang), &["mappa"])
                .save_file()
        }) else {
            return false;
        };
        if path.extension().is_none() {
            path.set_extension("mappa");
        }
        if io::extension(&path).as_deref() != Some("mappa") {
            self.error = Some(Text::ErrorSaveExt.get(lang).to_owned());
            return false;
        }
        self.save_to(path)
    }

    fn save_to(&mut self, path: PathBuf) -> bool {
        if self.path.as_deref() == Some(&path) {
            self.save_current_path(path, true);
        } else {
            // Save As to a new path: do not silently overwrite an existing
            // document. The atomic check catches both an existing file and a
            // file created by another process between the check and the write.
            match io::json::save_if_current(&path, self.map(), None) {
                Ok(io::json::SaveResult::Saved(new_revision)) => {
                    self.on_save_success(path, new_revision);
                }
                Ok(io::json::SaveResult::Conflict {
                    expected: _,
                    actual,
                }) => {
                    let actual = actual.unwrap_or(0);
                    self.confirm_save_as_overwrite(path, actual);
                }
                Err(error) => {
                    self.error = Some(fill(
                        self.lang,
                        Text::ErrorSave,
                        &[&path.display().to_string(), &error.to_string()],
                    ));
                }
            }
        }
        !self.editor.is_dirty()
    }

    /// Saves a dirty document before a document-level AI operation. Returns
    /// `false` when the user cancels or the save fails; the caller must then
    /// leave the current document untouched.
    fn save_before_document_change(&mut self) -> bool {
        self.commit_editing();
        if !self.editor.is_dirty() {
            return true;
        }
        self.save();
        !self.editor.is_dirty()
    }

    /// Asks before replacing an existing file during Save As. The caller has
    /// already confirmed once via the OS save dialog, but we ask again because
    /// the file may have changed or appeared after that dialog closed.
    fn confirm_save_as_overwrite(&mut self, path: PathBuf, actual: u64) {
        let lang = self.lang;
        let file = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| Text::TheFileLower.get(lang).to_owned());
        let choice = rfd::MessageDialog::new()
            .set_title(Text::DialogReplaceTitle.get(lang))
            .set_description(fill(lang, Text::DialogReplaceBody, &[&file]))
            .set_level(rfd::MessageLevel::Warning)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();

        if choice != rfd::MessageDialogResult::Yes {
            return;
        }
        // The file may have changed while the dialog was open; retry the
        // compare-and-save once with the revision we just observed.
        match io::json::save_if_current(&path, self.map(), Some(actual)) {
            Ok(io::json::SaveResult::Saved(new_revision)) => {
                self.on_save_success(path, new_revision);
            }
            Ok(io::json::SaveResult::Conflict { .. }) => {
                self.error = Some(fill(
                    lang,
                    Text::ErrorSaveChanged,
                    &[&path.display().to_string()],
                ));
            }
            Err(error) => {
                self.error = Some(fill(
                    lang,
                    Text::ErrorSave,
                    &[&path.display().to_string(), &error.to_string()],
                ));
            }
        }
    }

    /// Atomically saves the current document to its existing path, checking
    /// `base_revision` to avoid overwriting external changes.
    fn save_current_path(&mut self, path: PathBuf, interactive: bool) {
        // Only periodic autosave may skip a busy lock. Explicit saves keep the
        // blocking compare-and-save so a user action is never silently lost.
        let outcome = if interactive {
            io::json::save_if_current(&path, self.map(), self.base_revision).map(Some)
        } else {
            io::json::try_save_if_current(&path, self.map(), self.base_revision)
        };
        match outcome {
            Ok(None) => {
                // Lock held elsewhere: no read, no write, no state change.
            }
            Ok(Some(io::json::SaveResult::Saved(new_revision))) => {
                self.on_save_success(path, new_revision);
            }
            Ok(Some(io::json::SaveResult::Conflict {
                expected: _,
                actual,
            })) => {
                let actual = actual.unwrap_or(0);
                if interactive {
                    self.show_conflict_dialog(actual);
                } else {
                    // Autosave: do not block the UI with a modal. Record the
                    // divergence so later saves cannot silently overwrite.
                    self.diverged_revision = Some(actual);
                    let file = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| Text::TheFileCap.get(self.lang).to_owned());
                    self.error = Some(fill(self.lang, Text::ErrorSaveConflict, &[&file]));
                }
            }
            Err(error) => {
                // Autosave runs every frame. Without recording the attempt, a
                // failing save is retried on every frame until it succeeds.
                self.last_autosave_time_ms = now_ms();
                self.error = Some(fill(
                    self.lang,
                    Text::ErrorSave,
                    &[&path.display().to_string(), &error.to_string()],
                ));
            }
        }
    }

    fn on_save_success(&mut self, path: PathBuf, new_revision: u64) {
        let old_path = self.path.clone();
        self.editor.mark_saved();
        self.path = Some(path.clone());
        self.markdown_revision_cache = None;
        self.last_markdown_hash_ms = now_ms();
        self.base_revision = Some(new_revision);
        self.last_seen_revision = Some(new_revision);
        self.diverged_revision = None;
        self.autosave_suspended = false;
        self.error = None;
        self.last_autosave_time_ms = now_ms();
        self.file_watcher.watch(&path);
        if let Err(error) = io::recovery::cleanup_recovery(&path) {
            eprintln!("mappamente: could not remove recovery file: {error}");
        }
        if old_path.is_none() {
            // The untitled draft has just become a saved document.
            self.cleanup_draft();
        }
        let title = self.map().title.clone();
        self.replace_recent_path(old_path.as_deref(), &path, &title);
    }

    fn confirm_discard(&mut self) -> bool {
        if !self.editor.is_dirty() {
            return true;
        }
        #[cfg(test)]
        if let Some(choice) = self.discard_choice.take() {
            return choice;
        }
        let lang = self.lang;
        rfd::MessageDialog::new()
            .set_title(Text::DialogUnsavedTitle.get(lang))
            .set_description(Text::DialogUnsavedBody.get(lang))
            .set_level(rfd::MessageLevel::Warning)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            == rfd::MessageDialogResult::Yes
    }

    /// Saves the current document automatically when it has been dirty for a
    /// short delay and enough time has passed since the last autosave.
    fn autosave(&mut self) {
        let Some(path) = self.path.clone() else {
            self.autosave_draft();
            return;
        };
        if !self.editor.is_dirty() {
            return;
        }
        // Document-level AI replacement is kept dirty until an explicit save.
        if self.autosave_suspended {
            return;
        }
        // Suspend autosave while we already know we diverged from disk.
        if self.diverged_revision.is_some() {
            return;
        }
        let now = now_ms();
        if now.saturating_sub(self.last_edit_time_ms) < AUTOSAVE_DELAY_MS {
            return;
        }
        if now.saturating_sub(self.last_autosave_time_ms) < AUTOSAVE_INTERVAL_MS {
            return;
        }
        // Avoid autosaving imported/lossy formats; force native save first.
        if !matches!(io::extension(&path).as_deref(), Some("mappa" | "json")) {
            return;
        }
        self.commit_editing();
        self.save_current_path(path, false);
    }

    /// Writes the untitled draft snapshot after a short idle delay.
    ///
    /// An untitled document never becomes clean, so `draft_dirty` limits the
    /// write to actual changes instead of rewriting the same file every
    /// interval. Uncommitted inline text is included without committing the
    /// editor, so a crash while typing is covered too.
    fn autosave_draft(&mut self) {
        let Some(config_dir) = self.config.as_ref().map(|dir| dir.path().to_path_buf()) else {
            return;
        };
        if !self.draft_dirty {
            return;
        }
        let now = now_ms();
        if now.saturating_sub(self.last_edit_time_ms) < AUTOSAVE_DELAY_MS {
            return;
        }
        if now.saturating_sub(self.last_autosave_time_ms) < AUTOSAVE_INTERVAL_MS {
            return;
        }
        // Record the attempt even when the write fails, so a broken config
        // directory is not retried on every frame.
        self.last_autosave_time_ms = now;
        let snapshot = self.recovery_map();
        match io::draft::write_draft(&config_dir, &snapshot) {
            Ok(()) => {
                self.draft_dirty = false;
                let prefix = Text::ErrorSaveDraft
                    .get(self.lang)
                    .split('{')
                    .next()
                    .unwrap_or_default();
                if self
                    .error
                    .as_deref()
                    .is_some_and(|message| message.starts_with(prefix))
                {
                    self.error = None;
                }
            }
            Err(error) => {
                self.error = Some(fill(self.lang, Text::ErrorSaveDraft, &[&error.to_string()]));
            }
        }
    }

    /// Removes any untitled draft file and resets its change flag.
    fn cleanup_draft(&mut self) {
        self.draft_dirty = false;
        let Some(config_dir) = self.config.as_ref().map(|dir| dir.path().to_path_buf()) else {
            return;
        };
        if let Err(error) = io::draft::cleanup_draft(&config_dir) {
            eprintln!("mappamente: could not remove draft file: {error}");
        }
    }

    /// Writes a recovery snapshot if the document is dirty and enough time has
    /// passed since the last snapshot.
    fn write_recovery_snapshot(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if !self.editor.is_dirty() && self.pending_edit_text().is_none() {
            return;
        }
        let now = now_ms();
        if now.saturating_sub(self.last_recovery_time_ms) < RECOVERY_INTERVAL_MS {
            return;
        }
        self.last_recovery_time_ms = now;
        // Markdown has a content-hash revision, while native files use their
        // saved `modified_at`. Pass the base revision so a snapshot is never
        // offered after the source it was built from has changed.
        let source_revision = if is_markdown_path(&path) {
            self.base_revision
        } else {
            None
        };
        // Include the in-progress text edit: a crash while typing is exactly
        // when recovery matters, and the live map still holds the old label.
        if let Err(error) = io::recovery::write_recovery_with_source_revision(
            &path,
            &self.recovery_map(),
            source_revision,
        ) {
            eprintln!("mappamente: could not write recovery snapshot: {error}");
        }
    }

    /// The text currently being edited, when it differs from the committed
    /// document. Typing alone does not mark the editor dirty.
    ///
    /// The empty buffer follows `commit_editing`: an existing node becomes
    /// "Untitled", while an empty new node would be removed and has no text to
    /// preserve.
    fn pending_edit_text(&self) -> Option<(NodeId, String)> {
        let edit = self.editing.as_ref()?;
        let mut text = edit.buffer.trim().to_owned();
        if text.is_empty() {
            if edit.is_new {
                return None;
            }
            text = Text::UntitledNode.get(self.lang).to_owned();
        }
        let current = self.map().find(&edit.id)?.text.as_str();
        (text != current).then(|| (edit.id.clone(), text))
    }

    /// A copy of the document with the pending text edit applied, used only
    /// for recovery snapshots. The live editor is never modified here.
    fn recovery_map(&self) -> MindMap {
        let mut map = self.map().clone();
        if let Some((id, text)) = self.pending_edit_text() {
            // `edit` validates and calls `touch`. A direct field assignment
            // leaves `modified_at` unchanged, and `read_recovery` would then
            // discard the snapshot as not newer than the saved file.
            let _ = map.edit(|draft| draft.set_text(&id, text));
        }
        map
    }

    /// Returns the current revision of `path`: the JSON `modified_at` for
    /// native maps, a cached content hash for Markdown. `force_hash` is used
    /// when the watcher reported an event but metadata did not change.
    fn current_revision(&mut self, path: &Path, force_hash: bool) -> Result<Option<u64>> {
        if is_markdown_path(path) {
            Ok(Some(self.markdown_revision(path, force_hash)?))
        } else {
            try_saved_modified_at(path)
        }
    }

    /// Content revision for a Markdown file. Metadata is the cheap cache key;
    /// the file is read when metadata changes, an event forces a hash, or the
    /// periodic forced hash is due.
    fn markdown_revision(&mut self, path: &Path, force_hash: bool) -> std::io::Result<u64> {
        let metadata = std::fs::metadata(path)?;
        let len = metadata.len();
        if len > io::MAX_MAP_FILE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "the Markdown file is larger than {} bytes",
                    io::MAX_MAP_FILE_BYTES
                ),
            ));
        }
        let modified_ns = markdown_modified_ns(&metadata);
        if !force_hash
            && let Some(cached) = &self.markdown_revision_cache
            && cached.path.as_path() == path
            && cached.modified_ns == modified_ns
            && cached.len == len
        {
            return Ok(cached.revision);
        }
        let revision = markdown_revision_uncached(path)?;
        self.markdown_revision_cache = Some(MarkdownRevisionCache {
            path: path.to_path_buf(),
            modified_ns,
            len,
            revision,
        });
        self.last_markdown_hash_ms = now_ms();
        Ok(revision)
    }

    /// Checks for file-system events from the watcher and acts on real external
    /// changes. Also polls the disk revision periodically in case the watcher
    /// missed an event.
    fn check_external_changes(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let now = now_ms();

        let mut changed = false;
        let mut removed = false;
        for event in self.file_watcher.poll() {
            match event {
                FileEvent::Changed(event_path) if same_path(&event_path, &path) => changed = true,
                FileEvent::Removed(event_path) if same_path(&event_path, &path) => removed = true,
                FileEvent::Error(message) => {
                    self.error = Some(fill(self.lang, Text::WatcherError, &[&message]));
                }
                _ => {}
            }
        }

        if removed {
            if path.exists() {
                // Atomic saves rename a temporary file over the target. The
                // watcher can report the old target as removed before it
                // reports the replacement; only a missing path is a real
                // deletion. Treat the rename as a content change so the same
                // revision pass can reload or surface a conflict.
                changed = true;
            } else {
                self.handle_file_removed(path);
                return;
            }
        }

        // Periodic poll catches changes the watcher may have dropped.
        let poll_due = now.saturating_sub(self.last_revision_poll_ms) >= REVISION_POLL_INTERVAL_MS;
        if poll_due {
            self.last_revision_poll_ms = now;
        }
        if !changed && !poll_due {
            return;
        }

        let markdown = is_markdown_path(&path);
        let force_hash = changed
            || (markdown
                && now.saturating_sub(self.last_markdown_hash_ms)
                    >= MARKDOWN_FORCED_HASH_INTERVAL_MS);
        let mut external_revision = self.last_seen_revision;
        match self.current_revision(&path, force_hash) {
            Ok(Some(revision)) => {
                if markdown {
                    external_revision = Some(revision);
                } else {
                    external_revision = external_revision.max(Some(revision));
                }
            }
            Ok(None) => {}
            Err(error) if markdown && is_not_found_error(&error) => {
                self.handle_file_removed(path);
                return;
            }
            Err(error) if markdown => {
                self.error = Some(fill(
                    self.lang,
                    Text::ErrorCheck,
                    &[&path.display().to_string(), &error.to_string()],
                ));
                return;
            }
            Err(_) => {
                // Preserve the native behavior: a transient revision read error
                // is neither a deletion nor a successful reload.
            }
        }

        let Some(external_revision) = external_revision else {
            return;
        };
        self.last_seen_revision = Some(external_revision);

        if markdown {
            if self.base_revision.is_none() {
                // The initial hash could not be taken at load time; adopt the
                // first observable revision instead of reporting a conflict.
                self.base_revision = Some(external_revision);
                return;
            }
            // A content hash is not ordered: any different value is a change.
            if self.base_revision == Some(external_revision) {
                return;
            }
        } else if Some(external_revision) <= self.base_revision {
            // Ignore our own save echo and revisions we have already seen.
            return;
        }
        // Do not prompt again for the revision the user already chose to keep.
        if self.diverged_revision == Some(external_revision) {
            return;
        }

        // An inline edit is not part of the editor history yet, so
        // `Editor::is_dirty()` is still false. Commit it before deciding:
        // this preserves the typed text, marks the document dirty and turns
        // the external change into a normal conflict. The text remains
        // undoable and is never silently replaced by the reload.
        if self.pending_edit_text().is_some() {
            self.commit_editing();
        }
        let pending_drag = self.drag.as_ref().is_some_and(|drag| drag.moved);
        if self.editor.is_dirty() || pending_drag {
            self.show_conflict_dialog(external_revision);
            return;
        }
        match self.try_reload_from_disk() {
            // No local changes and no competing lock: safe to reload.
            ReloadOutcome::Reloaded => {
                let file = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| Text::TheFileCap.get(self.lang).to_owned());
                self.error = Some(fill(self.lang, Text::StatusReloaded, &[&file]));
            }
            ReloadOutcome::NotReloaded => self.show_conflict_dialog(external_revision),
            // Keep the specific reload error instead of claiming success.
            ReloadOutcome::Failed => {}
        }
    }

    fn handle_file_removed(&mut self, path: PathBuf) {
        let file = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| Text::TheOpenFile.get(self.lang).to_owned());
        self.error = Some(fill(self.lang, Text::StatusDeleted, &[&file]));
        self.file_watcher.clear();
        self.base_revision = None;
        self.last_seen_revision = None;
        self.markdown_revision_cache = None;
    }

    fn reload_from_disk(&mut self) -> bool {
        let Some(path) = self.path.clone() else {
            return false;
        };
        self.commit_editing();
        match io::load_path_with_revision(&path) {
            Ok((map, revision)) => {
                self.apply_loaded_map_with_revision(map, revision);
                true
            }
            Err(error) => {
                self.error = Some(fill(
                    self.lang,
                    Text::ErrorReload,
                    &[&path.display().to_string(), &error.to_string()],
                ));
                false
            }
        }
    }

    /// Automatic reload from the watcher/poll path. A busy lock leaves memory,
    /// history and error state untouched.
    fn try_reload_from_disk(&mut self) -> ReloadOutcome {
        let Some(path) = self.path.clone() else {
            return ReloadOutcome::NotReloaded;
        };
        // Markdown is not part of the advisory-lock protocol; load_path does
        // not take a lock for it, so the blocking path is safe here.
        if !matches!(io::extension(&path).as_deref(), Some("mappa" | "json")) {
            return if self.reload_from_disk() {
                ReloadOutcome::Reloaded
            } else {
                ReloadOutcome::Failed
            };
        }
        let map = match io::json::try_load(&path) {
            Ok(Some(map)) => map,
            Ok(None) => return ReloadOutcome::NotReloaded,
            Err(error) => {
                self.error = Some(fill(
                    self.lang,
                    Text::ErrorReload,
                    &[&path.display().to_string(), &error.to_string()],
                ));
                return ReloadOutcome::NotReloaded;
            }
        };
        self.commit_editing();
        self.apply_loaded_map(map);
        ReloadOutcome::Reloaded
    }

    fn apply_loaded_map(&mut self, map: MindMap) {
        let revision = map.modified_at;
        self.apply_loaded_map_with_revision(map, revision);
    }

    fn apply_loaded_map_with_revision(&mut self, map: MindMap, revision: u64) {
        self.cancel_ai_preview();
        self.reset_export_state();
        self.kind = map.layout;
        self.theme = Palette::by_name(&map.theme).name.to_owned();
        self.tokens = Tokens::for_theme(&self.theme);
        self.applied_style = None;
        self.layout = compute_layout(&map, self.kind);
        self.colors = collect_colors(&map);
        self.branch_of = collect_branches(&map);
        self.noted = collect_noted(&map);
        self.linked = collect_linked(&map);
        self.branching = collect_branching(&map);
        self.note_edit = None;
        self.link_edit = None;
        self.cross_link_target = None;
        self.cross_link_label.clear();
        self.cross_link_label_edits.clear();
        self.select_single(map.root.id.clone());
        self.editor = Editor::new(map);
        self.editing = None;
        self.drag = None;
        self.hovered = None;
        self.fit_animation = None;
        self.known_nodes.clear();
        self.node_birth.clear();
        self.nodes_initialized = false;
        self.fit_pending = true;
        self.error = None;
        self.base_revision = Some(revision);
        self.last_seen_revision = Some(revision);
        self.markdown_revision_cache = None;
        self.last_markdown_hash_ms = now_ms();
        self.diverged_revision = None;
        self.autosave_suspended = false;
        self.refresh_search_matches();
    }

    fn ask_conflict(&mut self, file: &str) -> rfd::MessageDialogResult {
        #[cfg(test)]
        if let Some(choice) = self.conflict_choice.take() {
            return choice;
        }
        let lang = self.lang;
        rfd::MessageDialog::new()
            .set_title(Text::DialogConflictTitle.get(lang))
            .set_description(fill(lang, Text::DialogConflictBody, &[file]))
            .set_level(rfd::MessageLevel::Warning)
            .set_buttons(rfd::MessageButtons::YesNoCancel)
            .show()
    }

    fn show_conflict_dialog(&mut self, external_modified_at: u64) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let file = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| Text::TheFileLower.get(self.lang).to_owned());
        let choice = self.ask_conflict(&file);

        match choice {
            rfd::MessageDialogResult::Yes => {
                self.reload_from_disk();
            }
            rfd::MessageDialogResult::No => {
                // Keep ours: remember the disk revision we are ignoring so
                // later saves (including autosave) cannot silently overwrite it.
                self.diverged_revision = Some(external_modified_at);
                self.last_seen_revision = Some(external_modified_at);
                self.error = Some(fill(self.lang, Text::ErrorConflictKept, &[&file]));
            }
            _ => {
                self.save_as();
            }
        }
    }

    /// Asks what to do with an untitled draft found at startup. The draft is
    /// only offered when the user confirms; declining removes the snapshot.
    fn handle_draft_recovery(&mut self) {
        let Some(draft) = self.pending_draft.take() else {
            return;
        };
        let Some(config_dir) = self.config.as_ref().map(|dir| dir.path().to_path_buf()) else {
            return;
        };
        if self.ask_draft(&draft) == rfd::MessageDialogResult::Yes {
            self.restore_draft(draft);
            return;
        }
        self.draft_dirty = false;
        if let Err(error) = io::draft::cleanup_draft(&config_dir) {
            eprintln!("mappamente: could not remove draft file: {error}");
        }
        // With no opened file or pending recovery, return to the launcher
        // instead of leaving the blank placeholder map in the editor.
        if self.path.is_none() && self.pending_recovery.is_none() {
            self.screen = Screen::Launcher;
        }
    }

    fn ask_draft(&mut self, draft: &MindMap) -> rfd::MessageDialogResult {
        #[cfg(test)]
        if let Some(choice) = self.draft_choice.take() {
            return choice;
        }
        let lang = self.lang;
        let age = recovery_age(lang, now_ms().saturating_sub(draft.modified_at));
        rfd::MessageDialog::new()
            .set_title(Text::DialogDraftTitle.get(lang))
            .set_description(fill(lang, Text::DialogDraftBody, &[&age]))
            .set_level(rfd::MessageLevel::Warning)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
    }

    /// Installs an untitled draft as the dirty current document. The draft
    /// file stays on disk until the document is saved or explicitly discarded,
    /// so a second crash before the next snapshot still preserves the work.
    fn restore_draft(&mut self, map: MindMap) {
        let saved_at = map.modified_at;
        let _ = self.replace_document_confirmed(map, false);
        self.pending_draft = None;
        self.pending_recovery = None;
        // The file on disk already matches the restored content.
        self.draft_dirty = false;
        let age = recovery_age(self.lang, now_ms().saturating_sub(saved_at));
        self.error = Some(fill(self.lang, Text::ErrorDraftRestored, &[&age]));
    }

    fn handle_recovery(&mut self) {
        let Some(candidate) = self.pending_recovery.take() else {
            return;
        };
        let lang = self.lang;
        let file = candidate
            .original_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| Text::TheFileLower.get(lang).to_owned());
        let age = recovery_age(lang, candidate.recovered_at);
        let choice = rfd::MessageDialog::new()
            .set_title(Text::DialogRecoveryTitle.get(lang))
            .set_description(fill(lang, Text::DialogRecoveryBody, &[&file, &age]))
            .set_level(rfd::MessageLevel::Warning)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();

        if choice == rfd::MessageDialogResult::Yes {
            self.restore_recovery(candidate);
        }
    }

    /// Installs a recovery snapshot as the dirty in-memory document. The base
    /// revision is the source revision captured with the snapshot, not the
    /// current one: this lets the normal revision poll report a source change
    /// that happened while the recovery dialog was open. Without it, a recovery
    /// could silently overwrite newer content.
    fn restore_recovery(&mut self, candidate: RecoveryCandidate) {
        let original_path = candidate.original_path.clone();
        let (base_revision, current_revision) = if is_markdown_path(&original_path) {
            let base = candidate.source_revision;
            let current = markdown_revision_uncached(&original_path).ok();
            (base, current)
        } else {
            let base = candidate.disk_modified_at;
            let current = io::json::try_modified_at(&original_path).ok().flatten();
            (base, current)
        };
        let map = candidate.map;
        // The saved file may be missing: make the recovered document current
        // at its original path so it can be saved and watched.
        self.path = Some(original_path.clone());
        self.file_watcher.watch(&original_path);
        self.markdown_revision_cache = None;
        self.last_markdown_hash_ms = now_ms();
        self.base_revision = base_revision;
        self.last_seen_revision = current_revision.or(base_revision);
        self.diverged_revision = None;
        // Keep the recovered document dirty until the user explicitly saves.
        // This leaves room to review it and prevents an automatic overwrite if
        // the file changed while the recovery prompt was open.
        self.autosave_suspended = true;
        self.launcher_can_return = true;
        self.kind = map.layout;
        self.theme = Palette::by_name(&map.theme).name.to_owned();
        self.tokens = Tokens::for_theme(&self.theme);
        self.applied_style = None;
        self.layout = compute_layout(&map, self.kind);
        self.colors = collect_colors(&map);
        self.branch_of = collect_branches(&map);
        self.noted = collect_noted(&map);
        self.linked = collect_linked(&map);
        self.branching = collect_branching(&map);
        self.note_edit = None;
        self.link_edit = None;
        self.cross_link_target = None;
        self.cross_link_label.clear();
        self.cross_link_label_edits.clear();
        self.select_single(map.root.id.clone());
        self.editor = Editor::new(map);
        self.cancel_ai_preview();
        self.reset_export_state();
        self.editor.mark_dirty();
        self.editing = None;
        self.drag = None;
        self.hovered = None;
        self.fit_animation = None;
        self.known_nodes.clear();
        self.node_birth.clear();
        self.nodes_initialized = false;
        self.fit_pending = true;
        let age = recovery_age(self.lang, candidate.recovered_at);
        self.error = Some(fill(self.lang, Text::ErrorRecovered, &[&age]));
        self.refresh_search_matches();
    }

    /// Recomputes derived data after a document change and prunes stale ids.
    fn after_change(&mut self) {
        self.last_edit_time_ms = now_ms();
        self.draft_dirty = true;
        // Own note/link edits clear the buffers too; the panel reloads them
        // from the updated document on the next frame, so undo/reload stay in
        // sync.
        self.note_edit = None;
        self.link_edit = None;
        self.cross_link_target = None;
        self.cross_link_label.clear();
        self.cross_link_label_edits.clear();
        self.kind = self.editor.map().layout;
        let theme = Palette::by_name(&self.editor.map().theme).name.to_owned();
        if theme != self.theme {
            self.theme = theme;
            self.tokens = Tokens::for_theme(&self.theme);
            self.applied_style = None;
        }

        let selected = self.selected.clone();
        let hovered = self.hovered.clone();
        let editing = self.editing.as_ref().map(|state| state.id.clone());
        let drag = self.drag.as_ref().map(|state| state.id.clone());

        let (
            colors,
            branches,
            noted,
            linked,
            branching,
            layout,
            hovered_valid,
            editing_valid,
            drag_valid,
        ) = {
            let map = self.map();
            (
                collect_colors(map),
                collect_branches(map),
                collect_noted(map),
                collect_linked(map),
                collect_branching(map),
                compute_layout(map, self.kind),
                hovered.as_deref().is_some_and(|id| map.find(id).is_some()),
                editing.as_deref().is_some_and(|id| map.find(id).is_some()),
                drag.as_deref().is_some_and(|id| map.find(id).is_some()),
            )
        };

        self.colors = colors;
        self.branch_of = branches;
        self.noted = noted;
        self.linked = linked;
        self.branching = branching;
        self.layout = layout;
        // Selected ids must stay visible: collapsing or deleting a branch drops
        // hidden descendants and promotes another selected node if the primary
        // one disappeared.
        self.extra_selected
            .retain(|id| self.layout.get(id).is_some());
        if selected
            .as_ref()
            .is_some_and(|id| self.layout.get(id).is_none())
        {
            self.selected = if self.extra_selected.is_empty() {
                None
            } else {
                Some(self.extra_selected.remove(0))
            };
        }
        if let Some(primary) = &self.selected {
            self.extra_selected.retain(|id| id != primary);
        }
        if hovered.is_some() && !hovered_valid {
            self.hovered = None;
        }
        if editing.is_some() && !editing_valid {
            self.editing = None;
        }
        if drag.is_some() && !drag_valid {
            self.drag = None;
        }
        self.refresh_search_matches();
    }

    fn apply<F, T>(&mut self, label: &str, change: F) -> Option<T>
    where
        F: FnOnce(&mut MindMap) -> mappamente_core::Result<T>,
    {
        match self.editor.apply(label, change) {
            Ok(value) => {
                self.error = None;
                self.after_change();
                Some(value)
            }
            Err(error) => {
                self.error = Some(error.to_string());
                None
            }
        }
    }

    fn apply_coalesced<F>(&mut self, label: &str, now_ms: u64, window_ms: u64, change: F) -> bool
    where
        F: FnOnce(&mut MindMap) -> mappamente_core::Result<()>,
    {
        match self
            .editor
            .apply_coalesced(label, now_ms, window_ms, change)
        {
            Ok(()) => {
                self.error = None;
                self.after_change();
                true
            }
            Err(error) => {
                self.error = Some(error.to_string());
                false
            }
        }
    }

    fn undo(&mut self) {
        if self.editor.undo() {
            self.editing = None;
            self.drag = None;
            self.error = None;
            self.after_change();
        }
    }

    fn redo(&mut self) {
        if self.editor.redo() {
            self.editing = None;
            self.drag = None;
            self.error = None;
            self.after_change();
        }
    }

    fn handle_ai_action(&mut self, action: AiPanelAction) {
        let AiPanelAction::Confirm { preview, mode } = action;
        // The UI normally removes the pending preview before returning the
        // action; direct callers (tests) must not leave a duplicate pending.
        self.ai.cancel_pending();
        match mode {
            AiMode::Edit => self.confirm_ai_edit(preview),
            AiMode::NewDocument | AiMode::ReplaceDocument => {
                self.confirm_ai_document(preview, mode)
            }
        }
    }

    fn confirm_ai_edit(&mut self, preview: mappamente_ai::PlanPreview) {
        self.commit_editing();
        // The user may have edited, undone or replaced the document
        // since the preview was shown. A stale preview is never applied.
        if self.editor.map() != &preview.expected {
            self.ai.stale_preview();
            self.error = Some(Text::AiMapChangedEdit.get(self.lang).to_owned());
            return;
        }
        // Re-check applicability on the live document before committing.
        if let Err(error) = build_preview(self.editor.map(), &preview.plan) {
            let message = fill(self.lang, Text::AiInvalidChanges, &[&error.to_string()]);
            self.error = Some(message.clone());
            self.ai.fail(preview.reply.clone(), message);
            return;
        }
        match self
            .editor
            .apply("AI edit", |map| apply_actions(map, &preview.plan.actions))
        {
            Ok(summary) => {
                self.error = None;
                self.drag = None;
                if let Some(id) = summary.node_ids.first() {
                    self.select_single(id.clone());
                }
                self.after_change();
                self.ai.finish(preview.reply.clone(), summary.applied);
            }
            Err(error) => {
                let message = fill(self.lang, Text::AiInvalidChanges, &[&error.to_string()]);
                self.error = Some(message.clone());
                self.ai.fail(preview.reply.clone(), message);
            }
        }
    }

    fn confirm_ai_document(&mut self, preview: mappamente_ai::PlanPreview, mode: AiMode) {
        self.commit_editing();
        if self.editor.map() != &preview.expected {
            self.ai.stale_preview();
            self.error = Some(Text::AiMapChangedNew.get(self.lang).to_owned());
            return;
        }

        // The AI confirmation is not a discard confirmation. Preserve dirty
        // work through the normal Save/Save As path; cancellation or failure
        // leaves the current document untouched.
        if !self.save_before_document_change() {
            let message = Text::AiSaveCancelled.get(self.lang).to_owned();
            self.error = Some(message.clone());
            self.ai.fail(preview.reply.clone(), message);
            return;
        }
        // Saving does not change map content, but a conflict dialog can reload
        // it. Re-check before installing the generated document.
        if self.editor.map() != &preview.expected {
            self.ai.stale_preview();
            self.error = Some(Text::AiMapChangedDuringSave.get(self.lang).to_owned());
            return;
        }

        let preserve_path = mode == AiMode::ReplaceDocument;
        if let Err(error) = self.replace_document_confirmed(preview.result, preserve_path) {
            let message = fill(self.lang, Text::AiReplaceRefused, &[&error.to_string()]);
            self.ai.fail(preview.reply.clone(), message.clone());
            self.error = Some(message);
            return;
        }
        self.ai.finish_document(preview.reply, mode);
    }

    /// Drops pending AI work and invalidates in-flight requests when the
    /// document is replaced or reloaded.
    fn cancel_ai_preview(&mut self) {
        self.ai.invalidate_for_document();
    }

    #[cfg(windows)]
    fn associate_mappa_files(&mut self) {
        let lang = self.lang;
        match crate::file_assoc::register_mappa_association() {
            Ok(()) => {
                rfd::MessageDialog::new()
                    .set_title(Text::AssocDoneTitle.get(lang))
                    .set_description(Text::AssocDoneBody.get(lang))
                    .set_level(rfd::MessageLevel::Info)
                    .show();
            }
            Err(error) => {
                self.error = Some(fill(lang, Text::AssocFailed, &[&error.to_string()]));
            }
        }
    }

    fn set_node_note(&mut self, id: &str, note: &str) {
        let label = format!("Nota nodo {id}");
        let now = now_ms();
        self.apply_coalesced(&label, now, NOTE_COALESCE_MS, |map| map.set_note(id, note));
    }

    fn set_node_link(&mut self, id: &str, link: Option<&str>) -> bool {
        self.apply("Link nodo", |map| map.set_link(id, link))
            .is_some()
    }

    fn open_node_link(&mut self, id: &str) {
        let Some(link) = self.map().find(id).and_then(|node| node.link.clone()) else {
            return;
        };
        let lower = link.to_ascii_lowercase();
        let is_url = lower.starts_with("http://") || lower.starts_with("https://");
        if !is_url && !Path::new(&link).exists() {
            self.error = Some(fill(self.lang, Text::LinkNotFound, &[&link]));
            return;
        }
        match launch_external(&link) {
            Ok(()) => self.error = None,
            Err(error) => {
                self.error = Some(fill(self.lang, Text::LinkOpenFailed, &[&error.to_string()]));
            }
        }
    }

    fn link_badge_at(&self, position: egui::Pos2, viewport: egui::Rect) -> Option<NodeId> {
        self.layout.nodes.iter().rev().find_map(|node| {
            if !self.linked.contains(&node.id) {
                return None;
            }
            let badge = link_badge_rect(self.to_screen_rect(node.rect, viewport));
            badge
                .expand(2.0)
                .contains(position)
                .then(|| node.id.clone())
        })
    }

    fn fold_handle_at(&self, position: egui::Pos2, viewport: egui::Rect) -> Option<NodeId> {
        self.layout.nodes.iter().rev().find_map(|node| {
            if !self.branching.contains(&node.id) {
                return None;
            }
            let center = fold_handle_center(self.to_screen_rect(node.rect, viewport));
            (position.distance(center) <= FOLD_HANDLE_HIT_RADIUS).then(|| node.id.clone())
        })
    }

    fn toggle_fold_at(&mut self, position: egui::Pos2, viewport: egui::Rect) -> bool {
        let Some(id) = self.fold_handle_at(position, viewport) else {
            return false;
        };
        self.select_single(id.clone());
        self.toggle_node_collapsed(&id)
    }

    fn set_nodes_color(&mut self, ids: &[NodeId], color: Option<&str>) -> bool {
        if ids.is_empty() {
            return false;
        }
        self.apply("Colore nodo", |map| {
            for id in ids {
                map.set_color(id, color)?;
            }
            Ok(())
        })
        .is_some()
    }

    fn toggle_node_collapsed(&mut self, id: &str) -> bool {
        let Some(collapsed) = self.map().find(id).map(|node| node.collapsed) else {
            return false;
        };
        let label = if collapsed {
            "Espandi ramo"
        } else {
            "Piega ramo"
        };
        self.apply(label, |map| map.set_collapsed(id, !collapsed))
            .is_some()
    }

    /// Inspector for the selected node(s): note, accent color and folded branch.
    fn node_panel(&mut self, ui: &mut egui::Ui) {
        let tokens = self.tokens;
        let lang = self.lang;
        let selected_ids = self.selected_in_document_order();
        let multi = selected_ids.len() > 1;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(if multi {
                    Text::NodePanelTitleMulti.get(lang)
                } else {
                    Text::NodePanelTitle.get(lang)
                })
                .strong()
                .size(style::FONT_TITLE)
                .color(tokens.text),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("×")
                    .on_hover_text(Text::NodePanelClose.get(lang))
                    .clicked()
                {
                    close = true;
                }
            });
        });
        ui.add_space(style::SPACE_1);

        let primary = self
            .selected
            .clone()
            .filter(|id| selected_ids.contains(id))
            .or_else(|| selected_ids.first().cloned());
        let Some(id) = primary else {
            self.note_edit = None;
            self.link_edit = None;
            self.cross_link_target = None;
            self.cross_link_label.clear();
            self.cross_link_label_edits.clear();
            ui.label(
                RichText::new(Text::NodePanelEmpty.get(lang))
                    .size(style::FONT_SMALL)
                    .color(tokens.text_muted),
            );
            if close {
                self.node_panel_open = false;
            }
            return;
        };

        let (text, note, link, color, collapsed, children, is_root, stored_colors) = {
            let map = self.map();
            let node = map.find(&id).expect("selected node was just validated");
            let stored_colors: Vec<Option<String>> = selected_ids
                .iter()
                .filter_map(|selected_id| map.find(selected_id).map(|node| node.color.clone()))
                .collect();
            (
                node.text.clone(),
                node.note.clone(),
                node.link.clone(),
                node.color.clone(),
                node.collapsed,
                node.children.len(),
                id == map.root.id,
                stored_colors,
            )
        };
        if self.note_edit.as_ref().is_none_or(|edit| edit.id != id) {
            self.note_edit = Some(NodeNoteEdit {
                id: id.clone(),
                buffer: note,
            });
        }
        if self.link_edit.as_ref().is_none_or(|edit| edit.id != id) {
            self.link_edit = Some(NodeNoteEdit {
                id: id.clone(),
                buffer: link.clone().unwrap_or_default(),
            });
        }
        let (cross_links, link_candidates) = {
            let map = self.map();
            let mut cross_links: Vec<(NodeId, NodeId, NodeId, String, Option<String>)> = Vec::new();
            for link in &map.links {
                if link.from == id || link.to == id {
                    let other = if link.from == id {
                        link.to.clone()
                    } else {
                        link.from.clone()
                    };
                    let other_text = map
                        .find(&other)
                        .map(|node| node.text.replace(['\n', '\r'], " "))
                        .unwrap_or_else(|| other.clone());
                    cross_links.push((
                        link.from.clone(),
                        link.to.clone(),
                        other,
                        other_text,
                        link.label.clone(),
                    ));
                }
            }
            let linked_others: HashSet<&str> = cross_links
                .iter()
                .map(|(_, _, other, _, _)| other.as_str())
                .collect();
            let mut candidates: Vec<(NodeId, String)> = Vec::new();
            let mut stack: Vec<(&Node, usize)> = vec![(&map.root, 0)];
            while let Some((node, depth)) = stack.pop() {
                if node.id != id && !linked_others.contains(node.id.as_str()) {
                    let mut label: String = node
                        .text
                        .chars()
                        .map(|ch| if matches!(ch, '\n' | '\r') { ' ' } else { ch })
                        .take(48)
                        .collect();
                    if node.text.chars().count() > 48 {
                        label.push('…');
                    }
                    if label.trim().is_empty() {
                        label = Text::UntitledNode.get(lang).to_owned();
                    }
                    candidates.push((
                        node.id.clone(),
                        format!("{}{}", "  ".repeat(depth.min(8)), label),
                    ));
                }
                stack.extend(node.children.iter().rev().map(|child| (child, depth + 1)));
            }
            (cross_links, candidates)
        };
        for (from, to, _, _, label) in &cross_links {
            self.cross_link_label_edits
                .entry((from.clone(), to.clone()))
                .or_insert_with(|| label.clone().unwrap_or_default());
        }
        self.cross_link_label_edits.retain(|(from, to), _| {
            cross_links
                .iter()
                .any(|(link_from, link_to, _, _, _)| link_from == from && link_to == to)
        });
        if let Some(target) = &self.cross_link_target
            && !link_candidates
                .iter()
                .any(|(candidate, _)| candidate == target)
        {
            self.cross_link_target = None;
        }
        let mut cross_link_buffers = std::mem::take(&mut self.cross_link_label_edits);
        let mut cross_link_target = self.cross_link_target.clone();
        let mut cross_link_label_input = self.cross_link_label.clone();
        let auto_selected = stored_colors.iter().all(Option::is_none);
        let link_buffer_present = self
            .link_edit
            .as_ref()
            .is_some_and(|edit| !edit.buffer.trim().is_empty());

        let mut note_changed = false;
        let mut commit_link = false;
        let mut open_link = false;
        let mut clear_link = false;
        let mut chosen_color: Option<Option<String>> = None;
        let mut toggle_collapsed = false;
        let mut add_cross_link: Option<(NodeId, String)> = None;
        let mut remove_cross_link: Option<(NodeId, NodeId)> = None;
        let mut relabel_cross_link: Option<(NodeId, NodeId, String)> = None;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::default()
                    .fill(tokens.surface_muted)
                    .corner_radius(CornerRadius::same(style::RADIUS_CONTROL))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(&text)
                                .size(style::FONT_BODY)
                                .color(tokens.text),
                        );
                        if is_root {
                            ui.label(
                                RichText::new(Text::NodePanelRoot.get(lang))
                                    .size(style::FONT_SMALL)
                                    .color(tokens.text_faint),
                            );
                        }
                        if multi {
                            ui.label(
                                RichText::new(fill(
                                    lang,
                                    Text::NodePanelMore,
                                    &[&(selected_ids.len() - 1).to_string()],
                                ))
                                .size(style::FONT_SMALL)
                                .color(tokens.text_faint),
                            );
                        }
                    });

                node_panel_heading(ui, &tokens, Text::NodePanelNote.get(lang));
                if let Some(edit) = self.note_edit.as_mut() {
                    let response = ui.add(
                        egui::TextEdit::multiline(&mut edit.buffer)
                            .desired_width(ui.available_width())
                            .desired_rows(4)
                            .hint_text(Text::NodePanelNoteHint.get(lang)),
                    );
                    if response.changed() {
                        note_changed = true;
                    }
                }
                ui.label(
                    RichText::new(Text::NodePanelNoteHelp.get(lang))
                        .size(style::FONT_SMALL)
                        .color(tokens.text_faint),
                );

                node_panel_heading(ui, &tokens, Text::NodePanelLink.get(lang));
                if let Some(edit) = self.link_edit.as_mut() {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut edit.buffer)
                            .desired_width(f32::INFINITY)
                            .hint_text(Text::NodePanelLinkHint.get(lang)),
                    );
                    let enter =
                        response.has_focus() && ui.input(|input| input.key_pressed(Key::Enter));
                    if enter || response.lost_focus() {
                        commit_link = true;
                    }
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            link.is_some() || link_buffer_present,
                            egui::Button::new(Text::SourcesOpen.get(lang)),
                        )
                        .clicked()
                    {
                        open_link = true;
                    }
                    if ui
                        .add_enabled(
                            link.is_some() || link_buffer_present,
                            egui::Button::new(Text::SourcesRemove.get(lang)),
                        )
                        .clicked()
                    {
                        clear_link = true;
                    }
                });
                ui.label(
                    RichText::new(Text::NodePanelLinkHelp.get(lang))
                        .size(style::FONT_SMALL)
                        .color(tokens.text_faint),
                );

                node_panel_heading(ui, &tokens, Text::NodePanelLinks.get(lang));
                if cross_links.is_empty() {
                    ui.label(
                        RichText::new(Text::NodePanelLinksEmpty.get(lang))
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                } else {
                    for (from, to, _, other_text, _) in &cross_links {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("↔ {other_text}"))
                                    .size(style::FONT_SMALL)
                                    .color(tokens.text),
                            );
                            if ui
                                .small_button("×")
                                .on_hover_text(Text::NodePanelRemoveLink.get(lang))
                                .clicked()
                            {
                                remove_cross_link = Some((from.clone(), to.clone()));
                            }
                        });
                        if let Some(buffer) =
                            cross_link_buffers.get_mut(&(from.clone(), to.clone()))
                        {
                            let response = ui.add(
                                egui::TextEdit::singleline(buffer)
                                    .desired_width(f32::INFINITY)
                                    .hint_text(Text::NodePanelLinkLabelHint.get(lang)),
                            );
                            let enter = response.has_focus()
                                && ui.input(|input| input.key_pressed(Key::Enter));
                            if enter || response.lost_focus() {
                                relabel_cross_link =
                                    Some((from.clone(), to.clone(), buffer.clone()));
                            }
                        }
                    }
                }

                node_panel_heading(ui, &tokens, Text::NodePanelAddLink.get(lang));
                if link_candidates.is_empty() {
                    ui.label(
                        RichText::new(Text::NodePanelNoLinkCandidates.get(lang))
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                } else {
                    let selected_text = cross_link_target
                        .as_ref()
                        .and_then(|target| {
                            link_candidates
                                .iter()
                                .find(|(candidate, _)| candidate == target)
                                .map(|(_, label)| label.clone())
                        })
                        .unwrap_or_else(|| Text::NodePanelLinkTarget.get(lang).to_owned());
                    egui::ComboBox::from_id_salt("cross_link_target")
                        .selected_text(selected_text)
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(220.0)
                                .show(ui, |ui| {
                                    for (candidate, label) in &link_candidates {
                                        ui.selectable_value(
                                            &mut cross_link_target,
                                            Some(candidate.clone()),
                                            label,
                                        );
                                    }
                                });
                        });
                    ui.add(
                        egui::TextEdit::singleline(&mut cross_link_label_input)
                            .desired_width(f32::INFINITY)
                            .hint_text(Text::NodePanelLinkLabelHint.get(lang)),
                    );
                    let can_add = cross_link_target.as_ref().is_some_and(|target| {
                        link_candidates
                            .iter()
                            .any(|(candidate, _)| candidate == target)
                    });
                    if ui
                        .add_enabled(
                            can_add,
                            egui::Button::new(Text::NodePanelAddLinkButton.get(lang)),
                        )
                        .clicked()
                        && let Some(target) = cross_link_target.clone()
                    {
                        add_cross_link = Some((target, cross_link_label_input.clone()));
                    }
                }

                node_panel_heading(ui, &tokens, Text::NodePanelColor.get(lang));
                if multi {
                    ui.label(
                        RichText::new(Text::NodePanelColorMulti.get(lang))
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .selectable_label(auto_selected, Text::NodePanelAuto.get(lang))
                        .on_hover_text(Text::NodePanelAutoHint.get(lang))
                        .clicked()
                    {
                        chosen_color = Some(None);
                    }
                    for swatch in tokens.branches {
                        let selected = stored_colors
                            .iter()
                            .all(|stored| color_matches(stored.as_deref(), swatch));
                        if color_swatch(ui, &tokens, swatch, selected) {
                            chosen_color = Some(Some(rgb_hex(swatch)));
                        }
                    }
                });
                if !multi && let Some(stored) = &color {
                    ui.label(
                        RichText::new(fill(lang, Text::NodePanelCurrentColor, &[stored]))
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                }

                node_panel_heading(ui, &tokens, Text::NodePanelBranch.get(lang));
                let toggle_label = if collapsed {
                    Text::NodePanelExpand.get(lang)
                } else {
                    Text::NodePanelCollapse.get(lang)
                };
                let can_fold = children > 0 || collapsed;
                if ui
                    .add_enabled(can_fold, egui::Button::new(toggle_label))
                    .on_disabled_hover_text(Text::NodePanelNoChildrenHint.get(lang))
                    .clicked()
                {
                    toggle_collapsed = true;
                }
                let children_text = match (children, collapsed) {
                    (0, _) => Text::NodePanelNoChildren.get(lang).to_owned(),
                    (1, false) => Text::NodePanelChildrenOne.get(lang).to_owned(),
                    (1, true) => Text::NodePanelChildrenOneHidden.get(lang).to_owned(),
                    (n, false) => fill(lang, Text::NodePanelChildrenMany, &[&n.to_string()]),
                    (n, true) => fill(lang, Text::NodePanelChildrenManyHidden, &[&n.to_string()]),
                };
                ui.label(
                    RichText::new(children_text)
                        .size(style::FONT_SMALL)
                        .color(tokens.text_muted),
                );
            });

        self.cross_link_label_edits = cross_link_buffers;
        self.cross_link_target = cross_link_target;
        self.cross_link_label = cross_link_label_input;

        if note_changed {
            let edited = self
                .note_edit
                .as_ref()
                .map(|edit| edit.buffer.clone())
                .unwrap_or_default();
            let current = self
                .map()
                .find(&id)
                .map(|node| node.note.clone())
                .unwrap_or_default();
            if edited != current {
                self.set_node_note(&id, &edited);
            }
        }
        let mut link_ready = true;
        if commit_link {
            let edited = self
                .link_edit
                .as_ref()
                .map(|edit| edit.buffer.trim().to_owned())
                .unwrap_or_default();
            let current = self
                .map()
                .find(&id)
                .and_then(|node| node.link.clone())
                .unwrap_or_default();
            if edited != current {
                let value = (!edited.is_empty()).then_some(edited.as_str());
                link_ready = self.set_node_link(&id, value);
            } else if let Some(edit) = self.link_edit.as_mut() {
                edit.buffer = edited;
            }
        }
        if clear_link {
            self.set_node_link(&id, None);
        }
        if open_link && link_ready {
            self.open_node_link(&id);
        }
        if let Some((from, to, label)) = relabel_cross_link {
            let trimmed = label.trim().to_owned();
            let current = self
                .map()
                .find_cross_link(&from, &to)
                .and_then(|link| link.label.clone())
                .unwrap_or_default();
            if trimmed != current {
                let value = (!trimmed.is_empty()).then_some(trimmed.as_str());
                let _ = self.apply("Etichetta collegamento", |map| {
                    map.set_cross_link_label(&from, &to, value)
                });
            }
        }
        if let Some((from, to)) = remove_cross_link {
            let _ = self.apply("Rimuovi collegamento", |map| {
                map.remove_cross_link(&from, &to).map(|_| ())
            });
        }
        if let Some((target, label)) = add_cross_link {
            let trimmed = label.trim().to_owned();
            let value = (!trimmed.is_empty()).then_some(trimmed.as_str());
            if self
                .apply("Aggiungi collegamento", |map| {
                    map.add_cross_link(&id, &target, value)
                })
                .is_some()
            {
                self.cross_link_target = None;
                self.cross_link_label.clear();
            }
        }
        if let Some(color) = chosen_color {
            self.set_nodes_color(&selected_ids, color.as_deref());
        }
        if toggle_collapsed {
            self.toggle_node_collapsed(&id);
        }
        if close {
            self.node_panel_open = false;
        }
    }

    fn open_search(&mut self) {
        self.commit_editing();
        self.search_open = true;
        self.search_focus = true;
    }

    fn close_search(&mut self) {
        self.search_open = false;
        self.search_focus = false;
        self.search_query.clear();
        self.search_matches.clear();
        self.search_index = 0;
        self.search_bar_height = 0.0;
    }

    fn refresh_search_matches(&mut self) {
        let query = self.search_query.trim().to_lowercase();
        if query.is_empty() {
            self.search_matches.clear();
            self.search_index = 0;
            return;
        }
        self.search_matches = find_matching_nodes(self.map(), &query);
        if self.search_matches.is_empty() {
            self.search_index = 0;
        } else {
            self.search_index = self.search_index.min(self.search_matches.len() - 1);
        }
    }

    fn step_search(&mut self, forward: bool) {
        if self.search_matches.is_empty() {
            return;
        }
        let len = self.search_matches.len();
        self.search_index = if forward {
            (self.search_index + 1) % len
        } else {
            (self.search_index + len - 1) % len
        };
        self.focus_search_match();
    }

    fn focus_search_match(&mut self) {
        let Some(id) = self.search_matches.get(self.search_index).cloned() else {
            return;
        };
        if self.map().find(&id).is_none() {
            self.refresh_search_matches();
            return;
        }
        let ancestors = ancestor_ids(self.map(), &id);
        let needs_expand = ancestors
            .iter()
            .any(|ancestor| self.map().find(ancestor).is_some_and(|node| node.collapsed));
        if needs_expand {
            self.apply("Espandi per ricerca", |map| {
                for ancestor in &ancestors {
                    map.set_collapsed(ancestor, false)?;
                }
                Ok(())
            });
        }
        if let Some(node) = self.layout.get(&id) {
            let center = node.rect.center();
            self.view_center = mappamente_core::Point::new(center.x, center.y);
            self.fit_animation = None;
            self.select_single(id);
            self.hovered = None;
        }
    }

    fn search_bar(&mut self, ui: &mut egui::Ui) {
        let tokens = self.tokens;
        let lang = self.lang;
        let mut query_changed = false;
        let mut close = false;
        let mut step_forward = false;
        let mut step_backward = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(Text::SearchLabel.get(lang))
                    .strong()
                    .size(style::FONT_SMALL)
                    .color(tokens.text_muted),
            );
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .desired_width(280.0)
                    .hint_text(Text::SearchHint.get(lang)),
            );
            if self.search_focus {
                response.request_focus();
                self.search_focus = false;
            }
            if response.changed() {
                query_changed = true;
            }
            if response.has_focus() {
                let (enter, shift, escape) = ui.input(|input| {
                    (
                        input.key_pressed(Key::Enter),
                        input.modifiers.shift,
                        input.key_pressed(Key::Escape),
                    )
                });
                if escape {
                    close = true;
                    response.surrender_focus();
                } else if enter {
                    if shift {
                        step_backward = true;
                    } else {
                        step_forward = true;
                    }
                    response.request_focus();
                }
            }
            let total = self.search_matches.len();
            if !self.search_query.trim().is_empty() {
                let status = if total == 0 {
                    Text::SearchNoResults.get(lang).to_owned()
                } else {
                    fill(
                        lang,
                        Text::SearchCount,
                        &[&(self.search_index + 1).to_string(), &total.to_string()],
                    )
                };
                ui.label(
                    RichText::new(status)
                        .size(style::FONT_SMALL)
                        .color(if total == 0 {
                            tokens.error
                        } else {
                            tokens.text_muted
                        }),
                );
                if ui
                    .add_enabled(total > 0, egui::Button::new("<"))
                    .on_hover_text(Text::SearchPrev.get(lang))
                    .clicked()
                {
                    step_backward = true;
                }
                if ui
                    .add_enabled(total > 0, egui::Button::new(">"))
                    .on_hover_text(Text::SearchNext.get(lang))
                    .clicked()
                {
                    step_forward = true;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("×")
                    .on_hover_text(Text::SearchClose.get(lang))
                    .clicked()
                {
                    close = true;
                }
            });
        });

        if query_changed {
            self.search_index = 0;
            self.refresh_search_matches();
            if !self.search_matches.is_empty() {
                self.focus_search_match();
            }
        }
        if step_forward || step_backward {
            if self.search_matches.len() <= 1 {
                self.focus_search_match();
            } else {
                self.step_search(step_forward);
            }
        }
        if close {
            self.close_search();
        }
    }

    fn choose_theme(&mut self, choice: Option<&str>) {
        match choice {
            Some(name) => {
                self.prefs.theme = Some(name.to_owned());
                self.prefs.save_in(self.config.as_ref());
                if name != self.theme {
                    self.set_theme(name);
                }
            }
            None => {
                self.prefs.theme = None;
                self.prefs.save_in(self.config.as_ref());
            }
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.settings_open {
            return;
        }
        let tokens = self.tokens;
        let lang = self.lang;
        let mut open = self.settings_open;
        let mut chosen_theme: Option<Option<String>> = None;
        let mut grid = self.prefs.grid;
        let mut animations = self.prefs.animations;
        let mut grid_changed = false;
        let mut animations_changed = false;
        let mut chosen_language: Option<&'static str> = None;
        let current_theme_pref = self.prefs.theme.clone();
        let current_language = self.prefs.language.clone();

        egui::Window::new(Text::SettingsTitle.get(lang))
            .id(egui::Id::unique("mappamente_settings"))
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_width(540.0)
            .min_width(420.0)
            .frame(
                egui::Frame::default()
                    .fill(tokens.bg)
                    .stroke(Stroke::new(1.0, tokens.border))
                    .corner_radius(CornerRadius::same(style::RADIUS_PANEL))
                    .shadow(tokens.floating_shadow())
                    .inner_margin(egui::Margin::symmetric(16, 14)),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(Text::SettingsSectionAppearance.get(lang))
                        .strong()
                        .size(style::FONT_BODY)
                        .color(tokens.text),
                );
                ui.add_space(style::SPACE_1);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .selectable_label(
                            current_theme_pref.is_none(),
                            Text::SettingsThemeSystem.get(lang),
                        )
                        .clicked()
                    {
                        chosen_theme = Some(None);
                    }
                    for name in Palette::NAMES {
                        if ui
                            .selectable_label(
                                current_theme_pref.as_deref() == Some(name),
                                theme_label(lang, name),
                            )
                            .clicked()
                        {
                            chosen_theme = Some(Some(name.to_owned()));
                        }
                    }
                });
                ui.label(
                    RichText::new(Text::SettingsThemeHelp.get(lang))
                        .size(style::FONT_SMALL)
                        .color(tokens.text_faint),
                );
                ui.add_space(style::SPACE_3);

                ui.label(
                    RichText::new(Text::SettingsSectionView.get(lang))
                        .strong()
                        .size(style::FONT_BODY)
                        .color(tokens.text),
                );
                ui.add_space(style::SPACE_1);
                if ui.checkbox(&mut grid, Text::DotGrid.get(lang)).changed() {
                    grid_changed = true;
                }
                if ui
                    .checkbox(&mut animations, Text::Animations.get(lang))
                    .changed()
                {
                    animations_changed = true;
                }
                ui.add_space(style::SPACE_3);

                ui.label(
                    RichText::new(Text::SettingsSectionLanguage.get(lang))
                        .strong()
                        .size(style::FONT_BODY)
                        .color(tokens.text),
                );
                ui.add_space(style::SPACE_1);
                ui.horizontal_wrapped(|ui| {
                    for (pref, label) in [
                        ("system", Text::LanguageSystem.get(lang)),
                        ("it", Lang::It.label()),
                        ("en", Lang::En.label()),
                    ] {
                        if ui
                            .selectable_label(current_language == pref, label)
                            .clicked()
                        {
                            chosen_language = Some(pref);
                        }
                    }
                });
                ui.label(
                    RichText::new(Text::SettingsLanguageHelp.get(lang))
                        .size(style::FONT_SMALL)
                        .color(tokens.text_faint),
                );
                ui.add_space(style::SPACE_3);

                ui.label(
                    RichText::new(Text::SettingsSectionShortcuts.get(lang))
                        .strong()
                        .size(style::FONT_BODY)
                        .color(tokens.text),
                );
                ui.add_space(style::SPACE_1);
                egui::ScrollArea::vertical()
                    .max_height(230.0)
                    .show(ui, |ui| {
                        egui::Grid::new("mappamente_shortcuts_grid")
                            .num_columns(2)
                            .spacing([18.0, 6.0])
                            .show(ui, |ui| {
                                let rows: [(&str, Text); 18] = [
                                    ("F2 / double-click", Text::ShortcutEditNode),
                                    ("Tab", Text::ShortcutAddChild),
                                    ("Enter", Text::ShortcutAddSibling),
                                    ("Delete / Backspace", Text::ShortcutDeleteBranch),
                                    ("Ctrl+Z / Ctrl+Shift+Z", Text::ShortcutUndoRedo),
                                    ("Ctrl+S / Ctrl+Shift+S", Text::ShortcutSave),
                                    ("Ctrl+O / Ctrl+N", Text::ShortcutOpenNew),
                                    ("F", Text::ShortcutFit),
                                    ("Ctrl+Shift+I", Text::ShortcutNodePanel),
                                    ("Ctrl+Shift+A", Text::ShortcutAi),
                                    ("Ctrl+Shift+F", Text::ShortcutSources),
                                    ("Ctrl+F / F3", Text::ShortcutSearch),
                                    ("Ctrl+C / Ctrl+X / Ctrl+V", Text::ShortcutClipboard),
                                    ("Ctrl+D", Text::ShortcutDuplicate),
                                    ("Ctrl+A", Text::ShortcutSelectAll),
                                    ("Ctrl+click / Shift+click", Text::ShortcutMultiSelect),
                                    ("Ctrl+,", Text::ShortcutSettings),
                                    ("Wheel / drag", Text::ShortcutPanZoom),
                                ];
                                for (keys, description) in rows {
                                    ui.label(
                                        RichText::new(keys)
                                            .monospace()
                                            .size(style::FONT_SMALL)
                                            .color(tokens.text),
                                    );
                                    ui.label(
                                        RichText::new(description.get(lang))
                                            .size(style::FONT_SMALL)
                                            .color(tokens.text_muted),
                                    );
                                    ui.end_row();
                                }
                            });
                    });
            });

        self.settings_open = open;
        if let Some(choice) = chosen_theme {
            self.choose_theme(choice.as_deref());
        }
        if grid_changed {
            self.prefs.grid = grid;
            self.prefs.save_in(self.config.as_ref());
        }
        if animations_changed {
            self.prefs.animations = animations;
            self.applied_style = None;
            self.prefs.save_in(self.config.as_ref());
        }
        if let Some(pref) = chosen_language {
            self.set_language(pref);
        }
    }

    fn sources_window(&mut self, ctx: &egui::Context) {
        if !self.sources_open {
            return;
        }
        let tokens = self.tokens;
        let lang = self.lang;
        let sources = self.editor.map().sources.clone();
        let mut open = self.sources_open;
        let mut add_paths: Vec<PathBuf> = Vec::new();
        let mut add_url: Option<(String, String)> = None;
        let mut remove: Option<usize> = None;
        let mut open_target: Option<String> = None;

        egui::Window::new(Text::SourcesWindowTitle.get(lang))
            .id(egui::Id::unique("mappamente_sources"))
            .open(&mut open)
            .resizable(true)
            .default_width(460.0)
            .min_width(340.0)
            .frame(
                egui::Frame::default()
                    .fill(tokens.bg)
                    .stroke(Stroke::new(1.0, tokens.border))
                    .corner_radius(CornerRadius::same(style::RADIUS_PANEL))
                    .shadow(tokens.floating_shadow())
                    .inner_margin(egui::Margin::symmetric(14, 12)),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(Text::SourcesTitle.get(lang))
                        .strong()
                        .size(style::FONT_TITLE)
                        .color(tokens.text),
                );
                ui.label(
                    RichText::new(Text::SourcesSubtitle.get(lang))
                        .size(style::FONT_SMALL)
                        .color(tokens.text_muted),
                );
                ui.add_space(style::SPACE_2);

                if sources.is_empty() {
                    ui.label(
                        RichText::new(Text::SourcesEmpty.get(lang))
                            .italics()
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .max_height(220.0)
                        .show(ui, |ui| {
                            for (index, source) in sources.iter().enumerate() {
                                egui::Frame::default()
                                    .fill(tokens.surface_muted)
                                    .corner_radius(CornerRadius::same(style::RADIUS_CONTROL))
                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new(source_kind(source))
                                                    .strong()
                                                    .size(style::FONT_SMALL)
                                                    .color(tokens.accent),
                                            );
                                            ui.vertical(|ui| {
                                                ui.label(
                                                    RichText::new(&source.title)
                                                        .size(style::FONT_BUTTON)
                                                        .color(tokens.text),
                                                );
                                                ui.label(
                                                    RichText::new(truncate(&source.location, 58))
                                                        .size(style::FONT_SMALL)
                                                        .color(tokens.text_faint),
                                                )
                                                .on_hover_text(&source.location);
                                            });
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .small_button(Text::SourcesRemove.get(lang))
                                                        .clicked()
                                                    {
                                                        remove = Some(index);
                                                    }
                                                    if ui
                                                        .small_button(Text::SourcesOpen.get(lang))
                                                        .clicked()
                                                    {
                                                        open_target = Some(source.location.clone());
                                                    }
                                                },
                                            );
                                        });
                                    });
                                ui.add_space(4.0);
                            }
                        });
                }

                ui.add_space(style::SPACE_2);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button(Text::SourcesAddFiles.get(lang)).clicked()
                        && let Some(paths) = rfd::FileDialog::new()
                            .add_filter(
                                Text::SourcesFilter.get(lang),
                                &[
                                    "pdf", "png", "jpg", "jpeg", "webp", "gif", "bmp", "tif",
                                    "tiff", "txt", "md", "csv", "doc", "docx", "ppt", "pptx",
                                ],
                            )
                            .pick_files()
                    {
                        add_paths = paths;
                    }
                    ui.label(
                        RichText::new(Text::SourcesFilesHint.get(lang))
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                });

                ui.add_space(style::SPACE_1);
                ui.label(
                    RichText::new(Text::SourcesAddUrl.get(lang))
                        .size(style::FONT_SMALL)
                        .color(tokens.text_muted),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.source_title_input)
                            .desired_width(140.0)
                            .hint_text(Text::SourcesTitleHint.get(lang)),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.source_location_input)
                            .desired_width((ui.available_width() - 70.0).max(100.0))
                            .hint_text("https://…"),
                    );
                    if ui.button(Text::SourcesAdd.get(lang)).clicked()
                        && !self.source_location_input.trim().is_empty()
                    {
                        add_url = Some((
                            self.source_title_input.clone(),
                            self.source_location_input.clone(),
                        ));
                    }
                });
            });

        self.sources_open = open;
        if let Some(index) = remove {
            self.remove_source(index);
        }
        if let Some(target) = open_target {
            self.open_source(&target);
        }
        if let Some((title, location)) = add_url {
            self.add_url_source(&title, &location);
        }
        if !add_paths.is_empty() {
            self.add_file_sources(&add_paths);
        }
    }

    fn add_file_sources(&mut self, paths: &[PathBuf]) {
        for path in paths {
            let title = source_title_from_path(path);
            let location = path.to_string_lossy().into_owned();
            self.add_source(title, location);
        }
    }

    fn add_url_source(&mut self, title: &str, location: &str) {
        let mut location = location.trim().to_owned();
        if !location.contains("://")
            && !Path::new(&location).exists()
            && !Path::new(&location).is_absolute()
            && !location.contains('\\')
        {
            location = format!("https://{location}");
        }
        if !location.starts_with("http://") && !location.starts_with("https://") {
            self.error = Some(fill(self.lang, Text::SourcesInvalidUrl, &[&location]));
            return;
        }
        self.add_source(title.to_owned(), location);
    }

    fn add_source(&mut self, title: String, location: String) {
        let location = location.trim().to_owned();
        if location.is_empty() {
            return;
        }
        let title = title.trim().to_owned();
        let title = if title.is_empty() {
            source_title_from_location(&location)
        } else {
            title
        };
        if matches!(
            self.apply("Aggiungi fonte", |map| map
                .add_source(Source { title, location })),
            Some(())
        ) {
            self.source_title_input.clear();
            self.source_location_input.clear();
        }
    }

    fn remove_source(&mut self, index: usize) {
        let _ = self.apply("Rimuovi fonte", |map| map.remove_source(index));
    }

    fn open_source(&mut self, location: &str) {
        let is_url = location.starts_with("http://") || location.starts_with("https://");
        if !is_url && !Path::new(location).exists() {
            self.error = Some(fill(self.lang, Text::SourcesNotFound, &[location]));
            return;
        }
        match launch_external(location) {
            Ok(()) => self.error = None,
            Err(error) => {
                self.error = Some(fill(
                    self.lang,
                    Text::SourcesOpenFailed,
                    &[&error.to_string()],
                ));
            }
        }
    }

    fn start_editing(&mut self, id: NodeId, is_new: bool) {
        self.commit_editing();
        let Some(text) = self.map().find(&id).map(|node| node.text.clone()) else {
            return;
        };
        self.select_single(id.clone());
        self.editing = Some(EditingState {
            id,
            buffer: text,
            is_new,
            focus: true,
        });
        self.drag = None;
    }

    fn edit_selected(&mut self) {
        if let Some(id) = self.selected.clone() {
            self.start_editing(id, false);
        }
    }

    fn commit_editing(&mut self) {
        let Some(edit) = self.editing.take() else {
            return;
        };
        let Some(current) = self.map().find(&edit.id).map(|node| node.text.clone()) else {
            return;
        };

        let mut text = edit.buffer.trim().to_owned();
        if edit.is_new && text.is_empty() {
            let parent = self.map().parent_of(&edit.id).map(|node| node.id.clone());
            self.apply("discard empty node", |map| map.remove(&edit.id).map(|_| ()));
            if let Some(parent) = parent {
                self.select_single(parent);
            } else {
                self.clear_selection();
            }
            return;
        }
        if text.is_empty() {
            text = Text::UntitledNode.get(self.lang).to_owned();
        }
        if text == current {
            return;
        }
        self.apply("edit text", |map| map.set_text(&edit.id, text));
    }

    fn cancel_editing(&mut self) {
        let Some(edit) = self.editing.take() else {
            return;
        };
        if edit.is_new {
            let parent = self.map().parent_of(&edit.id).map(|node| node.id.clone());
            self.apply("discard empty node", |map| map.remove(&edit.id).map(|_| ()));
            if let Some(parent) = parent {
                self.select_single(parent);
            } else {
                self.clear_selection();
            }
        }
    }

    fn add_child_to(&mut self, parent: NodeId) {
        self.add_node_at(parent, usize::MAX);
    }

    fn add_node_at(&mut self, parent: NodeId, index: usize) {
        if let Some(id) = self.apply("add node", |map| map.add_child_at(&parent, index, "")) {
            self.select_single(id.clone());
            self.start_editing(id, true);
        }
    }

    fn add_child(&mut self) {
        let root = self.map().root.id.clone();
        let parent = self
            .selected
            .clone()
            .filter(|id| self.map().find(id).is_some())
            .unwrap_or(root);
        self.add_child_to(parent);
    }

    fn add_sibling(&mut self) {
        let root = self.map().root.id.clone();
        let selected = self.selected.clone().unwrap_or_else(|| root.clone());
        let (parent, index) = if selected == root {
            (root, usize::MAX)
        } else {
            match self.map().parent_of(&selected) {
                Some(parent) => {
                    let index = parent
                        .children
                        .iter()
                        .position(|node| node.id == selected)
                        .map_or(usize::MAX, |position| position + 1);
                    (parent.id.clone(), index)
                }
                None => (self.map().root.id.clone(), usize::MAX),
            }
        };
        self.add_node_at(parent, index);
    }

    fn delete_selected(&mut self) {
        let roots = self.selected_roots();
        if roots.is_empty() {
            return;
        }
        if roots.iter().any(|id| id == &self.map().root.id) {
            self.error = Some(Text::ErrorRootDelete.get(self.lang).to_owned());
            return;
        }
        let parent = self.map().parent_of(&roots[0]).map(|node| node.id.clone());
        if self
            .apply("delete node", |map| {
                for id in &roots {
                    map.remove(id)?;
                }
                Ok(())
            })
            .is_some()
        {
            match parent {
                Some(parent) if self.map().find(&parent).is_some() => self.select_single(parent),
                _ => self.clear_selection(),
            }
        }
    }

    fn copy_selected(&mut self) {
        let roots = self.selected_roots();
        if roots.is_empty() {
            return;
        }
        let mut copies = Vec::with_capacity(roots.len());
        for id in roots {
            let Some(node) = self.map().find(&id) else {
                continue;
            };
            let mut copied = node.clone();
            clear_subtree_positions(&mut copied);
            copies.push(copied);
        }
        if !copies.is_empty() {
            self.node_clipboard = Some(copies);
        }
    }

    fn cut_selected(&mut self) -> bool {
        let roots = self.selected_roots();
        if roots.is_empty() {
            return false;
        }
        if roots.iter().any(|id| id == &self.map().root.id) {
            self.error = Some(Text::ErrorRootCut.get(self.lang).to_owned());
            return false;
        }
        let mut copies = Vec::with_capacity(roots.len());
        for id in &roots {
            let Some(node) = self.map().find(id) else {
                return false;
            };
            let mut copied = node.clone();
            clear_subtree_positions(&mut copied);
            copies.push(copied);
        }
        let parent = self.map().parent_of(&roots[0]).map(|node| node.id.clone());
        if self
            .apply("Taglia nodo", |map| {
                for id in &roots {
                    map.remove(id)?;
                }
                Ok(())
            })
            .is_some()
        {
            self.node_clipboard = Some(copies);
            match parent {
                Some(parent) if self.map().find(&parent).is_some() => self.select_single(parent),
                _ => self.clear_selection(),
            }
            true
        } else {
            false
        }
    }

    fn paste_clipboard(&mut self) -> bool {
        let Some(clipboard) = self.node_clipboard.clone() else {
            return false;
        };
        if clipboard.is_empty() {
            return false;
        }
        let root = self.map().root.id.clone();
        let parent = self
            .selected
            .clone()
            .filter(|id| self.map().find(id).is_some())
            .unwrap_or(root);
        let inserted = self.apply("Incolla nodo", |map| {
            let mut inserted = Vec::with_capacity(clipboard.len());
            for mut node in clipboard {
                clear_subtree_positions(&mut node);
                inserted.push(map.insert_subtree(&parent, usize::MAX, node)?);
            }
            map.set_collapsed(&parent, false)?;
            Ok(inserted)
        });
        if let Some(inserted) = inserted {
            self.select_many(inserted);
            true
        } else {
            false
        }
    }

    fn duplicate_selected(&mut self) -> bool {
        let roots = self.selected_roots();
        if roots.is_empty() {
            return false;
        }
        let root_id = self.map().root.id.clone();
        let mut plans = Vec::with_capacity(roots.len());
        for id in roots.iter().rev() {
            let Some(node) = self.map().find(id) else {
                continue;
            };
            let mut copy = node.clone();
            clear_subtree_positions(&mut copy);
            let (parent, index) = if id == &root_id {
                (root_id.clone(), usize::MAX)
            } else if let Some(parent) = self.map().parent_of(id) {
                let index = parent
                    .children
                    .iter()
                    .position(|child| &child.id == id)
                    .map_or(usize::MAX, |position| position + 1);
                (parent.id.clone(), index)
            } else {
                continue;
            };
            plans.push((parent, index, copy));
        }
        if plans.is_empty() {
            return false;
        }
        let inserted = self.apply("Duplica nodo", |map| {
            let mut inserted = Vec::with_capacity(plans.len());
            for (parent, index, copy) in plans {
                let new_id = map.insert_subtree(&parent, index, copy)?;
                map.set_collapsed(&parent, false)?;
                inserted.push(new_id);
            }
            Ok(inserted)
        });
        if let Some(mut inserted) = inserted {
            inserted.reverse();
            self.select_many(inserted);
            true
        } else {
            false
        }
    }

    fn navigate(&mut self, key: Key) {
        let root = self.map().root.id.clone();
        let Some(selected) = self.selected.clone() else {
            self.select_single(root);
            return;
        };
        let target = match key {
            Key::ArrowLeft => self.map().parent_of(&selected).map(|node| node.id.clone()),
            Key::ArrowRight => self
                .map()
                .find(&selected)
                .and_then(|node| node.children.first())
                .map(|node| node.id.clone()),
            Key::ArrowUp | Key::ArrowDown => {
                if selected == root {
                    None
                } else {
                    self.map().parent_of(&selected).and_then(|parent| {
                        let position = parent
                            .children
                            .iter()
                            .position(|node| node.id == selected)?;
                        let index = if key == Key::ArrowUp {
                            position.checked_sub(1)
                        } else {
                            Some(position + 1)
                        };
                        index
                            .and_then(|index| parent.children.get(index))
                            .map(|node| node.id.clone())
                    })
                }
            }
            _ => None,
        };
        if let Some(target) = target {
            self.select_single(target);
        }
    }

    fn handle_launcher_keys(&mut self, context: &egui::Context) {
        if context.egui_wants_keyboard_input() {
            return;
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::N)) {
            self.new_map();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::O)) {
            self.pick_file();
        }
        if self.launcher_can_return
            && context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape))
        {
            self.screen = Screen::Editor;
        }
    }

    fn handle_keys(&mut self, context: &egui::Context) {
        if self.editing.is_some() || context.egui_wants_keyboard_input() {
            return;
        }

        let command_shift = Modifiers {
            command: true,
            shift: true,
            ..Default::default()
        };
        if context.input_mut(|input| input.consume_key(command_shift, Key::A)) {
            if !self.ai_open {
                self.commit_editing();
            }
            self.ai_open = !self.ai_open;
        }
        if context.input_mut(|input| input.consume_key(command_shift, Key::F)) {
            self.sources_open = !self.sources_open;
        }
        if context.input_mut(|input| input.consume_key(command_shift, Key::I)) {
            if !self.node_panel_open {
                self.commit_editing();
            }
            self.node_panel_open = !self.node_panel_open;
        }
        if context.input_mut(|input| input.consume_key(command_shift, Key::Z)) {
            self.redo();
        } else if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::Z)) {
            self.undo();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::Y)) {
            self.redo();
        }
        if context.input_mut(|input| input.consume_key(command_shift, Key::S)) {
            self.save_as();
        } else if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::S)) {
            self.save();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::O)) {
            self.pick_file();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::N)) {
            self.new_map();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::F)) {
            self.open_search();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::C)) {
            self.copy_selected();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::X)) {
            self.cut_selected();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::V)) {
            self.paste_clipboard();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::D)) {
            self.duplicate_selected();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::A)) {
            self.select_all();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::Comma)) {
            if !self.settings_open {
                self.commit_editing();
            }
            self.settings_open = !self.settings_open;
        }
        let shift_only = Modifiers {
            shift: true,
            ..Default::default()
        };
        if context.input_mut(|input| input.consume_key(shift_only, Key::F3)) {
            self.step_search(false);
        } else if context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F3)) {
            self.step_search(true);
        }
        if context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F)) {
            self.fit_pending = true;
        }
        if context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Tab)) {
            self.add_child();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter)) {
            self.add_sibling();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::F2)) {
            self.edit_selected();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Delete))
            || context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Backspace))
        {
            self.delete_selected();
        }
        if context.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
            if self.search_open {
                self.close_search();
            } else {
                self.clear_selection();
            }
        }
        for key in [
            Key::ArrowLeft,
            Key::ArrowRight,
            Key::ArrowUp,
            Key::ArrowDown,
        ] {
            if context.input_mut(|input| input.consume_key(Modifiers::NONE, key)) {
                self.navigate(key);
            }
        }
    }

    fn handle_close(&mut self, context: &egui::Context) {
        if self.allow_close || !context.input(|input| input.viewport().close_requested()) {
            return;
        }
        self.commit_editing();
        if self.editor.is_dirty() && !self.confirm_discard() {
            context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        } else {
            if self.path.is_none() {
                // Closing an untitled document discards its draft.
                self.cleanup_draft();
            }
            self.allow_close = true;
        }
    }

    fn update_window_title(&mut self, context: &egui::Context) {
        let label = self
            .path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| self.map().title.clone());
        let title = window_title(self.screen, &label, self.editor.is_dirty());
        if title != self.window_title {
            context.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
    }

    fn apply_visuals(&mut self, context: &egui::Context) {
        let key = (self.theme.clone(), self.prefs.animations);
        if self.applied_style.as_ref() == Some(&key) {
            return;
        }
        style::apply(context, &self.tokens, self.prefs.animations);
        self.applied_style = Some(key);
    }

    /// The launcher: recent documents plus the three explicit entry points.
    /// The editor underneath is left untouched.
    fn launcher(&mut self, ui: &mut egui::Ui) {
        let tokens = self.tokens;
        let lang = self.lang;
        let mut action = None;

        egui::CentralPanel::default()
            .frame(egui::Frame::default().fill(tokens.bg))
            .show(ui, |ui| {
                // Vertical scrolling keeps long lists reachable on short
                // windows; the width adapts to the window instead of clipping.
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.vertical_centered(|ui| {
                            let column = launcher_column_width(ui.available_width());
                            ui.allocate_ui_with_layout(
                                egui::vec2(column, 0.0),
                                egui::Layout::top_down(egui::Align::LEFT),
                                |ui| {
                                    ui.add_space(44.0);
                                    ui.label(
                                        RichText::new(APP_NAME)
                                            .size(28.0)
                                            .color(tokens.text),
                                    );
                                    ui.label(
                                        RichText::new(Text::LauncherSubtitle.get(lang))
                                            .color(tokens.text_muted),
                                    );
                                    ui.add_space(style::SPACE_5);

                                    // Wrapping moves buttons to the next line when
                                    // they no longer fit, so none is cut off.
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.button(Text::NewMap.get(lang)).clicked() {
                                            action = Some(LauncherAction::New);
                                        }
                                        if ui.button(Text::OpenMap.get(lang)).clicked() {
                                            action = Some(LauncherAction::Open);
                                        }
                                        if ui.button(Text::QuickGuide.get(lang)).clicked() {
                                            action = Some(LauncherAction::Guide);
                                        }
                                        if self.launcher_can_return
                                            && ui.button(Text::BackToEditor.get(lang)).clicked()
                                        {
                                            action = Some(LauncherAction::Back);
                                        }
                                    });
                                    ui.add_space(style::SPACE_5);

                                    if let Some(error) = &self.error {
                                        ui.label(RichText::new(error).color(tokens.error));
                                        ui.add_space(style::SPACE_3);
                                    }

                                    ui.label(
                                        RichText::new(Text::Recent.get(lang))
                                            .size(style::FONT_BODY)
                                            .color(tokens.text),
                                    );
                                    ui.add_space(style::SPACE_2);

                                    if self.recent.is_empty() {
                                        ui.label(
                                            RichText::new(Text::NoRecent.get(lang))
                                                .color(tokens.text_muted),
                                        );
                                    } else {
                                        for index in 0..self.recent.len() {
                                            let (title, subtitle, available) = {
                                                let entry = self
                                                    .recent
                                                    .get(index)
                                                    .expect("index comes from len");
                                                let parent = entry
                                                    .path
                                                    .parent()
                                                    .map(|parent| {
                                                        parent.to_string_lossy().into_owned()
                                                    })
                                                    .unwrap_or_default();
                                                (
                                                    truncate(&entry.title, 42),
                                                    format!(
                                                        "{} · {}",
                                                        truncate(&parent, 44),
                                                        format_timestamp(
                                                            lang,
                                                            now_ms().saturating_sub(entry.opened_at),
                                                        )
                                                    ),
                                                    entry.is_available(),
                                                )
                                            };
                                            egui::Frame::default()
                                                .fill(tokens.surface)
                                                .stroke(Stroke::new(1.0, tokens.border))
                                                .corner_radius(CornerRadius::same(
                                                    style::RADIUS_PANEL,
                                                ))
                                                .inner_margin(egui::Margin::symmetric(12, 8))
                                                .show(ui, |ui| {
                                                    // The title fills the row and truncates to
                                                    // fit; space is reserved so the remove button
                                                    // is always visible at the right edge.
                                                    ui.horizontal(|ui| {
                                                        let color = if available {
                                                            tokens.text
                                                        } else {
                                                            tokens.text_muted
                                                        };
                                                        let title_width =
                                                            (ui.available_width() - 32.0).max(0.0);
                                                        let open = ui.add(
                                                            egui::Button::new(
                                                                RichText::new(title).color(color),
                                                            )
                                                            .truncate()
                                                            .min_size(egui::vec2(
                                                                title_width,
                                                                0.0,
                                                            )),
                                                        );
                                                        if open.clicked() {
                                                            action =
                                                                Some(LauncherAction::OpenRecent(
                                                                    index,
                                                                ));
                                                        }
                                                        ui.with_layout(
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                if ui
                                                                    .button("×")
                                                                    .on_hover_text(
                                                                        Text::RemoveRecentHint
                                                                            .get(lang),
                                                                    )
                                                                    .clicked()
                                                                {
                                                                    action = Some(
                                                                        LauncherAction::RemoveRecent(
                                                                            index,
                                                                        ),
                                                                    );
                                                                }
                                                            },
                                                        );
                                                    });
                                                    // Metadata gets its own wrapping line so a
                                                    // long path never pushes controls off-screen.
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.label(
                                                            RichText::new(subtitle)
                                                                .size(style::FONT_SMALL)
                                                                .color(tokens.text_muted),
                                                        );
                                                        if !available {
                                                            ui.label(
                                                                RichText::new(Text::Unavailable.get(lang))
                                                                    .size(style::FONT_SMALL)
                                                                    .color(tokens.warning),
                                                            );
                                                        }
                                                    });
                                                });
                                            ui.add_space(style::SPACE_2);
                                        }
                                    }
                                },
                            );
                        });
                    });
            });

        match action {
            Some(LauncherAction::New) => self.new_map(),
            Some(LauncherAction::Open) => self.pick_file(),
            Some(LauncherAction::Guide) => self.open_guide(),
            Some(LauncherAction::Back) => self.screen = Screen::Editor,
            Some(LauncherAction::OpenRecent(index)) => {
                if let Some(path) = self.recent.get(index).map(|entry| entry.path.clone()) {
                    self.load(path);
                }
            }
            Some(LauncherAction::RemoveRecent(index)) => self.remove_recent(index),
            None => {}
        }
    }

    fn remove_recent(&mut self, index: usize) {
        if self.recent.remove(index) {
            self.recent.save_in(self.config.as_ref());
        }
    }

    fn set_language(&mut self, pref: &str) {
        self.prefs.language = match pref {
            "en" | "it" => pref.to_owned(),
            _ => "system".to_owned(),
        };
        self.lang = self.prefs.lang_or(self.system_lang);
        self.prefs.save_in(self.config.as_ref());
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let tokens = self.tokens;
        let lang = self.lang;
        let can_undo = self.editing.is_none() && self.editor.can_undo();
        let can_redo = self.editing.is_none() && self.editor.can_redo();
        // The toolbar is an overlay anchored over the canvas. When side panels
        // leave a narrow canvas, shift it over the remaining area and wrap its
        // buttons instead of letting it paint over a panel's controls.
        let toolbar_max_width = (ui.available_width() - 24.0).max(220.0);
        let left_inset = if self.node_panel_open {
            NODE_PANEL_WIDTH
        } else {
            0.0
        };
        let right_inset = if self.ai_open { self.ai_width } else { 0.0 };
        let anchor = egui::vec2(
            (left_inset - right_inset) * 0.5,
            12.0 + self.search_bar_height,
        );

        egui::Area::new(egui::Id::unique("mappamente_toolbar"))
            .anchor(Align2::CENTER_TOP, anchor)
            .order(egui::Order::Foreground)
            .show(ui.ctx(), |ui| {
                ui.set_max_width(toolbar_max_width);
                egui::Frame::default()
                    .fill(tokens.surface)
                    .stroke(Stroke::new(1.0, tokens.border))
                    .corner_radius(CornerRadius::same(style::RADIUS_PANEL))
                    .shadow(tokens.floating_shadow())
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if self.toolbar_button(
                                ui,
                                Icon::New,
                                false,
                                true,
                                Text::ToolbarNew.get(lang),
                            ) {
                                self.new_map();
                            }
                            if self.toolbar_button(
                                ui,
                                Icon::Open,
                                false,
                                true,
                                Text::ToolbarOpen.get(lang),
                            ) {
                                self.pick_file();
                            }
                            if self.toolbar_button(
                                ui,
                                Icon::Save,
                                false,
                                true,
                                Text::ToolbarSave.get(lang),
                            ) {
                                self.save();
                            }
                            if !self.ai_open
                                && self.toolbar_button(
                                    ui,
                                    Icon::SaveAs,
                                    false,
                                    true,
                                    Text::ToolbarSaveAs.get(lang),
                                )
                            {
                                self.save_as();
                            }
                            let export_busy = !matches!(self.export_state, ExportState::Idle);
                            let export_tooltip = if export_busy {
                                Text::ExportBusy.get(lang)
                            } else {
                                Text::ExportTooltip.get(lang)
                            };
                            let export = self.toolbar_icon_response(
                                ui,
                                Icon::Export,
                                false,
                                !export_busy,
                                export_tooltip,
                            );
                            egui::Popup::menu(&export).show(|ui| {
                                if ui
                                    .add_enabled(
                                        !export_busy,
                                        egui::Button::new(Text::ExportSvg.get(lang)),
                                    )
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Svg, ui.ctx());
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(
                                        !export_busy,
                                        egui::Button::new(Text::ExportPng.get(lang)),
                                    )
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Png, ui.ctx());
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(
                                        !export_busy,
                                        egui::Button::new(Text::ExportPdf.get(lang)),
                                    )
                                    .on_hover_text(Text::ExportPdfHint.get(lang))
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Pdf, ui.ctx());
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(
                                        !export_busy,
                                        egui::Button::new(Text::ExportJpeg.get(lang)),
                                    )
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Jpeg, ui.ctx());
                                    ui.close();
                                }
                                ui.separator();
                                if ui
                                    .add_enabled(
                                        !export_busy,
                                        egui::Button::new(Text::ExportOpml.get(lang)),
                                    )
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Opml, ui.ctx());
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(
                                        !export_busy,
                                        egui::Button::new(Text::ExportFreemind.get(lang)),
                                    )
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Freemind, ui.ctx());
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button(Text::CopyImage.get(lang)).clicked() {
                                    self.copy_map_image(ui.ctx());
                                    ui.close();
                                }
                            });

                            ui.separator();
                            if self.toolbar_button(
                                ui,
                                Icon::Undo,
                                false,
                                can_undo,
                                Text::ToolbarUndo.get(lang),
                            ) {
                                self.undo();
                            }
                            if self.toolbar_button(
                                ui,
                                Icon::Redo,
                                false,
                                can_redo,
                                Text::ToolbarRedo.get(lang),
                            ) {
                                self.redo();
                            }
                            if self.toolbar_button(
                                ui,
                                Icon::Fit,
                                false,
                                true,
                                Text::ToolbarFit.get(lang),
                            ) {
                                self.fit_pending = true;
                            }

                            ui.separator();
                            if self.toolbar_button(
                                ui,
                                Icon::Ai,
                                self.ai_open,
                                true,
                                Text::ToolbarAi.get(lang),
                            ) {
                                if !self.ai_open {
                                    self.commit_editing();
                                }
                                self.ai_open = !self.ai_open;
                            }
                            let source_count = self.editor.map().sources.len();
                            let sources_tip =
                                fill(lang, Text::ToolbarSources, &[&source_count.to_string()]);
                            if self.toolbar_button(
                                ui,
                                Icon::Sources,
                                self.sources_open,
                                true,
                                &sources_tip,
                            ) {
                                self.sources_open = !self.sources_open;
                            }
                            if self.toolbar_button(
                                ui,
                                Icon::Inspector,
                                self.node_panel_open,
                                true,
                                Text::ToolbarNodePanel.get(lang),
                            ) {
                                if !self.node_panel_open {
                                    self.commit_editing();
                                }
                                self.node_panel_open = !self.node_panel_open;
                            }

                            ui.separator();
                            if !self.ai_open {
                                let layout_tip = fill(
                                    lang,
                                    Text::LayoutTooltip,
                                    &[layout_name(lang, self.kind)],
                                );
                                if self.toolbar_button(ui, Icon::Layout, false, true, &layout_tip) {
                                    self.cycle_layout();
                                }
                                let theme_tip = fill(
                                    lang,
                                    Text::ThemeTooltip,
                                    &[&theme_label(lang, &self.theme)],
                                );
                                if self.toolbar_button(ui, Icon::Theme, false, true, &theme_tip) {
                                    self.cycle_theme();
                                }
                                if self.toolbar_button(
                                    ui,
                                    Icon::Grid,
                                    self.prefs.grid,
                                    true,
                                    Text::DotGrid.get(lang),
                                ) {
                                    self.prefs.grid = !self.prefs.grid;
                                    self.prefs.save_in(self.config.as_ref());
                                }
                            }

                            ui.menu_button(
                                RichText::new("⋯").size(16.0).color(tokens.text_muted),
                                |ui| {
                                    if ui.button(Text::MenuHome.get(lang)).clicked() {
                                        self.show_launcher();
                                        ui.close();
                                    }
                                    if ui.button(Text::MenuSaveAs.get(lang)).clicked() {
                                        self.save_as();
                                        ui.close();
                                    }
                                    if ui.button(Text::MenuSettings.get(lang)).clicked() {
                                        self.commit_editing();
                                        self.settings_open = true;
                                        ui.close();
                                    }
                                    #[cfg(windows)]
                                    if ui.button(Text::MenuAssociate.get(lang)).clicked() {
                                        self.associate_mappa_files();
                                        ui.close();
                                    }
                                    ui.separator();
                                    ui.label(
                                        RichText::new(Text::MenuEdit.get(lang))
                                            .size(11.0)
                                            .color(tokens.text_muted),
                                    );
                                    let selected_id = self
                                        .selected
                                        .clone()
                                        .filter(|id| self.map().find(id).is_some());
                                    let has_selection = selected_id.is_some();
                                    let can_cut = selected_id
                                        .as_deref()
                                        .is_some_and(|id| id != self.map().root.id);
                                    let can_paste = self.node_clipboard.is_some();
                                    if ui
                                        .add_enabled(
                                            has_selection,
                                            egui::Button::new(Text::EditCopy.get(lang)),
                                        )
                                        .clicked()
                                    {
                                        self.copy_selected();
                                        ui.close();
                                    }
                                    if ui
                                        .add_enabled(
                                            can_cut,
                                            egui::Button::new(Text::EditCut.get(lang)),
                                        )
                                        .clicked()
                                    {
                                        self.cut_selected();
                                        ui.close();
                                    }
                                    if ui
                                        .add_enabled(
                                            can_paste,
                                            egui::Button::new(Text::EditPaste.get(lang)),
                                        )
                                        .clicked()
                                    {
                                        self.paste_clipboard();
                                        ui.close();
                                    }
                                    if ui
                                        .add_enabled(
                                            has_selection,
                                            egui::Button::new(Text::EditDuplicate.get(lang)),
                                        )
                                        .clicked()
                                    {
                                        self.duplicate_selected();
                                        ui.close();
                                    }
                                    if ui.button(Text::EditSelectAll.get(lang)).clicked() {
                                        self.select_all();
                                        ui.close();
                                    }
                                    if ui.button(Text::MenuSearch.get(lang)).clicked() {
                                        self.open_search();
                                        ui.close();
                                    }
                                    ui.separator();
                                    ui.label(
                                        RichText::new(Text::MenuLayout.get(lang))
                                            .size(11.0)
                                            .color(tokens.text_muted),
                                    );
                                    for kind in [
                                        LayoutKind::Tree,
                                        LayoutKind::Radial,
                                        LayoutKind::Logical,
                                        LayoutKind::Down,
                                    ] {
                                        if ui
                                            .selectable_label(
                                                self.kind == kind,
                                                layout_name(lang, kind),
                                            )
                                            .clicked()
                                        {
                                            self.set_layout(kind);
                                            ui.close();
                                        }
                                    }
                                    if ui.button(Text::ResetPositions.get(lang)).clicked() {
                                        self.reset_manual_positions();
                                        ui.close();
                                    }
                                    ui.separator();
                                    ui.label(
                                        RichText::new(Text::MenuTheme.get(lang))
                                            .size(11.0)
                                            .color(tokens.text_muted),
                                    );
                                    for name in Palette::NAMES {
                                        if ui
                                            .selectable_label(
                                                self.theme == name,
                                                theme_label(lang, name),
                                            )
                                            .clicked()
                                        {
                                            self.set_theme(name);
                                            ui.close();
                                        }
                                    }
                                    ui.separator();
                                    ui.label(
                                        RichText::new(Text::MenuLanguage.get(lang))
                                            .size(11.0)
                                            .color(tokens.text_muted),
                                    );
                                    for (pref, label) in [
                                        ("system", Text::LanguageSystem.get(lang)),
                                        ("it", Lang::It.label()),
                                        ("en", Lang::En.label()),
                                    ] {
                                        if ui
                                            .selectable_label(self.prefs.language == pref, label)
                                            .clicked()
                                        {
                                            self.set_language(pref);
                                            ui.close();
                                        }
                                    }
                                    ui.separator();
                                    if ui
                                        .checkbox(&mut self.prefs.grid, Text::DotGrid.get(lang))
                                        .changed()
                                    {
                                        self.prefs.save_in(self.config.as_ref());
                                    }
                                    if ui
                                        .checkbox(
                                            &mut self.prefs.animations,
                                            Text::Animations.get(lang),
                                        )
                                        .changed()
                                    {
                                        self.applied_style = None;
                                        self.prefs.save_in(self.config.as_ref());
                                    }
                                },
                            )
                            .response
                            .on_hover_text(Text::ViewOptions.get(lang));
                        });
                    });
            });
    }

    fn toolbar_button(
        &self,
        ui: &mut egui::Ui,
        icon: Icon,
        selected: bool,
        enabled: bool,
        tooltip: &str,
    ) -> bool {
        let response = self.toolbar_icon_response(ui, icon, selected, enabled, tooltip);
        enabled && response.clicked()
    }

    fn toolbar_icon_response(
        &self,
        ui: &mut egui::Ui,
        icon: Icon,
        selected: bool,
        enabled: bool,
        tooltip: &str,
    ) -> egui::Response {
        let (rect, response) = ui.allocate_exact_size(egui::vec2(32.0, 30.0), Sense::click());
        let hovered = response.hovered() && enabled;
        let fill = if selected {
            self.tokens.accent_soft
        } else if hovered {
            self.tokens.surface_muted
        } else {
            Color32::TRANSPARENT
        };
        if fill.a() > 0 {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(style::RADIUS_CONTROL), fill);
        }
        let color = if !enabled {
            self.tokens.text_faint
        } else if selected {
            self.tokens.accent
        } else if hovered {
            self.tokens.text
        } else {
            self.tokens.text_muted
        };
        icons::draw(ui.painter(), rect.shrink(5.0), icon, color);
        response.on_hover_text(tooltip)
    }

    /// Concise success message for a PDF, based on the generated file.
    fn pdf_export_notice(lang: Lang, info: &export::PdfExportInfo) -> String {
        let pages = if info.pages == 1 {
            Text::PdfPagesOne.get(lang).to_owned()
        } else {
            fill(
                lang,
                Text::PdfPagesMany,
                &[
                    &info.pages.to_string(),
                    &info.columns.to_string(),
                    &info.rows.to_string(),
                ],
            )
        };
        let readability = match info.readability() {
            export::PdfReadability::Readable => Text::PdfReadable.get(lang),
            export::PdfReadability::Small => Text::PdfSmall.get(lang),
            export::PdfReadability::Overview => Text::PdfOverview.get(lang),
        };
        fill(
            lang,
            Text::PdfNotice,
            &[
                &pages,
                &format!("{:.0}", info.scale_percent()),
                &format!("{:.1}", info.text_size_pt),
                readability,
            ],
        )
    }

    fn export_map(&mut self, format: ExportFormat, context: &egui::Context) {
        // A second request while one is running would duplicate work and could
        // deliver results out of order. The UI keeps every export button busy.
        if !matches!(self.export_state, ExportState::Idle) {
            return;
        }
        self.commit_editing();
        let lang = self.lang;
        let stem = sanitize_file_name(&self.map().title);
        let label = format.label();
        let extension = format.extension();
        let Some(path) = rfd::FileDialog::new()
            .set_file_name(format!("{stem}.{extension}"))
            .add_filter(label, &[extension])
            .save_file()
        else {
            return;
        };
        let path = ensure_extension(path, extension);
        // The worker owns a snapshot: it never touches `self` or any egui state.
        let snapshot = self.editor.map().clone();
        let epoch = self.export_epoch;
        let job = move || {
            match format {
                ExportFormat::Svg => export::export_svg(&snapshot, &path).map(|()| None),
                ExportFormat::Png => export::export_png(&snapshot, &path).map(|()| None),
                ExportFormat::Pdf => export::export_pdf_with_info(&snapshot, &path)
                    .map(|info| Some(MappamenteApp::pdf_export_notice(lang, &info))),
                ExportFormat::Jpeg => export::export_jpeg(&snapshot, &path).map(|()| None),
                ExportFormat::Opml => export::export_opml(&snapshot, &path).map(|()| None),
                ExportFormat::Freemind => export::export_freemind(&snapshot, &path).map(|()| None),
            }
            .map_err(|error| format!("{error:#}"))
        };
        self.export_receiver = Some(spawn_export(
            label,
            epoch,
            context.clone(),
            Text::ExportWorkerPanic.get(lang),
            job,
        ));
        self.export_state = ExportState::Running { format };
        self.notice = None;
        self.error = None;
    }

    /// Renders the current map off the clipboard path and copies it as RGBA.
    fn copy_map_image(&mut self, context: &egui::Context) {
        self.commit_editing();
        let lang = self.lang;
        let snapshot = self.editor.map().clone();
        let result = export::render_map_rgba(&snapshot).and_then(|(width, height, rgba)| {
            let mut clipboard = arboard::Clipboard::new()
                .map_err(|error| anyhow::anyhow!("clipboard unavailable: {error}"))?;
            clipboard
                .set_image(arboard::ImageData {
                    width: width as usize,
                    height: height as usize,
                    bytes: std::borrow::Cow::Owned(rgba),
                })
                .map_err(|error| anyhow::anyhow!("clipboard error: {error}"))?;
            Ok(())
        });
        match result {
            Ok(()) => {
                self.error = None;
                self.notice = Some(Text::ImageCopied.get(lang).to_owned());
            }
            Err(error) => {
                self.notice = None;
                self.error = Some(fill(lang, Text::CopyImageFailed, &[&format!("{error:#}")]));
            }
        }
        context.request_repaint();
    }

    /// Applies a finished export on the UI thread only. Called once per frame.
    fn poll_export(&mut self, context: &egui::Context) {
        let Some(receiver) = &self.export_receiver else {
            return;
        };
        match receiver.try_recv() {
            Ok(outcome) => {
                self.export_receiver = None;
                self.export_state = ExportState::Idle;
                // The document changed while the worker was running: the file
                // may be valid, but it is not the document the user now sees.
                if outcome.epoch != self.export_epoch {
                    return;
                }
                match outcome.result {
                    Ok(detail) => {
                        self.error = None;
                        self.notice = Some(detail.unwrap_or_else(|| {
                            fill(self.lang, Text::ExportSuccess, &[outcome.label])
                        }));
                    }
                    Err(error) => {
                        self.notice = None;
                        self.error = Some(fill(self.lang, Text::ExportFailed, &[&error]));
                    }
                }
                context.request_repaint();
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.export_receiver = None;
                self.export_state = ExportState::Idle;
                self.notice = None;
                self.error = Some(Text::ExportInterrupted.get(self.lang).to_owned());
                context.request_repaint();
            }
        }
    }

    /// Invalidates any in-flight export when the current document is replaced.
    fn reset_export_state(&mut self) {
        self.export_epoch = self.export_epoch.wrapping_add(1);
        self.export_state = ExportState::Idle;
        self.export_receiver = None;
        self.notice = None;
    }

    fn set_layout(&mut self, kind: LayoutKind) {
        if kind == self.kind {
            return;
        }
        self.commit_editing();
        if self
            .apply("change layout", |map| {
                map.set_layout(kind);
                Ok(())
            })
            .is_some()
        {
            self.fit_pending = true;
        }
    }

    fn reset_manual_positions(&mut self) {
        self.commit_editing();
        if self
            .apply("reset manual positions", |map| {
                map.clear_manual_positions();
                Ok(())
            })
            .is_some()
        {
            self.fit_pending = true;
        }
    }

    fn cycle_layout(&mut self) {
        let order = [
            LayoutKind::Tree,
            LayoutKind::Radial,
            LayoutKind::Logical,
            LayoutKind::Down,
        ];
        let index = order
            .iter()
            .position(|kind| *kind == self.kind)
            .unwrap_or(0);
        self.set_layout(order[(index + 1) % order.len()]);
    }

    fn set_theme(&mut self, theme: &str) {
        if theme == self.theme {
            return;
        }
        self.commit_editing();
        if self
            .apply("change theme", |map| {
                map.theme = theme.to_owned();
                Ok(())
            })
            .is_some()
        {
            self.prefs.theme = Some(theme.to_owned());
            self.prefs.save_in(self.config.as_ref());
        }
    }

    fn cycle_theme(&mut self) {
        let index = Palette::NAMES
            .iter()
            .position(|name| *name == self.theme)
            .unwrap_or(0);
        let next = Palette::NAMES[(index + 1) % Palette::NAMES.len()];
        self.set_theme(next);
    }

    fn paint_status(&self, painter: &egui::Painter, viewport: egui::Rect) {
        let tokens = self.tokens;
        let dirty = self.editor.is_dirty();
        let file_name = self
            .path
            .as_ref()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| self.map().title.clone());
        let file_name = truncate(&file_name, 34);
        let lang = self.lang;
        let nodes = self.map().node_count();
        let nodes_text = if nodes == 1 {
            Text::StatusNodesOne.get(lang).to_owned()
        } else {
            fill(lang, Text::StatusNodesMany, &[&nodes.to_string()])
        };
        let state = if dirty {
            Text::StatusUnsaved.get(lang)
        } else {
            Text::StatusSaved.get(lang)
        };
        let text = format!(
            "{file_name}   ·   {state}   ·   {:.0}%   ·   {nodes_text}",
            self.zoom * 100.0
        );
        let font = FontId::proportional(style::FONT_SMALL);
        let status = painter.layout_no_wrap(text, font.clone(), tokens.text_muted);
        let text_width = (viewport.width() - 48.0).clamp(180.0, 440.0);
        let error = self
            .error
            .as_ref()
            .map(|error| painter.layout(error.clone(), font.clone(), tokens.error, text_width));
        // No invented percentages: heavy exports only report an indeterminate
        // "in progress" state. A completed export keeps a short success notice.
        let message = match &self.export_state {
            ExportState::Running { format, .. } => Some((
                fill(lang, Text::ExportRunning, &[format.label()]),
                tokens.warning,
            )),
            _ => self
                .notice
                .as_ref()
                .map(|notice| (notice.clone(), tokens.success)),
        }
        .map(|(text, color)| (painter.layout(text, font, color, text_width), color));

        let padding = 10.0;
        let dot_width = 14.0;
        let error_height = error
            .as_ref()
            .map_or(0.0, |galley| galley.size().y + style::SPACE_1);
        let message_height = message
            .as_ref()
            .map_or(0.0, |(galley, _)| galley.size().y + style::SPACE_1);
        let width = (status.size().x + dot_width + padding * 2.0)
            .max(
                error
                    .as_ref()
                    .map_or(0.0, |galley| galley.size().x + padding * 2.0),
            )
            .max(
                message
                    .as_ref()
                    .map_or(0.0, |(galley, _)| galley.size().x + padding * 2.0),
            )
            .min(viewport.width() - 24.0);
        let height = status.size().y + error_height + message_height + padding * 2.0;
        let rect = egui::Rect::from_min_size(
            egui::pos2(
                viewport.center().x - width * 0.5,
                viewport.bottom() - 12.0 - height,
            ),
            egui::vec2(width, height),
        );
        let radius = CornerRadius::same(style::RADIUS_PANEL);
        let radius_soft = CornerRadius::same(style::RADIUS_PANEL.saturating_add(1));
        let shadow = tokens.status_shadow();

        painter.rect_filled(
            rect.translate(egui::vec2(
                f32::from(shadow.offset[0]),
                f32::from(shadow.offset[1]),
            ))
            .expand(f32::from(shadow.spread) + 1.0),
            radius_soft,
            style::with_alpha(shadow.color, 14),
        );
        painter.rect_filled(rect, radius, tokens.surface);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, tokens.border),
            StrokeKind::Inside,
        );

        let line_y = rect.top() + padding + error_height + message_height;
        painter.circle_filled(
            egui::pos2(rect.left() + padding + 3.0, line_y + status.size().y * 0.5),
            3.0,
            if dirty {
                tokens.warning
            } else {
                tokens.success
            },
        );
        painter.galley(
            egui::pos2(rect.left() + padding + dot_width, line_y),
            status,
            tokens.text_muted,
        );
        if let Some(error) = error {
            painter.galley(
                egui::pos2(rect.left() + padding, rect.top() + padding),
                error,
                tokens.error,
            );
        }
        if let Some((message, color)) = message {
            painter.galley(
                egui::pos2(rect.left() + padding, rect.top() + padding + error_height),
                message,
                color,
            );
        }
    }

    fn canvas(&mut self, ui: &mut egui::Ui) {
        let tokens = self.tokens;
        // The root UI is already the remaining area after the AI panel. A
        // nested CentralPanel would use the full parent rect and paint over
        // the panel; a frame consumes exactly the space left by the side panel.
        egui::Frame::default().fill(tokens.bg).show(ui, |ui| {
            let available = ui.available_size();
            let (response, painter) = ui.allocate_painter(available, Sense::click_and_drag());
            let viewport = response.rect;
            if viewport.width() < 2.0 || viewport.height() < 2.0 {
                return;
            }

            if self.fit_pending {
                self.begin_fit(ui.ctx(), viewport);
                self.fit_pending = false;
            }
            self.update_fit_animation(ui.ctx());

            let now = ui.input(|input| input.time);
            self.track_node_births(now);
            let pointer = ui.input(|input| input.pointer.hover_pos());
            self.hovered = pointer
                .and_then(|position| self.node_at(position, viewport))
                .map(|node| node.id.clone());

            // Trackpad pinch zoom takes precedence; fall back to scroll-wheel zoom.
            let zoom_delta = ui.input(|input| input.zoom_delta());
            let scroll = ui.input(|input| input.smooth_scroll_delta.y);
            if response.hovered() && (zoom_delta != 1.0 || scroll.abs() > 0.01) {
                self.fit_animation = None;
                let pointer = pointer.unwrap_or_else(|| viewport.center());
                let before = self.world_at(pointer, viewport);
                let factor = if zoom_delta != 1.0 {
                    zoom_delta
                } else {
                    (scroll * 0.0015).exp()
                };
                self.zoom = (self.zoom * factor).clamp(0.08, 4.0);
                let after = self.world_at(pointer, viewport);
                self.view_center.x += before.x - after.x;
                self.view_center.y += before.y - after.y;
            }

            self.handle_canvas_input(ui, &response, viewport);

            self.paint_grid(&painter, viewport);
            self.paint_edges(&painter, viewport);
            self.paint_cross_links(&painter, viewport);
            self.paint_nodes(ui.ctx(), &painter, viewport, now, pointer);
            self.paint_drop_indicator(&painter, viewport, pointer);
            self.show_editor(ui, viewport);
            self.paint_status(&painter, viewport);
        });
    }

    fn handle_canvas_input(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        viewport: egui::Rect,
    ) {
        let pointer = ui.input(|input| input.pointer.interact_pos());
        let additive = ui.input(|input| input.modifiers.command || input.modifiers.shift);

        if response.clicked_by(egui::PointerButton::Primary)
            && let Some(position) = pointer
            && let Some(id) = self.link_badge_at(position, viewport)
        {
            self.drag = None;
            self.select_single(id.clone());
            self.open_node_link(&id);
            return;
        }

        if response.clicked_by(egui::PointerButton::Primary)
            && let Some(position) = pointer
            && self.fold_handle_at(position, viewport).is_some()
        {
            self.drag = None;
            self.toggle_fold_at(position, viewport);
            return;
        }

        if response.double_clicked_by(egui::PointerButton::Primary)
            && let Some(position) = pointer
            && let Some(id) = self.node_at(position, viewport).map(|node| node.id.clone())
        {
            self.select_single(id.clone());
            self.start_editing(id, false);
            return;
        }

        if response.drag_started_by(egui::PointerButton::Primary)
            && let Some(position) = pointer
            && let Some(node) = self.node_at(position, viewport)
        {
            let node_id = node.id.clone();
            let node_rect = node.rect;
            let start_world = self.world_at(position, viewport);
            let already_selected = self.is_selected(&node_id);
            let group = if already_selected {
                self.selected_roots()
                    .into_iter()
                    .filter_map(|id| {
                        self.layout.get(&id).map(|layout_node| {
                            (
                                id,
                                mappamente_core::Point::new(layout_node.rect.x, layout_node.rect.y),
                            )
                        })
                    })
                    .collect()
            } else {
                vec![(
                    node_id.clone(),
                    mappamente_core::Point::new(node_rect.x, node_rect.y),
                )]
            };
            self.drag = Some(DragState {
                id: node_id,
                start_screen: position,
                moved: false,
                start_world,
                already_selected,
                group,
            });
        }

        if let Some(drag) = self.drag.as_mut()
            && let Some(position) = pointer
            && position.distance(drag.start_screen) > 3.0
        {
            drag.moved = true;
        }

        let drag_move = self.drag.as_ref().and_then(|drag| {
            if !drag.moved || !response.dragged_by(egui::PointerButton::Primary) {
                return None;
            }
            let position = pointer?;
            let world = self.world_at(position, viewport);
            Some((
                drag.id.clone(),
                drag.already_selected,
                drag.group.clone(),
                world.x - drag.start_world.x,
                world.y - drag.start_world.y,
            ))
        });
        if let Some((id, already_selected, group, dx, dy)) = drag_move {
            if !already_selected {
                self.select_single(id);
                if let Some(drag) = self.drag.as_mut() {
                    drag.already_selected = true;
                }
            }
            let now_ms = (ui.input(|input| input.time) * 1000.0) as u64;
            self.apply_coalesced("move node", now_ms, 700, |map| {
                for (member, origin) in &group {
                    map.set_pos(member, Some([origin.x + dx, origin.y + dy]))?;
                }
                Ok(())
            });
        }

        if response.drag_stopped_by(egui::PointerButton::Primary)
            && let Some(drag) = self.drag.take()
            && drag.moved
        {
            if !drag.already_selected {
                self.select_single(drag.id.clone());
            }
            if let Some(plan) =
                pointer.and_then(|position| self.drop_plan_at(position, viewport, &drag.id))
            {
                self.apply_drop(&drag.id, &plan);
            }
        }

        if response.clicked_by(egui::PointerButton::Primary)
            && let Some(position) = pointer
        {
            match self.node_at(position, viewport).map(|node| node.id.clone()) {
                Some(id) if additive => self.toggle_selection(id),
                Some(id) => self.select_single(id),
                None if !additive => self.clear_selection(),
                None => {}
            }
        }

        if self.drag.is_none()
            && (response.dragged_by(egui::PointerButton::Primary)
                || response.dragged_by(egui::PointerButton::Middle))
        {
            let delta = response.drag_delta();
            self.view_center.x -= delta.x / self.zoom;
            self.view_center.y -= delta.y / self.zoom;
        }

        if let Some(position) = pointer {
            let cursor = if self.drag.is_some() {
                egui::CursorIcon::Grabbing
            } else if self.link_badge_at(position, viewport).is_some()
                || self.fold_handle_at(position, viewport).is_some()
            {
                egui::CursorIcon::PointingHand
            } else if self.node_at(position, viewport).is_some() {
                egui::CursorIcon::Grab
            } else {
                egui::CursorIcon::Default
            };
            ui.ctx().set_cursor_icon(cursor);
        }
    }

    fn show_editor(&mut self, ui: &egui::Ui, viewport: egui::Rect) {
        let Some(id) = self.editing.as_ref().map(|state| state.id.clone()) else {
            return;
        };
        let Some(node_rect) = self.layout.get(&id).map(|node| node.rect) else {
            self.editing = None;
            return;
        };
        let screen_rect = self.to_screen_rect(node_rect, viewport);
        let position = egui::pos2(
            screen_rect.min.x.max(viewport.min.x + 8.0),
            screen_rect.min.y.max(viewport.min.y + 8.0),
        );
        let width = screen_rect.width().max(220.0);
        let font_size = (style::FONT_NODE * self.zoom).clamp(11.0, 22.0);
        let fill = self.tokens.surface;
        let border = Stroke::new(1.5, self.tokens.accent);

        let Some(edit) = self.editing.as_mut() else {
            return;
        };
        let mut commit = false;
        let mut cancel = false;
        let mut text_changed = false;

        egui::Area::new(egui::Id::unique("node_editor"))
            .order(egui::Order::Foreground)
            .fixed_pos(position)
            .show(ui.ctx(), |ui| {
                egui::Frame::default()
                    .fill(fill)
                    .stroke(border)
                    .corner_radius(egui::CornerRadius::same(style::RADIUS_CONTROL))
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_min_width(width);
                        let response = ui.add(
                            egui::TextEdit::singleline(&mut edit.buffer)
                                .font(FontId::proportional(font_size))
                                .desired_width(width)
                                .hint_text(Text::NodeTextHint.get(self.lang)),
                        );
                        if response.changed() {
                            text_changed = true;
                        }
                        if edit.focus {
                            response.request_focus();
                            edit.focus = false;
                        } else if ui.input(|input| input.key_pressed(Key::Escape)) {
                            cancel = true;
                        } else if ui.input(|input| input.key_pressed(Key::Enter))
                            || response.lost_focus()
                        {
                            commit = true;
                        }
                    });
            });

        if text_changed {
            // Typing does not commit until Enter/lost focus, but the draft
            // snapshot should still capture the uncommitted text after a pause.
            self.draft_dirty = true;
            self.last_edit_time_ms = now_ms();
        }
        if cancel {
            self.cancel_editing();
        } else if commit {
            self.commit_editing();
        }
    }

    fn paint_grid(&self, painter: &egui::Painter, viewport: egui::Rect) {
        if !self.prefs.grid || self.zoom < 0.16 {
            return;
        }
        // Keep dots between roughly 24 and 72 screen pixels apart, so the count
        // stays bounded at every zoom level.
        let mut step = 48.0;
        while step * self.zoom < 24.0 {
            step *= 2.0;
        }
        while step * self.zoom > 72.0 && step > 12.0 {
            step *= 0.5;
        }
        let top_left = self.world_at(viewport.left_top(), viewport);
        let start_x = (top_left.x / step).floor() * step;
        let start_y = (top_left.y / step).floor() * step;
        let screen_step = (step * self.zoom).max(1.0);
        let columns = (viewport.width() / screen_step).ceil() as usize + 2;
        let rows = (viewport.height() / screen_step).ceil() as usize + 2;
        let dot = style::with_alpha(self.tokens.grid, if self.tokens.dark { 150 } else { 200 });
        for column in 0..columns {
            let x = start_x + column as f32 * step;
            for row in 0..rows {
                let y = start_y + row as f32 * step;
                let position = self.to_screen(mappamente_core::Point::new(x, y), viewport);
                painter.circle_filled(position, 1.0, dot);
            }
        }
    }

    fn paint_edges(&self, painter: &egui::Painter, viewport: egui::Rect) {
        for node in &self.layout.nodes {
            let Some(parent_id) = &node.parent else {
                continue;
            };
            let Some(parent) = self.layout.get(parent_id) else {
                continue;
            };
            let from = parent.rect.edge_toward(node.rect.center());
            let to = node.rect.edge_toward(parent.rect.center());
            let (control_a, control_b) = control_points(from, to);
            let p0 = self.to_screen(from, viewport);
            let p1 = self.to_screen(control_a, viewport);
            let p2 = self.to_screen(control_b, viewport);
            let p3 = self.to_screen(to, viewport);
            if !egui::Rect::from_two_pos(p0, p3)
                .expand(160.0)
                .intersects(viewport)
                || p0.distance(p3) < 0.5
            {
                continue;
            }

            let branch = self.branch_of.get(&node.id).copied();
            let color = self.tokens.edge_color(branch, node.depth);
            let width = (2.6 - 0.22 * node.depth as f32).max(1.1) * self.zoom.clamp(0.55, 1.8);
            painter.add(egui::Shape::CubicBezier(
                egui::epaint::CubicBezierShape::from_points_stroke(
                    [p0, p1, p2, p3],
                    false,
                    Color32::TRANSPARENT,
                    Stroke::new(width, color),
                ),
            ));
        }
    }

    /// Paints cross-branch links as dashed curves with optional label pills.
    fn paint_cross_links(&self, painter: &egui::Painter, viewport: egui::Rect) {
        let map = self.map();
        if map.links.is_empty() {
            return;
        }
        let zoom = self.zoom.clamp(0.55, 1.8);
        let color = style::with_alpha(self.tokens.accent, 205);
        let width = 1.7 * zoom;
        let dash = 8.0 * zoom.clamp(0.8, 1.2);
        let gap = 5.0 * zoom.clamp(0.8, 1.2);
        for link in &map.links {
            let Some(from) = self.layout.get(&link.from) else {
                continue;
            };
            let Some(to) = self.layout.get(&link.to) else {
                continue;
            };
            if from.id == to.id {
                continue;
            }
            let from_world = from.rect.edge_toward(to.rect.center());
            let to_world = to.rect.edge_toward(from.rect.center());
            let dx = to_world.x - from_world.x;
            let dy = to_world.y - from_world.y;
            let distance = (dx * dx + dy * dy).sqrt().max(1.0);
            let (nx, ny) = (-dy / distance, dx / distance);
            let bend = (distance * 0.16).clamp(26.0, 140.0);
            let control_a = mappamente_core::Point::new(
                from_world.x + dx * 0.28 + nx * bend,
                from_world.y + dy * 0.28 + ny * bend,
            );
            let control_b = mappamente_core::Point::new(
                to_world.x - dx * 0.28 + nx * bend,
                to_world.y - dy * 0.28 + ny * bend,
            );
            let p0 = self.to_screen(from_world, viewport);
            let p1 = self.to_screen(control_a, viewport);
            let p2 = self.to_screen(control_b, viewport);
            let p3 = self.to_screen(to_world, viewport);
            if !egui::Rect::from_two_pos(p0, p3)
                .expand(220.0)
                .intersects(viewport)
                || p0.distance(p3) < 0.5
            {
                continue;
            }
            let steps = 40usize;
            let mut points = Vec::with_capacity(steps + 1);
            for step in 0..=steps {
                let t = step as f32 / steps as f32;
                let u = 1.0 - t;
                let x = u * u * u * p0.x
                    + 3.0 * u * u * t * p1.x
                    + 3.0 * u * t * t * p2.x
                    + t * t * t * p3.x;
                let y = u * u * u * p0.y
                    + 3.0 * u * u * t * p1.y
                    + 3.0 * u * t * t * p2.y
                    + t * t * t * p3.y;
                points.push(egui::pos2(x, y));
            }
            let mut drawing = true;
            let mut remaining = dash;
            for pair in points.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let length = a.distance(b);
                if length <= f32::EPSILON {
                    continue;
                }
                let mut consumed = 0.0;
                while consumed < length - 0.001 {
                    let step = remaining.min(length - consumed);
                    let t0 = consumed / length;
                    let t1 = (consumed + step) / length;
                    let s0 = egui::pos2(a.x + (b.x - a.x) * t0, a.y + (b.y - a.y) * t0);
                    let s1 = egui::pos2(a.x + (b.x - a.x) * t1, a.y + (b.y - a.y) * t1);
                    if drawing {
                        painter.line_segment([s0, s1], Stroke::new(width, color));
                    }
                    consumed += step;
                    remaining -= step;
                    if remaining <= 0.001 {
                        drawing = !drawing;
                        remaining = if drawing { dash } else { gap };
                    }
                }
            }
            if let Some(label) = link
                .label
                .as_deref()
                .map(str::trim)
                .filter(|label| !label.is_empty())
            {
                let mid = egui::pos2(
                    (p0.x + 3.0 * p1.x + 3.0 * p2.x + p3.x) / 8.0,
                    (p0.y + 3.0 * p1.y + 3.0 * p2.y + p3.y) / 8.0,
                );
                let size = (style::FONT_SMALL * zoom.clamp(0.75, 1.5)).max(9.0);
                let galley = painter.layout_no_wrap(
                    label.to_owned(),
                    FontId::proportional(size),
                    self.tokens.text,
                );
                let rect = egui::Rect::from_center_size(mid, galley.size() + egui::vec2(12.0, 4.0));
                if rect.intersects(viewport) {
                    painter.rect_filled(rect, CornerRadius::same(6), self.tokens.surface);
                    painter.rect_stroke(
                        rect,
                        CornerRadius::same(6),
                        Stroke::new(1.0, self.tokens.accent),
                        StrokeKind::Inside,
                    );
                    painter.galley(
                        rect.center() - galley.size() / 2.0,
                        galley,
                        self.tokens.text,
                    );
                }
            }
        }
    }

    fn paint_nodes(
        &self,
        context: &egui::Context,
        painter: &egui::Painter,
        viewport: egui::Rect,
        now: f64,
        pointer: Option<egui::Pos2>,
    ) {
        let text_size = style::FONT_NODE * self.zoom;
        let mut selected_set: HashSet<&str> = HashSet::new();
        if let Some(id) = self.selected.as_deref() {
            selected_set.insert(id);
        }
        for id in &self.extra_selected {
            selected_set.insert(id.as_str());
        }
        let hovered_id = self.hovered.as_deref();
        let search_matches: HashSet<&str> = if self.search_open {
            self.search_matches.iter().map(String::as_str).collect()
        } else {
            HashSet::new()
        };
        let current_match = if self.search_open {
            self.search_matches
                .get(self.search_index)
                .map(String::as_str)
        } else {
            None
        };
        let hover = if self.prefs.animations {
            hovered_id.map_or(0.0, |id| {
                context.animate_bool_with_time(
                    egui::Id::unique(("node_hover", id)),
                    true,
                    style::ANIMATION_TIME,
                )
            })
        } else if hovered_id.is_some() {
            1.0
        } else {
            0.0
        };

        for node in &self.layout.nodes {
            let screen_rect = self.to_screen_rect(node.rect, viewport);
            if !screen_rect.intersects(viewport) {
                continue;
            }

            let appear = self.node_alpha(&node.id, now);
            if appear <= 0.0 {
                continue;
            }
            let custom = self.colors.get(&node.id).copied();
            let base_fill =
                self.tokens
                    .node_fill(self.branch_of.get(&node.id).copied(), node.depth, custom);
            let base_text = self.tokens.node_text(base_fill, node.depth);
            let fill = style::fade(base_fill, appear);
            let text_color = style::fade(base_text, appear);
            let visual_rect = if node.depth == 0 {
                screen_rect.expand(1.5)
            } else {
                screen_rect
            };
            let radius = (visual_rect.height() * 0.5).clamp(3.0, style::RADIUS_NODE_MAX) as u8;
            let corner = CornerRadius::same(radius);
            let is_selected = selected_set.contains(node.id.as_str());
            let selection = if is_selected {
                if self.prefs.animations {
                    context.animate_bool_with_time(
                        egui::Id::unique(("node_selection", &node.id)),
                        true,
                        style::ANIMATION_TIME,
                    )
                } else {
                    1.0
                }
            } else {
                0.0
            };
            let is_hovered = hovered_id == Some(node.id.as_str());

            if is_selected && selection > 0.0 {
                painter.rect_filled(
                    visual_rect.expand(4.0 * selection),
                    CornerRadius::same(radius.saturating_add(3)),
                    style::fade(self.tokens.halo(), selection),
                );
            } else if is_hovered && hover > 0.0 {
                painter.rect_filled(
                    visual_rect.expand(3.0 * hover),
                    CornerRadius::same(radius.saturating_add(2)),
                    style::fade(self.tokens.halo(), hover * 0.6),
                );
            }

            painter.rect_filled(visual_rect, corner, fill);
            if appear > 0.15 {
                painter.rect_stroke(
                    visual_rect,
                    corner,
                    Stroke::new(
                        1.0,
                        style::fade(style::mix(base_fill, self.tokens.text, 0.16), appear),
                    ),
                    StrokeKind::Inside,
                );
            }

            if is_selected && selection > 0.0 {
                painter.rect_stroke(
                    visual_rect.expand(1.0 + selection),
                    CornerRadius::same(radius.saturating_add(1)),
                    Stroke::new(
                        (1.2 + 0.8 * selection).min(2.0),
                        style::with_alpha(self.tokens.accent, (255.0 * selection) as u8),
                    ),
                    StrokeKind::Outside,
                );
            }
            if search_matches.contains(node.id.as_str()) {
                let current = current_match == Some(node.id.as_str());
                painter.rect_stroke(
                    visual_rect.expand(if current { 4.0 } else { 3.0 }),
                    CornerRadius::same(radius.saturating_add(3)),
                    Stroke::new(
                        if current { 2.2 } else { 1.3 },
                        style::fade(self.tokens.warning, appear),
                    ),
                    StrokeKind::Outside,
                );
            }

            let editing_this = self
                .editing
                .as_ref()
                .is_some_and(|state| state.id == node.id);
            if text_size >= 5.0 && !editing_this && appear > 0.05 {
                let font_id = FontId::proportional(text_size);
                let row_height = context.fonts_mut(|fonts| fonts.row_height(&font_id));
                let pad_x = 14.0 * self.zoom;
                let text_block_height = node.lines.len() as f32 * row_height;
                let top_y = screen_rect.top() + (screen_rect.height() - text_block_height) / 2.0;
                // Clip to the node so text does not spill outside if the current
                // zoom makes the wrapped lines wider than the node.
                let clipped = painter.with_clip_rect(screen_rect);
                for (index, line) in node.lines.iter().enumerate() {
                    if line.is_empty() {
                        continue;
                    }
                    let position = egui::pos2(
                        screen_rect.left() + pad_x,
                        top_y + index as f32 * row_height + row_height * 0.5,
                    );
                    clipped.text(
                        position,
                        Align2::LEFT_CENTER,
                        line,
                        font_id.clone(),
                        text_color,
                    );
                }
            }

            if self.noted.contains(&node.id) {
                let position = self.to_screen(
                    mappamente_core::Point::new(node.rect.x + 6.5, node.rect.center().y),
                    viewport,
                );
                painter.circle_filled(
                    position,
                    (2.5 * self.zoom).clamp(1.2, 3.4),
                    style::fade(style::mix(base_fill, base_text, 0.6), appear),
                );
            }
            if self.branching.contains(&node.id) {
                let center = fold_handle_center(screen_rect);
                let hovered = pointer.is_some_and(|p| p.distance(center) <= FOLD_HANDLE_HIT_RADIUS);
                let fill = if node.collapsed {
                    self.tokens.accent
                } else if hovered {
                    self.tokens.accent_soft
                } else {
                    self.tokens.surface
                };
                let border = if node.collapsed || hovered {
                    self.tokens.accent
                } else {
                    self.tokens.border_strong
                };
                let glyph = if node.collapsed {
                    self.tokens.accent_text
                } else {
                    self.tokens.text
                };
                painter.circle_filled(center, FOLD_HANDLE_RADIUS, style::fade(fill, appear));
                painter.circle_stroke(
                    center,
                    FOLD_HANDLE_RADIUS,
                    Stroke::new(1.2, style::fade(border, appear)),
                );
                let stroke = Stroke::new(1.6, style::fade(glyph, appear));
                painter.line_segment(
                    [
                        egui::pos2(center.x - 3.2, center.y),
                        egui::pos2(center.x + 3.2, center.y),
                    ],
                    stroke,
                );
                if node.collapsed {
                    painter.line_segment(
                        [
                            egui::pos2(center.x, center.y - 3.2),
                            egui::pos2(center.x, center.y + 3.2),
                        ],
                        stroke,
                    );
                }
            }
            if self.linked.contains(&node.id) {
                let badge = link_badge_rect(screen_rect);
                let corner = CornerRadius::same(5);
                painter.rect_filled(badge, corner, style::fade(self.tokens.accent, appear));
                painter.rect_stroke(
                    badge,
                    corner,
                    Stroke::new(1.0, style::fade(self.tokens.surface, appear)),
                    StrokeKind::Inside,
                );
                let center = badge.center();
                let stroke = Stroke::new(1.6, style::fade(self.tokens.accent_text, appear));
                painter.line_segment(
                    [
                        egui::pos2(center.x - 4.0, center.y + 4.0),
                        egui::pos2(center.x + 4.0, center.y - 4.0),
                    ],
                    stroke,
                );
                painter.line_segment(
                    [
                        egui::pos2(center.x - 1.0, center.y - 4.0),
                        egui::pos2(center.x + 4.0, center.y - 4.0),
                    ],
                    stroke,
                );
                painter.line_segment(
                    [
                        egui::pos2(center.x + 4.0, center.y - 4.0),
                        egui::pos2(center.x + 4.0, center.y + 1.0),
                    ],
                    stroke,
                );
            }
        }
    }

    fn begin_fit(&mut self, context: &egui::Context, viewport: egui::Rect) {
        let bounds = self.layout.bounds;
        let width = bounds.w.max(1.0);
        let height = bounds.h.max(1.0);
        let margin = 96.0;
        let scale_x = (viewport.width() - margin * 2.0).max(20.0) / width;
        let scale_y = (viewport.height() - margin * 2.0).max(20.0) / height;
        let zoom = scale_x.min(scale_y).clamp(0.02, 3.0);
        let center = bounds.center();
        if self.prefs.animations
            && ((zoom - self.zoom).abs() > 0.001
                || (center.x - self.view_center.x).abs() > 0.5
                || (center.y - self.view_center.y).abs() > 0.5)
        {
            self.fit_animation = Some(FitAnimation {
                start_time: context.input(|input| input.time),
                from_zoom: self.zoom,
                to_zoom: zoom,
                from_center: self.view_center,
                to_center: center,
            });
            context.request_repaint();
        } else {
            self.fit_animation = None;
            self.zoom = zoom;
            self.view_center = center;
        }
    }

    fn update_fit_animation(&mut self, context: &egui::Context) {
        let Some(animation) = &self.fit_animation else {
            return;
        };
        let elapsed = context.input(|input| input.time) - animation.start_time;
        let duration = f64::from(style::ANIMATION_TIME) * 1.35;
        let progress = (elapsed / duration).clamp(0.0, 1.0) as f32;
        let eased = 1.0 - (1.0 - progress).powi(3);
        self.zoom = animation.from_zoom + (animation.to_zoom - animation.from_zoom) * eased;
        self.view_center = mappamente_core::Point::new(
            animation.from_center.x + (animation.to_center.x - animation.from_center.x) * eased,
            animation.from_center.y + (animation.to_center.y - animation.from_center.y) * eased,
        );
        if progress >= 1.0 {
            self.fit_animation = None;
        } else {
            context.request_repaint();
        }
    }

    fn track_node_births(&mut self, now: f64) {
        if !self.nodes_initialized {
            self.known_nodes = self
                .layout
                .nodes
                .iter()
                .map(|node| node.id.clone())
                .collect();
            self.nodes_initialized = true;
        } else if self.prefs.animations {
            for node in &self.layout.nodes {
                if !self.known_nodes.contains(&node.id) {
                    self.known_nodes.insert(node.id.clone());
                    self.node_birth.insert(node.id.clone(), now);
                }
            }
        }
        self.node_birth.retain(|_, at| now - *at < 0.35);
    }

    fn node_alpha(&self, id: &str, now: f64) -> f32 {
        if !self.prefs.animations {
            return 1.0;
        }
        let Some(birth) = self.node_birth.get(id) else {
            return 1.0;
        };
        ((now - birth) / f64::from(style::ANIMATION_TIME)).clamp(0.0, 1.0) as f32
    }

    fn world_at(&self, screen: egui::Pos2, viewport: egui::Rect) -> mappamente_core::Point {
        mappamente_core::Point::new(
            self.view_center.x + (screen.x - viewport.center().x) / self.zoom,
            self.view_center.y + (screen.y - viewport.center().y) / self.zoom,
        )
    }

    fn to_screen(&self, point: mappamente_core::Point, viewport: egui::Rect) -> egui::Pos2 {
        egui::pos2(
            viewport.center().x + (point.x - self.view_center.x) * self.zoom,
            viewport.center().y + (point.y - self.view_center.y) * self.zoom,
        )
    }

    fn to_screen_rect(&self, rect: mappamente_core::Rect, viewport: egui::Rect) -> egui::Rect {
        let min = self.to_screen(mappamente_core::Point::new(rect.x, rect.y), viewport);
        egui::Rect::from_min_size(min, egui::vec2(rect.w * self.zoom, rect.h * self.zoom))
    }

    fn node_at(&self, position: egui::Pos2, viewport: egui::Rect) -> Option<&LayoutNode> {
        self.layout
            .nodes
            .iter()
            .rev()
            .find(|node| self.to_screen_rect(node.rect, viewport).contains(position))
    }

    /// Root-most nodes excluded as drop targets for a drag: the whole selected
    /// group when the dragged node is part of a multi-selection.
    fn drag_exclusions(&self, dragged: &str) -> Vec<NodeId> {
        if self.is_selected(dragged) {
            self.selected_roots()
        } else {
            vec![dragged.to_owned()]
        }
    }

    /// Computes the drop zone under `position` for a dragged node.
    ///
    /// The top/bottom bands of a node insert the dragged branch before or after
    /// it as a sibling (left/right bands in the top-down layout); the middle
    /// band reparents it as a child. The root only accepts children.
    fn drop_plan_at(
        &self,
        position: egui::Pos2,
        viewport: egui::Rect,
        dragged: &str,
    ) -> Option<DropPlan> {
        let excluded = self.drag_exclusions(dragged);
        let target = self.layout.nodes.iter().rev().find(|node| {
            !excluded.contains(&node.id)
                && !excluded
                    .iter()
                    .any(|ancestor| is_descendant(self.map(), ancestor, &node.id))
                && self.to_screen_rect(node.rect, viewport).contains(position)
        })?;
        if target.id == self.map().root.id {
            return Some(DropPlan {
                target: target.id.clone(),
                position: DropPosition::Inside,
            });
        }
        let screen_rect = self.to_screen_rect(target.rect, viewport);
        let fraction = if self.kind == LayoutKind::Down {
            (position.x - screen_rect.left()) / screen_rect.width().max(1.0)
        } else {
            (position.y - screen_rect.top()) / screen_rect.height().max(1.0)
        };
        let position = if fraction < 0.28 {
            DropPosition::Before
        } else if fraction > 0.72 {
            DropPosition::After
        } else {
            DropPosition::Inside
        };
        Some(DropPlan {
            target: target.id.clone(),
            position,
        })
    }

    /// Applies a drop of the dragged node (and its selected siblings) to `plan`.
    ///
    /// Sibling drops reorder or reparent the group next to the target; child
    /// drops append it below the target and expand the target. The whole move
    /// is one undo step and clears manual positions on the moved branches.
    fn apply_drop(&mut self, dragged: &str, plan: &DropPlan) -> bool {
        if self.map().find(&plan.target).is_none() {
            return false;
        }
        let group = if self.is_selected(dragged) {
            self.selected_roots()
        } else if self.map().find(dragged).is_some() {
            vec![dragged.to_owned()]
        } else {
            Vec::new()
        };
        if group.is_empty()
            || group
                .iter()
                .any(|id| id == &plan.target || is_descendant(self.map(), id, &plan.target))
        {
            return false;
        }
        match plan.position {
            DropPosition::Inside => {
                let target = plan.target.clone();
                let group_for_move = group.clone();
                self.apply("Sposta ramo", |map| {
                    for id in &group_for_move {
                        map.move_node(id, &target, usize::MAX)?;
                        map.set_pos(id, None)?;
                    }
                    map.set_collapsed(&target, false)?;
                    Ok(())
                })
                .is_some()
            }
            DropPosition::Before | DropPosition::After => {
                let Some(parent) = self.map().parent_of(&plan.target).map(|p| p.id.clone()) else {
                    return false;
                };
                let Some(parent_node) = self.map().find(&parent) else {
                    return false;
                };
                let siblings: Vec<NodeId> = parent_node
                    .children
                    .iter()
                    .filter(|child| !group.contains(&child.id))
                    .map(|child| child.id.clone())
                    .collect();
                let Some(target_pos) = siblings.iter().position(|id| id == &plan.target) else {
                    return false;
                };
                let base = if plan.position == DropPosition::Before {
                    target_pos
                } else {
                    target_pos + 1
                };
                let current: Vec<NodeId> = parent_node
                    .children
                    .iter()
                    .map(|child| child.id.clone())
                    .collect();
                let mut desired = siblings;
                for (offset, id) in group.iter().enumerate() {
                    desired.insert(base + offset, id.clone());
                }
                if current == desired {
                    return false;
                }
                let group_for_move = group.clone();
                self.apply("Riordina fratelli", |map| {
                    for (offset, id) in group_for_move.iter().enumerate() {
                        map.move_node(id, &parent, base + offset)?;
                        map.set_pos(id, None)?;
                    }
                    Ok(())
                })
                .is_some()
            }
        }
    }

    fn paint_drop_indicator(
        &self,
        painter: &egui::Painter,
        viewport: egui::Rect,
        pointer: Option<egui::Pos2>,
    ) {
        let Some(drag) = &self.drag else {
            return;
        };
        if !drag.moved {
            return;
        }
        let Some(pointer) = pointer else {
            return;
        };
        let Some(plan) = self.drop_plan_at(pointer, viewport, &drag.id) else {
            return;
        };
        let Some(target) = self.layout.get(&plan.target) else {
            return;
        };
        let rect = self.to_screen_rect(target.rect, viewport);
        let accent = self.tokens.accent;
        match plan.position {
            DropPosition::Inside => {
                let radius = (rect.height() * 0.5).clamp(3.0, style::RADIUS_NODE_MAX) as u8;
                painter.rect_filled(
                    rect.expand(4.0),
                    CornerRadius::same(radius.saturating_add(3)),
                    self.tokens.halo(),
                );
                painter.rect_stroke(
                    rect.expand(3.0),
                    CornerRadius::same(radius.saturating_add(2)),
                    Stroke::new(2.4, accent),
                    StrokeKind::Outside,
                );
            }
            DropPosition::Before | DropPosition::After => {
                let before = plan.position == DropPosition::Before;
                let thickness = 3.5;
                let gap = 6.0;
                let line = if self.kind == LayoutKind::Down {
                    let x = if before {
                        rect.left() - gap
                    } else {
                        rect.right() + gap
                    };
                    egui::Rect::from_min_size(
                        egui::pos2(x - thickness * 0.5, rect.top()),
                        egui::vec2(thickness, rect.height()),
                    )
                } else {
                    let y = if before {
                        rect.top() - gap
                    } else {
                        rect.bottom() + gap
                    };
                    egui::Rect::from_min_size(
                        egui::pos2(rect.left(), y - thickness * 0.5),
                        egui::vec2(rect.width(), thickness),
                    )
                };
                painter.rect_filled(line, CornerRadius::same(2), accent);
            }
        }
    }
}

impl eframe::App for MappamenteApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // File-system events only reach `check_external_changes` when a frame
        // runs. Keep a slow heartbeat while a document is open so an external
        // edit is surfaced even when the pointer and keyboard are idle.
        if self.path.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(REVISION_POLL_INTERVAL_MS));
        }
        // Export results are applied here, on the UI thread, once per frame.
        self.poll_export(ui.ctx());
        // Recovery is deferred until the editor is visible, so a pending
        // candidate is not lost while the launcher is on screen.
        if self.screen == Screen::Editor {
            self.handle_draft_recovery();
            self.handle_recovery();
        }
        self.handle_close(ui.ctx());
        self.apply_visuals(ui.ctx());
        if self.screen == Screen::Launcher {
            self.handle_launcher_keys(ui.ctx());
        } else {
            self.handle_keys(ui.ctx());
        }
        // Data safety stays active on both screens: these only touch disk.
        self.autosave();
        self.write_recovery_snapshot();
        self.check_external_changes();

        let dropped = ui.ctx().input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .next()
        });
        if let Some(path) = dropped {
            self.load(path);
        }

        if self.screen == Screen::Launcher {
            self.launcher(ui);
            self.update_window_title(ui.ctx());
            return;
        }

        if self.search_open {
            let tokens = self.tokens;
            let response = egui::Panel::top("mappamente_search")
                .resizable(false)
                .frame(
                    egui::Frame::default()
                        .fill(tokens.bg)
                        .stroke(Stroke::new(1.0, tokens.border))
                        .inner_margin(egui::Margin::symmetric(14, 8)),
                )
                .show(ui, |ui| self.search_bar(ui));
            self.search_bar_height = response.response.rect.height();
        } else {
            self.search_bar_height = 0.0;
        }

        if self.ai_open {
            let tokens = self.tokens;
            let response = {
                let map = self.editor.map();
                egui::Panel::right("mappamente_ai")
                    .resizable(true)
                    .default_size(380.0)
                    .min_size(380.0)
                    .max_size(560.0)
                    .frame(
                        egui::Frame::default()
                            .fill(tokens.bg)
                            .stroke(Stroke::new(1.0, tokens.border))
                            .inner_margin(egui::Margin::symmetric(14, 12)),
                    )
                    .show(ui, |ui| self.ai.ui(ui, map, &tokens, self.lang))
            };
            self.ai_width = response.response.rect.width();
            if let Some(action) = response.inner {
                self.handle_ai_action(action);
            }
        }
        if self.node_panel_open {
            let tokens = self.tokens;
            egui::Panel::left("mappamente_node")
                .resizable(false)
                .default_size(NODE_PANEL_WIDTH)
                .min_size(NODE_PANEL_WIDTH)
                .max_size(NODE_PANEL_WIDTH)
                .frame(
                    egui::Frame::default()
                        .fill(tokens.bg)
                        .stroke(Stroke::new(1.0, tokens.border))
                        .inner_margin(egui::Margin::symmetric(14, 12)),
                )
                .show(ui, |ui| self.node_panel(ui));
        }
        self.toolbar(ui);
        self.canvas(ui);
        self.sources_window(ui.ctx());
        self.settings_window(ui.ctx());
        self.update_window_title(ui.ctx());
    }
}

fn compute_layout(map: &MindMap, kind: LayoutKind) -> Layout {
    Layout::compute_with(map, kind, Metrics::default(), LayoutOptions::default())
}

/// Width of the centred launcher column. It never exceeds the window width,
/// which is the invariant that keeps every launcher control reachable.
fn launcher_column_width(available_width: f32) -> f32 {
    available_width.clamp(0.0, LAUNCHER_COLUMN_MAX_WIDTH)
}

/// Window title for the active screen. The dirty marker is kept on the launcher
/// too: the editor is only hidden, so its unsaved work is still live.
fn window_title(screen: Screen, label: &str, dirty: bool) -> String {
    let marker = if dirty { " *" } else { "" };
    match screen {
        Screen::Launcher => format!("{APP_NAME}{marker}"),
        Screen::Editor => format!("{APP_NAME} — {label}{marker}"),
    }
}

fn node_panel_heading(ui: &mut egui::Ui, tokens: &Tokens, title: &str) {
    ui.add_space(style::SPACE_4);
    ui.label(
        RichText::new(title)
            .strong()
            .size(style::FONT_SMALL)
            .color(tokens.text_muted),
    );
    ui.add_space(style::SPACE_1);
}

/// Paints one clickable color swatch and returns whether it was clicked.
fn color_swatch(ui: &mut egui::Ui, tokens: &Tokens, color: Color32, selected: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        if response.hovered() {
            painter.rect_filled(
                rect,
                CornerRadius::same(style::RADIUS_CONTROL),
                tokens.accent_soft,
            );
        }
        painter.rect_filled(
            rect.shrink(4.0),
            CornerRadius::same(style::RADIUS_CONTROL),
            color,
        );
        if selected {
            painter.rect_stroke(
                rect.shrink(1.0),
                CornerRadius::same(style::RADIUS_CONTROL),
                Stroke::new(1.5, tokens.text),
                StrokeKind::Inside,
            );
        }
    }
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_text(rgb_hex(color)).clicked()
}

/// Hex string stored in `.mappa` for an RGB swatch (no alpha).
fn rgb_hex(color: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b())
}

/// Whether a stored node color matches a swatch, ignoring case and alpha.
fn color_matches(stored: Option<&str>, swatch: Color32) -> bool {
    stored
        .and_then(parse_hex)
        .is_some_and(|[r, g, b, _]| r == swatch.r() && g == swatch.g() && b == swatch.b())
}

/// Clears manual positions in a copied subtree so pasted/duplicated copies are
/// placed by the layout next to their new parent instead of overlapping the
/// original.
fn clear_subtree_positions(root: &mut Node) {
    let mut stack: Vec<&mut Node> = vec![root];
    while let Some(node) = stack.pop() {
        node.pos = None;
        stack.extend(node.children.iter_mut());
    }
}

/// Nodes whose label or note contains `query_lower`, in document order.
fn find_matching_nodes(map: &MindMap, query_lower: &str) -> Vec<NodeId> {
    let mut matches = Vec::new();
    let mut stack = vec![&map.root];
    while let Some(node) = stack.pop() {
        if node.text.to_lowercase().contains(query_lower)
            || node.note.to_lowercase().contains(query_lower)
        {
            matches.push(node.id.clone());
        }
        stack.extend(node.children.iter().rev());
    }
    matches
}

/// Ancestors of `id`, from its parent up to the root.
fn ancestor_ids(map: &MindMap, id: &str) -> Vec<NodeId> {
    let mut ancestors = Vec::new();
    let mut current = id.to_owned();
    while let Some(parent) = map.parent_of(&current) {
        ancestors.push(parent.id.clone());
        current = parent.id.clone();
    }
    ancestors
}

fn collect_noted(map: &MindMap) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack = vec![&map.root];
    while let Some(node) = stack.pop() {
        if !node.note.trim().is_empty() {
            out.insert(node.id.clone());
        }
        stack.extend(node.children.iter());
    }
    out
}

fn collect_linked(map: &MindMap) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack = vec![&map.root];
    while let Some(node) = stack.pop() {
        if node.link.is_some() {
            out.insert(node.id.clone());
        }
        stack.extend(node.children.iter());
    }
    out
}

fn collect_branching(map: &MindMap) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut stack = vec![&map.root];
    while let Some(node) = stack.pop() {
        if !node.children.is_empty() {
            out.insert(node.id.clone());
        }
        stack.extend(node.children.iter());
    }
    out
}

/// Screen-space badge anchored to a node's top-right corner.
fn link_badge_rect(screen_rect: egui::Rect) -> egui::Rect {
    egui::Rect::from_center_size(
        egui::pos2(screen_rect.right(), screen_rect.top()),
        egui::vec2(18.0, 18.0),
    )
}

/// Screen-space fold handle anchored to the middle of a node's right edge.
fn fold_handle_center(screen_rect: egui::Rect) -> egui::Pos2 {
    egui::pos2(screen_rect.right(), screen_rect.center().y)
}

const FOLD_HANDLE_RADIUS: f32 = 7.5;
const FOLD_HANDLE_HIT_RADIUS: f32 = 11.0;

fn collect_colors(map: &MindMap) -> HashMap<String, Color32> {
    let mut out = HashMap::with_capacity(map.node_count());
    let mut stack = vec![&map.root];
    while let Some(node) = stack.pop() {
        if let Some(value) = &node.color
            && let Some([r, g, b, a]) = parse_hex(value)
        {
            out.insert(node.id.clone(), Color32::from_rgba_unmultiplied(r, g, b, a));
        }
        stack.extend(node.children.iter());
    }
    out
}

/// Maps every node to the index of its first-level branch.
fn collect_branches(map: &MindMap) -> HashMap<String, usize> {
    let mut out = HashMap::with_capacity(map.node_count());
    for (branch, child) in map.root.children.iter().enumerate() {
        out.insert(child.id.clone(), branch);
        let mut stack = vec![child];
        while let Some(node) = stack.pop() {
            for descendant in &node.children {
                out.insert(descendant.id.clone(), branch);
                stack.push(descendant);
            }
        }
    }
    out
}

fn is_descendant(map: &MindMap, ancestor: &str, candidate: &str) -> bool {
    fn contains(node: &Node, id: &str) -> bool {
        node.id == id || node.children.iter().any(|child| contains(child, id))
    }
    map.find(ancestor)
        .is_some_and(|node| contains(node, candidate))
}

fn layout_name(lang: Lang, kind: LayoutKind) -> &'static str {
    match kind {
        LayoutKind::Tree => Text::LayoutTree.get(lang),
        LayoutKind::Radial => Text::LayoutRadial.get(lang),
        LayoutKind::Logical => Text::LayoutLogical.get(lang),
        LayoutKind::Down => Text::LayoutDown.get(lang),
    }
}

fn theme_label(lang: Lang, name: &str) -> String {
    match name {
        "light" => Text::ThemeLight.get(lang).to_owned(),
        "dark" => Text::ThemeDark.get(lang).to_owned(),
        "paper" => Text::ThemePaper.get(lang).to_owned(),
        "ocean" => Text::ThemeOcean.get(lang).to_owned(),
        other => other.to_owned(),
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn source_kind(source: &Source) -> &'static str {
    if source.is_url() {
        return "URL";
    }
    let extension = Path::new(&source.location)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    if extension.eq_ignore_ascii_case("pdf") {
        "PDF"
    } else if ["png", "jpg", "jpeg", "webp", "gif", "bmp", "tif", "tiff"]
        .iter()
        .any(|image| extension.eq_ignore_ascii_case(image))
    {
        "IMG"
    } else if ["doc", "docx", "odt", "rtf", "txt", "md"]
        .iter()
        .any(|document| extension.eq_ignore_ascii_case(document))
    {
        "DOC"
    } else {
        "FILE"
    }
}

fn source_title_from_path(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| source_title_from_location(&path.to_string_lossy()))
}

fn source_title_from_location(location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        let rest = location
            .split_once("://")
            .map_or(location, |(_, rest)| rest);
        let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let host = host.strip_prefix("www.").unwrap_or(host);
        if !host.is_empty() {
            return host.to_owned();
        }
    }
    Path::new(location)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| truncate(location, 60))
}

fn launch_external(target: &str) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("rundll32.exe");
        command.args(["url.dll,FileProtocolHandler", target]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(target);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(target);
        command
    };
    command.spawn().map(|_| ())
}

fn ensure_extension(mut path: PathBuf, extension: &str) -> PathBuf {
    if !path
        .extension()
        .is_some_and(|current| current.to_string_lossy().eq_ignore_ascii_case(extension))
    {
        path.set_extension(extension);
    }
    path
}

fn sanitize_file_name(title: &str) -> String {
    let mut out: String = title
        .chars()
        .map(|character| {
            if matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            ) {
                '-'
            } else {
                character
            }
        })
        .collect();
    out = out.trim().trim_matches('.').to_owned();
    if out.is_empty() {
        "untitled".to_owned()
    } else {
        out
    }
}

fn control_points(
    from: mappamente_core::Point,
    to: mappamente_core::Point,
) -> (mappamente_core::Point, mappamente_core::Point) {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    if dx.abs() >= dy.abs() {
        (
            mappamente_core::Point::new(from.x + dx * 0.5, from.y),
            mappamente_core::Point::new(to.x - dx * 0.5, to.y),
        )
    } else {
        (
            mappamente_core::Point::new(from.x, from.y + dy * 0.5),
            mappamente_core::Point::new(to.x, to.y - dy * 0.5),
        )
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// Non-blocking revision peek for the periodic watcher/poll paths. A busy
/// lock yields `Ok(None)` and must not be mistaken for an external change.
fn try_saved_modified_at(path: &std::path::Path) -> anyhow::Result<Option<u64>> {
    Ok(io::json::try_modified_at(path)?)
}

/// Human-readable age of a recovery snapshot. `recovered_at` is an absolute
/// Unix timestamp, while `format_timestamp` expects an elapsed duration.
fn recovery_age(lang: Lang, recovered_at: u64) -> String {
    format_timestamp(lang, now_ms().saturating_sub(recovered_at))
}

fn format_timestamp(lang: Lang, ms: u64) -> String {
    let seconds = ms / 1000;
    let minutes = seconds / 60;
    let hours = minutes / 60;
    let days = hours / 24;
    if days > 0 {
        if days == 1 {
            Text::AgeDaysOne.get(lang).to_owned()
        } else {
            fill(lang, Text::AgeDaysMany, &[&days.to_string()])
        }
    } else if hours > 0 {
        if hours == 1 {
            Text::AgeHoursOne.get(lang).to_owned()
        } else {
            fill(lang, Text::AgeHoursMany, &[&hours.to_string()])
        }
    } else if minutes > 0 {
        if minutes == 1 {
            Text::AgeMinutesOne.get(lang).to_owned()
        } else {
            fill(lang, Text::AgeMinutesMany, &[&minutes.to_string()])
        }
    } else {
        Text::AgeJustNow.get(lang).to_owned()
    }
}

/// A neutral placeholder behind the launcher and after a failed explicit open.
/// The tutorial map is only created by the launcher's "Quick guide" action.
fn blank_map(theme: &str, lang: Lang) -> MindMap {
    let mut map = MindMap::new(Text::UntitledMap.get(lang), Text::CentralIdea.get(lang));
    map.theme = theme.to_owned();
    map
}

fn welcome_map(theme: &str, lang: Lang) -> MindMap {
    let mut map = MindMap::new(Text::GuideTitle.get(lang), Text::GuideRoot.get(lang));
    map.theme = theme.to_owned();
    map.layout = LayoutKind::Tree;

    let root = map.root.id.clone();
    let create = add(&mut map, &root, Text::GuideCreate.get(lang));
    add(&mut map, &create, Text::GuideCreateChild.get(lang));
    add(&mut map, &create, Text::GuideCreateSibling.get(lang));
    add(&mut map, &create, Text::GuideCreateEdit.get(lang));

    let navigate = add(&mut map, &root, Text::GuideNavigate.get(lang));
    add(&mut map, &navigate, Text::GuideNavigatePan.get(lang));
    add(&mut map, &navigate, Text::GuideNavigateZoom.get(lang));
    add(&mut map, &navigate, Text::GuideNavigateFit.get(lang));

    let organize = add(&mut map, &root, Text::GuideOrganize.get(lang));
    add(&mut map, &organize, Text::GuideOrganizeMove.get(lang));
    add(&mut map, &organize, Text::GuideOrganizeReparent.get(lang));
    add(&mut map, &organize, Text::GuideOrganizeDelete.get(lang));

    let files = add(&mut map, &root, Text::GuideFiles.get(lang));
    add(&mut map, &files, Text::GuideFilesNative.get(lang));
    add(&mut map, &files, Text::GuideFilesAtomic.get(lang));
    add(&mut map, &files, Text::GuideFilesMarkdown.get(lang));

    let next = add(&mut map, &root, Text::GuideNext.get(lang));
    add(&mut map, &next, Text::GuideNextMcp.get(lang));
    add(&mut map, &next, Text::GuideNextAi.get(lang));
    add(&mut map, &next, Text::GuideNextLayouts.get(lang));

    map
}

fn add(map: &mut MindMap, parent: &str, text: &str) -> String {
    map.add_child(parent, text)
        .expect("adding nodes to a fresh map cannot fail")
}

/// Draws the Mappamente mark as RGBA pixels for the window/taskbar icon.
fn window_icon() -> egui::IconData {
    const SIZE: usize = 128;
    let mut canvas = IconCanvas::new(SIZE);
    canvas.fill_rounded_rect(0.0, 0.0, 128.0, 128.0, 30.0, [14, 16, 20, 255]);
    // The mark is an M drawn as a route between nodes.
    let points = [
        (24.0, 98.0),
        (24.0, 34.0),
        (64.0, 72.0),
        (104.0, 34.0),
        (104.0, 98.0),
    ];
    for pair in points.windows(2) {
        canvas.line(
            pair[0].0,
            pair[0].1,
            pair[1].0,
            pair[1].1,
            4.5,
            [79, 140, 255, 255],
        );
    }
    canvas.fill_circle(24.0, 34.0, 7.0, [79, 140, 255, 255]);
    canvas.fill_circle(104.0, 34.0, 7.0, [45, 212, 191, 255]);
    canvas.fill_circle(64.0, 72.0, 9.0, [232, 236, 244, 255]);
    canvas.fill_circle(24.0, 98.0, 5.0, [232, 236, 244, 255]);
    canvas.fill_circle(104.0, 98.0, 5.0, [232, 236, 244, 255]);
    canvas.into_icon()
}

struct IconCanvas {
    size: usize,
    pixels: Vec<u8>,
}

impl IconCanvas {
    fn new(size: usize) -> Self {
        Self {
            size,
            pixels: vec![0; size * size * 4],
        }
    }

    fn set(&mut self, x: i32, y: i32, color: [u8; 4]) {
        if x < 0 || y < 0 {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        if x >= self.size || y >= self.size {
            return;
        }
        let index = (y * self.size + x) * 4;
        self.pixels[index..index + 4].copy_from_slice(&color);
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, color: [u8; 4]) {
        let min_x = (cx - radius).floor() as i32;
        let max_x = (cx + radius).ceil() as i32;
        let min_y = (cy - radius).floor() as i32;
        let max_y = (cy + radius).ceil() as i32;
        for y in min_y..=max_y {
            for x in min_x..=max_x {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                if dx * dx + dy * dy <= radius * radius {
                    self.set(x, y, color);
                }
            }
        }
    }

    fn fill_rounded_rect(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        radius: f32,
        color: [u8; 4],
    ) {
        for y in (y0.floor() as i32)..=(y1.ceil() as i32) {
            for x in (x0.floor() as i32)..=(x1.ceil() as i32) {
                let px = x as f32;
                let py = y as f32;
                if !(x0..=x1).contains(&px) || !(y0..=y1).contains(&py) {
                    continue;
                }
                let nearest_x = px.clamp(x0 + radius, x1 - radius);
                let nearest_y = py.clamp(y0 + radius, y1 - radius);
                let dx = px - nearest_x;
                let dy = py - nearest_y;
                if dx * dx + dy * dy <= radius * radius {
                    self.set(x, y, color);
                }
            }
        }
    }

    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, color: [u8; 4]) {
        let dx = x1 - x0;
        let dy = y1 - y0;
        let length = (dx * dx + dy * dy).sqrt();
        let steps = (length * 2.0).ceil().max(1.0) as i32;
        for step in 0..=steps {
            let t = step as f32 / steps as f32;
            self.fill_circle(x0 + dx * t, y0 + dy * t, width / 2.0, color);
        }
    }

    fn into_icon(self) -> egui::IconData {
        egui::IconData {
            rgba: self.pixels,
            width: self.size as u32,
            height: self.size as u32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Isolated config directory for one test. No process environment is
    /// touched, so tests stay independent when run in parallel.
    fn test_config() -> Option<ConfigDir> {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-test-config-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        Some(ConfigDir::new(directory))
    }

    #[test]
    fn sanitizes_file_names() {
        assert_eq!(sanitize_file_name("My map"), "My map");
        assert_eq!(sanitize_file_name("a/b:c*?"), "a-b-c--");
        assert_eq!(sanitize_file_name("..."), "untitled");
        assert_eq!(sanitize_file_name("  "), "untitled");
    }

    #[test]
    fn descendant_detection() {
        let mut map = MindMap::new("Test", "Root");
        let child = map.add_child(&map.root.id.clone(), "Child").unwrap();
        let grandchild = map.add_child(&child, "Grandchild").unwrap();
        assert!(is_descendant(&map, &map.root.id, &child));
        assert!(is_descendant(&map, &child, &grandchild));
        assert!(!is_descendant(&map, &grandchild, &child));
    }

    #[test]
    fn branches_follow_first_level_ancestors() {
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let first = map.add_child(&root, "First").unwrap();
        let first_child = map.add_child(&first, "First child").unwrap();
        let second = map.add_child(&root, "Second").unwrap();
        let second_child = map.add_child(&second, "Second child").unwrap();
        let branches = collect_branches(&map);
        assert_eq!(branches.get(&first), Some(&0));
        assert_eq!(branches.get(&first_child), Some(&0));
        assert_eq!(branches.get(&second), Some(&1));
        assert_eq!(branches.get(&second_child), Some(&1));
        assert!(!branches.contains_key(&root));
    }

    #[test]
    fn explicit_node_colors_are_parsed() {
        let mut map = MindMap::new("Test", "Root");
        let child = map.add_child(&map.root.id.clone(), "Child").unwrap();
        map.set_color(&child, Some("#112233")).unwrap();
        let colors = collect_colors(&map);
        assert_eq!(
            colors.get(&child),
            Some(&Color32::from_rgb(0x11, 0x22, 0x33))
        );
    }

    #[test]
    fn noted_nodes_are_collected_and_ignore_blank_notes() {
        let mut map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let noted = map.add_child(&root, "Noted").unwrap();
        let blank = map.add_child(&root, "Blank").unwrap();
        let spaces = map.add_child(&root, "Spaces").unwrap();
        map.set_note(&noted, "A useful note").unwrap();
        map.set_note(&spaces, "   \n  ").unwrap();
        let set = collect_noted(&map);
        assert!(set.contains(&noted));
        assert!(!set.contains(&root));
        assert!(!set.contains(&blank));
        assert!(!set.contains(&spaces));
    }

    #[test]
    fn color_helpers_match_case_and_alpha() {
        let accent = Color32::from_rgb(0x2f, 0x6f, 0xed);
        assert_eq!(rgb_hex(accent), "#2f6fed");
        assert!(color_matches(Some("#2F6FED"), accent));
        assert!(color_matches(Some("#2f6fedcc"), accent));
        assert!(!color_matches(Some("#000000"), accent));
        assert!(!color_matches(None, accent));
        assert!(!color_matches(Some("red"), accent));
    }

    #[test]
    fn node_panel_note_edits_update_the_map_and_coalesce() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        app.set_node_note(&root, "First line");
        app.set_node_note(&root, "First line\nSecond line");
        assert_eq!(
            app.map().find(&root).unwrap().note,
            "First line\nSecond line"
        );
        assert!(app.noted.contains(&root));
        assert!(app.note_edit.is_none());

        // Consecutive edits of the same node coalesce into one undo step.
        app.undo();
        assert_eq!(app.map().find(&root).unwrap().note, "");
        assert!(!app.noted.contains(&root));
        app.redo();
        assert_eq!(
            app.map().find(&root).unwrap().note,
            "First line\nSecond line"
        );
        assert!(app.noted.contains(&root));
    }

    #[test]
    fn node_panel_color_can_be_set_reset_and_rejects_invalid_values() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let ids = [root.clone()];
        assert!(app.set_nodes_color(&ids, Some("#ff8800")));
        assert_eq!(
            app.map().find(&root).unwrap().color.as_deref(),
            Some("#ff8800")
        );
        assert_eq!(
            app.colors.get(&root),
            Some(&Color32::from_rgb(0xff, 0x88, 0x00))
        );

        assert!(!app.set_nodes_color(&ids, Some("orange")));
        assert!(app.error.is_some());
        assert_eq!(
            app.map().find(&root).unwrap().color.as_deref(),
            Some("#ff8800")
        );

        assert!(app.set_nodes_color(&ids, None));
        assert_eq!(app.map().find(&root).unwrap().color, None);
        assert!(!app.colors.contains_key(&root));
        app.undo();
        assert_eq!(
            app.map().find(&root).unwrap().color.as_deref(),
            Some("#ff8800")
        );
    }

    #[test]
    fn node_panel_collapse_toggles_visibility_and_expands_back() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let child = app
            .apply("add branch", |map| map.add_child(&root, "Branch"))
            .expect("add child");
        let grandchild = app
            .apply("add leaf", |map| map.add_child(&child, "Leaf"))
            .expect("add grandchild");
        assert_eq!(app.layout.len(), 3);

        assert!(app.toggle_node_collapsed(&child));
        assert!(app.map().find(&child).unwrap().collapsed);
        assert!(app.layout.get(&child).is_some());
        assert!(app.layout.get(&grandchild).is_none());
        assert_eq!(app.layout.len(), 2);

        assert!(app.toggle_node_collapsed(&child));
        assert!(!app.map().find(&child).unwrap().collapsed);
        assert!(app.layout.get(&grandchild).is_some());
        assert_eq!(app.layout.len(), 3);

        assert!(!app.toggle_node_collapsed("n_missing"));
    }

    #[test]
    fn node_panel_renders_with_and_without_a_selected_node() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        app.apply("note", |map| map.set_note(&root, "Existing note"));
        app.apply("color", |map| map.set_color(&root, Some("#2f6fed")));
        app.apply("link", |map| {
            map.set_link(&root, Some("https://example.com"))
        });
        app.node_panel_open = true;
        let context = egui::Context::default();
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            max_texture_side: Some(8192),
            ..Default::default()
        };
        for _ in 0..2 {
            let mut output = context.run_ui(raw(), |ui| {
                egui::Panel::left("test_node_panel")
                    .resizable(false)
                    .default_size(NODE_PANEL_WIDTH)
                    .min_size(NODE_PANEL_WIDTH)
                    .max_size(NODE_PANEL_WIDTH)
                    .show(ui, |ui| app.node_panel(ui));
            });
            output.textures_delta.clear();
        }
        assert_eq!(
            app.note_edit.as_ref().map(|edit| edit.buffer.as_str()),
            Some("Existing note")
        );
        assert_eq!(
            app.link_edit.as_ref().map(|edit| edit.buffer.as_str()),
            Some("https://example.com")
        );

        let child = app
            .apply("child", |map| map.add_child(&root, "Child"))
            .unwrap();
        app.select_many(vec![root.clone(), child]);
        let mut output = context.run_ui(raw(), |ui| {
            egui::Panel::left("test_node_panel").show(ui, |ui| app.node_panel(ui));
        });
        output.textures_delta.clear();
        assert_eq!(app.selected_in_document_order().len(), 2);

        app.clear_selection();
        let mut output = context.run_ui(raw(), |ui| {
            egui::Panel::left("test_node_panel").show(ui, |ui| app.node_panel(ui));
        });
        output.textures_delta.clear();
        assert!(app.note_edit.is_none());
    }

    #[test]
    fn cross_links_edit_render_and_validate_through_the_app() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let first = app
            .apply("first", |map| map.add_child(&root, "First"))
            .unwrap();
        let second = app
            .apply("second", |map| map.add_child(&root, "Second"))
            .unwrap();
        app.apply("link", |map| {
            map.add_cross_link(&root, &second, Some("related"))
        });
        assert_eq!(
            app.map()
                .find_cross_link(&root, &second)
                .unwrap()
                .label
                .as_deref(),
            Some("related")
        );
        assert!(
            app.apply("dup", |map| map.add_cross_link(&second, &root, None))
                .is_none()
        );

        app.select_single(root.clone());
        app.node_panel_open = true;
        let context = egui::Context::default();
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            max_texture_side: Some(8192),
            ..Default::default()
        };
        for _ in 0..2 {
            let mut output = context.run_ui(raw(), |ui| {
                egui::Panel::left("test_cross_link_panel")
                    .resizable(false)
                    .default_size(NODE_PANEL_WIDTH)
                    .show(ui, |ui| app.node_panel(ui));
            });
            output.textures_delta.clear();
        }
        assert_eq!(
            app.cross_link_label_edits
                .get(&(root.clone(), second.clone()))
                .map(String::as_str),
            Some("related")
        );

        app.apply("relabel", |map| {
            map.set_cross_link_label(&root, &second, Some("  "))
        });
        assert_eq!(
            app.map().find_cross_link(&root, &second).unwrap().label,
            None
        );
        app.apply("remove", |map| {
            map.remove_cross_link(&root, &second).map(|_| ())
        });
        assert!(app.map().links.is_empty());
        // The panel must also render after links disappeared.
        let mut output = context.run_ui(raw(), |ui| {
            egui::Panel::left("test_cross_link_panel").show(ui, |ui| app.node_panel(ui));
        });
        output.textures_delta.clear();
        assert!(!app.map().links.iter().any(|link| {
            link.from == first || link.to == first || link.from == second || link.to == second
        }));
    }

    #[test]
    fn copy_paste_duplicates_a_subtree_with_fresh_ids_and_no_positions() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let branch = app
            .apply("branch", |map| map.add_child(&root, "Branch"))
            .unwrap();
        let leaf = app
            .apply("leaf", |map| map.add_child(&branch, "Leaf"))
            .unwrap();
        app.apply("style", |map| {
            map.set_note(&branch, "Branch note")?;
            map.set_color(&branch, Some("#ff8800"))?;
            map.set_note(&leaf, "Leaf note")?;
            map.set_pos(&branch, Some([120.0, 80.0]))?;
            map.set_pos(&leaf, Some([240.0, 80.0]))?;
            map.set_collapsed(&branch, true)?;
            Ok(())
        });
        app.selected = Some(branch.clone());
        app.copy_selected();
        assert!(app.node_clipboard.is_some());

        app.apply("collapse root", |map| map.set_collapsed(&root, true))
            .unwrap();
        app.selected = Some(root.clone());
        assert!(app.paste_clipboard());
        let pasted_id = app
            .selected
            .clone()
            .expect("pasted node should be selected");
        assert_ne!(pasted_id, branch);
        let pasted = app.map().find(&pasted_id).unwrap();
        assert_eq!(pasted.text, "Branch");
        assert_eq!(pasted.note, "Branch note");
        assert_eq!(pasted.color.as_deref(), Some("#ff8800"));
        assert!(pasted.collapsed);
        assert_eq!(pasted.pos, None);
        assert_eq!(pasted.children.len(), 1);
        let pasted_leaf = &pasted.children[0];
        assert_ne!(pasted_leaf.id, leaf);
        assert_eq!(pasted_leaf.text, "Leaf");
        assert_eq!(pasted_leaf.note, "Leaf note");
        assert_eq!(pasted_leaf.pos, None);
        assert!(!app.map().find(&root).unwrap().collapsed);
        assert_eq!(app.map().node_count(), 5);

        app.undo();
        assert_eq!(app.map().node_count(), 3);
        assert!(app.map().find(&root).unwrap().collapsed);
    }

    #[test]
    fn cut_and_paste_moves_a_branch_and_protects_the_root() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let a = app.apply("a", |map| map.add_child(&root, "A")).unwrap();
        let a1 = app.apply("a1", |map| map.add_child(&a, "A1")).unwrap();
        let b = app.apply("b", |map| map.add_child(&root, "B")).unwrap();

        app.selected = Some(a.clone());
        assert!(app.cut_selected());
        assert!(app.map().find(&a).is_none());
        assert_eq!(app.map().node_count(), 2);
        assert_eq!(app.selected.as_deref(), Some(root.as_str()));

        assert!(app.paste_clipboard());
        let pasted_id = app.selected.clone().unwrap();
        assert_ne!(pasted_id, a);
        assert_ne!(pasted_id, b);
        assert_eq!(app.map().node_count(), 4);
        assert_eq!(app.map().find(&pasted_id).unwrap().text, "A");
        assert_eq!(app.map().find(&pasted_id).unwrap().children[0].text, "A1");
        assert!(app.map().find(&a1).is_none());

        app.selected = Some(root.clone());
        assert!(!app.cut_selected());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("cannot be cut"))
        );
        assert!(app.map().find(&root).is_some());

        app.node_clipboard = None;
        assert!(!app.paste_clipboard());
    }

    #[test]
    fn duplicate_inserts_a_copy_as_next_sibling_and_root_duplicates_as_child() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let a = app.apply("a", |map| map.add_child(&root, "A")).unwrap();
        app.apply("b", |map| map.add_child(&root, "B")).unwrap();

        app.selected = Some(a.clone());
        assert!(app.duplicate_selected());
        let copy = app.selected.clone().unwrap();
        assert_ne!(copy, a);
        let names: Vec<&str> = app
            .map()
            .root
            .children
            .iter()
            .map(|node| node.text.as_str())
            .collect();
        assert_eq!(names, ["A", "A", "B"]);
        assert_eq!(app.map().root.children[1].id, copy);

        app.selected = Some(root.clone());
        assert!(app.duplicate_selected());
        let root_copy = app.selected.clone().unwrap();
        assert_ne!(root_copy, root);
        let children = &app.map().find(&root).unwrap().children;
        assert_eq!(children.len(), 4);
        assert_eq!(children[3].id, root_copy);
        assert_eq!(children[3].text, "Central idea");
    }

    #[test]
    fn search_matches_text_and_notes_in_document_order() {
        let mut map = MindMap::new("Project", "Root");
        let root = map.root.id.clone();
        let alpha = map.add_child(&root, "Alpha planning").unwrap();
        let subtask = map.add_child(&alpha, "alpha task").unwrap();
        let beta = map.add_child(&root, "Beta").unwrap();
        map.set_note(&beta, "Budget review for ALPHA").unwrap();

        assert_eq!(
            find_matching_nodes(&map, "alpha"),
            vec![alpha.clone(), subtask.clone(), beta.clone()]
        );
        assert!(find_matching_nodes(&map, "budget").contains(&beta));
        assert!(find_matching_nodes(&map, "missing").is_empty());
        assert_eq!(ancestor_ids(&map, &subtask), vec![alpha, root]);
    }

    #[test]
    fn search_navigation_expands_collapsed_ancestors_and_centers_the_match() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let branch = app
            .apply("branch", |map| map.add_child(&root, "Branch"))
            .unwrap();
        let first = app
            .apply("first", |map| map.add_child(&branch, "Needle one"))
            .unwrap();
        let second = app
            .apply("second", |map| map.add_child(&branch, "Needle two"))
            .unwrap();
        app.apply("collapse", |map| map.set_collapsed(&branch, true))
            .unwrap();
        assert!(app.layout.get(&first).is_none());

        app.search_open = true;
        app.search_query = "needle".to_owned();
        app.refresh_search_matches();
        assert_eq!(app.search_matches, vec![first.clone(), second.clone()]);
        assert_eq!(app.layout.len(), 2);

        app.focus_search_match();
        assert!(!app.map().find(&branch).unwrap().collapsed);
        assert!(app.layout.get(&first).is_some());
        assert_eq!(app.selected.as_deref(), Some(first.as_str()));
        let center = app.layout.get(&first).unwrap().rect.center();
        assert!((app.view_center.x - center.x).abs() < 0.01);
        assert!((app.view_center.y - center.y).abs() < 0.01);

        app.step_search(true);
        assert_eq!(app.search_index, 1);
        assert_eq!(app.selected.as_deref(), Some(second.as_str()));
        app.step_search(true);
        assert_eq!(app.search_index, 0);
        app.step_search(false);
        assert_eq!(app.search_index, 1);

        app.close_search();
        assert!(!app.search_open);
        assert!(app.search_query.is_empty());
        assert!(app.search_matches.is_empty());
    }

    #[test]
    fn search_matches_refresh_after_document_edits() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        app.search_open = true;
        app.search_query = "central".to_owned();
        app.refresh_search_matches();
        assert_eq!(app.search_matches, vec![root.clone()]);

        app.apply("rename", |map| map.set_text(&root, "Renamed"))
            .unwrap();
        assert!(app.search_matches.is_empty());
        assert_eq!(app.search_index, 0);
        app.close_search();
    }

    #[test]
    fn search_bar_renders_without_losing_the_query() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        app.apply("child", |map| map.add_child(&root, "Alpha"))
            .unwrap();
        app.search_open = true;
        app.search_query = "alpha".to_owned();
        app.refresh_search_matches();
        let context = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            max_texture_side: Some(8192),
            ..Default::default()
        };
        let mut output = context.run_ui(raw, |ui| {
            egui::Panel::top("test_search_panel").show(ui, |ui| app.search_bar(ui));
        });
        output.textures_delta.clear();
        assert_eq!(app.search_query, "alpha");
        assert_eq!(app.search_matches.len(), 1);
    }

    #[test]
    fn selected_roots_keeps_root_most_nodes_in_document_order() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let a = app.apply("a", |map| map.add_child(&root, "A")).unwrap();
        let a1 = app.apply("a1", |map| map.add_child(&a, "A1")).unwrap();
        let b = app.apply("b", |map| map.add_child(&root, "B")).unwrap();

        app.select_many(vec![b.clone(), a.clone()]);
        assert!(app.is_selected(&a));
        assert!(app.is_selected(&b));
        app.toggle_selection(a1.clone());
        assert!(app.is_selected(&a1));
        assert_eq!(app.selected_roots(), vec![a.clone(), b.clone()]);

        app.toggle_selection(a1.clone());
        assert!(!app.is_selected(&a1));
        app.toggle_selection(b.clone());
        assert_eq!(app.selected.as_deref(), Some(a.as_str()));
        app.toggle_selection(a.clone());
        assert!(app.selected.is_none());
        assert!(app.extra_selected.is_empty());
    }

    #[test]
    fn multi_selection_copy_paste_and_cut_work_as_one_step() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let a = app.apply("a", |map| map.add_child(&root, "A")).unwrap();
        let b = app.apply("b", |map| map.add_child(&root, "B")).unwrap();
        let c = app.apply("c", |map| map.add_child(&root, "C")).unwrap();

        app.select_many(vec![a.clone(), b.clone()]);
        app.copy_selected();
        assert_eq!(app.node_clipboard.as_ref().map(Vec::len), Some(2));
        app.select_single(c.clone());
        assert!(app.paste_clipboard());
        let mut pasted = app.selected.clone().into_iter().collect::<Vec<_>>();
        pasted.extend(app.extra_selected.iter().cloned());
        assert_eq!(pasted.len(), 2);
        assert_eq!(app.map().find(&pasted[0]).unwrap().text, "A");
        assert_eq!(app.map().find(&pasted[1]).unwrap().text, "B");
        assert_eq!(app.map().find(&c).unwrap().children.len(), 2);
        assert_eq!(app.map().node_count(), 6);

        app.undo();
        assert_eq!(app.map().node_count(), 4);
        assert!(app.map().find(&c).unwrap().children.is_empty());

        app.select_many(vec![a.clone(), b.clone()]);
        assert!(app.cut_selected());
        assert_eq!(app.map().node_count(), 2);
        assert!(app.map().find(&a).is_none());
        assert!(app.map().find(&b).is_none());
        app.select_single(root.clone());
        assert!(app.paste_clipboard());
        let root_children: Vec<&str> = app
            .map()
            .root
            .children
            .iter()
            .map(|node| node.text.as_str())
            .collect();
        assert_eq!(root_children, ["C", "A", "B"]);
        assert_eq!(app.map().node_count(), 4);
    }

    #[test]
    fn multi_selection_duplicate_and_delete_are_single_steps() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let a = app.apply("a", |map| map.add_child(&root, "A")).unwrap();
        let b = app.apply("b", |map| map.add_child(&root, "B")).unwrap();

        app.select_many(vec![a.clone(), b.clone()]);
        assert!(app.duplicate_selected());
        let names: Vec<&str> = app
            .map()
            .root
            .children
            .iter()
            .map(|node| node.text.as_str())
            .collect();
        assert_eq!(names, ["A", "A", "B", "B"]);
        assert_eq!(app.selected_in_document_order().len(), 2);
        assert_eq!(app.map().node_count(), 5);
        app.undo();
        assert_eq!(app.map().node_count(), 3);

        let a1 = app.apply("a1", |map| map.add_child(&a, "A1")).unwrap();
        app.select_many(vec![a.clone(), a1.clone(), b.clone()]);
        assert_eq!(app.selected_roots(), vec![a.clone(), b.clone()]);
        app.delete_selected();
        assert_eq!(app.map().node_count(), 1);
        assert_eq!(app.selected.as_deref(), Some(root.as_str()));
        app.undo();
        assert_eq!(app.map().node_count(), 4);
    }

    #[test]
    fn multi_selection_color_applies_to_all_and_undoes_together() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let a = app.apply("a", |map| map.add_child(&root, "A")).unwrap();
        let b = app.apply("b", |map| map.add_child(&root, "B")).unwrap();
        let ids = vec![a.clone(), b.clone()];

        assert!(app.set_nodes_color(&ids, Some("#2f6fed")));
        assert_eq!(
            app.map().find(&a).unwrap().color.as_deref(),
            Some("#2f6fed")
        );
        assert_eq!(
            app.map().find(&b).unwrap().color.as_deref(),
            Some("#2f6fed")
        );
        assert!(!app.set_nodes_color(&ids, Some("not-a-color")));
        assert_eq!(
            app.map().find(&a).unwrap().color.as_deref(),
            Some("#2f6fed")
        );
        app.undo();
        assert_eq!(app.map().find(&a).unwrap().color, None);
        assert_eq!(app.map().find(&b).unwrap().color, None);
    }

    #[test]
    fn drop_plan_uses_before_inside_after_zones_and_skips_descendants() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let a = app.apply("a", |map| map.add_child(&root, "A")).unwrap();
        let a1 = app.apply("a1", |map| map.add_child(&a, "A1")).unwrap();
        let b = app.apply("b", |map| map.add_child(&root, "B")).unwrap();
        let context = egui::Context::default();
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        app.prefs.animations = false;
        app.begin_fit(&context, viewport);

        let screen = app.to_screen_rect(app.layout.get(&b).unwrap().rect, viewport);
        let top = egui::pos2(screen.center().x, screen.top() + 2.0);
        let middle = screen.center();
        let bottom = egui::pos2(screen.center().x, screen.bottom() - 2.0);
        assert_eq!(
            app.drop_plan_at(top, viewport, &a),
            Some(DropPlan {
                target: b.clone(),
                position: DropPosition::Before,
            })
        );
        assert_eq!(
            app.drop_plan_at(middle, viewport, &a),
            Some(DropPlan {
                target: b.clone(),
                position: DropPosition::Inside,
            })
        );
        assert_eq!(
            app.drop_plan_at(bottom, viewport, &a),
            Some(DropPlan {
                target: b.clone(),
                position: DropPosition::After,
            })
        );

        let a1_screen = app.to_screen_rect(app.layout.get(&a1).unwrap().rect, viewport);
        assert_eq!(app.drop_plan_at(a1_screen.center(), viewport, &a), None);
        let root_screen = app.to_screen_rect(app.layout.get(&root).unwrap().rect, viewport);
        assert_eq!(
            app.drop_plan_at(
                egui::pos2(root_screen.center().x, root_screen.top() + 1.0),
                viewport,
                &a
            ),
            Some(DropPlan {
                target: root,
                position: DropPosition::Inside,
            })
        );

        app.apply("down", |map| {
            map.set_layout(LayoutKind::Down);
            Ok(())
        });
        app.begin_fit(&context, viewport);
        let screen = app.to_screen_rect(app.layout.get(&b).unwrap().rect, viewport);
        let left = egui::pos2(screen.left() + 2.0, screen.center().y);
        let right = egui::pos2(screen.right() - 2.0, screen.center().y);
        assert_eq!(
            app.drop_plan_at(left, viewport, &a)
                .map(|plan| plan.position),
            Some(DropPosition::Before)
        );
        assert_eq!(
            app.drop_plan_at(right, viewport, &a)
                .map(|plan| plan.position),
            Some(DropPosition::After)
        );
    }

    #[test]
    fn dropping_reorders_siblings_and_reparents_the_selected_group() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let a = app.apply("a", |map| map.add_child(&root, "A")).unwrap();
        let b = app.apply("b", |map| map.add_child(&root, "B")).unwrap();
        let c = app.apply("c", |map| map.add_child(&root, "C")).unwrap();
        let names = |map: &MindMap| -> Vec<String> {
            map.root
                .children
                .iter()
                .map(|node| node.text.clone())
                .collect()
        };

        app.select_single(a.clone());
        assert!(app.apply_drop(
            &a,
            &DropPlan {
                target: c.clone(),
                position: DropPosition::After,
            }
        ));
        assert_eq!(names(app.map()), ["B", "C", "A"]);
        assert!(app.map().find(&a).unwrap().pos.is_none());
        app.undo();
        assert_eq!(names(app.map()), ["A", "B", "C"]);

        app.select_single(a.clone());
        let depth = app.editor.undo_depth();
        assert!(!app.apply_drop(
            &a,
            &DropPlan {
                target: b.clone(),
                position: DropPosition::Before,
            }
        ));
        assert_eq!(app.editor.undo_depth(), depth);

        app.select_many(vec![a.clone(), b.clone()]);
        assert!(app.apply_drop(
            &a,
            &DropPlan {
                target: c.clone(),
                position: DropPosition::Inside,
            }
        ));
        assert_eq!(app.map().root.children.len(), 1);
        let child_names: Vec<&str> = app
            .map()
            .find(&c)
            .unwrap()
            .children
            .iter()
            .map(|node| node.text.as_str())
            .collect();
        assert_eq!(child_names, ["A", "B"]);
        app.undo();
        assert_eq!(names(app.map()), ["A", "B", "C"]);
    }

    #[test]
    fn language_preference_localizes_new_maps_and_persists() {
        let directory = document_temp_dir("language");
        let config = ConfigDir::new(directory.clone());
        std::fs::write(directory.join("ui.conf"), "language=it\n").unwrap();
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), Some(config));
        assert_eq!(app.lang, Lang::It);
        app.new_map();
        assert_eq!(app.map().title, "Mappa senza titolo");
        assert_eq!(app.map().root.text, "Idea centrale");

        app.set_language("en");
        assert_eq!(app.lang, Lang::En);
        let saved = std::fs::read_to_string(directory.join("ui.conf")).unwrap();
        assert!(saved.contains("language=en"), "{saved}");
        app.discard_choice = Some(true);
        app.new_map();
        assert_eq!(app.map().title, "Untitled map");
        assert_eq!(app.map().root.text, "Central idea");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn export_format_metadata_is_wired() {
        assert_eq!(ExportFormat::Png.label(), "PNG");
        assert_eq!(ExportFormat::Png.extension(), "png");
        assert_eq!(ExportFormat::Opml.label(), "OPML");
        assert_eq!(ExportFormat::Opml.extension(), "opml");
        assert_eq!(ExportFormat::Freemind.label(), "FreeMind");
        assert_eq!(ExportFormat::Freemind.extension(), "mm");
        assert!(is_markdown_path(Path::new("outline.opml")));
        assert!(is_markdown_path(Path::new("outline.mm")));
    }

    #[test]
    fn node_links_update_validation_and_indicator() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        assert!(app.set_node_link(&root, Some("  https://example.com/docs  ")));
        assert_eq!(
            app.map().find(&root).unwrap().link.as_deref(),
            Some("https://example.com/docs")
        );
        assert!(app.linked.contains(&root));
        assert!(app.set_node_link(&root, Some("docs/file.pdf")));

        assert!(!app.set_node_link(&root, Some("javascript:alert(1)")));
        assert!(app.error.is_some());
        assert_eq!(
            app.map().find(&root).unwrap().link.as_deref(),
            Some("docs/file.pdf")
        );

        assert!(app.set_node_link(&root, None));
        assert_eq!(app.map().find(&root).unwrap().link, None);
        assert!(!app.linked.contains(&root));
        app.undo();
        assert_eq!(
            app.map().find(&root).unwrap().link.as_deref(),
            Some("docs/file.pdf")
        );
        assert!(app.linked.contains(&root));
    }

    #[test]
    fn link_badge_is_hit_tested_at_the_node_corner() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let child = app
            .apply("child", |map| map.add_child(&root, "Child"))
            .unwrap();
        app.apply("link", |map| {
            map.set_link(&child, Some("https://example.com"))
        })
        .unwrap();
        let context = egui::Context::default();
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        app.prefs.animations = false;
        app.begin_fit(&context, viewport);
        let screen = app.to_screen_rect(app.layout.get(&child).unwrap().rect, viewport);
        let badge = link_badge_rect(screen);
        assert_eq!(
            app.link_badge_at(badge.center(), viewport),
            Some(child.clone())
        );
        assert_eq!(app.link_badge_at(screen.center(), viewport), None);
        let root_screen = app.to_screen_rect(app.layout.get(&root).unwrap().rect, viewport);
        assert_eq!(
            app.link_badge_at(link_badge_rect(root_screen).center(), viewport),
            None
        );
    }

    #[test]
    fn missing_link_targets_report_an_error_without_launching() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let missing = "mappamente-missing-link-target-xyz.pdf";
        app.apply("link", |map| map.set_link(&root, Some(missing)))
            .unwrap();
        app.open_node_link(&root);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("not found")),
            "unexpected error: {:?}",
            app.error
        );
    }

    #[test]
    fn fold_handle_toggles_branches_from_the_canvas() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        let root = app.map().root.id.clone();
        let child = app
            .apply("child", |map| map.add_child(&root, "Child"))
            .unwrap();
        let leaf = app
            .apply("leaf", |map| map.add_child(&child, "Leaf"))
            .unwrap();
        assert!(app.branching.contains(&root));
        assert!(app.branching.contains(&child));
        assert!(!app.branching.contains(&leaf));

        let context = egui::Context::default();
        let viewport = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0));
        app.prefs.animations = false;
        app.begin_fit(&context, viewport);
        let root_handle =
            fold_handle_center(app.to_screen_rect(app.layout.get(&root).unwrap().rect, viewport));
        let leaf_handle =
            fold_handle_center(app.to_screen_rect(app.layout.get(&leaf).unwrap().rect, viewport));
        assert_eq!(
            app.fold_handle_at(root_handle, viewport),
            Some(root.clone())
        );
        assert_eq!(app.fold_handle_at(leaf_handle, viewport), None);

        assert!(app.toggle_fold_at(root_handle, viewport));
        assert!(app.map().find(&root).unwrap().collapsed);
        assert_eq!(app.layout.len(), 1);
        assert!(app.layout.get(&leaf).is_none());

        let root_handle =
            fold_handle_center(app.to_screen_rect(app.layout.get(&root).unwrap().rect, viewport));
        assert!(app.toggle_fold_at(root_handle, viewport));
        assert!(!app.map().find(&root).unwrap().collapsed);
        assert_eq!(app.layout.len(), 3);
    }

    #[test]
    fn settings_window_renders_and_theme_choice_updates_preferences() {
        let directory = document_temp_dir("settings");
        let config = ConfigDir::new(directory.clone());
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), Some(config));
        app.new_map();
        app.settings_open = true;
        let context = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            max_texture_side: Some(8192),
            ..Default::default()
        };
        let mut output = context.run_ui(raw, |ui| app.settings_window(ui.ctx()));
        output.textures_delta.clear();
        assert!(app.settings_open);

        app.choose_theme(Some("ocean"));
        assert_eq!(app.theme, "ocean");
        assert_eq!(app.map().theme, "ocean");
        assert_eq!(app.prefs.theme.as_deref(), Some("ocean"));
        let saved = std::fs::read_to_string(directory.join("ui.conf")).unwrap();
        assert!(saved.contains("theme=ocean"), "{saved}");

        app.choose_theme(None);
        assert_eq!(app.prefs.theme, None);
        // The current document keeps its theme until changed explicitly.
        assert_eq!(app.map().theme, "ocean");
        let saved = std::fs::read_to_string(directory.join("ui.conf")).unwrap();
        assert!(saved.contains("theme=system"), "{saved}");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn long_status_names_are_truncated() {
        assert_eq!(truncate("demo.mappa", 34), "demo.mappa");
        let long = "a".repeat(40);
        let short = truncate(&long, 10);
        assert_eq!(short.chars().count(), 10);
        assert!(short.ends_with('…'));
    }

    #[test]
    fn ai_panel_reserves_space_for_the_canvas() {
        for (screen_width, expected_canvas) in [(800.0, 420.0), (1000.0, 620.0), (1400.0, 1020.0)] {
            let context = egui::Context::default();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(screen_width, 600.0),
                )),
                max_texture_side: Some(8192),
                ..Default::default()
            };
            let mut panel_width = 0.0;
            let mut canvas_width = 0.0;
            let mut output = context.run_ui(raw, |ui| {
                let full_width = ui.available_width();
                let panel = egui::Panel::right("test_ai_panel")
                    .resizable(true)
                    .default_size(380.0)
                    .min_size(380.0)
                    .max_size(560.0)
                    .show(ui, |ui| {
                        ui.label("panel");
                    });
                panel_width = panel.response.rect.width();
                egui::Frame::default().show(ui, |ui| {
                    canvas_width = ui.available_width();
                });
                assert!(canvas_width < full_width);
            });
            output.textures_delta.clear();
            assert!(
                (panel_width - 380.0).abs() < 1.0,
                "screen={screen_width} panel={panel_width} canvas={canvas_width}"
            );
            assert!(
                (canvas_width - expected_canvas).abs() < 1.0,
                "screen={screen_width} panel={panel_width} canvas={canvas_width}"
            );
        }
    }

    #[test]
    fn launcher_column_never_exceeds_the_window() {
        assert_eq!(launcher_column_width(1_500.0), LAUNCHER_COLUMN_MAX_WIDTH);
        assert_eq!(launcher_column_width(480.0), 480.0);
        assert_eq!(launcher_column_width(200.0), 200.0);
        assert_eq!(launcher_column_width(0.0), 0.0);
        assert_eq!(launcher_column_width(-1.0), 0.0);
    }

    fn ai_add_preview(map: &MindMap, root: &str, text: &str) -> mappamente_ai::PlanPreview {
        use mappamente_ai::{MapAction, Plan, build_preview};
        let plan = Plan {
            reply: "Fatto".to_owned(),
            actions: vec![MapAction::AddNode {
                parent_id: root.to_owned(),
                text: text.to_owned(),
                index: None,
                temp_id: None,
                note: None,
                color: None,
                collapsed: None,
            }],
        };
        build_preview(map, &plan).unwrap()
    }

    fn document_temp_dir(label: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-ai-doc-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn saved_document_app(label: &str) -> (MappamenteApp, PathBuf, PathBuf) {
        let directory = document_temp_dir(label);
        let path = directory.join("map.mappa");
        let map = MindMap::new("Original", "Root");
        io::json::save(&path, &map).unwrap();
        let app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        (app, directory, path)
    }

    fn ai_document_preview(title: &str) -> mappamente_ai::PlanPreview {
        use mappamente_ai::{MapAction, Plan, build_preview};
        let base = MindMap::new("Blank", "Root");
        let root = base.root.id.clone();
        let plan = Plan {
            reply: "Documento pronto".to_owned(),
            actions: vec![
                MapAction::SetTitle {
                    title: title.to_owned(),
                },
                MapAction::AddNode {
                    parent_id: root,
                    text: "Generated".to_owned(),
                    index: None,
                    temp_id: None,
                    note: None,
                    color: None,
                    collapsed: None,
                },
            ],
        };
        build_preview(&base, &plan).unwrap()
    }

    #[test]
    fn ai_confirm_applies_the_preview_as_one_undo_step() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        let preview = ai_add_preview(app.map(), &root, "From AI");
        assert_eq!(preview.changes.len(), 1);

        app.ai.set_pending(preview.clone());
        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::Edit,
        });

        assert_eq!(app.editor.map().node_count(), 2);
        assert!(
            app.editor
                .map()
                .root
                .children
                .iter()
                .any(|node| node.text == "From AI")
        );
        assert_eq!(app.editor.undo_depth(), 1);

        assert!(app.editor.undo());
        assert_eq!(app.editor.map().node_count(), 1);
        assert!(app.editor.redo());
        assert_eq!(app.editor.map().node_count(), 2);
    }

    #[test]
    fn ai_confirm_applies_every_operation_as_one_undo_step() {
        use mappamente_ai::{MapAction, Plan, build_preview};

        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        let original_text = app.map().root.text.clone();
        let original_title = app.map().title.clone();
        let plan = Plan {
            reply: String::new(),
            actions: vec![
                MapAction::AddNode {
                    parent_id: root.clone(),
                    text: "Added".to_owned(),
                    index: None,
                    temp_id: None,
                    note: None,
                    color: None,
                    collapsed: None,
                },
                MapAction::UpdateNode {
                    node_id: root.clone(),
                    text: Some("New root".to_owned()),
                    note: None,
                    color: None,
                    collapsed: None,
                },
                MapAction::SetTitle {
                    title: "Renamed".to_owned(),
                },
            ],
        };
        let preview = build_preview(app.map(), &plan).unwrap();
        app.ai.set_pending(preview.clone());
        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::Edit,
        });

        let map = app.editor.map();
        assert_eq!(map.node_count(), 2);
        assert_eq!(map.root.text, "New root");
        assert_eq!(map.title, "Renamed");
        assert_eq!(app.editor.undo_depth(), 1);

        assert!(app.editor.undo());
        let map = app.editor.map();
        assert_eq!(map.node_count(), 1);
        assert_eq!(map.root.text, original_text);
        assert_eq!(map.title, original_title);
        assert!(app.editor.redo());
        assert_eq!(app.editor.map().title, "Renamed");
    }

    #[test]
    fn ai_reject_leaves_the_document_identical() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        let preview = ai_add_preview(app.map(), &root, "From AI");
        app.ai.set_pending(preview);
        let before = app.editor.map().clone();

        app.ai.reject_pending();

        assert_eq!(app.editor.map(), &before);
        assert_eq!(app.editor.undo_depth(), 0);
        assert!(app.ai.pending().is_none());
    }

    #[test]
    fn ai_new_document_creates_an_independent_document() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let before = app.map().clone();
        let mut preview = ai_document_preview("Nuova mappa AI");
        preview.expected = before.clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::NewDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::NewDocument,
        });

        assert_ne!(app.editor.map(), &before);
        assert_eq!(app.editor.map().title, "Nuova mappa AI");
        assert!(app.path.is_none());
        assert!(app.editor.is_dirty());
        assert_eq!(app.editor.undo_depth(), 0);
    }

    #[test]
    fn ai_replace_document_installs_the_preview_result() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let before = app.map().clone();
        let mut preview = ai_document_preview("Mappa sostitutiva");
        preview.expected = before.clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_ne!(app.editor.map(), &before);
        assert_eq!(app.editor.map().title, "Mappa sostitutiva");
        assert!(app.path.is_none());
        assert_eq!(app.editor.undo_depth(), 0);
    }

    #[test]
    fn ai_document_rejection_preserves_the_original_exactly() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let before = app.editor.map().clone();
        let preview = ai_document_preview("Da scartare");

        for mode in [AiMode::NewDocument, AiMode::ReplaceDocument] {
            app.ai.set_pending_for_mode(preview.clone(), mode);
            app.ai.reject_pending();
            assert_eq!(app.editor.map(), &before);
            assert!(app.ai.pending().is_none());
            assert_eq!(app.editor.undo_depth(), 0);
        }
    }

    #[test]
    fn new_document_keeps_a_clean_saved_source_untouched() {
        let (mut app, directory, path) = saved_document_app("clean-new");
        let original = std::fs::read(&path).unwrap();
        let mut preview = ai_document_preview("Generated clean");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::NewDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::NewDocument,
        });

        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(app.path.is_none());
        assert_eq!(app.editor.map().title, "Generated clean");
        assert!(app.editor.is_dirty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn new_document_saves_a_dirty_saved_source_before_switching() {
        let (mut app, directory, path) = saved_document_app("dirty-saved");
        let root = app.map().root.id.clone();
        app.apply("edit", |map| map.set_text(&root, "Saved edit").map(|_| ()));
        let mut preview = ai_document_preview("Generated after save");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::NewDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::NewDocument,
        });

        let saved = io::json::load(&path).unwrap();
        assert_eq!(saved.root.text, "Saved edit");
        assert!(app.path.is_none());
        assert_eq!(app.editor.map().title, "Generated after save");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn new_document_prompts_save_as_for_a_dirty_pathless_source() {
        let (mut app, directory, _) = saved_document_app("dirty-pathless");
        let save_as = directory.join("source.mappa");
        app.path = None;
        app.base_revision = None;
        app.last_seen_revision = None;
        app.save_as_override = Some(save_as.clone());
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Pathless edit").map(|_| ())
        });
        let mut preview = ai_document_preview("Generated pathless");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::NewDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::NewDocument,
        });

        assert!(save_as.exists());
        assert_eq!(io::json::load(&save_as).unwrap().root.text, "Pathless edit");
        assert!(app.path.is_none());
        assert_eq!(app.editor.map().title, "Generated pathless");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn new_document_does_not_switch_when_save_is_cancelled_or_fails() {
        let (mut app, directory, _) = saved_document_app("cancel-save");
        app.path = None;
        app.base_revision = None;
        app.last_seen_revision = None;
        let root = app.map().root.id.clone();
        app.apply("edit", |map| map.set_text(&root, "Unsaved").map(|_| ()));
        let before = app.editor.map().clone();
        let mut preview = ai_document_preview("Must not appear");
        preview.expected = before.clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::NewDocument);
        app.save_as_cancel = true;

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::NewDocument,
        });

        assert_eq!(app.editor.map(), &before);
        assert!(app.editor.is_dirty());
        assert!(app.error.is_some());
        assert!(app.ai.pending().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn new_document_does_not_switch_when_save_fails() {
        let (mut app, directory, _) = saved_document_app("failed-save");
        let blocked = directory.join("blocked.mappa");
        std::fs::create_dir(&blocked).unwrap();
        app.path = Some(blocked.clone());
        app.base_revision = None;
        app.last_seen_revision = None;
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Unsaved failure").map(|_| ())
        });
        let before = app.editor.map().clone();
        let mut preview = ai_document_preview("Must not appear after failure");
        preview.expected = before.clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::NewDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::NewDocument,
        });

        assert_eq!(app.editor.map(), &before);
        assert!(app.editor.is_dirty());
        assert!(app.error.is_some());
        assert_eq!(app.path.as_deref(), Some(blocked.as_path()));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_preserves_dirty_source_before_replacing() {
        let (mut app, directory, path) = saved_document_app("replace-dirty");
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Dirty source").map(|_| ())
        });
        let mut preview = ai_document_preview("Replacement after dirty");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        let saved = io::json::load(&path).unwrap();
        assert_eq!(saved.root.text, "Dirty source");
        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert_eq!(app.base_revision, Some(saved.modified_at));
        assert_eq!(app.editor.map().title, "Replacement after dirty");
        assert!(app.autosave_suspended);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_preserves_path_and_does_not_write_until_save() {
        let (mut app, directory, path) = saved_document_app("replace-path");
        let original = std::fs::read(&path).unwrap();
        let old_base = app.base_revision;
        let mut preview = ai_document_preview("Replacement");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert_eq!(app.base_revision, old_base);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(app.editor.is_dirty());
        assert!(app.autosave_suspended);

        app.last_edit_time_ms = now_ms().saturating_sub(AUTOSAVE_DELAY_MS + 1_000);
        app.last_autosave_time_ms = now_ms().saturating_sub(AUTOSAVE_INTERVAL_MS + 1_000);
        app.autosave();
        assert_eq!(std::fs::read(&path).unwrap(), original);

        app.save();
        assert!(!app.editor.is_dirty());
        assert!(!app.autosave_suspended);
        assert_ne!(std::fs::read(&path).unwrap(), original);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_can_be_saved_to_a_new_path() {
        let (mut app, directory, path) = saved_document_app("replace-save-as");
        let original = std::fs::read(&path).unwrap();
        let mut preview = ai_document_preview("Replacement Save As");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);
        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        let new_path = directory.join("replacement.mappa");
        app.save_as_override = Some(new_path.clone());
        assert!(app.save_as());
        assert_eq!(app.path.as_deref(), Some(new_path.as_path()));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(
            io::json::load(&new_path).unwrap().title,
            "Replacement Save As"
        );
        assert!(!app.editor.is_dirty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_rejects_an_external_revision_change() {
        let (mut app, directory, path) = saved_document_app("replace-conflict");
        let mut preview = ai_document_preview("Replacement conflict");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        let mut external = MindMap::new("External", "External root");
        external.modified_at = app.base_revision.unwrap_or(0).saturating_add(1);
        io::json::save(&path, &external).unwrap();
        let before = app.editor.map().clone();

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.editor.map(), &before);
        assert_eq!(io::json::load(&path).unwrap().title, "External");
        assert!(app.error.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_clean_markdown_keeps_its_source_path() {
        let directory = markdown_temp_dir("replace-clean-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let original = std::fs::read(&path).unwrap();
        let mut preview = ai_document_preview("Replacement over Markdown");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(app.editor.map().title, "Replacement over Markdown");
        assert!(app.editor.is_dirty());
        assert!(app.autosave_suspended);
        assert!(app.error.is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_preserves_a_json_path_and_source() {
        let directory = markdown_temp_dir("replace-json");
        let path = directory.join("map.json");
        io::json::save(&path, &MindMap::new("Original JSON", "Root")).unwrap();
        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let original = std::fs::read(&path).unwrap();
        let mut preview = ai_document_preview("JSON replacement");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(app.editor.map().title, "JSON replacement");
        assert!(app.editor.is_dirty());
        assert!(app.autosave_suspended);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_dirty_markdown_saves_native_before_replacing() {
        let directory = markdown_temp_dir("replace-dirty-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Dirty Markdown").map(|_| ())
        });
        let native = directory.join("saved.mappa");
        app.save_as_override = Some(native.clone());
        let original_markdown = std::fs::read(&path).unwrap();
        let mut preview = ai_document_preview("Replacement after Markdown save");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.path.as_deref(), Some(native.as_path()));
        assert_eq!(io::json::load(&native).unwrap().root.text, "Dirty Markdown");
        assert_eq!(std::fs::read(&path).unwrap(), original_markdown);
        assert_eq!(app.editor.map().title, "Replacement after Markdown save");
        assert!(app.autosave_suspended);
        assert!(app.error.is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_markdown_cancellation_keeps_the_source() {
        let directory = markdown_temp_dir("replace-cancel-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Unsaved Markdown").map(|_| ())
        });
        let original_markdown = std::fs::read(&path).unwrap();
        let before = app.editor.map().clone();
        let mut preview = ai_document_preview("Must not replace");
        preview.expected = before.clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);
        app.save_as_cancel = true;

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.editor.map(), &before);
        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert_eq!(std::fs::read(&path).unwrap(), original_markdown);
        assert!(app.editor.is_dirty());
        assert!(app.error.is_some());
        assert!(app.ai.pending().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_markdown_save_error_keeps_the_source() {
        let directory = markdown_temp_dir("replace-error-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Must stay local").map(|_| ())
        });
        let blocked = directory.join("blocked.mappa");
        std::fs::create_dir(&blocked).unwrap();
        app.save_as_override = Some(blocked);
        let original_markdown = std::fs::read(&path).unwrap();
        let before = app.editor.map().clone();
        let mut preview = ai_document_preview("Must not replace after error");
        preview.expected = before.clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.editor.map(), &before);
        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert_eq!(std::fs::read(&path).unwrap(), original_markdown);
        assert!(app.editor.is_dirty());
        assert!(app.error.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_markdown_preserves_a_pending_inline_edit() {
        let directory = markdown_temp_dir("replace-pending-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        begin_pending_edit(&mut app, "Pending Markdown edit");
        let before = app.editor.map().clone();
        let mut preview = ai_document_preview("Must not replace pending");
        preview.expected = before.clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.map().root.text, "Pending Markdown edit");
        assert_ne!(app.map().title, "Must not replace pending");
        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert!(app.editor.is_dirty());
        assert!(app.editing.is_none());
        assert!(app.error.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn replace_document_clean_markdown_rejects_a_source_change() {
        let directory = markdown_temp_dir("replace-changed-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let mut preview = ai_document_preview("Stale Markdown replacement");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::ReplaceDocument);
        let before = app.editor.map().clone();
        std::fs::write(&path, "- Root\n  - External change\n").unwrap();

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::ReplaceDocument,
        });

        assert_eq!(app.editor.map(), &before);
        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert!(app.error.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn new_document_from_clean_markdown_keeps_the_source_untouched() {
        let directory = markdown_temp_dir("new-clean-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let original = std::fs::read(&path).unwrap();
        let mut preview = ai_document_preview("Generated from Markdown");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::NewDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::NewDocument,
        });

        assert!(app.path.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(app.editor.map().title, "Generated from Markdown");
        assert!(app.editor.is_dirty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn new_document_from_dirty_markdown_saves_native_first() {
        let directory = markdown_temp_dir("new-dirty-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Dirty source Markdown").map(|_| ())
        });
        let native = directory.join("saved-source.mappa");
        app.save_as_override = Some(native.clone());
        let original_markdown = std::fs::read(&path).unwrap();
        let mut preview = ai_document_preview("Generated after Markdown save");
        preview.expected = app.map().clone();
        app.ai
            .set_pending_for_mode(preview.clone(), AiMode::NewDocument);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::NewDocument,
        });

        assert!(app.path.is_none());
        assert_eq!(std::fs::read(&path).unwrap(), original_markdown);
        assert_eq!(
            io::json::load(&native).unwrap().root.text,
            "Dirty source Markdown"
        );
        assert_eq!(app.editor.map().title, "Generated after Markdown save");
        assert!(app.editor.is_dirty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn document_preview_is_rejected_after_the_source_changes() {
        for mode in [AiMode::NewDocument, AiMode::ReplaceDocument] {
            let (mut app, directory, _) = saved_document_app("stale-document");
            let mut preview = ai_document_preview("Stale result");
            preview.expected = app.map().clone();
            app.ai.set_pending_for_mode(preview.clone(), mode);
            let root = app.map().root.id.clone();
            app.apply("edit", |map| map.set_text(&root, "Changed").map(|_| ()));
            let before = app.editor.map().clone();

            app.handle_ai_action(AiPanelAction::Confirm { preview, mode });

            assert_eq!(app.editor.map(), &before);
            assert!(app.error.is_some());
            assert!(app.ai.pending().is_none());
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn replacing_the_document_invalidates_an_in_flight_ai_request() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let document_a = app.map().clone();
        app.ai.mark_request_in_flight(&document_a);

        app.apply_loaded_map(MindMap::new("Documento B", "Root B"));

        assert!(!app.ai.is_busy());
        assert!(app.ai.pending().is_none());
        assert_eq!(app.editor.map().title, "Documento B");
    }

    #[test]
    fn ai_confirm_twice_does_not_duplicate_changes() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        let preview = ai_add_preview(app.map(), &root, "From AI");
        app.ai.set_pending(preview.clone());

        app.handle_ai_action(AiPanelAction::Confirm {
            preview: preview.clone(),
            mode: AiMode::Edit,
        });
        // A repeated confirm is a stale preview and must be refused.
        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::Edit,
        });

        assert_eq!(app.editor.map().node_count(), 2);
        assert_eq!(app.editor.undo_depth(), 1);
    }

    #[test]
    fn stale_ai_preview_is_rejected_and_manual_changes_survive() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        let preview = ai_add_preview(app.map(), &root, "From AI");
        app.ai.set_pending(preview.clone());

        app.apply("manual", |map| map.set_text(&root, "Manual").map(|_| ()));
        let before = app.editor.map().clone();
        let depth = app.editor.undo_depth();

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::Edit,
        });

        assert_eq!(app.editor.map(), &before);
        assert_eq!(app.editor.map().root.text, "Manual");
        assert_eq!(app.editor.undo_depth(), depth);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("changed after the preview"))
        );

        // A new preview taken from the current document can be confirmed.
        let fresh = ai_add_preview(app.editor.map(), &root, "From AI");
        app.ai.set_pending(fresh.clone());
        app.handle_ai_action(AiPanelAction::Confirm {
            preview: fresh,
            mode: AiMode::Edit,
        });
        assert!(
            app.editor
                .map()
                .root
                .children
                .iter()
                .any(|node| node.text == "From AI")
        );
    }

    #[test]
    fn ai_preview_remains_valid_after_an_exact_undo() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        let preview = ai_add_preview(app.map(), &root, "From AI");
        app.ai.set_pending(preview.clone());

        app.apply("manual", |map| map.set_text(&root, "Manual").map(|_| ()));
        assert!(app.editor.undo());
        assert_eq!(app.editor.map(), &preview.expected);

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::Edit,
        });
        assert_eq!(app.editor.map().node_count(), 2);
    }

    #[test]
    fn ai_preview_is_rejected_after_redo() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        let preview = ai_add_preview(app.map(), &root, "From AI");

        app.apply("manual", |map| map.set_text(&root, "Manual").map(|_| ()));
        assert!(app.editor.undo());
        assert!(app.editor.redo());
        let before = app.editor.map().clone();

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::Edit,
        });
        assert_eq!(app.editor.map(), &before);
        assert_eq!(app.editor.map().root.text, "Manual");
    }

    #[test]
    fn ai_preview_is_cleared_on_reload_and_document_replacement() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        app.ai
            .set_pending(ai_add_preview(app.map(), &root, "From AI"));

        let replacement = MindMap::new("Other", "Other root");
        app.apply_loaded_map(replacement.clone());
        assert!(app.ai.pending().is_none());
        assert_eq!(app.editor.map(), &replacement);

        let other_root = app.editor.map().root.id.clone();
        app.ai
            .set_pending(ai_add_preview(app.editor.map(), &other_root, "Again"));
        app.replace_document(MindMap::new("New", "New root"));
        assert!(app.ai.pending().is_none());
    }

    #[test]
    fn ai_confirm_revalidates_the_plan_without_partial_changes() {
        use mappamente_ai::{MapAction, Plan, PlanPreview};

        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let before = app.editor.map().clone();
        let plan = Plan {
            reply: "Fatto".to_owned(),
            actions: vec![MapAction::AddNode {
                parent_id: "n_missing".to_owned(),
                text: "Orphan".to_owned(),
                index: None,
                temp_id: None,
                note: None,
                color: None,
                collapsed: None,
            }],
        };
        let preview = PlanPreview {
            reply: plan.reply.clone(),
            plan,
            changes: Vec::new(),
            expected: before.clone(),
            result: before.clone(),
        };
        app.ai.set_pending(preview.clone());

        app.handle_ai_action(AiPanelAction::Confirm {
            preview,
            mode: AiMode::Edit,
        });

        assert_eq!(app.editor.map(), &before);
        assert_eq!(app.editor.undo_depth(), 0);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("invalid changes"))
        );
    }

    #[test]
    fn startup_selects_launcher_or_editor_and_reports_bad_paths() {
        let app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        assert_eq!(app.screen, Screen::Launcher);
        assert!(app.path.is_none());
        assert!(app.error.is_none());
        assert!(!app.launcher_can_return);

        // A missing file falls back to the launcher, where the error is shown
        // prominently; it never opens a blank map or silently ignores the path.
        let missing = std::env::temp_dir().join(format!(
            "mappamente-missing-{}-{}.mappa",
            std::process::id(),
            fastrand::u64(..)
        ));
        let app = MappamenteApp::new(
            Some(missing.clone()),
            Some("dark".to_owned()),
            test_config(),
        );
        assert_eq!(app.screen, Screen::Launcher);
        assert!(app.path.is_none());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("Could not open"))
        );
    }

    #[test]
    fn restoring_recovery_keeps_the_on_disk_revision_as_base() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recovery-base-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        let saved = MindMap::new("Saved", "On disk");
        io::json::save(&path, &saved).unwrap();
        let saved_revision = io::json::modified_at(&path).unwrap();

        let mut recovered = MindMap::new("Recovered", "From snapshot");
        recovered
            .add_child(&recovered.root.id.clone(), "Unsaved")
            .unwrap();
        // The recovery envelope must be newer than the saved revision even
        // when both documents are created within the same millisecond.
        recovered.touch();
        io::recovery::write_recovery(&path, &recovered).unwrap();

        let app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let candidate = app
            .pending_recovery
            .clone()
            .expect("the recovery candidate should be pending");
        let mut app = app;
        app.restore_recovery(candidate);

        assert_eq!(app.base_revision, Some(saved_revision));
        assert_eq!(app.last_seen_revision, Some(saved_revision));
        assert_eq!(app.editor.map().title, "Recovered");
        assert!(app.editor.is_dirty());
        assert!(app.autosave_suspended);
        app.check_external_changes();
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("Recovered")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn recovery_restored_after_an_external_change_keeps_the_old_base() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recovery-race-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        let saved = MindMap::new("Saved", "On disk");
        io::json::save(&path, &saved).unwrap();
        let saved_revision = io::json::modified_at(&path).unwrap();

        let mut recovered = MindMap::new("Recovered", "From snapshot");
        // The saved map and this snapshot can be created in the same
        // filesystem-clock tick on fast CI runners. Make the recovery revision
        // strictly newer without relying on a sleep.
        recovered.touch();
        io::recovery::write_recovery(&path, &recovered).unwrap();

        let app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let candidate = app
            .pending_recovery
            .clone()
            .expect("the recovery candidate should be pending");
        // The file changes while the recovery prompt is open.
        let mut newer = MindMap::new("Newer", "External");
        newer.modified_at = saved_revision + 1_000;
        io::json::save(&path, &newer).unwrap();
        let newer_revision = io::json::modified_at(&path).unwrap();
        assert!(newer_revision > saved_revision);

        let mut app = app;
        app.restore_recovery(candidate);

        assert_eq!(app.base_revision, Some(saved_revision));
        assert_eq!(app.last_seen_revision, Some(newer_revision));
        assert!(app.autosave_suspended);
        assert_eq!(app.editor.map().title, "Recovered");
        assert!(app.editor.is_dirty());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn markdown_recovery_restore_uses_the_snapshot_source_revision() {
        let directory = markdown_temp_dir("recovery-md-base");
        let path = directory.join("map.md");
        std::fs::write(&path, "- Root\n  - Saved\n").unwrap();
        let source_revision = io::content_revision(&path).unwrap();
        let mut recovered = MindMap::new("Recovered", "Root");
        recovered
            .add_child(&recovered.root.id.clone(), "Unsaved")
            .unwrap();
        io::recovery::write_recovery_with_source_revision(&path, &recovered, Some(source_revision))
            .unwrap();

        let app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let candidate = app
            .pending_recovery
            .clone()
            .expect("the Markdown recovery should be pending");
        assert_eq!(candidate.source_revision, Some(source_revision));
        let mut app = app;
        app.restore_recovery(candidate);

        assert_eq!(app.base_revision, Some(source_revision));
        assert_eq!(app.last_seen_revision, Some(source_revision));
        assert_eq!(app.editor.map().title, "Recovered");
        assert!(app.editor.is_dirty());
        assert!(app.autosave_suspended);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_recovery_restored_after_a_source_change_keeps_the_old_base() {
        let directory = markdown_temp_dir("recovery-md-race");
        let path = directory.join("map.md");
        std::fs::write(&path, "- Root\n  - Saved\n").unwrap();
        let old_revision = io::content_revision(&path).unwrap();
        let recovered = MindMap::new("Recovered", "Root");
        io::recovery::write_recovery_with_source_revision(&path, &recovered, Some(old_revision))
            .unwrap();

        let app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let candidate = app
            .pending_recovery
            .clone()
            .expect("the Markdown recovery should be pending");
        // The source changes while the recovery prompt is open.
        std::fs::write(&path, "- Root\n  - External change\n").unwrap();
        let new_revision = io::content_revision(&path).unwrap();
        assert_ne!(old_revision, new_revision);

        let mut app = app;
        app.restore_recovery(candidate);

        assert_eq!(app.base_revision, Some(old_revision));
        assert_eq!(app.last_seen_revision, Some(new_revision));
        assert_eq!(app.editor.map().title, "Recovered");
        assert!(app.editor.is_dirty());
        assert!(app.autosave_suspended);

        app.conflict_choice = Some(rfd::MessageDialogResult::No);
        app.last_revision_poll_ms = now_ms().saturating_sub(REVISION_POLL_INTERVAL_MS + 1_000);
        app.check_external_changes();
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("Your local changes are kept")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_recovery_snapshot_uses_the_current_source_revision() {
        let directory = markdown_temp_dir("recovery-md-write");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Dirty Markdown").map(|_| ())
        });
        let base = app.base_revision.expect("Markdown base revision");
        app.last_recovery_time_ms = now_ms().saturating_sub(RECOVERY_INTERVAL_MS + 1_000);
        app.write_recovery_snapshot();

        let candidate = io::recovery::read_recovery(&path)
            .unwrap()
            .expect("the Markdown recovery should be readable");
        assert_eq!(candidate.source_revision, Some(base));

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_recovery_snapshot_is_ignored_after_an_undetected_source_change() {
        let directory = markdown_temp_dir("recovery-md-stale-write");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Local Markdown").map(|_| ())
        });
        // The source changes before the snapshot is written. The snapshot must
        // keep the base of the in-memory document, not the new source hash.
        std::fs::write(&path, "- Root\n  - External before snapshot\n").unwrap();
        app.last_recovery_time_ms = now_ms().saturating_sub(RECOVERY_INTERVAL_MS + 1_000);
        app.write_recovery_snapshot();

        assert!(io::recovery::read_recovery(&path).unwrap().is_none());

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn missing_file_with_recovery_stays_on_the_editor_screen() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recovery-screen-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("missing.mappa");
        let map = MindMap::new("Recover", "Root");
        mappamente_core::io::recovery::write_recovery(&path, &map).unwrap();
        assert!(!path.exists());

        let app = MappamenteApp::new(Some(path), Some("dark".to_owned()), test_config());
        assert_eq!(app.screen, Screen::Editor);
        assert!(app.pending_recovery.is_some());
        assert!(app.error.is_some());

        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn showing_launcher_preserves_the_editor_and_its_unsaved_state() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.new_map();
        assert_eq!(app.screen, Screen::Editor);
        assert!(app.editor.is_dirty());
        let before = app.map().clone();

        app.show_launcher();
        assert_eq!(app.screen, Screen::Launcher);
        assert!(app.launcher_can_return);
        assert!(app.editor.is_dirty());
        assert_eq!(app.map().clone(), before);

        // Esc only switches the screen back; no document state is rebuilt.
        app.screen = Screen::Editor;
        assert_eq!(app.map().clone(), before);
        assert!(app.editor.is_dirty());
    }

    #[test]
    fn recovery_is_offered_when_only_text_was_typed() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recovery-typed-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        let saved = MindMap::new("Map", "Original");
        mappamente_core::io::json::save(&path, &saved).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        app.editing = Some(EditingState {
            id: root.clone(),
            buffer: "Typed but not committed".to_owned(),
            is_new: false,
            focus: false,
        });
        app.last_recovery_time_ms = now_ms().saturating_sub(RECOVERY_INTERVAL_MS + 1_000);
        app.write_recovery_snapshot();

        let candidate = mappamente_core::io::recovery::read_recovery(&path)
            .unwrap()
            .expect("a typed-but-uncommitted edit must produce a recovery candidate");
        assert_eq!(candidate.map.root.text, "Typed but not committed");
        assert_eq!(app.map().root.text, "Original");
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn recovery_is_offered_when_text_was_committed() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recovery-committed-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        mappamente_core::io::json::save(&path, &MindMap::new("Map", "Original")).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        app.apply("commit", |map| map.set_text(&root, "Committed").map(|_| ()));
        app.last_recovery_time_ms = now_ms().saturating_sub(RECOVERY_INTERVAL_MS + 1_000);
        app.write_recovery_snapshot();

        let candidate = mappamente_core::io::recovery::read_recovery(&path)
            .unwrap()
            .expect("a committed edit must still produce a recovery candidate");
        assert_eq!(candidate.map.root.text, "Committed");
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn recovery_snapshot_is_not_written_without_changes() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recovery-clean-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        mappamente_core::io::json::save(&path, &MindMap::new("Map", "Original")).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        app.last_recovery_time_ms = now_ms().saturating_sub(RECOVERY_INTERVAL_MS + 1_000);
        app.write_recovery_snapshot();

        assert!(
            mappamente_core::io::recovery::read_recovery(&path)
                .unwrap()
                .is_none()
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn recovery_snapshot_includes_uncommitted_text() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-recovery-text-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        mappamente_core::io::json::save(&path, &MindMap::new("Map", "Original")).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        app.apply("commit", |map| {
            map.set_text(&root, "Committed")?;
            Ok(())
        });
        app.editing = Some(EditingState {
            id: root.clone(),
            buffer: "Typed but not committed".to_owned(),
            is_new: false,
            focus: false,
        });
        app.last_recovery_time_ms = now_ms().saturating_sub(RECOVERY_INTERVAL_MS + 1_000);
        app.write_recovery_snapshot();

        let candidate = mappamente_core::io::recovery::read_recovery(&path)
            .unwrap()
            .expect("recovery snapshot should exist");
        assert_eq!(candidate.map.root.text, "Typed but not committed");
        // The live editor still holds the committed version, and disk is older.
        assert_eq!(app.map().root.text, "Committed");
        assert_eq!(
            mappamente_core::io::json::load(&path).unwrap().root.text,
            "Original"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn untitled_autosave_writes_a_draft_in_the_config_directory() {
        let directory = document_temp_dir("draft-autosave");
        let config = ConfigDir::new(directory.clone());
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), Some(config));
        app.new_map();
        let root = app.map().root.id.clone();
        app.apply("edit draft", |map| {
            map.set_text(&root, "Draft text").map(|_| ())
        });
        assert!(app.path.is_none());
        assert!(app.editor.is_dirty());
        assert!(app.draft_dirty);

        app.last_edit_time_ms = now_ms().saturating_sub(AUTOSAVE_DELAY_MS + 1_000);
        app.last_autosave_time_ms = now_ms().saturating_sub(AUTOSAVE_INTERVAL_MS + 1_000);
        app.autosave();

        let draft = io::draft::read_draft(&directory)
            .unwrap()
            .expect("untitled autosave should write a draft");
        assert_eq!(draft.root.text, "Draft text");
        assert!(app.path.is_none());
        assert!(
            app.editor.is_dirty(),
            "writing a draft must not mark the document saved"
        );
        assert!(!app.draft_dirty);

        // Nothing changed since the last snapshot: no write is attempted.
        app.last_edit_time_ms = now_ms().saturating_sub(AUTOSAVE_DELAY_MS + 1_000);
        app.last_autosave_time_ms = now_ms().saturating_sub(AUTOSAVE_INTERVAL_MS + 1_000);
        let autosave_at = app.last_autosave_time_ms;
        app.autosave();
        assert_eq!(app.last_autosave_time_ms, autosave_at);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn untitled_draft_includes_uncommitted_inline_text() {
        let directory = document_temp_dir("draft-typing");
        let config = ConfigDir::new(directory.clone());
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), Some(config));
        app.new_map();
        let root = app.map().root.id.clone();
        app.start_editing(root.clone(), false);
        app.editing.as_mut().unwrap().buffer = "Typed but not committed".to_owned();
        app.draft_dirty = true;
        app.last_edit_time_ms = now_ms().saturating_sub(AUTOSAVE_DELAY_MS + 1_000);
        app.last_autosave_time_ms = now_ms().saturating_sub(AUTOSAVE_INTERVAL_MS + 1_000);
        app.autosave();

        let draft = io::draft::read_draft(&directory)
            .unwrap()
            .expect("draft should exist");
        assert_eq!(draft.root.text, "Typed but not committed");
        assert_eq!(app.map().root.text, "Central idea");
        assert_eq!(
            app.editing.as_ref().unwrap().buffer,
            "Typed but not committed"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn startup_offers_an_untitled_draft_and_restores_it_on_confirm() {
        let directory = document_temp_dir("draft-restore");
        let config = ConfigDir::new(directory.clone());
        let mut draft = MindMap::new("My unsaved map", "Central idea");
        let root = draft.root.id.clone();
        draft.add_child(&root, "Keep me").unwrap();
        draft.touch();
        io::draft::write_draft(&directory, &draft).unwrap();

        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), Some(config));
        assert_eq!(app.screen, Screen::Editor);
        assert!(app.pending_draft.is_some());
        assert!(app.path.is_none());
        assert!(!app.editor.is_dirty());

        app.draft_choice = Some(rfd::MessageDialogResult::Yes);
        app.handle_draft_recovery();

        assert_eq!(app.screen, Screen::Editor);
        assert_eq!(app.editor.map(), &draft);
        assert!(app.path.is_none());
        assert!(app.editor.is_dirty());
        assert!(!app.autosave_suspended);
        assert!(app.pending_draft.is_none());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("draft restored")),
            "unexpected error: {:?}",
            app.error
        );
        // The draft stays on disk until the user saves or discards it.
        assert_eq!(io::draft::read_draft(&directory).unwrap(), Some(draft));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn declining_an_untitled_draft_discards_it_and_returns_to_launcher() {
        let directory = document_temp_dir("draft-discard");
        let config = ConfigDir::new(directory.clone());
        io::draft::write_draft(&directory, &MindMap::new("Old draft", "Root")).unwrap();

        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), Some(config));
        assert_eq!(app.screen, Screen::Editor);
        assert!(app.pending_draft.is_some());

        app.draft_choice = Some(rfd::MessageDialogResult::No);
        app.handle_draft_recovery();

        assert_eq!(app.screen, Screen::Launcher);
        assert!(app.pending_draft.is_none());
        assert!(io::draft::read_draft(&directory).unwrap().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn saving_an_untitled_draft_to_a_file_removes_the_draft() {
        let directory = document_temp_dir("draft-save");
        let config_dir = directory.join("config");
        let config = ConfigDir::new(config_dir.clone());
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), Some(config));
        app.new_map();
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Saved finally").map(|_| ())
        });
        app.last_edit_time_ms = now_ms().saturating_sub(AUTOSAVE_DELAY_MS + 1_000);
        app.last_autosave_time_ms = now_ms().saturating_sub(AUTOSAVE_INTERVAL_MS + 1_000);
        app.autosave();
        assert!(io::draft::read_draft(&config_dir).unwrap().is_some());

        let path = directory.join("saved.mappa");
        app.save_as_override = Some(path.clone());
        assert!(app.save_as(), "save as should succeed");

        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert!(!app.editor.is_dirty());
        assert!(
            io::draft::read_draft(&config_dir).unwrap().is_none(),
            "a saved document must not leave a draft behind"
        );
        assert_eq!(io::json::load(&path).unwrap().root.text, "Saved finally");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn discarding_an_untitled_document_removes_its_draft() {
        let directory = document_temp_dir("draft-new");
        let config_dir = directory.join("config");
        let config = ConfigDir::new(config_dir.clone());
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), Some(config));
        app.new_map();
        let root = app.map().root.id.clone();
        app.apply("edit", |map| map.set_text(&root, "Throwaway").map(|_| ()));
        app.last_edit_time_ms = now_ms().saturating_sub(AUTOSAVE_DELAY_MS + 1_000);
        app.last_autosave_time_ms = now_ms().saturating_sub(AUTOSAVE_INTERVAL_MS + 1_000);
        app.autosave();
        assert!(io::draft::read_draft(&config_dir).unwrap().is_some());

        app.discard_choice = Some(true);
        app.new_map();

        assert!(app.path.is_none());
        assert_eq!(app.map().title, "Untitled map");
        assert!(io::draft::read_draft(&config_dir).unwrap().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn untitled_draft_with_an_initial_file_restores_without_touching_the_file() {
        let directory = document_temp_dir("draft-file");
        let config_dir = directory.join("config");
        let config = ConfigDir::new(config_dir.clone());
        let path = directory.join("map.mappa");
        let file_map = MindMap::new("On disk", "Original root");
        io::json::save(&path, &file_map).unwrap();
        let mut draft = MindMap::new("Unsaved", "Draft root");
        draft.touch();
        io::draft::write_draft(&config_dir, &draft).unwrap();

        let mut app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), Some(config));
        assert_eq!(app.screen, Screen::Editor);
        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert!(app.pending_draft.is_some());

        app.draft_choice = Some(rfd::MessageDialogResult::Yes);
        app.handle_draft_recovery();

        assert!(app.path.is_none());
        assert_eq!(app.editor.map().title, "Unsaved");
        assert!(app.editor.is_dirty());
        assert_eq!(io::json::load(&path).unwrap(), file_map);
        assert_eq!(io::draft::read_draft(&config_dir).unwrap(), Some(draft));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn declining_a_draft_keeps_an_explicitly_opened_file() {
        let directory = document_temp_dir("draft-file-no");
        let config_dir = directory.join("config");
        let config = ConfigDir::new(config_dir.clone());
        let path = directory.join("map.mappa");
        let file_map = MindMap::new("On disk", "Original root");
        io::json::save(&path, &file_map).unwrap();
        io::draft::write_draft(&config_dir, &MindMap::new("Unsaved", "Draft root")).unwrap();

        let mut app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), Some(config));
        app.draft_choice = Some(rfd::MessageDialogResult::No);
        app.handle_draft_recovery();

        assert_eq!(app.screen, Screen::Editor);
        assert_eq!(app.path.as_deref(), Some(path.as_path()));
        assert_eq!(app.map().title, "On disk");
        assert!(!app.editor.is_dirty());
        assert!(io::draft::read_draft(&config_dir).unwrap().is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn export_temp_dir(label: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-async-export-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn export_spawn_returns_before_the_job_finishes() {
        let (gate_tx, gate_rx) = mpsc::channel();
        let receiver = spawn_export(
            "PDF",
            1,
            egui::Context::default(),
            "export interrupted",
            move || {
                let _ = gate_rx.recv();
                Ok(None)
            },
        );

        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
        gate_tx.send(()).unwrap();
        let outcome = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(outcome.label, "PDF");
        assert!(outcome.result.is_ok());
    }

    #[test]
    fn export_spawn_preserves_a_pdf_detail() {
        let receiver = spawn_export("PDF", 6, egui::Context::default(), "panic", || {
            Ok(Some("PDF esportato: 24 pagine (4×6)".to_owned()))
        });

        let outcome = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            outcome.result.unwrap().as_deref(),
            Some("PDF esportato: 24 pagine (4×6)")
        );
    }

    #[test]
    fn export_spawn_converts_a_worker_panic_to_an_error() {
        let receiver = spawn_export(
            "PDF",
            7,
            egui::Context::default(),
            "export interrupted",
            || {
                panic!("forced export panic");
            },
        );

        let outcome = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(outcome.result.unwrap_err().contains("interrupted"));
    }

    #[test]
    fn export_spawn_reports_failure_without_panicking() {
        let receiver = spawn_export("JPEG", 2, egui::Context::default(), "panic", || {
            Err("disk full".to_owned())
        });

        let outcome = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(outcome.result.unwrap_err(), "disk full");
    }

    #[test]
    fn consecutive_export_requests_each_report_once() {
        let first = spawn_export("SVG", 3, egui::Context::default(), "panic", || Ok(None));
        let second = spawn_export("PDF", 3, egui::Context::default(), "panic", || Ok(None));

        for receiver in [first, second] {
            let outcome = receiver
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert!(outcome.result.is_ok());
            // The worker may not have dropped its sender yet: both Empty and
            // Disconnected mean no second outcome was delivered.
            assert!(matches!(
                receiver.try_recv(),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected)
            ));
        }
    }

    #[test]
    fn export_worker_uses_the_snapshot_not_the_live_document() {
        let directory = export_temp_dir("snapshot");
        let path = directory.join("map.svg");
        let map = MindMap::new("Snapshot", "Original");
        let snapshot = map.clone();
        let worker_path = path.clone();
        let receiver = spawn_export("SVG", 4, egui::Context::default(), "panic", move || {
            export::export_svg(&snapshot, &worker_path)
                .map(|()| None)
                .map_err(|error| format!("{error:#}"))
        });

        let mut live = map;
        live.edit(|draft| draft.set_text(&draft.root.id.clone(), "Later").map(|_| ()))
            .unwrap();
        let outcome = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(outcome.result.is_ok());
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("Original"));
        assert!(!written.contains("Later"));
        assert_eq!(live.root.text, "Later");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pdf_export_notice_reports_pages_scale_and_estimated_text() {
        let info = export::PdfExportInfo {
            pages: 24,
            columns: 4,
            rows: 6,
            page_width_pt: 1_190.55,
            page_height_pt: 841.89,
            effective_scale: 0.11,
            text_size_pt: 1.62,
        };

        let notice = MappamenteApp::pdf_export_notice(Lang::En, &info);

        assert!(notice.contains("24 pages (4×6)"), "{notice}");
        assert!(notice.contains("scale 11%"), "{notice}");
        assert!(notice.contains("text ~1.6 pt"), "{notice}");
        assert!(notice.contains("preview"), "{notice}");

        let italian = MappamenteApp::pdf_export_notice(Lang::It, &info);
        assert!(italian.contains("24 pagine (4×6)"), "{italian}");
        assert!(italian.contains("scala 11%"), "{italian}");
        assert!(italian.contains("anteprima"), "{italian}");
    }

    #[test]
    fn pdf_export_notice_distinguishes_a_readable_single_page() {
        let info = export::PdfExportInfo {
            pages: 1,
            columns: 1,
            rows: 1,
            page_width_pt: 136.0,
            page_height_pt: 86.0,
            effective_scale: 1.0,
            text_size_pt: 15.0,
        };

        let notice = MappamenteApp::pdf_export_notice(Lang::En, &info);

        assert!(notice.contains("1 page"), "{notice}");
        assert!(notice.contains("scale 100%"), "{notice}");
        assert!(notice.contains("text ~15.0 pt"), "{notice}");
        assert!(notice.contains("readable"), "{notice}");
    }

    #[test]
    fn poll_export_applies_a_successful_outcome_on_the_ui_thread() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let (sender, receiver) = mpsc::channel();
        app.export_receiver = Some(receiver);
        app.export_state = ExportState::Running {
            format: ExportFormat::Pdf,
        };
        sender
            .send(ExportOutcome {
                epoch: app.export_epoch,
                label: "PDF",
                result: Ok(None),
            })
            .unwrap();

        app.poll_export(&egui::Context::default());

        assert!(matches!(app.export_state, ExportState::Idle));
        assert!(app.export_receiver.is_none());
        assert!(app.error.is_none());
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|notice| notice.contains("PDF"))
        );
    }

    #[test]
    fn poll_export_uses_the_worker_detail_for_the_status_message() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let (sender, receiver) = mpsc::channel();
        app.export_receiver = Some(receiver);
        app.export_state = ExportState::Running {
            format: ExportFormat::Pdf,
        };
        let detail = "PDF esportato: 24 pagine (4×6)".to_owned();
        sender
            .send(ExportOutcome {
                epoch: app.export_epoch,
                label: "PDF",
                result: Ok(Some(detail.clone())),
            })
            .unwrap();

        app.poll_export(&egui::Context::default());

        assert_eq!(app.notice.as_deref(), Some(detail.as_str()));
    }

    #[test]
    fn poll_export_propagates_failure_to_the_status_message() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let (sender, receiver) = mpsc::channel();
        app.export_receiver = Some(receiver);
        app.export_state = ExportState::Running {
            format: ExportFormat::Jpeg,
        };
        sender
            .send(ExportOutcome {
                epoch: app.export_epoch,
                label: "JPEG",
                result: Err("disk full".to_owned()),
            })
            .unwrap();

        app.poll_export(&egui::Context::default());

        assert!(matches!(app.export_state, ExportState::Idle));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("disk full"))
        );
        assert!(app.notice.is_none());
    }

    #[test]
    fn poll_export_ignores_an_outcome_from_a_replaced_document() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let (sender, receiver) = mpsc::channel();
        app.export_state = ExportState::Running {
            format: ExportFormat::Pdf,
        };
        let stale_epoch = app.export_epoch;
        app.reset_export_state();
        // Install the receiver only after the reset so the epoch guard itself
        // is exercised even though a real replacement also drops the channel.
        app.export_receiver = Some(receiver);
        sender
            .send(ExportOutcome {
                epoch: stale_epoch,
                label: "PDF",
                result: Ok(None),
            })
            .unwrap();

        app.poll_export(&egui::Context::default());

        assert!(matches!(app.export_state, ExportState::Idle));
        assert!(app.error.is_none());
        assert!(app.notice.is_none());
    }

    #[test]
    fn poll_export_does_not_apply_the_same_outcome_twice() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let (sender, receiver) = mpsc::channel();
        app.export_receiver = Some(receiver);
        app.export_state = ExportState::Running {
            format: ExportFormat::Svg,
        };
        sender
            .send(ExportOutcome {
                epoch: app.export_epoch,
                label: "SVG",
                result: Ok(None),
            })
            .unwrap();

        app.poll_export(&egui::Context::default());
        let first = app.notice.clone();
        app.poll_export(&egui::Context::default());

        assert_eq!(app.notice, first);
    }

    #[test]
    fn replacing_the_document_invalidates_the_export_epoch() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        let before = app.export_epoch;

        app.apply_loaded_map(MindMap::new("Other", "Other root"));

        assert_ne!(app.export_epoch, before);
        assert!(matches!(app.export_state, ExportState::Idle));
    }

    #[test]
    fn export_request_is_ignored_while_another_one_is_running() {
        let mut app = MappamenteApp::new(None, Some("dark".to_owned()), test_config());
        app.export_state = ExportState::Running {
            format: ExportFormat::Pdf,
        };
        let before = app.export_epoch;

        // `export_map` returns before opening a dialog while busy.
        app.export_map(ExportFormat::Jpeg, &egui::Context::default());

        assert_eq!(app.export_epoch, before);
        assert_eq!(
            app.export_state,
            ExportState::Running {
                format: ExportFormat::Pdf
            }
        );
    }

    #[test]
    fn ai_delete_keeps_links_valid_and_undo_redo_works() {
        use mappamente_ai::MapAction;
        use mappamente_core::model::Link;

        let mut map = MindMap::new("AI", "Root");
        let root = map.root.id.clone();
        let child = map.add_child(&root, "Child").unwrap();
        map.links.push(Link {
            from: child.clone(),
            to: root,
            label: None,
        });
        let mut editor = Editor::new(map);

        let plan = [MapAction::DeleteNode {
            node_id: child.clone(),
        }];
        editor
            .apply("AI delete", |draft| apply_actions(draft, &plan))
            .unwrap();
        assert!(editor.map().validate().is_ok());
        assert!(editor.map().links.is_empty());

        editor.undo();
        assert!(editor.map().find(&child).is_some());
        assert_eq!(editor.map().links.len(), 1);
        editor.redo();
        assert!(editor.map().find(&child).is_none());
        assert!(editor.map().links.is_empty());

        let before = editor.map().clone();
        let invalid = [MapAction::DeleteNode {
            node_id: "missing-node".to_owned(),
        }];
        assert!(
            editor
                .apply("invalid AI plan", |draft| apply_actions(draft, &invalid))
                .is_err()
        );
        assert_eq!(editor.map(), &before);
        assert!(editor.can_undo());
    }

    #[test]
    fn failed_save_keeps_path_and_recents_then_valid_save_works() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-save-failure-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let a = directory.join("A.mappa");
        let b = directory.join("B.mappa");
        mappamente_core::io::json::save(&a, &MindMap::new("Map", "Original")).unwrap();

        // A directory with a .mappa name makes the atomic rename fail while
        // still passing the extension check, like a read-only destination.
        let blocked = directory.join("blocked.mappa");
        std::fs::create_dir_all(&blocked).unwrap();

        let mut app = MappamenteApp::new(Some(a.clone()), Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Changed")?;
            Ok(())
        });

        app.save_current_path(blocked.clone(), false);
        assert!(app.error.is_some());
        assert_eq!(app.path.as_deref(), Some(a.as_path()));
        assert!(app.editor.is_dirty());
        assert_eq!(app.recent.get(0).unwrap().path, a);
        assert_eq!(
            mappamente_core::io::json::load(&a).unwrap().root.text,
            "Original"
        );

        // A valid save afterwards must work and update the current path.
        app.save_to(b.clone());
        assert_eq!(app.path.as_deref(), Some(b.as_path()));
        assert!(!app.editor.is_dirty());
        assert_eq!(app.recent.get(0).unwrap().path, b);
        assert_eq!(
            mappamente_core::io::json::load(&b).unwrap().root.text,
            "Changed"
        );
        assert_eq!(
            mappamente_core::io::json::load(&a).unwrap().root.text,
            "Original"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn save_as_overwrite_error_keeps_document_state() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-save-overwrite-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let a = directory.join("A.mappa");
        // An existing directory with a .mappa name makes the compare-and-save
        // read fail before any write is attempted.
        let occupied = directory.join("occupied.mappa");
        std::fs::create_dir_all(&occupied).unwrap();
        mappamente_core::io::json::save(&a, &MindMap::new("Map", "Original")).unwrap();

        let mut app = MappamenteApp::new(Some(a.clone()), Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        app.apply("edit", |map| {
            map.set_text(&root, "Changed")?;
            Ok(())
        });

        app.save_to(occupied.clone());
        assert!(app.error.is_some());
        assert_eq!(app.path.as_deref(), Some(a.as_path()));
        assert!(app.editor.is_dirty());
        assert_eq!(app.recent.get(0).unwrap().path, a);
        assert_eq!(
            mappamente_core::io::json::load(&a).unwrap().root.text,
            "Original"
        );

        let valid = directory.join("valid.mappa");
        app.save_to(valid.clone());
        assert_eq!(app.path.as_deref(), Some(valid.as_path()));
        assert!(!app.editor.is_dirty());
        assert_eq!(app.recent.get(0).unwrap().path, valid);
        assert_eq!(
            mappamente_core::io::json::load(&valid).unwrap().root.text,
            "Changed"
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn autosave_skips_a_held_lock_without_changing_state() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-autosave-lock-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        mappamente_core::io::json::save(&path, &MindMap::new("Map", "Original")).unwrap();
        let bytes_before = std::fs::read(&path).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        app.apply("edit", |map| map.set_text(&root, "Changed").map(|_| ()));
        app.last_edit_time_ms = now_ms().saturating_sub(AUTOSAVE_DELAY_MS + 1_000);
        app.last_autosave_time_ms = now_ms().saturating_sub(AUTOSAVE_INTERVAL_MS + 1_000);
        let autosave_at = app.last_autosave_time_ms;

        let holder = mappamente_core::io::lock::FileLock::exclusive(&path).unwrap();
        app.autosave();
        assert!(app.editor.is_dirty());
        assert!(app.error.is_none());
        assert_eq!(app.last_autosave_time_ms, autosave_at);
        assert_eq!(std::fs::read(&path).unwrap(), bytes_before);

        drop(holder);
        app.autosave();
        assert!(!app.editor.is_dirty());
        assert_ne!(std::fs::read(&path).unwrap(), bytes_before);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn revision_poll_with_a_held_lock_does_not_report_a_conflict() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-revision-lock-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        let map = MindMap::new("Map", "Original");
        mappamente_core::io::json::save(&path, &map).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let base = app.base_revision;
        let seen = app.last_seen_revision;
        app.last_revision_poll_ms = now_ms().saturating_sub(REVISION_POLL_INTERVAL_MS + 1_000);

        let holder = mappamente_core::io::lock::FileLock::exclusive(&path).unwrap();
        app.check_external_changes();
        assert!(app.error.is_none());
        assert_eq!(app.base_revision, base);
        assert_eq!(app.last_seen_revision, seen);
        assert_eq!(app.diverged_revision, None);
        drop(holder);
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn automatic_reload_with_a_held_lock_keeps_the_in_memory_document() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-reload-lock-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        let original = MindMap::new("Map", "Original");
        mappamente_core::io::json::save(&path, &original).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let base = app.base_revision;
        // The external save uses an atomic rename; drop the watcher so only the
        // periodic revision poll is under test, not rename notifications.
        app.file_watcher.clear();

        let mut changed = original.clone();
        changed
            .edit(|map| map.set_text(&map.root.id.clone(), "External").map(|_| ()))
            .unwrap();
        changed.modified_at = base.unwrap_or(original.modified_at).saturating_add(1);
        mappamente_core::io::json::save(&path, &changed).unwrap();
        app.last_revision_poll_ms = now_ms().saturating_sub(REVISION_POLL_INTERVAL_MS + 1_000);

        let holder = mappamente_core::io::lock::FileLock::exclusive(&path).unwrap();
        app.check_external_changes();
        assert_eq!(app.map().root.text, "Original");
        assert_eq!(app.base_revision, base);
        assert!(app.error.is_none());
        drop(holder);

        app.last_revision_poll_ms = now_ms().saturating_sub(REVISION_POLL_INTERVAL_MS + 1_000);
        app.check_external_changes();
        assert_eq!(app.map().root.text, "External");
        std::fs::remove_dir_all(&directory).unwrap();
    }

    fn force_revision_poll(app: &mut MappamenteApp) {
        app.last_revision_poll_ms = now_ms().saturating_sub(REVISION_POLL_INTERVAL_MS + 1_000);
        app.file_watcher.clear();
    }

    #[test]
    fn markdown_external_reload_updates_the_document_and_reports_success() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-markdown-reload-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.md");
        std::fs::write(&path, "- Root\n  - Child\n").unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        std::fs::write(&path, "- Root\n  - Updated\n").unwrap();
        force_revision_poll(&mut app);

        app.check_external_changes();

        assert!(
            app.map().outline().contains("Updated"),
            "map was not reloaded: {}",
            app.map().outline()
        );
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("updated externally and reloaded")),
            "missing success message: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_reload_failure_preserves_the_error() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-markdown-reload-fail-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.md");
        std::fs::write(&path, "- Root\n  - Child\n").unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        std::fs::write(&path, "# Only a title\n").unwrap();
        force_revision_poll(&mut app);

        app.check_external_changes();

        let error = app.error.as_deref().unwrap_or_default();
        assert!(
            error.contains("Could not reload"),
            "reload error was lost: {error}"
        );
        assert!(
            !error.contains("updated externally and reloaded"),
            "reload failure was reported as success: {error}"
        );
        assert_eq!(app.map().root.text, "Root");
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn markdown_app(directory: &Path, body: &str) -> (PathBuf, MappamenteApp) {
        let path = directory.join("map.md");
        std::fs::write(&path, body).unwrap();
        let app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        (path, app)
    }

    fn markdown_temp_dir(label: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-md-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn native_app(directory: &Path) -> (PathBuf, MappamenteApp) {
        let path = directory.join("map.mappa");
        io::json::save(&path, &MindMap::new("Native test", "Root")).unwrap();
        let app = MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        (path, app)
    }

    fn begin_pending_edit(app: &mut MappamenteApp, text: &str) {
        let root = app.map().root.id.clone();
        app.start_editing(root, false);
        app.editing.as_mut().unwrap().buffer = text.to_owned();
        assert!(app.pending_edit_text().is_some());
    }

    fn write_external_native_change(app: &MappamenteApp, path: &Path) {
        let mut changed = MindMap::new("Native external", "Root");
        changed
            .edit(|map| map.set_text(&map.root.id.clone(), "External").map(|_| ()))
            .unwrap();
        changed.modified_at = app.map().modified_at + 1;
        io::json::save(path, &changed).unwrap();
    }

    #[test]
    fn markdown_dirty_external_change_keeps_local_content_and_records_conflict() {
        let directory = markdown_temp_dir("dirty-conflict");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.apply("local edit", |map| {
            map.set_text(&root, "Local root").map(|_| ())
        });

        std::fs::write(&path, "- Root\n  - External\n").unwrap();
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::No);
        app.check_external_changes();

        assert_eq!(app.map().root.text, "Local root");
        assert!(!app.map().outline().contains("External"));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("Your local changes are kept")),
            "unexpected error: {:?}",
            app.error
        );
        assert_eq!(app.diverged_revision, app.last_seen_revision);
        assert!(app.diverged_revision.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_atomic_replacement_is_detected_as_a_change() {
        let directory = markdown_temp_dir("atomic");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let replacement = directory.join("replacement.md");
        std::fs::write(&replacement, "- Root\n  - Atomic\n").unwrap();
        std::fs::rename(&replacement, &path).unwrap();

        force_revision_poll(&mut app);
        app.check_external_changes();

        assert!(
            app.map().outline().contains("Atomic"),
            "atomic replacement was not reloaded: {}",
            app.map().outline()
        );
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("updated externally and reloaded")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_unchanged_file_does_not_reload_or_conflict() {
        let directory = markdown_temp_dir("unchanged");
        let (_path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let before = app.map().clone();

        force_revision_poll(&mut app);
        app.check_external_changes();

        assert_eq!(app.map(), &before);
        assert!(app.error.is_none(), "unexpected error: {:?}", app.error);
        assert_eq!(app.base_revision, app.last_seen_revision);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_reload_uses_the_revision_of_the_loaded_bytes() {
        let directory = markdown_temp_dir("reload-revision");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let first = app.base_revision.expect("initial Markdown revision");
        assert_eq!(first, io::content_revision(&path).unwrap());
        assert!(app.markdown_revision_cache.is_none());

        std::fs::write(&path, "- Root\n  - Updated\n").unwrap();
        force_revision_poll(&mut app);
        app.check_external_changes();

        assert!(app.map().outline().contains("Updated"));
        assert_eq!(
            app.base_revision,
            Some(io::content_revision(&path).unwrap())
        );
        assert!(app.markdown_revision_cache.is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_same_size_same_mtime_change_is_detected_by_the_forced_hash() {
        let directory = markdown_temp_dir("forced-hash");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");

        // Populate the metadata cache without changing the file.
        force_revision_poll(&mut app);
        app.check_external_changes();
        assert!(app.markdown_revision_cache.is_some());

        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, "- Root\n  - Other\n").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        drop(file);

        app.last_markdown_hash_ms =
            now_ms().saturating_sub(MARKDOWN_FORCED_HASH_INTERVAL_MS + 1_000);
        force_revision_poll(&mut app);
        app.check_external_changes();

        assert!(app.map().outline().contains("Other"));
        assert_eq!(
            app.base_revision,
            Some(io::content_revision(&path).unwrap())
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_deleted_file_is_reported_without_overwriting() {
        let directory = markdown_temp_dir("deleted");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let before = app.map().clone();
        std::fs::remove_file(&path).unwrap();

        force_revision_poll(&mut app);
        app.check_external_changes();

        assert_eq!(app.map(), &before);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("deleted or renamed")),
            "unexpected error: {:?}",
            app.error
        );
        assert!(app.base_revision.is_none());
        assert!(app.last_seen_revision.is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_unreadable_file_is_not_reported_as_deleted_or_reloaded() {
        let directory = markdown_temp_dir("unreadable");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        force_revision_poll(&mut app);
        app.check_external_changes();

        let error = app.error.as_deref().unwrap_or_default();
        assert!(
            error.contains("Could not check"),
            "missing read error: {error}"
        );
        assert!(
            !error.contains("deleted or renamed"),
            "unreadable file was reported as deleted: {error}"
        );
        assert!(
            !error.contains("reloaded"),
            "unreadable file was reported as reloaded: {error}"
        );
        assert_eq!(app.map().root.text, "Root");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_save_as_native_updates_revision_without_immediate_conflict() {
        let directory = markdown_temp_dir("save-as");
        let (markdown_path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.apply("local edit", |map| {
            map.set_text(&root, "Local root").map(|_| ())
        });
        let native = directory.join("saved.mappa");
        app.save_as_override = Some(native.clone());

        assert!(app.save_as());
        assert_eq!(app.path, Some(native));
        assert!(!app.editor.is_dirty());
        assert_eq!(app.base_revision, Some(app.map().modified_at));

        force_revision_poll(&mut app);
        app.check_external_changes();
        assert!(app.error.is_none(), "unexpected error: {:?}", app.error);

        // The Markdown file is no longer watched after switching to native.
        std::fs::write(&markdown_path, "- Root\n  - External\n").unwrap();
        force_revision_poll(&mut app);
        app.check_external_changes();
        assert!(app.error.is_none(), "unexpected error: {:?}", app.error);
        assert!(!app.map().outline().contains("External"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_pending_inline_edit_is_preserved_on_external_change() {
        let directory = markdown_temp_dir("pending-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        begin_pending_edit(&mut app, "Local pending");

        std::fs::write(&path, "- Root\n  - External\n").unwrap();
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::No);
        app.check_external_changes();

        assert_eq!(app.map().root.text, "Local pending");
        assert!(!app.map().outline().contains("External"));
        assert!(app.editor.is_dirty());
        assert!(app.editing.is_none());
        assert!(app.diverged_revision.is_some());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("Your local changes are kept")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_pending_inline_edit_is_preserved_on_external_change() {
        let directory = markdown_temp_dir("pending-mappa");
        let (path, mut app) = native_app(&directory);
        begin_pending_edit(&mut app, "Local pending");

        write_external_native_change(&app, &path);
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::No);
        app.check_external_changes();

        assert_eq!(app.map().root.text, "Local pending");
        assert!(!app.map().outline().contains("External"));
        assert!(app.editor.is_dirty());
        assert!(app.editing.is_none());
        assert!(app.diverged_revision.is_some());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("Your local changes are kept")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pending_edit_explicit_reload_replaces_document_without_stale_buffer() {
        let directory = markdown_temp_dir("pending-reload");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        begin_pending_edit(&mut app, "Local pending");

        std::fs::write(&path, "- Root\n  - External\n").unwrap();
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::Yes);
        app.check_external_changes();

        assert!(app.map().outline().contains("External"));
        assert!(!app.map().outline().contains("Local pending"));
        assert!(app.editing.is_none());
        assert!(!app.editor.is_dirty());
        assert_eq!(app.base_revision, app.last_seen_revision);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn confirmed_inline_edit_still_produces_a_conflict_on_external_change() {
        let directory = markdown_temp_dir("confirmed-edit");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        begin_pending_edit(&mut app, "Confirmed local");
        app.commit_editing();
        assert!(app.editor.is_dirty());
        assert!(app.editing.is_none());

        std::fs::write(&path, "- Root\n  - External\n").unwrap();
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::No);
        app.check_external_changes();

        assert_eq!(app.map().root.text, "Confirmed local");
        assert!(!app.map().outline().contains("External"));
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("Your local changes are kept")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_clean_external_change_still_reloads() {
        let directory = markdown_temp_dir("clean-native");
        let (path, mut app) = native_app(&directory);
        write_external_native_change(&app, &path);
        force_revision_poll(&mut app);

        app.check_external_changes();

        assert_eq!(app.map().root.text, "External");
        assert!(app.editing.is_none());
        assert!(!app.editor.is_dirty());
        assert_eq!(app.base_revision, app.last_seen_revision);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("updated externally and reloaded")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pending_drag_blocks_automatic_reload() {
        let directory = markdown_temp_dir("pending-drag");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        app.drag = Some(DragState {
            id: app.map().root.id.clone(),
            start_screen: egui::pos2(10.0, 10.0),
            moved: true,
            start_world: mappamente_core::Point::ZERO,
            already_selected: true,
            group: Vec::new(),
        });

        std::fs::write(&path, "- Root\n  - External\n").unwrap();
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::No);
        app.check_external_changes();

        assert_eq!(app.map().root.text, "Root");
        assert!(!app.map().outline().contains("External"));
        assert!(app.drag.is_some());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("Your local changes are kept")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pending_empty_and_whitespace_existing_edits_normalize_to_untitled() {
        let directory = markdown_temp_dir("pending-normalize");
        let (_path, mut app) = markdown_app(&directory, "- Root\n");
        let root = app.map().root.id.clone();
        app.start_editing(root.clone(), false);
        app.editing.as_mut().unwrap().buffer.clear();
        assert_eq!(
            app.pending_edit_text(),
            Some((root.clone(), "Untitled".to_owned()))
        );

        app.editing.as_mut().unwrap().buffer = "   ".to_owned();
        assert_eq!(
            app.pending_edit_text(),
            Some((root.clone(), "Untitled".to_owned()))
        );

        app.editing.as_mut().unwrap().buffer = "Root".to_owned();
        assert_eq!(app.pending_edit_text(), None);

        app.add_node_at(root, usize::MAX);
        assert_eq!(app.pending_edit_text(), None);
        app.editing.as_mut().unwrap().buffer = "   ".to_owned();
        assert_eq!(app.pending_edit_text(), None);
        app.editing.as_mut().unwrap().buffer = "New".to_owned();
        assert!(app.pending_edit_text().is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn markdown_empty_pending_edit_is_preserved_on_external_change() {
        let directory = markdown_temp_dir("pending-empty-md");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.start_editing(root, false);
        app.editing.as_mut().unwrap().buffer.clear();

        std::fs::write(&path, "- Root\n  - External\n").unwrap();
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::No);
        app.check_external_changes();

        assert_eq!(app.map().root.text, "Untitled");
        assert!(!app.map().outline().contains("External"));
        assert!(app.editor.is_dirty());
        assert!(app.editing.is_none());
        assert!(app.diverged_revision.is_some());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|message| message.contains("Your local changes are kept")),
            "unexpected error: {:?}",
            app.error
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_empty_pending_edit_is_preserved_on_external_change() {
        let directory = markdown_temp_dir("pending-empty-mappa");
        let (path, mut app) = native_app(&directory);
        let root = app.map().root.id.clone();
        app.start_editing(root, false);
        app.editing.as_mut().unwrap().buffer.clear();

        write_external_native_change(&app, &path);
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::No);
        app.check_external_changes();

        assert_eq!(app.map().root.text, "Untitled");
        assert!(!app.map().outline().contains("External"));
        assert!(app.editor.is_dirty());
        assert!(app.editing.is_none());
        assert!(app.diverged_revision.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn empty_pending_edit_explicit_reload_clears_the_buffer() {
        let directory = markdown_temp_dir("pending-empty-reload");
        let (path, mut app) = markdown_app(&directory, "- Root\n  - Child\n");
        let root = app.map().root.id.clone();
        app.start_editing(root, false);
        app.editing.as_mut().unwrap().buffer.clear();

        std::fs::write(&path, "- Root\n  - External\n").unwrap();
        force_revision_poll(&mut app);
        app.conflict_choice = Some(rfd::MessageDialogResult::Yes);
        app.check_external_changes();

        assert!(app.map().outline().contains("External"));
        assert!(!app.map().outline().contains("Untitled"));
        assert!(app.editing.is_none());
        assert!(!app.editor.is_dirty());
        assert_eq!(app.base_revision, app.last_seen_revision);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn recovery_snapshot_keeps_empty_and_whitespace_pending_edits() {
        let directory = markdown_temp_dir("pending-empty-recovery");
        let (path, mut app) = native_app(&directory);
        let root = app.map().root.id.clone();
        app.start_editing(root, false);
        app.editing.as_mut().unwrap().buffer.clear();

        app.last_recovery_time_ms = now_ms().saturating_sub(RECOVERY_INTERVAL_MS + 1_000);
        app.write_recovery_snapshot();
        let candidate = io::recovery::read_recovery(&path)
            .unwrap()
            .expect("empty pending edit should be recovered");
        assert_eq!(candidate.map.root.text, "Untitled");

        app.editing.as_mut().unwrap().buffer = "   ".to_owned();
        app.last_recovery_time_ms = now_ms().saturating_sub(RECOVERY_INTERVAL_MS + 1_000);
        app.write_recovery_snapshot();
        let candidate = io::recovery::read_recovery(&path)
            .unwrap()
            .expect("whitespace pending edit should be recovered");
        assert_eq!(candidate.map.root.text, "Untitled");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn empty_pending_edit_commit_is_undoable() {
        let directory = markdown_temp_dir("pending-empty-undo");
        let (_path, mut app) = native_app(&directory);
        let root = app.map().root.id.clone();
        app.start_editing(root, false);
        app.editing.as_mut().unwrap().buffer.clear();
        app.commit_editing();

        assert_eq!(app.map().root.text, "Untitled");
        assert!(app.editor.is_dirty());
        assert!(app.editor.undo());
        assert_eq!(app.map().root.text, "Root");
        assert!(app.editor.redo());
        assert_eq!(app.map().root.text, "Untitled");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn atomic_external_save_reloads_without_a_false_deletion() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-atomic-external-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        let original = MindMap::new("Map", "Original");
        io::json::save(&path, &original).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let mut changed = original.clone();
        changed
            .edit(|map| map.set_text(&map.root.id.clone(), "External").map(|_| ()))
            .unwrap();
        changed.modified_at = app
            .base_revision
            .unwrap_or(original.modified_at)
            .saturating_add(1);
        io::json::save(&path, &changed).unwrap();

        // Force a revision poll so the assertion is not timing-dependent on
        // filesystem notification delivery.
        std::thread::sleep(std::time::Duration::from_millis(500));
        app.last_revision_poll_ms = now_ms().saturating_sub(REVISION_POLL_INTERVAL_MS + 1_000);
        app.check_external_changes();

        assert_eq!(app.map().root.text, "External");
        assert!(
            !app.error
                .as_deref()
                .is_some_and(|message| message.contains("deleted or renamed")),
            "atomic save was reported as deletion: {:?}",
            app.error
        );
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn autosave_writes_content_while_launcher_is_visible() {
        // Autosave runs before the screen branch in App::ui, so switching to the
        // launcher must not suspend it. Verify the bytes on disk change.

        let directory = std::env::temp_dir().join(format!(
            "mappamente-autosave-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("map.mappa");
        mappamente_core::io::json::save(&path, &MindMap::new("Autosave", "Original")).unwrap();

        let mut app =
            MappamenteApp::new(Some(path.clone()), Some("dark".to_owned()), test_config());
        let root = app.map().root.id.clone();
        app.apply("autosave test", |map| {
            map.set_text(&root, "Autosaved")?;
            Ok(())
        });
        app.screen = Screen::Launcher;
        app.last_edit_time_ms = now_ms().saturating_sub(AUTOSAVE_DELAY_MS + 1_000);
        app.last_autosave_time_ms = now_ms().saturating_sub(AUTOSAVE_INTERVAL_MS + 1_000);
        app.autosave();

        let on_disk = mappamente_core::io::json::load(&path).unwrap();
        assert_eq!(on_disk.root.text, "Autosaved");
        assert!(!app.editor.is_dirty());
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn recovery_age_is_relative_to_now() {
        let age = recovery_age(Lang::En, now_ms() - 3_600_000);
        assert!(age.contains("hour"), "unexpected age: {age}");
        assert!(
            !age.contains("day"),
            "epoch timestamp treated as a duration: {age}"
        );
        assert_eq!(format_timestamp(Lang::En, 0), "just now");
        assert_eq!(format_timestamp(Lang::It, 0), "proprio ora");
    }

    #[test]
    fn title_keeps_the_dirty_marker_on_both_screens() {
        assert_eq!(
            window_title(Screen::Launcher, "map.mappa", false),
            "Mappamente"
        );
        assert_eq!(
            window_title(Screen::Launcher, "map.mappa", true),
            "Mappamente *"
        );
        assert_eq!(
            window_title(Screen::Editor, "map.mappa", false),
            "Mappamente — map.mappa"
        );
        assert_eq!(
            window_title(Screen::Editor, "map.mappa", true),
            "Mappamente — map.mappa *"
        );
        assert_eq!(
            window_title(Screen::Editor, "Untitled map", true),
            "Mappamente — Untitled map *"
        );
    }
}
