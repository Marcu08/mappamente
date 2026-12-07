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

struct DragState {
    id: NodeId,
    /// Offset from the node's top-left to the pointer, in world coordinates.
    grab: mappamente_core::Point,
    start_screen: egui::Pos2,
    moved: bool,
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
    Pdf,
    Jpeg,
}

impl ExportFormat {
    fn label(self) -> &'static str {
        match self {
            Self::Svg => "SVG",
            Self::Pdf => "PDF",
            Self::Jpeg => "JPEG",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Pdf => "pdf",
            Self::Jpeg => "jpg",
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
    matches!(io::extension(path).as_deref(), Some("md" | "markdown"))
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
            Err(_) => Err("esportazione interrotta da un errore interno".to_owned()),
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
    zoom: f32,
    view_center: mappamente_core::Point,
    fit_pending: bool,
    fit_animation: Option<FitAnimation>,
    error: Option<String>,
    selected: Option<NodeId>,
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
    system_theme: Option<String>,
    known_nodes: HashSet<String>,
    node_birth: HashMap<String, f64>,
    nodes_initialized: bool,
    file_watcher: FileWatcher,
    last_edit_time_ms: u64,
    last_autosave_time_ms: u64,
    last_recovery_time_ms: u64,
    pending_recovery: Option<RecoveryCandidate>,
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
        let default_theme = prefs.theme_or(system_theme.as_deref());
        let mut recent = RecentDocs::load_in(config.as_ref());
        let mut error = None;
        let now_ms = now_ms();
        // An explicit file (CLI or file association) opens straight into the
        // editor when it loads. If it cannot be opened, fall back to the
        // launcher so the error is shown in the open instead of an empty map.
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
                        error = Some(format!("Could not open {}: {load_error}", path.display()));
                        (blank_map(&default_theme), None, recovery, None)
                    }
                }
            }
            None => (blank_map(&default_theme), None, None, None),
        };
        // Keep the editor screen when a recovery snapshot exists even if the
        // saved file could not be opened: handle_recovery is only called there,
        // and the snapshot may be the user's only copy.
        let screen = if path.is_some() || pending_recovery.is_some() {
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
        let editor = Editor::new(map);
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
            zoom: 1.0,
            view_center: mappamente_core::Point::ZERO,
            fit_pending: true,
            fit_animation: None,
            error,
            selected,
            hovered: None,
            editing: None,
            drag: None,
            window_title: String::new(),
            allow_close: false,
            export_state: ExportState::Idle,
            export_receiver: None,
            export_epoch: 0,
            notice: None,
            ai: AiPanel::new(),
            ai_open: false,
            ai_width: 380.0,
            sources_open: false,
            source_title_input: String::new(),
            source_location_input: String::new(),
            prefs,
            system_theme,
            known_nodes: HashSet::new(),
            node_birth: HashMap::new(),
            nodes_initialized: false,
            file_watcher,
            last_edit_time_ms: now_ms,
            last_autosave_time_ms: now_ms,
            last_recovery_time_ms: now_ms,
            pending_recovery,
            base_revision,
            last_seen_revision: base_revision,
            diverged_revision: None,
            last_revision_poll_ms: now_ms,
            markdown_revision_cache: None,
            last_markdown_hash_ms: now_ms,
            #[cfg(test)]
            conflict_choice: None,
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

    fn load(&mut self, path: PathBuf) {
        self.commit_editing();
        if !self.confirm_discard() {
            return;
        }
        match io::load_path_with_revision(&path) {
            Ok((map, revision)) => {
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
                self.selected = Some(map.root.id.clone());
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
            }
            Err(error) => {
                self.error = Some(format!("Could not open {}: {error}", path.display()));
            }
        }
    }

    fn pick_file(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Open a map")
            .add_filter("Mappamente maps", &["mappa", "json"])
            .add_filter("Markdown outlines", &["md", "markdown"])
            .pick_file()
        {
            self.load(path);
        }
    }

    /// Creates an empty document.
    fn new_map(&mut self) {
        let theme = self.prefs.theme_or(self.system_theme.as_deref());
        let mut map = MindMap::new("Untitled map", "Central idea");
        map.theme = theme;
        self.replace_document(map);
    }

    /// Explicitly loads the tutorial map. Nothing loads it automatically.
    fn open_guide(&mut self) {
        let theme = self.prefs.theme_or(self.system_theme.as_deref());
        let map = welcome_map(&theme);
        self.replace_document(map);
    }

    /// Swaps in `map` only after the user accepts losing unsaved changes.
    fn replace_document(&mut self, map: MindMap) {
        self.commit_editing();
        if !self.confirm_discard() {
            return;
        }
        let _ = self.replace_document_confirmed(map, false);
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
        self.selected = Some(root);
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

        let title = sanitize_file_name(&self.map().title);
        let Some(mut path) = override_path.or_else(|| {
            rfd::FileDialog::new()
                .set_title("Save map")
                .set_file_name(format!("{title}.mappa"))
                .add_filter("Mappamente map", &["mappa"])
                .save_file()
        }) else {
            return false;
        };
        if path.extension().is_none() {
            path.set_extension("mappa");
        }
        if io::extension(&path).as_deref() != Some("mappa") {
            self.error = Some("Save the native format with the .mappa extension".to_owned());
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
                    self.error = Some(format!("Could not save {}: {error}", path.display()));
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
        let file = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("the file");
        let choice = rfd::MessageDialog::new()
            .set_title("Replace existing file?")
            .set_description(format!(
                "{file} already exists. Replace it with the current document?"
            ))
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
                self.error = Some(format!(
                    "Could not save {}: the file changed before it could be overwritten",
                    path.display()
                ));
            }
            Err(error) => {
                self.error = Some(format!("Could not save {}: {error}", path.display()));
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
                        .unwrap_or("The file");
                    self.error = Some(format!(
                        "{file} was modified externally. Save manually to resolve the conflict."
                    ));
                }
            }
            Err(error) => {
                // Autosave runs every frame. Without recording the attempt, a
                // failing save is retried on every frame until it succeeds.
                self.last_autosave_time_ms = now_ms();
                self.error = Some(format!("Could not save {}: {error}", path.display()));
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
        let title = self.map().title.clone();
        self.replace_recent_path(old_path.as_deref(), &path, &title);
    }

    fn confirm_discard(&self) -> bool {
        if !self.editor.is_dirty() {
            return true;
        }
        rfd::MessageDialog::new()
            .set_title("Unsaved changes")
            .set_description("Discard the unsaved changes?")
            .set_level(rfd::MessageLevel::Warning)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            == rfd::MessageDialogResult::Yes
    }

    /// Saves the current document automatically when it has been dirty for a
    /// short delay and enough time has passed since the last autosave.
    fn autosave(&mut self) {
        let Some(path) = self.path.clone() else {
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
            text = "Untitled".to_owned();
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
                    self.error = Some(format!("File watcher error: {message}"));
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
                self.error = Some(format!("Could not check {}: {error}", path.display()));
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
                self.error = Some(format!(
                    "{} was updated externally and reloaded.",
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("The file")
                ));
            }
            ReloadOutcome::NotReloaded => self.show_conflict_dialog(external_revision),
            // Keep the specific reload error instead of claiming success.
            ReloadOutcome::Failed => {}
        }
    }

    fn handle_file_removed(&mut self, path: PathBuf) {
        self.error = Some(format!(
            "{} was deleted or renamed externally. Save to keep your changes.",
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("The open file")
        ));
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
                self.error = Some(format!("Could not reload {}: {error}", path.display()));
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
                self.error = Some(format!("Could not reload {}: {error}", path.display()));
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
        self.selected = Some(map.root.id.clone());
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
    }

    fn ask_conflict(&mut self, file: &str) -> rfd::MessageDialogResult {
        #[cfg(test)]
        if let Some(choice) = self.conflict_choice.take() {
            return choice;
        }
        rfd::MessageDialog::new()
            .set_title("External changes detected")
            .set_description(format!(
                "{file} was modified externally while you had unsaved changes.\n\nYes = Reload the external version (lose local changes)\nNo = Keep your local version\nCancel = Save your version under a new name"
            ))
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
            .unwrap_or("the file");
        let choice = self.ask_conflict(file);

        match choice {
            rfd::MessageDialogResult::Yes => {
                self.reload_from_disk();
            }
            rfd::MessageDialogResult::No => {
                // Keep ours: remember the disk revision we are ignoring so
                // later saves (including autosave) cannot silently overwrite it.
                self.diverged_revision = Some(external_modified_at);
                self.last_seen_revision = Some(external_modified_at);
                self.error = Some(format!(
                    "{file} was modified externally. Your local changes are kept; use Save As to preserve them."
                ));
            }
            _ => {
                self.save_as();
            }
        }
    }

    fn handle_recovery(&mut self) {
        let Some(candidate) = self.pending_recovery.take() else {
            return;
        };
        let file = candidate
            .original_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("the file");
        let choice = rfd::MessageDialog::new()
            .set_title("Recover unsaved changes?")
            .set_description(format!(
                "A newer recovery snapshot was found for {file}.\n\nIt was saved {} because Mappamente did not shut down cleanly. Restore it?",
                recovery_age(candidate.recovered_at)
            ))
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
        self.selected = Some(map.root.id.clone());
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
        self.error = Some(format!(
            "Recovered unsaved changes saved {}.",
            recovery_age(candidate.recovered_at)
        ));
    }

    /// Recomputes derived data after a document change and prunes stale ids.
    fn after_change(&mut self) {
        self.last_edit_time_ms = now_ms();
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

        let (colors, branches, layout, selected_valid, hovered_valid, editing_valid, drag_valid) = {
            let map = self.map();
            (
                collect_colors(map),
                collect_branches(map),
                compute_layout(map, self.kind),
                selected.as_deref().is_some_and(|id| map.find(id).is_some()),
                hovered.as_deref().is_some_and(|id| map.find(id).is_some()),
                editing.as_deref().is_some_and(|id| map.find(id).is_some()),
                drag.as_deref().is_some_and(|id| map.find(id).is_some()),
            )
        };

        self.colors = colors;
        self.branch_of = branches;
        self.layout = layout;
        if selected.is_some() && !selected_valid {
            self.selected = None;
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
            self.error = Some(
                "La mappa è cambiata dopo l'anteprima: conferma rifiutata. Nessuna modifica applicata."
                    .to_owned(),
            );
            return;
        }
        // Re-check applicability on the live document before committing.
        if let Err(error) = build_preview(self.editor.map(), &preview.plan) {
            let message = format!("L'AI ha proposto modifiche non valide: {error}");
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
                    self.selected = Some(id.clone());
                }
                self.after_change();
                self.ai.finish(preview.reply.clone(), summary.applied);
            }
            Err(error) => {
                let message = format!("L'AI ha proposto modifiche non valide: {error}");
                self.error = Some(message.clone());
                self.ai.fail(preview.reply.clone(), message);
            }
        }
    }

    fn confirm_ai_document(&mut self, preview: mappamente_ai::PlanPreview, mode: AiMode) {
        self.commit_editing();
        if self.editor.map() != &preview.expected {
            self.ai.stale_preview();
            self.error = Some(
                "La mappa è cambiata dopo l'anteprima: creazione rifiutata. Nessuna modifica applicata."
                    .to_owned(),
            );
            return;
        }

        // The AI confirmation is not a discard confirmation. Preserve dirty
        // work through the normal Save/Save As path; cancellation or failure
        // leaves the current document untouched.
        if !self.save_before_document_change() {
            let message =
                "Creazione annullata: salva il documento corrente prima di procedere.".to_owned();
            self.error = Some(message.clone());
            self.ai.fail(preview.reply.clone(), message);
            return;
        }
        // Saving does not change map content, but a conflict dialog can reload
        // it. Re-check before installing the generated document.
        if self.editor.map() != &preview.expected {
            self.ai.stale_preview();
            self.error =
                Some("La mappa è cambiata durante il salvataggio: creazione rifiutata.".to_owned());
            return;
        }

        let preserve_path = mode == AiMode::ReplaceDocument;
        if let Err(error) = self.replace_document_confirmed(preview.result, preserve_path) {
            self.ai.fail(
                preview.reply.clone(),
                format!("Sostituzione rifiutata: {error}"),
            );
            self.error = Some(format!("Sostituzione rifiutata: {error}"));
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
        match crate::file_assoc::register_mappa_association() {
            Ok(()) => {
                rfd::MessageDialog::new()
                    .set_title("Mappamente")
                    .set_description(
                        "Fatto: i file .mappa ora si aprono con Mappamente.\n\nSe Explorer non aggiorna subito l'icona, riavvia Esplora risorse.",
                    )
                    .set_level(rfd::MessageLevel::Info)
                    .show();
            }
            Err(error) => {
                self.error = Some(format!("Impossibile associare i file .mappa: {error}"));
            }
        }
    }

    fn sources_window(&mut self, ctx: &egui::Context) {
        if !self.sources_open {
            return;
        }
        let tokens = self.tokens;
        let sources = self.editor.map().sources.clone();
        let mut open = self.sources_open;
        let mut add_paths: Vec<PathBuf> = Vec::new();
        let mut add_url: Option<(String, String)> = None;
        let mut remove: Option<usize> = None;
        let mut open_target: Option<String> = None;

        egui::Window::new("Fonti")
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
                    RichText::new("Fonti della mappa")
                        .strong()
                        .size(style::FONT_TITLE)
                        .color(tokens.text),
                );
                ui.label(
                    RichText::new(
                        "Aggiungi PDF, immagini o link. Restano riferimenti: i file non vengono copiati nel .mappa.",
                    )
                    .size(style::FONT_SMALL)
                    .color(tokens.text_muted),
                );
                ui.add_space(style::SPACE_2);

                if sources.is_empty() {
                    ui.label(
                        RichText::new("Nessuna fonte ancora.")
                            .italics()
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                } else {
                    egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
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
                                                if ui.small_button("Rimuovi").clicked() {
                                                    remove = Some(index);
                                                }
                                                if ui.small_button("Apri").clicked() {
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
                    if ui.button("Aggiungi file…").clicked()
                        && let Some(paths) = rfd::FileDialog::new()
                            .add_filter(
                                "Fonti",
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
                        RichText::new("PDF, immagini e documenti")
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                });

                ui.add_space(style::SPACE_1);
                ui.label(
                    RichText::new("Aggiungi URL")
                        .size(style::FONT_SMALL)
                        .color(tokens.text_muted),
                );
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.source_title_input)
                            .desired_width(140.0)
                            .hint_text("Titolo (opzionale)"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.source_location_input)
                            .desired_width((ui.available_width() - 70.0).max(100.0))
                            .hint_text("https://…"),
                    );
                    if ui.button("Aggiungi").clicked()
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
            self.error = Some(format!("URL non valido: {location}"));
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
            self.error = Some(format!("Fonte non trovata: {location}"));
            return;
        }
        match launch_external(location) {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(format!("Impossibile aprire la fonte: {error}")),
        }
    }

    fn start_editing(&mut self, id: NodeId, is_new: bool) {
        self.commit_editing();
        let Some(text) = self.map().find(&id).map(|node| node.text.clone()) else {
            return;
        };
        self.selected = Some(id.clone());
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
            self.selected = parent;
            return;
        }
        if text.is_empty() {
            text = "Untitled".to_owned();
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
            self.selected = parent;
        }
    }

    fn add_child_to(&mut self, parent: NodeId) {
        self.add_node_at(parent, usize::MAX);
    }

    fn add_node_at(&mut self, parent: NodeId, index: usize) {
        if let Some(id) = self.apply("add node", |map| map.add_child_at(&parent, index, "")) {
            self.selected = Some(id.clone());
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
        let Some(id) = self.selected.clone() else {
            return;
        };
        if id == self.map().root.id {
            self.error = Some("The root node cannot be deleted".to_owned());
            return;
        }
        let parent = self.map().parent_of(&id).map(|node| node.id.clone());
        if self
            .apply("delete node", |map| map.remove(&id).map(|_| ()))
            .is_some()
        {
            self.selected = parent;
        }
    }

    fn navigate(&mut self, key: Key) {
        let root = self.map().root.id.clone();
        let Some(selected) = self.selected.clone() else {
            self.selected = Some(root);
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
            self.selected = Some(target);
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
            self.selected = None;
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
                                        RichText::new(
                                            "Crea una mappa o riprendi da dove eri rimasto.",
                                        )
                                        .color(tokens.text_muted),
                                    );
                                    ui.add_space(style::SPACE_5);

                                    // Wrapping moves buttons to the next line when
                                    // they no longer fit, so none is cut off.
                                    ui.horizontal_wrapped(|ui| {
                                        if ui.button("Nuova mappa · Ctrl+N").clicked() {
                                            action = Some(LauncherAction::New);
                                        }
                                        if ui.button("Apri mappa… · Ctrl+O").clicked() {
                                            action = Some(LauncherAction::Open);
                                        }
                                        if ui.button("Guida rapida").clicked() {
                                            action = Some(LauncherAction::Guide);
                                        }
                                        if self.launcher_can_return
                                            && ui.button("Torna all'editor").clicked()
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
                                        RichText::new("Recenti")
                                            .size(style::FONT_BODY)
                                            .color(tokens.text),
                                    );
                                    ui.add_space(style::SPACE_2);

                                    if self.recent.is_empty() {
                                        ui.label(
                                            RichText::new(
                                                "Nessuna mappa recente. Aprine una per iniziare.",
                                            )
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
                                                                        "Rimuovi dai recenti (il file non viene eliminato)",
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
                                                                RichText::new("non disponibile")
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

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let tokens = self.tokens;
        let can_undo = self.editing.is_none() && self.editor.can_undo();
        let can_redo = self.editing.is_none() && self.editor.can_redo();
        // The toolbar is an overlay anchored over the canvas. When the AI panel
        // leaves a narrow canvas, wrap its buttons instead of letting it paint
        // over the panel's header and controls.
        let toolbar_max_width = (ui.available_width() - 24.0).max(220.0);

        egui::Area::new(egui::Id::unique("mappamente_toolbar"))
            .anchor(
                Align2::CENTER_TOP,
                egui::vec2(
                    if self.ai_open {
                        -self.ai_width * 0.5
                    } else {
                        0.0
                    },
                    12.0,
                ),
            )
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
                            if self.toolbar_button(ui, Icon::New, false, true, "New map · Ctrl+N")
                            {
                                self.new_map();
                            }
                            if self.toolbar_button(ui, Icon::Open, false, true, "Open map · Ctrl+O")
                            {
                                self.pick_file();
                            }
                            if self.toolbar_button(ui, Icon::Save, false, true, "Save · Ctrl+S") {
                                self.save();
                            }
                            if !self.ai_open
                                && self.toolbar_button(
                                    ui,
                                    Icon::SaveAs,
                                    false,
                                    true,
                                    "Save as · Ctrl+Shift+S",
                                )
                            {
                                self.save_as();
                            }
                            let export_busy = !matches!(self.export_state, ExportState::Idle);
                            let export_tooltip = if export_busy {
                                "Esportazione in corso…"
                            } else {
                                "Esporta SVG, PDF o JPEG"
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
                                    .add_enabled(!export_busy, egui::Button::new("Esporta SVG…"))
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Svg, ui.ctx());
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(!export_busy, egui::Button::new("Esporta PDF…"))
                                    .on_hover_text("Mappe grandi: più pagine A3 a scala leggibile")
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Pdf, ui.ctx());
                                    ui.close();
                                }
                                if ui
                                    .add_enabled(!export_busy, egui::Button::new("Esporta JPEG…"))
                                    .clicked()
                                {
                                    self.export_map(ExportFormat::Jpeg, ui.ctx());
                                    ui.close();
                                }
                            });

                            ui.separator();
                            if self.toolbar_button(ui, Icon::Undo, false, can_undo, "Undo · Ctrl+Z")
                            {
                                self.undo();
                            }
                            if self.toolbar_button(
                                ui,
                                Icon::Redo,
                                false,
                                can_redo,
                                "Redo · Ctrl+Shift+Z / Ctrl+Y",
                            ) {
                                self.redo();
                            }
                            if self.toolbar_button(ui, Icon::Fit, false, true, "Fit map · F") {
                                self.fit_pending = true;
                            }

                            ui.separator();
                            if self.toolbar_button(
                                ui,
                                Icon::Ai,
                                self.ai_open,
                                true,
                                "AI assistant · Ctrl+Shift+A",
                            ) {
                                if !self.ai_open {
                                    self.commit_editing();
                                }
                                self.ai_open = !self.ai_open;
                            }
                            let source_count = self.editor.map().sources.len();
                            if self.toolbar_button(
                                ui,
                                Icon::Sources,
                                self.sources_open,
                                true,
                                &format!("Fonti ({source_count}) · Ctrl+Shift+F"),
                            ) {
                                self.sources_open = !self.sources_open;
                            }

                            ui.separator();
                            if !self.ai_open {
                                let layout_tip =
                                    format!("Layout: {} · click to cycle", layout_name(self.kind));
                                if self.toolbar_button(ui, Icon::Layout, false, true, &layout_tip) {
                                    self.cycle_layout();
                                }
                                let theme_tip = format!("Theme: {} · click to cycle", self.theme);
                                if self.toolbar_button(ui, Icon::Theme, false, true, &theme_tip) {
                                    self.cycle_theme();
                                }
                                if self.toolbar_button(
                                    ui,
                                    Icon::Grid,
                                    self.prefs.grid,
                                    true,
                                    "Dot grid",
                                ) {
                                    self.prefs.grid = !self.prefs.grid;
                                    self.prefs.save_in(self.config.as_ref());
                                }
                            }

                            ui.menu_button(
                                RichText::new("⋯").size(16.0).color(tokens.text_muted),
                                |ui| {
                                    if ui.button("Home — mappe recenti").clicked() {
                                        self.show_launcher();
                                        ui.close();
                                    }
                                    if ui.button("Save as…").clicked() {
                                        self.save_as();
                                        ui.close();
                                    }
                                    #[cfg(windows)]
                                    if ui.button("Associa file .mappa…").clicked() {
                                        self.associate_mappa_files();
                                        ui.close();
                                    }
                                    ui.separator();
                                    ui.label(
                                        RichText::new("Layout").size(11.0).color(tokens.text_muted),
                                    );
                                    for kind in [
                                        LayoutKind::Tree,
                                        LayoutKind::Radial,
                                        LayoutKind::Logical,
                                        LayoutKind::Down,
                                    ] {
                                        if ui
                                            .selectable_label(self.kind == kind, layout_name(kind))
                                            .clicked()
                                        {
                                            self.set_layout(kind);
                                            ui.close();
                                        }
                                    }
                                    if ui.button("Ripristina posizioni automatiche").clicked() {
                                        self.reset_manual_positions();
                                        ui.close();
                                    }
                                    ui.separator();
                                    ui.label(
                                        RichText::new("Theme").size(11.0).color(tokens.text_muted),
                                    );
                                    for name in Palette::NAMES {
                                        if ui.selectable_label(self.theme == name, name).clicked() {
                                            self.set_theme(name);
                                            ui.close();
                                        }
                                    }
                                    ui.separator();
                                    if ui.checkbox(&mut self.prefs.grid, "Dot grid").changed() {
                                        self.prefs.save_in(self.config.as_ref());
                                    }
                                    if ui
                                        .checkbox(&mut self.prefs.animations, "Animations")
                                        .changed()
                                    {
                                        self.applied_style = None;
                                        self.prefs.save_in(self.config.as_ref());
                                    }
                                },
                            )
                            .response
                            .on_hover_text("View options");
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
    fn pdf_export_notice(info: &export::PdfExportInfo) -> String {
        let pages = if info.pages == 1 {
            "1 pagina".to_owned()
        } else {
            format!("{} pagine ({}×{})", info.pages, info.columns, info.rows)
        };
        let readability = match info.readability() {
            export::PdfReadability::Readable => "testo leggibile a stampa",
            export::PdfReadability::Small => "testo piccolo a stampa",
            export::PdfReadability::Overview => "anteprima: ingrandisci o usa SVG",
        };
        format!(
            "PDF esportato: {pages}, scala {:.0}%, testo ~{:.1} pt — {readability}.",
            info.scale_percent(),
            info.text_size_pt
        )
    }

    fn export_map(&mut self, format: ExportFormat, context: &egui::Context) {
        // A second request while one is running would duplicate work and could
        // deliver results out of order. The UI keeps every export button busy.
        if !matches!(self.export_state, ExportState::Idle) {
            return;
        }
        self.commit_editing();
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
                ExportFormat::Pdf => export::export_pdf_with_info(&snapshot, &path)
                    .map(|info| Some(MappamenteApp::pdf_export_notice(&info))),
                ExportFormat::Jpeg => export::export_jpeg(&snapshot, &path).map(|()| None),
            }
            .map_err(|error| format!("{error:#}"))
        };
        self.export_receiver = Some(spawn_export(label, epoch, context.clone(), job));
        self.export_state = ExportState::Running { format };
        self.notice = None;
        self.error = None;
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
                            format!("{} esportato correttamente", outcome.label)
                        }));
                    }
                    Err(error) => {
                        self.notice = None;
                        self.error = Some(format!("Esportazione non riuscita: {error}"));
                    }
                }
                context.request_repaint();
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.export_receiver = None;
                self.export_state = ExportState::Idle;
                self.notice = None;
                self.error =
                    Some("Esportazione interrotta: worker terminato senza risultato".to_owned());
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
        let nodes = self.map().node_count();
        let nodes_text = if nodes == 1 {
            "1 node".to_owned()
        } else {
            format!("{nodes} nodes")
        };
        let state = if dirty { "unsaved" } else { "saved" };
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
                format!("Esportazione {} in corso…", format.label()),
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
            self.paint_nodes(ui.ctx(), &painter, viewport, now);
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

        if response.double_clicked_by(egui::PointerButton::Primary)
            && let Some(position) = pointer
            && let Some(id) = self.node_at(position, viewport).map(|node| node.id.clone())
        {
            self.selected = Some(id.clone());
            self.start_editing(id, false);
            return;
        }

        if response.drag_started_by(egui::PointerButton::Primary)
            && let Some(position) = pointer
            && let Some(node) = self.node_at(position, viewport)
        {
            let node_id = node.id.clone();
            let rect = node.rect;
            let world = self.world_at(position, viewport);
            self.selected = Some(node_id.clone());
            self.drag = Some(DragState {
                id: node_id,
                grab: mappamente_core::Point::new(world.x - rect.x, world.y - rect.y),
                start_screen: position,
                moved: false,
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
                world.x - drag.grab.x,
                world.y - drag.grab.y,
            ))
        });
        if let Some((id, x, y)) = drag_move {
            let now_ms = (ui.input(|input| input.time) * 1000.0) as u64;
            self.apply_coalesced("move node", now_ms, 700, |map| {
                map.set_pos(&id, Some([x, y]))
            });
        }

        if response.drag_stopped_by(egui::PointerButton::Primary)
            && let Some(drag) = self.drag.take()
        {
            if drag.moved {
                let target = pointer
                    .and_then(|position| self.drop_target_at(position, viewport, &drag.id))
                    .map(|node| node.id.clone());
                if let Some(target) = target {
                    let id = drag.id.clone();
                    if self
                        .apply("reparent node", |map| {
                            map.move_node(&id, &target, usize::MAX)?;
                            map.set_pos(&id, None)
                        })
                        .is_some()
                    {
                        self.selected = Some(id);
                    }
                }
            }
            self.selected = Some(drag.id);
        }

        if response.clicked_by(egui::PointerButton::Primary)
            && let Some(position) = pointer
        {
            self.selected = self.node_at(position, viewport).map(|node| node.id.clone());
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
                                .hint_text("Node text"),
                        );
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

    fn paint_nodes(
        &self,
        context: &egui::Context,
        painter: &egui::Painter,
        viewport: egui::Rect,
        now: f64,
    ) {
        let text_size = style::FONT_NODE * self.zoom;
        let selected_id = self.selected.as_deref();
        let hovered_id = self.hovered.as_deref();
        let selection = if self.prefs.animations {
            selected_id.map_or(0.0, |id| {
                context.animate_bool_with_time(
                    egui::Id::unique(("node_selection", id)),
                    true,
                    style::ANIMATION_TIME,
                )
            })
        } else if selected_id.is_some() {
            1.0
        } else {
            0.0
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
            let is_selected = selected_id == Some(node.id.as_str());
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

            if node.collapsed {
                let position = self.to_screen(
                    mappamente_core::Point::new(node.rect.right() - 10.0, node.rect.center().y),
                    viewport,
                );
                painter.circle_filled(
                    position,
                    (4.0 * self.zoom).clamp(1.5, 5.0),
                    style::fade(style::mix(base_fill, base_text, 0.75), appear),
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

    /// Finds the node under `position`, ignoring the dragged branch.
    ///
    /// While dragging, the moving node follows the pointer and covers the
    /// intended drop target, so the target must be searched underneath it.
    fn drop_target_at(
        &self,
        position: egui::Pos2,
        viewport: egui::Rect,
        dragged: &str,
    ) -> Option<&LayoutNode> {
        self.layout.nodes.iter().rev().find(|node| {
            node.id != dragged
                && !is_descendant(self.map(), dragged, &node.id)
                && self.to_screen_rect(node.rect, viewport).contains(position)
        })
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
                    .show(ui, |ui| self.ai.ui(ui, map, &tokens))
            };
            self.ai_width = response.response.rect.width();
            if let Some(action) = response.inner {
                self.handle_ai_action(action);
            }
        }
        self.toolbar(ui);
        self.canvas(ui);
        self.sources_window(ui.ctx());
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

fn layout_name(kind: LayoutKind) -> &'static str {
    match kind {
        LayoutKind::Tree => "Tree",
        LayoutKind::Radial => "Radial",
        LayoutKind::Logical => "Logical",
        LayoutKind::Down => "Top-down",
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
fn recovery_age(recovered_at: u64) -> String {
    format_timestamp(now_ms().saturating_sub(recovered_at))
}

fn format_timestamp(ms: u64) -> String {
    let seconds = ms / 1000;
    let minutes = seconds / 60;
    let hours = minutes / 60;
    let days = hours / 24;
    if days > 0 {
        format!("{days} day{} ago", if days == 1 { "" } else { "s" })
    } else if hours > 0 {
        format!("{hours} hour{} ago", if hours == 1 { "" } else { "s" })
    } else if minutes > 0 {
        format!(
            "{minutes} minute{} ago",
            if minutes == 1 { "" } else { "s" }
        )
    } else {
        "just now".to_owned()
    }
}

/// A neutral placeholder behind the launcher and after a failed explicit open.
/// The tutorial map is only created by the launcher's "Guida rapida" action.
fn blank_map(theme: &str) -> MindMap {
    let mut map = MindMap::new("Untitled map", "Central idea");
    map.theme = theme.to_owned();
    map
}

fn welcome_map(theme: &str) -> MindMap {
    let mut map = MindMap::new("Welcome to Mappamente", "Mappamente");
    map.theme = theme.to_owned();
    map.layout = LayoutKind::Tree;

    let root = map.root.id.clone();
    let create = add(&mut map, &root, "Create");
    add(&mut map, &create, "Tab: add a child");
    add(&mut map, &create, "Enter: add a sibling");
    add(&mut map, &create, "Double-click: edit text");

    let navigate = add(&mut map, &root, "Navigate");
    add(&mut map, &navigate, "Drag the canvas to pan");
    add(&mut map, &navigate, "Scroll to zoom");
    add(&mut map, &navigate, "Fit to frame everything");

    let organize = add(&mut map, &root, "Organize");
    add(&mut map, &organize, "Drag a node to move it");
    add(&mut map, &organize, "Drop it on another to reparent");
    add(&mut map, &organize, "Delete removes a branch");

    let files = add(&mut map, &root, "Files");
    add(&mut map, &files, "Native .mappa JSON");
    add(&mut map, &files, "Atomic saves");
    add(&mut map, &files, "Markdown import");

    let next = add(&mut map, &root, "Next");
    add(&mut map, &next, "MCP server");
    add(&mut map, &next, "AI panel");
    add(&mut map, &next, "More layouts");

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

        let external = MindMap::new("External", "External root");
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
                .is_some_and(|error| error.contains("cambiata"))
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
                .is_some_and(|error| error.contains("non valide"))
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
        let receiver = spawn_export("PDF", 1, egui::Context::default(), move || {
            let _ = gate_rx.recv();
            Ok(None)
        });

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
        let receiver = spawn_export("PDF", 6, egui::Context::default(), || {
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
        let receiver = spawn_export("PDF", 7, egui::Context::default(), || {
            panic!("forced export panic");
        });

        let outcome = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(outcome.result.unwrap_err().contains("errore interno"));
    }

    #[test]
    fn export_spawn_reports_failure_without_panicking() {
        let receiver = spawn_export("JPEG", 2, egui::Context::default(), || {
            Err("disk full".to_owned())
        });

        let outcome = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(outcome.result.unwrap_err(), "disk full");
    }

    #[test]
    fn consecutive_export_requests_each_report_once() {
        let first = spawn_export("SVG", 3, egui::Context::default(), || Ok(None));
        let second = spawn_export("PDF", 3, egui::Context::default(), || Ok(None));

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
        let receiver = spawn_export("SVG", 4, egui::Context::default(), move || {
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

        let notice = MappamenteApp::pdf_export_notice(&info);

        assert!(notice.contains("24 pagine (4×6)"), "{notice}");
        assert!(notice.contains("scala 11%"), "{notice}");
        assert!(notice.contains("testo ~1.6 pt"), "{notice}");
        assert!(notice.contains("anteprima"), "{notice}");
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

        let notice = MappamenteApp::pdf_export_notice(&info);

        assert!(notice.contains("1 pagina"), "{notice}");
        assert!(notice.contains("scala 100%"), "{notice}");
        assert!(notice.contains("testo ~15.0 pt"), "{notice}");
        assert!(notice.contains("leggibile"), "{notice}");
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
            grab: mappamente_core::Point::ZERO,
            start_screen: egui::pos2(10.0, 10.0),
            moved: true,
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
        io::json::save(&path, &changed).unwrap();

        // Give the native watcher time to report the rename, then force a
        // revision poll so the assertion is not timing-dependent on FSEvents.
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
        let age = recovery_age(now_ms() - 3_600_000);
        assert!(age.contains("hour"), "unexpected age: {age}");
        assert!(
            !age.contains("day"),
            "epoch timestamp treated as a duration: {age}"
        );
        assert_eq!(format_timestamp(0), "just now");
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
