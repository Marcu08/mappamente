//! AI assistant side panel.
//!
//! Network calls run on a worker thread; the UI polls a channel and applies a
//! parsed plan through the app's `Editor`, so the canvas updates immediately and
//! every turn is one undo step. Plans are simulated on a copy first: the live
//! document changes only after the user explicitly confirms the preview.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui::{self, Align, Key, Margin, RichText, Stroke, StrokeKind};
use mappamente_ai::{
    AiError, ChatMessage, ChatRequest, ChatResponse, KeySource, ModelInfo, PRESETS, PlanPreview,
    PreviewChange, ProviderClient, ProviderPreset, ProviderSettings, Role, build_preview,
    clear_api_key, key_source, load_api_key, map_context, parse_plan, save_api_key, system_prompt,
};
use mappamente_core::MindMap;
use serde::{Deserialize, Serialize};

use crate::config::ConfigDir;
use crate::i18n::{Lang, Text, fill};
use crate::style::{self, Tokens};
/// Bounds the user's own message so the outgoing context stays predictable.
const MAX_USER_TEXT_CHARS: usize = 10_000;
/// Height of the composer without an error message.
const AI_COMPOSER_BASE: f32 = 112.0;
/// Extra room for the scrollable error message above the composer.
const AI_COMPOSER_ERROR: f32 = 80.0;

/// The composer is the only fixed-height region: the provider form and the
/// transcript share one scroll area so expanding the form can never clip it or
/// push the confirmation buttons outside the window.
fn ai_composer_height(has_error: bool) -> f32 {
    AI_COMPOSER_BASE + if has_error { AI_COMPOSER_ERROR } else { 0.0 }
}

/// What the assistant should do with the current document.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum AiMode {
    /// Apply an incremental edit to the live document.
    #[default]
    Edit,
    /// Generate a complete new document, leaving the current one untouched.
    NewDocument,
    /// Generate a complete replacement for the current document.
    ReplaceDocument,
}

impl AiMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::NewDocument => "new_document",
            Self::ReplaceDocument => "replace_document",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "edit" => Some(Self::Edit),
            "new_document" => Some(Self::NewDocument),
            "replace_document" => Some(Self::ReplaceDocument),
            _ => None,
        }
    }

    fn label(self, lang: Lang) -> &'static str {
        match self {
            Self::Edit => Text::AiModeEdit.get(lang),
            Self::NewDocument => Text::AiModeNewDocument.get(lang),
            Self::ReplaceDocument => Text::AiModeReplaceDocument.get(lang),
        }
    }

    fn description(self, lang: Lang) -> &'static str {
        match self {
            Self::Edit => Text::AiModeEditHelp.get(lang),
            Self::NewDocument => Text::AiModeNewHelp.get(lang),
            Self::ReplaceDocument => Text::AiModeReplaceHelp.get(lang),
        }
    }

    fn creates_document(self) -> bool {
        !matches!(self, Self::Edit)
    }
}

/// An action the app must apply to its live document.
pub(crate) enum AiPanelAction {
    /// Apply a previously previewed plan, as one undoable edit.
    Confirm {
        /// Preview the user examined and explicitly confirmed.
        preview: PlanPreview,
        /// Whether this is an incremental edit or a document-level operation.
        mode: AiMode,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RequestOrigin {
    id: String,
    modified_at: u64,
}

impl RequestOrigin {
    fn from_map(map: &MindMap) -> Self {
        Self {
            id: map.id.clone(),
            modified_at: map.modified_at,
        }
    }

    fn matches(&self, map: &MindMap) -> bool {
        self.id == map.id && self.modified_at == map.modified_at
    }
}

enum WorkerEvent {
    Delta {
        generation: u64,
        text: String,
    },
    Finished {
        generation: u64,
        result: mappamente_ai::Result<ChatResponse>,
    },
}

enum ModelsEvent {
    Finished(mappamente_ai::Result<Vec<ModelInfo>>),
}

enum PollState {
    Ready(WorkerEvent),
    Disconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryKind {
    User,
    Assistant,
    Status,
    Error,
}

struct ChatEntry {
    kind: EntryKind,
    text: String,
}

impl ChatEntry {
    fn user(text: impl Into<String>) -> Self {
        Self {
            kind: EntryKind::User,
            text: text.into(),
        }
    }

    fn assistant(text: impl Into<String>) -> Self {
        Self {
            kind: EntryKind::Assistant,
            text: text.into(),
        }
    }

    fn status(text: impl Into<String>) -> Self {
        Self {
            kind: EntryKind::Status,
            text: text.into(),
        }
    }

    fn error(text: impl Into<String>) -> Self {
        Self {
            kind: EntryKind::Error,
            text: text.into(),
        }
    }
}

impl EntryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Status => "status",
            Self::Error => "error",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "status" => Some(Self::Status),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

const AI_STATE_FILE: &str = "ai.json";
const AI_STATE_VERSION: u32 = 1;
/// Upper bound on persisted transcript rows so the session file stays small.
const MAX_PERSISTED_ENTRIES: usize = 200;

#[derive(Serialize, Deserialize)]
struct PersistedEntry {
    kind: String,
    text: String,
}

#[derive(Serialize, Deserialize, Default)]
struct PersistedAiState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    provider_id: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    messages: Vec<PersistedEntry>,
}

/// State of the AI side panel.
/// Extracts a readable answer from a partially streamed JSON plan, so the
/// user sees the reply text grow instead of raw JSON syntax.
fn streaming_preview(raw: &str) -> String {
    let trimmed = raw.trim_start();
    if !trimmed.starts_with('{') {
        return raw.trim().to_owned();
    }
    let Some(key) = trimmed.find("\"reply\"") else {
        return String::new();
    };
    let after_key = &trimmed[key + "\"reply\"".len()..];
    let Some(colon) = after_key.find(':') else {
        return String::new();
    };
    let mut chars = after_key[colon + 1..].chars().peekable();
    while chars.next_if(|ch| ch.is_whitespace()).is_some() {}
    if chars.peek() != Some(&'"') {
        return String::new();
    }
    chars.next();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => break,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('u') => {
                    let mut code = String::new();
                    for _ in 0..4 {
                        if let Some(digit) = chars.next() {
                            code.push(digit);
                        }
                    }
                    if let Some(ch) = u32::from_str_radix(&code, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            ch => out.push(ch),
        }
    }
    out.trim_end().to_owned()
}

pub(crate) struct AiPanel {
    provider_index: usize,
    base_url: String,
    model: String,
    api_key_input: String,
    session_id: String,
    key_status: KeySource,
    initialized: bool,
    /// Mirrors the provider form's collapsing state so the panel can reserve
    /// exactly as much vertical space as the form currently needs.
    settings_open: bool,
    messages: Vec<ChatEntry>,
    /// Raw text received from the in-flight streaming response.
    streaming_text: String,
    input: String,
    busy: bool,
    error: Option<String>,
    receiver: Option<Receiver<WorkerEvent>>,
    usage: Option<(u64, u64)>,
    models: Vec<ModelInfo>,
    models_busy: bool,
    models_error: Option<String>,
    models_receiver: Option<Receiver<ModelsEvent>>,
    /// The preview currently awaiting an explicit confirm or reject.
    pending: Option<PlanPreview>,
    pending_mode: AiMode,
    /// Selected generation/editing behavior.
    mode: AiMode,
    /// Monotonic token used to discard results from an older worker.
    request_generation: u64,
    /// Document identity/version the current request was started from.
    request_origin: Option<RequestOrigin>,
    /// Snapshot the request was generated against. New-document modes use a
    /// blank map here, never the live document.
    request_base: Option<MindMap>,
    /// Mode captured with the request so a later UI change cannot reinterpret it.
    request_mode: AiMode,
    /// Current UI language, refreshed by `ui` every frame.
    lang: Lang,
    /// Last request text/mode, kept after failures or cancellation so the user
    /// can retry without retyping. Cleared when a response completes.
    retry: Option<(String, AiMode)>,
    /// Set when the current worker request should stop at the next read.
    cancel_flag: Option<Arc<AtomicBool>>,
    /// User config directory for persisted AI settings/transcript.
    config: Option<ConfigDir>,
}

impl AiPanel {
    /// Creates the panel with the first provider preset selected.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::new_with_config(None)
    }

    /// Creates the panel and restores the persisted provider/model/chat state.
    #[must_use]
    pub(crate) fn new_with_config(config: Option<&ConfigDir>) -> Self {
        let preset = &PRESETS[0];
        let mut panel = Self {
            provider_index: 0,
            base_url: preset.base_url.to_owned(),
            model: preset.model.to_owned(),
            api_key_input: String::new(),
            session_id: new_session_id(),
            key_status: KeySource::Missing,
            initialized: false,
            settings_open: false,
            messages: vec![ChatEntry::status(Text::AiWelcome.get(Lang::En))],
            streaming_text: String::new(),
            input: String::new(),
            busy: false,
            error: None,
            receiver: None,
            usage: None,
            models: Vec::new(),
            models_busy: false,
            models_error: None,
            models_receiver: None,
            pending: None,
            pending_mode: AiMode::Edit,
            mode: AiMode::Edit,
            request_generation: 0,
            request_origin: None,
            request_base: None,
            request_mode: AiMode::Edit,
            lang: Lang::En,
            retry: None,
            cancel_flag: None,
            config: config.cloned(),
        };
        if panel.config.is_some() {
            panel.load_state();
        }
        panel
    }

    fn state_path(&self) -> Option<std::path::PathBuf> {
        self.config.as_ref().map(|dir| dir.file(AI_STATE_FILE))
    }

    fn load_state(&mut self) {
        let Some(path) = self.state_path() else {
            return;
        };
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        let Ok(state) = serde_json::from_str::<PersistedAiState>(&text) else {
            return;
        };
        if state.version != AI_STATE_VERSION {
            return;
        }
        if let Some(index) = PRESETS
            .iter()
            .position(|preset| preset.id == state.provider_id)
        {
            self.provider_index = index;
            let preset = &PRESETS[index];
            if !state.base_url.trim().is_empty() {
                self.base_url = state.base_url;
            } else {
                self.base_url = preset.base_url.to_owned();
            }
            if !state.model.trim().is_empty() || preset.model.is_empty() {
                self.model = state.model;
            } else {
                self.model = preset.model.to_owned();
            }
            if !state.session_id.trim().is_empty() {
                self.session_id = state.session_id;
            }
        }
        if let Some(mode) = AiMode::parse(&state.mode) {
            self.mode = mode;
        }
        let mut loaded: Vec<ChatEntry> = state
            .messages
            .into_iter()
            .filter_map(|entry| {
                let kind = EntryKind::parse(&entry.kind)?;
                Some(ChatEntry {
                    kind,
                    text: entry.text,
                })
            })
            .collect();
        if !loaded.is_empty() {
            if loaded.len() > MAX_PERSISTED_ENTRIES {
                loaded.drain(..loaded.len() - MAX_PERSISTED_ENTRIES);
            }
            self.messages = loaded;
        }
    }

    fn save_state(&self) {
        let Some(path) = self.state_path() else {
            return;
        };
        let start = self.messages.len().saturating_sub(MAX_PERSISTED_ENTRIES);
        let messages = self.messages[start..]
            .iter()
            .map(|entry| PersistedEntry {
                kind: entry.kind.as_str().to_owned(),
                text: entry.text.clone(),
            })
            .collect();
        let state = PersistedAiState {
            version: AI_STATE_VERSION,
            provider_id: self.preset().id.to_owned(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            session_id: self.session_id.clone(),
            mode: self.mode.as_str().to_owned(),
            messages,
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&state) {
            let _ = fs::write(path, text);
        }
    }

    /// Draws the panel and returns an edit to apply, if one is ready.
    pub(crate) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        map: &MindMap,
        tokens: &Tokens,
        lang: Lang,
    ) -> Option<AiPanelAction> {
        if self.lang != lang {
            // Keep the single initial welcome entry in sync with the chosen UI
            // language until the user starts a conversation.
            if self.messages.len() == 1 && self.messages[0].kind == EntryKind::Status {
                self.messages[0].text = Text::AiWelcome.get(lang).to_owned();
            }
            self.lang = lang;
        }
        if !self.initialized {
            self.initialized = true;
            self.key_status = key_source(self.preset());
            self.settings_open = self.preset().needs_key && self.key_status == KeySource::Missing;
        }
        self.poll(ui.ctx(), map);
        self.header(ui, tokens);
        self.mode_selector(ui, tokens);

        // The composer is the only fixed region. Provider form and transcript
        // share one scroll area: expanding the form can no longer clip its
        // fields or push the preview's confirm/reject buttons out of the window.
        let composer_height = ai_composer_height(self.error.is_some());
        egui::Panel::bottom("ai_composer")
            .resizable(false)
            .exact_size(composer_height)
            .frame(egui::Frame::NONE)
            .show_separator_line(false)
            .show(ui, |ui| self.composer(ui, map, tokens));

        let mut action = None;
        egui::CentralPanel::no_frame().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("ai_conversation")
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    self.settings(ui, tokens);
                    ui.add_space(style::SPACE_2);
                    action = self.conversation(ui, tokens);
                });
        });
        action
    }

    /// Reports a successfully applied plan.
    pub(crate) fn finish(&mut self, reply: String, applied: usize) {
        self.busy = false;
        if !reply.trim().is_empty() {
            self.messages.push(ChatEntry::assistant(reply));
        }
        self.messages.push(ChatEntry::status(fill(
            self.lang,
            Text::AiApplied,
            &[&applied.to_string()],
        )));
        self.error = None;
        self.retry = None;
        self.save_state();
    }

    /// Reports a successfully created or replaced document.
    pub(crate) fn finish_document(&mut self, reply: String, mode: AiMode) {
        self.busy = false;
        if !reply.trim().is_empty() {
            self.messages.push(ChatEntry::assistant(reply));
        }
        self.messages.push(ChatEntry::status(match mode {
            AiMode::NewDocument => Text::AiNewCreated.get(self.lang),
            AiMode::ReplaceDocument => Text::AiReplaced.get(self.lang),
            AiMode::Edit => Text::AiEditApplied.get(self.lang),
        }));
        self.error = None;
        self.pending = None;
        self.pending_mode = AiMode::Edit;
        self.mode = AiMode::Edit;
        self.retry = None;
        self.save_state();
    }

    /// Reports a plan that could not be applied.
    pub(crate) fn fail(&mut self, reply: String, error: String) {
        self.busy = false;
        if !reply.trim().is_empty() {
            self.messages.push(ChatEntry::assistant(reply));
        }
        self.messages.push(ChatEntry::error(error.clone()));
        self.error = Some(error);
        self.save_state();
    }

    /// Takes the pending preview out of the panel. Used by the confirm button
    /// and by tests; taking it prevents a repeated confirm from applying twice.
    pub(crate) fn take_pending(&mut self) -> Option<(PlanPreview, AiMode)> {
        let preview = self.pending.take()?;
        Some((preview, self.pending_mode))
    }

    /// Installs a preview directly, for tests that drive the confirm flow.
    #[cfg(test)]
    pub(crate) fn set_pending(&mut self, preview: PlanPreview) {
        self.pending = Some(preview);
        self.pending_mode = AiMode::Edit;
    }

    /// Installs a preview with an explicit document-level mode, for tests.
    #[cfg(test)]
    pub(crate) fn set_pending_for_mode(&mut self, preview: PlanPreview, mode: AiMode) {
        self.pending = Some(preview);
        self.pending_mode = mode;
    }

    /// Read access to the pending preview, for tests.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> Option<&PlanPreview> {
        self.pending.as_ref()
    }

    /// Whether a request is currently in flight, for tests.
    #[cfg(test)]
    pub(crate) fn is_busy(&self) -> bool {
        self.busy
    }

    /// Marks a fake in-flight request for document-replacement tests.
    #[cfg(test)]
    pub(crate) fn mark_request_in_flight(&mut self, map: &MindMap) {
        self.request_generation = self.request_generation.wrapping_add(1);
        self.request_origin = Some(RequestOrigin::from_map(map));
        self.busy = true;
    }

    /// Drops the pending preview without touching the document.
    pub(crate) fn cancel_pending(&mut self) {
        self.pending = None;
        self.pending_mode = AiMode::Edit;
    }

    /// Invalidates any in-flight request and pending preview because the
    /// document changed identity or revision. A late worker result is ignored
    /// by both its generation token and its origin snapshot.
    pub(crate) fn invalidate_for_document(&mut self) {
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.request_generation = self.request_generation.wrapping_add(1);
        self.receiver = None;
        self.busy = false;
        self.streaming_text.clear();
        self.request_origin = None;
        self.request_base = None;
        self.request_mode = self.mode;
        self.retry = None;
        self.cancel_pending();
    }

    /// Cancels the in-flight request and ignores any late worker event.
    pub(crate) fn cancel_request(&mut self) {
        if !self.busy {
            return;
        }
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.request_generation = self.request_generation.wrapping_add(1);
        self.receiver = None;
        self.busy = false;
        self.streaming_text.clear();
        self.request_origin = None;
        self.request_base = None;
        self.error = None;
        self.messages
            .push(ChatEntry::status(Text::AiCancelled.get(self.lang)));
        self.save_state();
    }

    /// Rejects the pending preview, recording it in the chat history.
    pub(crate) fn reject_pending(&mut self) {
        self.cancel_pending();
        self.messages
            .push(ChatEntry::status(Text::AiPreviewRejected.get(self.lang)));
        self.save_state();
    }

    /// Rejects a preview that no longer matches the examined document.
    pub(crate) fn stale_preview(&mut self) {
        self.pending = None;
        self.pending_mode = AiMode::Edit;
        self.messages
            .push(ChatEntry::error(Text::AiPreviewStale.get(self.lang)));
        self.error = Some(Text::AiPreviewChanged.get(self.lang).to_owned());
        self.save_state();
    }

    fn preset(&self) -> &'static ProviderPreset {
        &PRESETS[self.provider_index]
    }

    fn apply_preset(&mut self) {
        let preset = self.preset();
        self.base_url = preset.base_url.to_owned();
        self.model = preset.model.to_owned();
        self.api_key_input.clear();
        self.key_status = key_source(preset);
        self.error = None;
        self.models.clear();
        self.models_busy = false;
        self.models_error = None;
        self.models_receiver = None;
    }

    fn header(&mut self, ui: &mut egui::Ui, tokens: &Tokens) {
        let lang = self.lang;
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(Text::AiPanelTitle.get(lang))
                    .strong()
                    .size(style::FONT_TITLE)
                    .color(tokens.text),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !self.busy,
                        egui::Button::new(
                            RichText::new(Text::AiNewChat.get(lang))
                                .size(style::FONT_SMALL)
                                .color(tokens.text_muted),
                        )
                        .fill(tokens.surface_muted)
                        .stroke(Stroke::new(1.0, tokens.border)),
                    )
                    .clicked()
                {
                    self.reset_chat();
                }
            });
        });
        ui.label(
            RichText::new(Text::AiSubtitle.get(lang))
                .size(style::FONT_SMALL)
                .color(tokens.text_muted),
        );
        ui.add_space(style::SPACE_3);
    }

    fn mode_selector(&mut self, ui: &mut egui::Ui, tokens: &Tokens) {
        let lang = self.lang;
        let mut chosen = self.mode;
        ui.add_enabled_ui(!self.busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                for mode in [AiMode::Edit, AiMode::NewDocument, AiMode::ReplaceDocument] {
                    ui.selectable_value(&mut chosen, mode, mode.label(lang));
                }
            });
        });
        if chosen != self.mode {
            self.mode = chosen;
            // A preview belongs to the mode that created it.
            self.cancel_pending();
            self.save_state();
        }
        ui.label(
            RichText::new(self.mode.description(lang))
                .size(style::FONT_SMALL)
                .color(tokens.text_faint),
        );
        ui.add_space(style::SPACE_2);
    }

    fn settings(&mut self, ui: &mut egui::Ui, tokens: &Tokens) {
        let lang = self.lang;
        let provider_before = self.provider_index;
        let model_before = self.model.clone();
        let base_url_before = self.base_url.clone();
        let mut load_models = false;
        let mut settings_open = self.settings_open;
        egui::Frame::default()
            .fill(tokens.surface_muted)
            .corner_radius(egui::CornerRadius::same(style::RADIUS_CONTROL))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                let label = if settings_open {
                    format!("▾ {}", Text::AiProviderModel.get(lang))
                } else {
                    format!("▸ {}", Text::AiProviderModel.get(lang))
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(label)
                                .size(style::FONT_SMALL)
                                .color(tokens.text_muted),
                        )
                        .frame(false),
                    )
                    .clicked()
                {
                    settings_open = !settings_open;
                }
                if settings_open {
                    let previous = self.provider_index;
                    egui::ComboBox::from_id_salt("ai_provider")
                        .selected_text(self.preset().name)
                        .width(ui.available_width())
                        .show_ui(ui, |ui| {
                            for (index, preset) in PRESETS.iter().enumerate() {
                                ui.selectable_value(&mut self.provider_index, index, preset.name);
                            }
                        });
                    if self.provider_index != previous {
                        self.apply_preset();
                    }

                    ui.label(
                        RichText::new(self.preset().note)
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                    ui.add_space(style::SPACE_1);

                    field_label(ui, tokens, Text::AiModel.get(lang));
                    ui.horizontal(|ui| {
                        let button_width = 118.0;
                        ui.add(
                            egui::TextEdit::singleline(&mut self.model)
                                .desired_width((ui.available_width() - button_width).max(80.0))
                                .hint_text("model id"),
                        );
                        if ui
                            .add_enabled(
                                !self.models_busy,
                                egui::Button::new(
                                    RichText::new(Text::AiLoadModels.get(lang))
                                        .size(style::FONT_SMALL),
                                )
                                .fill(tokens.surface)
                                .stroke(Stroke::new(1.0, tokens.border)),
                            )
                            .clicked()
                        {
                            load_models = true;
                        }
                    });

                    if self.models_busy {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new(Text::AiLoadingModels.get(lang))
                                    .size(style::FONT_SMALL)
                                    .color(tokens.text_muted),
                            );
                        });
                    }
                    if let Some(error) = &self.models_error {
                        ui.label(
                            RichText::new(error)
                                .size(style::FONT_SMALL)
                                .color(tokens.error),
                        );
                    }
                    if !self.models.is_empty() {
                        egui::ComboBox::from_id_salt("ai_model_list")
                            .selected_text(fill(
                                lang,
                                Text::AiChooseModel,
                                &[&self.models.len().to_string()],
                            ))
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                egui::ScrollArea::vertical()
                                    .max_height(260.0)
                                    .show(ui, |ui| {
                                        for model in &self.models {
                                            let label = match model.name.as_deref() {
                                                Some(name) if name != model.id => {
                                                    format!("{name} ({})", model.id)
                                                }
                                                _ => model.id.clone(),
                                            };
                                            ui.selectable_value(
                                                &mut self.model,
                                                model.id.clone(),
                                                label,
                                            );
                                        }
                                    });
                            });
                    }

                    field_label(ui, tokens, Text::AiBaseUrl.get(lang));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.base_url)
                            .desired_width(f32::INFINITY)
                            .hint_text("https://provider.example/v1"),
                    );

                    field_label(ui, tokens, Text::AiApiKey.get(lang));
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.api_key_input)
                                .password(true)
                                .desired_width(150.0)
                                .hint_text(Text::AiPasteKey.get(lang)),
                        );
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(Text::AiSave.get(lang)).size(style::FONT_SMALL),
                                )
                                .fill(tokens.surface)
                                .stroke(Stroke::new(1.0, tokens.border)),
                            )
                            .clicked()
                        {
                            self.store_key();
                        }
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(Text::AiRemove.get(lang)).size(style::FONT_SMALL),
                                )
                                .fill(tokens.surface)
                                .stroke(Stroke::new(1.0, tokens.border)),
                            )
                            .clicked()
                        {
                            self.remove_key();
                        }
                    });

                    let preset = self.preset();
                    let (text, color) = if !self.api_key_input.trim().is_empty()
                        && self.key_status == KeySource::Missing
                    {
                        (Text::AiKeySession.get(lang).to_owned(), tokens.text_muted)
                    } else {
                        match self.key_status {
                            KeySource::Keyring => {
                                (Text::AiKeyKeyring.get(lang).to_owned(), tokens.text_muted)
                            }
                            KeySource::Environment => (
                                fill(lang, Text::AiKeyEnv, &[preset.key_env]),
                                tokens.text_muted,
                            ),
                            KeySource::Missing if preset.needs_key => (
                                fill(lang, Text::AiKeyMissing, &[preset.key_env]),
                                tokens.warning,
                            ),
                            KeySource::Missing => {
                                (Text::AiKeyNotNeeded.get(lang).to_owned(), tokens.text_muted)
                            }
                        }
                    };
                    ui.label(RichText::new(text).size(style::FONT_SMALL).color(color));

                    ui.label(
                        RichText::new(Text::AiPrivacy.get(lang))
                            .size(style::FONT_SMALL)
                            .color(tokens.text_faint),
                    );
                }
            });
        self.settings_open = settings_open;
        if provider_before != self.provider_index
            || model_before != self.model
            || base_url_before != self.base_url
        {
            self.save_state();
        }
        if load_models {
            self.load_models(ui.ctx());
        }
    }

    fn load_models(&mut self, ctx: &egui::Context) {
        if self.models_busy {
            return;
        }
        let preset = self.preset();
        let api_key = if self.api_key_input.trim().is_empty() {
            load_api_key(preset)
        } else {
            Some(self.api_key_input.trim().to_owned())
        };
        let settings = ProviderSettings {
            id: preset.id.to_owned(),
            name: preset.name.to_owned(),
            protocol: preset.protocol,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key,
            session_id: None,
            key_env: preset.key_env.to_owned(),
            needs_key: preset.needs_key,
        };

        let (sender, receiver) = mpsc::channel();
        self.models_receiver = Some(receiver);
        self.models_busy = true;
        self.models_error = None;
        thread::spawn(move || {
            let result = ProviderClient::new().and_then(|client| client.models(&settings));
            let _ = sender.send(ModelsEvent::Finished(result));
        });
        ctx.request_repaint();
    }

    fn store_key(&mut self) {
        let preset = self.preset();
        match save_api_key(preset, &self.api_key_input) {
            Ok(()) => {
                self.api_key_input.clear();
                self.key_status = KeySource::Keyring;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn remove_key(&mut self) {
        let preset = self.preset();
        match clear_api_key(preset) {
            Ok(()) => {
                self.api_key_input.clear();
                self.key_status = key_source(preset);
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn conversation(&mut self, ui: &mut egui::Ui, tokens: &Tokens) -> Option<AiPanelAction> {
        let lang = self.lang;
        for entry in &self.messages {
            bubble(ui, entry, tokens, lang);
            ui.add_space(style::SPACE_2);
        }
        if !self.streaming_text.is_empty() {
            let preview = streaming_preview(&self.streaming_text);
            if !preview.is_empty() {
                bubble(ui, &ChatEntry::assistant(preview), tokens, lang);
                ui.add_space(style::SPACE_2);
            }
        }

        let action = self.preview_block(ui, tokens);

        if self.busy {
            let mut cancel = false;
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new(Text::AiWaiting.get(lang))
                        .size(style::FONT_SMALL)
                        .color(tokens.text_muted),
                );
                if ui
                    .button(RichText::new(Text::AiCancel.get(lang)).size(style::FONT_SMALL))
                    .clicked()
                {
                    cancel = true;
                }
            });
            if cancel {
                self.cancel_request();
            }
        }
        action
    }

    /// Renders the pending preview and returns a confirm action when clicked.
    /// The preview is removed here so a repeated confirm cannot apply twice.
    fn preview_block(&mut self, ui: &mut egui::Ui, tokens: &Tokens) -> Option<AiPanelAction> {
        let lang = self.lang;
        let preview = self.pending.as_ref()?;
        let mode = self.pending_mode;
        let document_mode = mode.creates_document();
        let (added, updated, moved, deleted, global) = counts(preview);
        let destructive = preview.is_destructive();
        let mut confirm = false;
        let mut reject = false;

        egui::Frame::default()
            .fill(tokens.surface_muted)
            .stroke(Stroke::new(
                1.0,
                if destructive {
                    tokens.warning
                } else {
                    tokens.border_strong
                },
            ))
            .corner_radius(egui::CornerRadius::same(style::RADIUS_PANEL))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                let title = match mode {
                    AiMode::Edit => Text::AiPreviewEdits.get(lang),
                    AiMode::NewDocument => Text::AiPreviewNew.get(lang),
                    AiMode::ReplaceDocument => Text::AiPreviewReplace.get(lang),
                };
                ui.label(RichText::new(title).strong().color(tokens.text));
                ui.label(
                    RichText::new(fill(
                        lang,
                        Text::AiPreviewCounts,
                        &[
                            &added.to_string(),
                            &updated.to_string(),
                            &moved.to_string(),
                            &deleted.to_string(),
                            &global.to_string(),
                        ],
                    ))
                    .size(style::FONT_SMALL)
                    .color(tokens.text_muted),
                );
                if destructive {
                    ui.label(
                        RichText::new(fill(
                            lang,
                            Text::AiPreviewDestructive,
                            &[&deleted.to_string()],
                        ))
                        .size(style::FONT_SMALL)
                        .color(tokens.warning),
                    );
                }
                ui.add_space(style::SPACE_1);
                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .show(ui, |ui| {
                        if preview.changes.is_empty() {
                            ui.label(
                                RichText::new(Text::AiNoChanges.get(lang))
                                    .size(style::FONT_SMALL)
                                    .color(tokens.text_faint),
                            );
                        }
                        for change in &preview.changes {
                            change_row(ui, change, tokens, lang);
                        }
                    });
                ui.add_space(style::SPACE_2);
                ui.horizontal_wrapped(|ui| {
                    let confirm_label = match mode {
                        AiMode::Edit => Text::AiConfirmEdits.get(lang),
                        AiMode::NewDocument => Text::AiCreateDocument.get(lang),
                        AiMode::ReplaceDocument => Text::AiReplace.get(lang),
                    };
                    confirm = ui
                        .add(
                            egui::Button::new(
                                RichText::new(confirm_label)
                                    .size(style::FONT_BUTTON)
                                    .color(tokens.accent_text),
                            )
                            .fill(tokens.accent)
                            .stroke(Stroke::NONE),
                        )
                        .clicked();
                    reject = ui
                        .add(
                            egui::Button::new(
                                RichText::new(Text::AiReject.get(lang)).size(style::FONT_BUTTON),
                            )
                            .fill(tokens.surface)
                            .stroke(Stroke::new(1.0, tokens.border)),
                        )
                        .clicked();
                });
                if document_mode {
                    ui.label(
                        RichText::new(match mode {
                            AiMode::NewDocument => Text::AiKeepUnchanged.get(lang),
                            AiMode::ReplaceDocument => Text::AiReplaceAfterConfirm.get(lang),
                            AiMode::Edit => "",
                        })
                        .size(style::FONT_SMALL)
                        .color(tokens.text_faint),
                    );
                }
            });

        if confirm {
            self.take_pending()
                .map(|(preview, mode)| AiPanelAction::Confirm { preview, mode })
        } else if reject {
            self.reject_pending();
            None
        } else {
            None
        }
    }

    fn composer(&mut self, ui: &mut egui::Ui, map: &MindMap, tokens: &Tokens) {
        let lang = self.lang;
        ui.add_space(style::SPACE_2);
        if let Some(error) = &self.error {
            egui::ScrollArea::vertical()
                .id_salt("ai_composer_error")
                .max_height(80.0)
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(error)
                            .size(style::FONT_SMALL)
                            .color(tokens.error),
                    );
                });
        }

        let input = egui::Frame::default()
            .fill(tokens.surface_muted)
            .stroke(Stroke::new(1.0, tokens.border))
            .corner_radius(egui::CornerRadius::same(style::RADIUS_CONTROL))
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut self.input)
                        .frame(egui::Frame::NONE)
                        .margin(0)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .hint_text(Text::AiComposerHint.get(lang)),
                )
            });
        if input.inner.has_focus() {
            ui.painter().rect_stroke(
                input.response.rect.expand(1.0),
                egui::CornerRadius::same(style::RADIUS_CONTROL),
                Stroke::new(1.2, tokens.accent),
                StrokeKind::Outside,
            );
        }

        let mut send = false;
        let mut retry = false;
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !self.busy && !self.input.trim().is_empty(),
                    egui::Button::new(
                        RichText::new(Text::AiSend.get(lang))
                            .size(style::FONT_BUTTON)
                            .color(tokens.accent_text),
                    )
                    .fill(tokens.accent)
                    .stroke(Stroke::NONE),
                )
                .clicked()
            {
                send = true;
            }
            if !self.busy
                && self.retry.is_some()
                && ui
                    .add(
                        egui::Button::new(
                            RichText::new(Text::AiRetry.get(lang)).size(style::FONT_BUTTON),
                        )
                        .fill(tokens.surface)
                        .stroke(Stroke::new(1.0, tokens.border)),
                    )
                    .clicked()
            {
                retry = true;
            }
            if self.busy {
                ui.spinner();
            }
            if let Some((input, output)) = self.usage {
                ui.label(
                    RichText::new(fill(
                        lang,
                        Text::AiTokens,
                        &[&input.to_string(), &output.to_string()],
                    ))
                    .size(style::FONT_SMALL)
                    .color(tokens.text_faint),
                );
            }
        });

        let shortcut = input.inner.has_focus()
            && ui.input(|input| input.modifiers.command && input.key_pressed(Key::Enter));
        if !self.busy && (send || shortcut) && !self.input.trim().is_empty() {
            self.send(ui.ctx(), map);
        } else if retry {
            self.retry_last(ui.ctx(), map);
        }
    }

    fn send(&mut self, ctx: &egui::Context, map: &MindMap) {
        if self.busy {
            return;
        }
        let user_text = self.input.trim().to_owned();
        if user_text.is_empty() {
            return;
        }
        if user_text.chars().count() > MAX_USER_TEXT_CHARS {
            self.set_error(AiError::InvalidSettings(fill(
                self.lang,
                Text::AiMessageTooLong,
                &[&MAX_USER_TEXT_CHARS.to_string()],
            )));
            return;
        }
        let mode = self.mode;
        self.start_request(ctx, map, user_text, mode, true);
    }

    /// Re-sends the last failed or cancelled request without duplicating its
    /// user message.
    pub(crate) fn retry_last(&mut self, ctx: &egui::Context, map: &MindMap) {
        if self.busy {
            return;
        }
        let Some((user_text, mode)) = self.retry.clone() else {
            return;
        };
        while matches!(
            self.messages.last(),
            Some(entry) if matches!(entry.kind, EntryKind::Error | EntryKind::Status)
        ) {
            self.messages.pop();
        }
        self.mode = mode;
        self.start_request(ctx, map, user_text, mode, false);
    }

    fn start_request(
        &mut self,
        ctx: &egui::Context,
        map: &MindMap,
        user_text: String,
        mode: AiMode,
        add_user_entry: bool,
    ) {
        // New-document modes must never use the live map as scratch space.
        // They are generated against an independent blank document; the
        // preview result is the complete document that will be created.
        let base = if mode.creates_document() {
            let mut blank = MindMap::new(
                Text::UntitledMap.get(self.lang),
                Text::CentralIdea.get(self.lang),
            );
            blank.layout = map.layout;
            blank.theme = map.theme.clone();
            blank
        } else {
            map.clone()
        };

        let preset = self.preset();
        let api_key = if self.api_key_input.trim().is_empty() {
            load_api_key(preset)
        } else {
            Some(self.api_key_input.trim().to_owned())
        };
        let settings = ProviderSettings {
            id: preset.id.to_owned(),
            name: preset.name.to_owned(),
            protocol: preset.protocol,
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key,
            session_id: matches!(preset.id, "opencode" | "opencode-go")
                .then(|| self.session_id.clone()),
            key_env: preset.key_env.to_owned(),
            needs_key: preset.needs_key,
        };
        let system = match system_prompt(&base) {
            Ok(system) => system,
            Err(error) => {
                self.set_error(error);
                return;
            }
        };
        // Map contents are untrusted data: they travel in a user message, never
        // in the system instructions. The prompt rules mark the tags as data.
        let mode_hint = match mode {
            AiMode::Edit => "",
            AiMode::NewDocument => {
                "\n\nCreate a complete new mind map from scratch. Use set_title and\
                 add_tree/add_node actions. Do not refer to any previous document."
            }
            AiMode::ReplaceDocument => {
                "\n\nCreate a complete replacement mind map from scratch. Use\
                 set_title and add_tree/add_node actions. Do not refer to the current document."
            }
        };
        let outgoing = format!(
            "{}\n\nUser request:\n{}{}",
            map_context(&base),
            user_text,
            mode_hint
        );
        let mut messages = if mode.creates_document() {
            Vec::new()
        } else {
            self.history()
        };
        if let Some(last) = messages.last_mut()
            && last.role == Role::User
        {
            last.content.push_str("\n\n");
            last.content.push_str(&outgoing);
        } else {
            messages.push(ChatMessage::user(outgoing));
        }
        let request = ChatRequest {
            settings,
            system,
            messages,
        };

        if add_user_entry {
            self.messages.push(ChatEntry::user(user_text.clone()));
            self.retry = Some((user_text, mode));
        }
        self.streaming_text.clear();
        self.input.clear();
        self.busy = true;
        self.error = None;
        self.usage = None;
        self.pending = None;
        self.pending_mode = AiMode::Edit;
        self.request_generation = self.request_generation.wrapping_add(1);
        let generation = self.request_generation;
        self.request_origin = Some(RequestOrigin::from_map(map));
        self.request_base = Some(base);
        self.request_mode = mode;

        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(Arc::clone(&cancel));
        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        let repaint = ctx.clone();
        thread::spawn(move || {
            let delta_sender = sender.clone();
            let result = ProviderClient::new().and_then(|client| {
                client.send_streaming_cancellable(&request, &cancel, &mut |delta| {
                    let _ = delta_sender.send(WorkerEvent::Delta {
                        generation,
                        text: delta.to_owned(),
                    });
                    repaint.request_repaint();
                })
            });
            let _ = sender.send(WorkerEvent::Finished { generation, result });
        });
        self.save_state();
        ctx.request_repaint();
    }

    #[cfg(test)]
    fn streaming_text(&self) -> &str {
        &self.streaming_text
    }

    fn history(&self) -> Vec<ChatMessage> {
        let mut messages: Vec<ChatMessage> = self
            .messages
            .iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::User => Some(ChatMessage::user(entry.text.clone())),
                EntryKind::Assistant => Some(ChatMessage::assistant(entry.text.clone())),
                EntryKind::Status | EntryKind::Error => None,
            })
            .collect();
        if messages.len() > 12 {
            messages.drain(..messages.len() - 12);
        }
        // Anthropic expects the conversation to start with a user turn and to
        // alternate roles. Merge consecutive same-role turns and drop a leading
        // assistant turn left over after trimming.
        while messages
            .first()
            .is_some_and(|message| message.role == Role::Assistant)
        {
            messages.remove(0);
        }
        let mut normalized: Vec<ChatMessage> = Vec::with_capacity(messages.len());
        for message in messages {
            if let Some(last) = normalized.last_mut()
                && last.role == message.role
            {
                last.content.push_str("\n\n");
                last.content.push_str(&message.content);
            } else {
                normalized.push(message);
            }
        }
        normalized
    }

    fn poll(&mut self, ctx: &egui::Context, map: &MindMap) {
        self.poll_models(ctx);

        // The document can change while a request is in flight. Invalidate as
        // soon as the origin no longer matches, before a late response can be
        // turned into a preview for another document.
        if self.busy
            && let Some(origin) = self.request_origin.as_ref()
            && !origin.matches(map)
        {
            self.invalidate_for_document();
            self.messages
                .push(ChatEntry::status(Text::AiResponseIgnored.get(self.lang)));
            ctx.request_repaint();
            return;
        }

        let (generation, result) = loop {
            let state = {
                let Some(receiver) = &self.receiver else {
                    return;
                };
                match receiver.try_recv() {
                    Ok(event) => PollState::Ready(event),
                    Err(TryRecvError::Empty) => return,
                    Err(TryRecvError::Disconnected) => PollState::Disconnected,
                }
            };
            let event = match state {
                PollState::Ready(event) => event,
                PollState::Disconnected => {
                    self.receiver = None;
                    self.busy = false;
                    self.streaming_text.clear();
                    self.cancel_flag = None;
                    self.request_origin = None;
                    self.request_base = None;
                    self.set_error(AiError::Network(
                        Text::AiWorkerStopped.get(self.lang).to_owned(),
                    ));
                    return;
                }
            };
            match event {
                WorkerEvent::Delta { generation, text } => {
                    if generation == self.request_generation {
                        self.streaming_text.push_str(&text);
                        ctx.request_repaint();
                    }
                }
                WorkerEvent::Finished { generation, result } => break (generation, result),
            }
        };
        if generation != self.request_generation {
            // A replaced channel normally makes this impossible, but the
            // generation check keeps the invariant explicit and deterministic.
            self.receiver = None;
            self.busy = false;
            self.streaming_text.clear();
            self.cancel_flag = None;
            self.request_origin = None;
            self.request_base = None;
            return;
        }

        self.receiver = None;
        self.busy = false;
        self.streaming_text.clear();
        self.cancel_flag = None;
        self.request_origin = None;
        let base = self.request_base.take().unwrap_or_else(|| map.clone());
        let mode = self.request_mode;
        match result {
            Ok(response) => {
                self.usage = match (response.usage.input, response.usage.output) {
                    (None, None) => None,
                    (input, output) => Some((input.unwrap_or(0), output.unwrap_or(0))),
                };
                match parse_plan(&response.text) {
                    Ok(plan) if plan.actions.is_empty() => {
                        let reply = plan.reply.trim();
                        self.messages
                            .push(ChatEntry::assistant(if reply.is_empty() {
                                Text::AiNoMapChange.get(self.lang)
                            } else {
                                reply
                            }));
                        self.messages
                            .push(ChatEntry::status(Text::AiNoMapChanges.get(self.lang)));
                        self.error = None;
                        self.retry = None;
                    }
                    Ok(plan) => match build_preview(&base, &plan) {
                        Ok(mut preview) => {
                            if mode.creates_document() {
                                // The generated document is based on a blank
                                // template, but its confirmation must also be
                                // tied to the source document the user saw.
                                preview.expected = map.clone();
                            }
                            let total = preview.changes.len();
                            self.messages.push(ChatEntry::status(fill(
                                self.lang,
                                Text::AiPreviewReady,
                                &[&total.to_string()],
                            )));
                            self.pending = Some(preview);
                            self.pending_mode = mode;
                            self.retry = None;
                        }
                        Err(error) => {
                            let reply = plan.reply.trim();
                            if !reply.is_empty() {
                                self.messages.push(ChatEntry::assistant(reply.to_owned()));
                            }
                            self.set_error(error);
                        }
                    },
                    Err(error) => {
                        let raw = response.text.trim();
                        if !raw.is_empty() {
                            self.messages.push(ChatEntry::assistant(raw.to_owned()));
                        }
                        self.set_error(error);
                    }
                }
            }
            Err(AiError::Cancelled) => {
                self.messages
                    .push(ChatEntry::status(Text::AiCancelled.get(self.lang)));
                self.error = None;
            }
            Err(error) => self.set_error(error),
        }
        self.save_state();
        ctx.request_repaint();
    }

    fn poll_models(&mut self, ctx: &egui::Context) {
        let event = match &self.models_receiver {
            None => return,
            Some(receiver) => match receiver.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.models_receiver = None;
                    self.models_busy = false;
                    self.models_error = Some(
                        AiError::Network(Text::AiModelsWorkerStopped.get(self.lang).to_owned())
                            .to_string(),
                    );
                    ctx.request_repaint();
                    return;
                }
            },
        };
        self.models_receiver = None;
        self.models_busy = false;
        let ModelsEvent::Finished(result) = event;
        match result {
            Ok(models) => {
                self.models = models;
                if self.models.is_empty() {
                    self.models_error = Some(Text::AiNoUsableModels.get(self.lang).to_owned());
                }
            }
            Err(error) => self.models_error = Some(error.to_string()),
        }
        ctx.request_repaint();
    }

    fn set_error(&mut self, error: AiError) {
        let message = error.to_string();
        self.error = Some(message.clone());
        self.messages.push(ChatEntry::error(message));
        self.save_state();
    }

    fn reset_chat(&mut self) {
        if self.busy {
            return;
        }
        self.session_id = new_session_id();
        self.messages.clear();
        self.messages
            .push(ChatEntry::status(Text::AiWelcome.get(self.lang)));
        self.usage = None;
        self.error = None;
        self.retry = None;
        self.cancel_pending();
        self.save_state();
    }
}

/// Returns a stable id for this conversation, sent to the OpenCode gateway as
/// `x-opencode-session` so its routing and prompt cache stay consistent.
fn new_session_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("ses_{nanos:032x}")
}

fn counts(preview: &PlanPreview) -> (usize, usize, usize, usize, usize) {
    let mut result = (0, 0, 0, 0, 0);
    for change in &preview.changes {
        match change {
            PreviewChange::Added { .. } => result.0 += 1,
            PreviewChange::Updated { .. } => result.1 += 1,
            PreviewChange::Moved { .. } => result.2 += 1,
            PreviewChange::Deleted { .. } => result.3 += 1,
            PreviewChange::Global { .. }
            | PreviewChange::LinkAdded { .. }
            | PreviewChange::LinkRemoved { .. }
            | PreviewChange::LinkUpdated { .. } => result.4 += 1,
        }
    }
    result
}

fn change_row(ui: &mut egui::Ui, change: &PreviewChange, tokens: &Tokens, lang: Lang) {
    let (kind, color, detail) = match change {
        PreviewChange::Added { text, parent, .. } => (
            Text::AiChangeAdded.get(lang),
            tokens.success,
            fill(lang, Text::AiChangeIn, &[text, parent]),
        ),
        PreviewChange::Updated {
            id,
            field,
            before,
            after,
        } => (
            Text::AiChangeModified.get(lang),
            tokens.accent,
            fill(lang, Text::AiChangeField, &[id, field, before, after]),
        ),
        PreviewChange::Moved {
            id,
            from_parent,
            from_index,
            to_parent,
            to_index,
        } => (
            Text::AiChangeMoved.get(lang),
            tokens.warning,
            fill(
                lang,
                Text::AiChangeMoveFromTo,
                &[
                    id,
                    from_parent,
                    &from_index.to_string(),
                    to_parent,
                    &to_index.to_string(),
                ],
            ),
        ),
        PreviewChange::Deleted { id, text, .. } => (
            Text::AiChangeDeleted.get(lang),
            tokens.error,
            fill(lang, Text::AiChangeDeletedItem, &[text, id]),
        ),
        PreviewChange::LinkAdded { from, to, label } => (
            Text::AiChangeLinkAdded.get(lang),
            tokens.accent,
            if label.trim().is_empty() {
                format!("{from} ↔ {to}")
            } else {
                format!("{from} ↔ {to} ({label})")
            },
        ),
        PreviewChange::LinkRemoved { from, to } => (
            Text::AiChangeLinkRemoved.get(lang),
            tokens.warning,
            format!("{from} ↔ {to}"),
        ),
        PreviewChange::LinkUpdated {
            from,
            to,
            before,
            after,
        } => (
            Text::AiChangeLinkUpdated.get(lang),
            tokens.accent,
            fill(
                lang,
                Text::AiChangeField,
                &[&format!("{from} ↔ {to}"), "label", before, after],
            ),
        ),
        PreviewChange::Global {
            field,
            before,
            after,
        } => (
            Text::AiChangeGeneral.get(lang),
            tokens.accent,
            fill(lang, Text::AiChangeFieldValue, &[field, before, after]),
        ),
    };
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(kind)
                .strong()
                .size(style::FONT_SMALL)
                .color(color),
        );
        ui.label(
            RichText::new(detail)
                .size(style::FONT_SMALL)
                .color(tokens.text),
        );
    });
}

fn field_label(ui: &mut egui::Ui, tokens: &Tokens, text: &str) {
    ui.add_space(style::SPACE_1);
    ui.label(
        RichText::new(text)
            .size(style::FONT_SMALL)
            .color(tokens.text_muted),
    );
}

fn bubble(ui: &mut egui::Ui, entry: &ChatEntry, tokens: &Tokens, lang: Lang) {
    let max_width = (ui.available_width() * 0.84).max(160.0);
    let corner = egui::CornerRadius::same(style::RADIUS_PANEL);
    let margin = Margin::symmetric(10, 8);
    match entry.kind {
        EntryKind::Status => {
            ui.label(
                RichText::new(&entry.text)
                    .italics()
                    .size(style::FONT_SMALL)
                    .color(tokens.text_muted),
            );
        }
        EntryKind::Error => {
            egui::Frame::default()
                .fill(style::with_alpha(tokens.error, 22))
                .stroke(Stroke::new(1.0, style::with_alpha(tokens.error, 90)))
                .corner_radius(corner)
                .inner_margin(margin)
                .show(ui, |ui| {
                    ui.set_max_width(max_width);
                    ui.add(
                        egui::Label::new(
                            RichText::new(fill(lang, Text::AiErrorPrefix, &[&entry.text]))
                                .size(style::FONT_BUTTON)
                                .color(tokens.error),
                        )
                        .wrap(),
                    );
                });
        }
        EntryKind::User => {
            ui.with_layout(egui::Layout::right_to_left(Align::Min), |ui| {
                egui::Frame::default()
                    .fill(tokens.accent_soft)
                    .corner_radius(corner)
                    .inner_margin(margin)
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::top_down(Align::Min), |ui| {
                            ui.set_max_width(max_width);
                            ui.label(
                                RichText::new(Text::AiYou.get(lang))
                                    .strong()
                                    .size(style::FONT_SMALL)
                                    .color(tokens.accent),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&entry.text)
                                        .size(style::FONT_BUTTON)
                                        .color(tokens.text),
                                )
                                .wrap(),
                            );
                        });
                    });
            });
        }
        EntryKind::Assistant => {
            egui::Frame::default()
                .fill(tokens.surface)
                .stroke(Stroke::new(1.0, tokens.border))
                .corner_radius(corner)
                .inner_margin(margin)
                .show(ui, |ui| {
                    ui.set_max_width(max_width);
                    ui.label(
                        RichText::new(Text::AiAssistant.get(lang))
                            .strong()
                            .size(style::FONT_SMALL)
                            .color(tokens.text_muted),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&entry.text)
                                .size(style::FONT_BUTTON)
                                .color(tokens.text),
                        )
                        .wrap(),
                    );
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn composer_reserves_extra_height_for_an_error_message() {
        assert_eq!(ai_composer_height(false), AI_COMPOSER_BASE);
        assert_eq!(
            ai_composer_height(true),
            AI_COMPOSER_BASE + AI_COMPOSER_ERROR
        );
    }
    use mappamente_ai::{PRESETS, apply_actions};

    fn mock_plan_server(content: String) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let _request: Value = serde_json::from_slice(&body).unwrap();

            let response = json!({
                "choices": [{"message": {"content": content}}]
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            )
            .unwrap();
            stream.flush().unwrap();
        });
        (format!("http://{address}"), handle)
    }

    #[test]
    fn history_starts_with_a_user_turn_and_merges_same_roles() {
        let panel = AiPanel {
            provider_index: 0,
            base_url: String::new(),
            model: String::new(),
            api_key_input: String::new(),
            session_id: new_session_id(),
            key_status: KeySource::Missing,
            initialized: true,
            settings_open: false,
            messages: vec![
                ChatEntry::assistant("welcome"),
                ChatEntry::user("first"),
                ChatEntry::user("second"),
                ChatEntry::assistant("reply"),
            ],
            streaming_text: String::new(),
            input: String::new(),
            busy: false,
            error: None,
            receiver: None,
            usage: None,
            models: Vec::new(),
            models_busy: false,
            models_error: None,
            models_receiver: None,
            pending: None,
            pending_mode: AiMode::Edit,
            mode: AiMode::Edit,
            request_generation: 0,
            request_origin: None,
            request_base: None,
            request_mode: AiMode::Edit,
            lang: Lang::En,
            retry: None,
            cancel_flag: None,
            config: None,
        };
        let history = panel.history();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[0].content, "first\n\nsecond");
        assert_eq!(history[1].role, Role::Assistant);
    }

    #[test]
    fn a_late_response_from_a_replaced_document_is_never_previewed() {
        let mut panel = AiPanel::new();
        let document_a = MindMap::new("A", "Root A");
        let document_b = MindMap::new("B", "Root B");
        let (sender, receiver) = mpsc::channel();
        sender
            .send(WorkerEvent::Finished {
                generation: 1,
                result: Ok(ChatResponse {
                    text: r#"{"reply":"late","actions":[{"op":"set_title","title":"Wrong"}]}"#
                        .to_owned(),
                    usage: mappamente_ai::TokenUsage::default(),
                }),
            })
            .unwrap();
        panel.receiver = Some(receiver);
        panel.busy = true;
        panel.request_generation = 1;
        panel.request_origin = Some(RequestOrigin::from_map(&document_a));
        panel.request_base = Some(document_a);
        panel.request_mode = AiMode::Edit;

        panel.poll(&egui::Context::default(), &document_b);

        assert!(!panel.is_busy());
        assert!(panel.receiver.is_none());
        assert!(panel.pending().is_none());
    }

    fn panel_with_mock(base: &str) -> AiPanel {
        let index = PRESETS
            .iter()
            .position(|preset| preset.id == "custom")
            .unwrap();
        let mut panel = AiPanel::new();
        panel.provider_index = index;
        panel.base_url = format!("{base}/v1");
        panel.model = "test-model".to_owned();
        panel.initialized = true;
        panel.input = "Crea una mappa".to_owned();
        panel
    }

    fn wait_until_idle(panel: &mut AiPanel, context: &egui::Context, map: &MindMap) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while panel.is_busy() {
            panel.poll(context, map);
            assert!(Instant::now() < deadline, "AI worker timed out");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn malformed_and_empty_responses_do_not_create_previews() {
        for (content, expect_error) in [
            ("not json", true),
            (r#"{"reply":"ok","actions":[]}"#, false),
        ] {
            let (base, server) = mock_plan_server(content.to_owned());
            let mut panel = panel_with_mock(&base);
            let map = MindMap::new("Test", "Root");
            let context = egui::Context::default();
            panel.send(&context, &map);
            wait_until_idle(&mut panel, &context, &map);
            assert!(
                panel.pending().is_none(),
                "unexpected preview for {content}"
            );
            assert_eq!(panel.error.is_some(), expect_error, "content={content}");
            server.join().unwrap();
        }
    }

    #[test]
    fn oversized_response_never_creates_a_preview() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            if length > 0 {
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                mappamente_ai::MAX_RESPONSE_BYTES + 1
            )
            .unwrap();
            stream.flush().unwrap();
        });
        let mut panel = panel_with_mock(&format!("http://{address}"));
        let map = MindMap::new("Test", "Root");
        let context = egui::Context::default();
        panel.send(&context, &map);
        wait_until_idle(&mut panel, &context, &map);

        assert!(panel.pending().is_none());
        assert!(
            panel
                .error
                .as_deref()
                .is_some_and(|message| message.contains("exceeded")),
            "unexpected error: {:?}",
            panel.error
        );
        server.join().unwrap();
    }

    #[test]
    fn new_document_request_uses_an_independent_blank_base() {
        let (base, server) = mock_plan_server(
            json!({
                "reply": "Nuovo",
                "actions": [{"op": "set_title", "title": "Generated"}]
            })
            .to_string(),
        );
        let index = PRESETS
            .iter()
            .position(|preset| preset.id == "custom")
            .unwrap();
        let mut panel = AiPanel::new();
        panel.provider_index = index;
        panel.base_url = format!("{base}/v1");
        panel.model = "test-model".to_owned();
        panel.initialized = true;
        panel.mode = AiMode::NewDocument;
        panel.input = "Crea una mappa".to_owned();
        let current = MindMap::new("Current", "Root");
        let context = egui::Context::default();

        panel.send(&context, &current);
        let deadline = Instant::now() + Duration::from_secs(5);
        while panel.pending().is_none() {
            panel.poll(&context, &current);
            assert!(Instant::now() < deadline, "AI worker timed out");
            thread::sleep(Duration::from_millis(20));
        }

        let (preview, mode) = panel.take_pending().unwrap();
        assert_eq!(mode, AiMode::NewDocument);
        assert_eq!(preview.expected.id, current.id);
        assert_eq!(preview.expected.title, "Current");
        assert_eq!(preview.result.title, "Generated");
        server.join().unwrap();
    }

    #[test]
    fn worker_response_is_parsed_and_can_update_the_map() {
        let map = MindMap::new("Test", "Root");
        let root = map.root.id.clone();
        let plan = json!({
            "reply": "Fatto",
            "actions": [
                {"op": "add_node", "parent_id": root, "text": "From AI"}
            ]
        });
        let (base, server) = mock_plan_server(plan.to_string());

        let index = PRESETS
            .iter()
            .position(|preset| preset.id == "custom")
            .unwrap();
        let mut panel = AiPanel {
            provider_index: index,
            base_url: format!("{base}/v1"),
            model: "test-model".to_owned(),
            api_key_input: String::new(),
            session_id: new_session_id(),
            key_status: KeySource::Missing,
            initialized: true,
            settings_open: false,
            messages: Vec::new(),
            streaming_text: String::new(),
            input: "Crea un nodo".to_owned(),
            busy: false,
            error: None,
            receiver: None,
            usage: None,
            models: Vec::new(),
            models_busy: false,
            models_error: None,
            models_receiver: None,
            pending: None,
            pending_mode: AiMode::Edit,
            mode: AiMode::Edit,
            request_generation: 0,
            request_origin: None,
            request_base: None,
            request_mode: AiMode::Edit,
            lang: Lang::En,
            retry: None,
            cancel_flag: None,
            config: None,
        };
        let context = egui::Context::default();
        panel.send(&context, &map);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            panel.poll(&context, &map);
            if panel.pending().is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "AI worker timed out");
            thread::sleep(Duration::from_millis(20));
        }

        // The response only produces a preview: the live map is untouched.
        assert_eq!(map.node_count(), 1);
        let (preview, mode) = panel.take_pending().unwrap();
        assert_eq!(mode, AiMode::Edit);
        assert_eq!(preview.reply, "Fatto");
        assert!(preview.changes.iter().any(
            |change| matches!(change, PreviewChange::Added { text, .. } if text == "From AI")
        ));

        // The confirmed preview is what actually changes the document.
        let mut live = map.clone();
        let summary = live
            .edit(|draft| apply_actions(draft, &preview.plan.actions))
            .unwrap();
        assert_eq!(summary.applied, 1);
        assert!(
            live.find(&root)
                .unwrap()
                .children
                .iter()
                .any(|node| node.text == "From AI")
        );

        // A repeated confirm finds nothing left to apply.
        assert!(panel.take_pending().is_none());
        server.join().unwrap();
    }

    #[test]
    fn streaming_preview_extracts_partial_reply_text() {
        assert_eq!(streaming_preview("plain text"), "plain text");
        assert_eq!(streaming_preview(r#"{"reply":"Hel"#), "Hel");
        assert_eq!(streaming_preview(r#"{"actions":[]}"#), "");
        assert_eq!(
            streaming_preview(r#"{"reply":"a \"quote\"\nnext"#),
            "a \"quote\"\nnext"
        );
        assert_eq!(
            streaming_preview(r#"{"reply":"done","actions":[]}"#),
            "done"
        );
    }

    #[test]
    fn streaming_events_update_the_panel_before_the_plan_finishes() {
        use std::io::Write;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" || header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut request = vec![0u8; length];
            reader.read_exact(&mut request).unwrap();
            let request: Value = serde_json::from_slice(&request).unwrap();
            assert_eq!(request["stream"], true);

            let first =
                "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"reply\\\":\\\"Ci\"}}]}\n\n";
            let second = "data: {\"choices\":[{\"delta\":{\"content\":\"ao\\\",\\\"actions\\\":[{\\\"op\\\":\\\"set_title\\\",\\\"title\\\":\\\"Nuovo\\\"}]}\"}}]}\n\ndata: [DONE]\n\n";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{first}",
                first.len() + second.len()
            )
            .unwrap();
            stream.flush().unwrap();
            thread::sleep(Duration::from_millis(300));
            stream.write_all(second.as_bytes()).unwrap();
            stream.flush().unwrap();
        });
        let mut panel = panel_with_mock(&format!("http://{address}"));
        let map = MindMap::new("Test", "Root");
        let context = egui::Context::default();
        panel.send(&context, &map);

        let deadline = Instant::now() + Duration::from_secs(5);
        while panel.streaming_text().is_empty() {
            panel.poll(&context, &map);
            assert!(Instant::now() < deadline, "no streamed delta arrived");
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(streaming_preview(panel.streaming_text()), "Ci");
        assert!(panel.is_busy());
        assert!(panel.pending().is_none());

        wait_until_idle(&mut panel, &context, &map);
        assert!(panel.streaming_text().is_empty());
        let (preview, mode) = panel.take_pending().unwrap();
        assert_eq!(mode, AiMode::Edit);
        assert_eq!(preview.reply, "Ciao");
        server.join().unwrap();
    }

    #[test]
    fn provider_settings_and_transcript_persist_without_api_keys() {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-ai-state-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        let config = ConfigDir::new(&directory);
        let index = PRESETS
            .iter()
            .position(|preset| preset.id == "ollama")
            .unwrap();
        let mut panel = AiPanel::new_with_config(Some(&config));
        panel.provider_index = index;
        panel.base_url = "http://127.0.0.1:9/v1".to_owned();
        panel.model = "my-model".to_owned();
        panel.session_id = "ses_saved".to_owned();
        panel.mode = AiMode::NewDocument;
        panel.api_key_input = "sk-secret-value".to_owned();
        panel.messages = vec![
            ChatEntry::user("ciao"),
            ChatEntry::assistant("risposta"),
            ChatEntry::status("stato"),
        ];
        panel.save_state();

        let saved = std::fs::read_to_string(directory.join(AI_STATE_FILE)).unwrap();
        assert!(!saved.contains("sk-secret-value"));
        let restored = AiPanel::new_with_config(Some(&config));
        assert_eq!(restored.preset().id, "ollama");
        assert_eq!(restored.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(restored.model, "my-model");
        assert_eq!(restored.session_id, "ses_saved");
        assert_eq!(restored.mode, AiMode::NewDocument);
        assert_eq!(restored.messages.len(), 3);
        assert_eq!(restored.messages[0].kind, EntryKind::User);
        assert_eq!(restored.messages[0].text, "ciao");
        assert_eq!(restored.messages[1].kind, EntryKind::Assistant);
        assert_eq!(restored.messages[2].kind, EntryKind::Status);
        assert_eq!(restored.messages[2].text, "stato");

        std::fs::write(directory.join(AI_STATE_FILE), "not json").unwrap();
        let fallback = AiPanel::new_with_config(Some(&config));
        assert_eq!(fallback.provider_index, 0);
        assert_eq!(fallback.messages.len(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn cancel_stops_the_stream_and_retry_reuses_the_user_message() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut length = 0usize;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header == "\r\n" || header.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0u8; length];
                reader.read_exact(&mut body).unwrap();
                if attempt == 0 {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    write!(
                        stream,
                        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{{\\\"reply\\\":\\\"Prima\"}}}}]}}\n\n"
                    )
                    .unwrap();
                    stream.flush().unwrap();
                    thread::sleep(Duration::from_millis(250));
                    let _ = stream.write_all(b"data: [DONE]\n\n");
                } else {
                    let response = json!({
                        "choices": [{"message": {"content": json!({
                            "reply": "Riprova ok",
                            "actions": [{"op": "set_title", "title": "Retried"}]
                        }).to_string()}}]
                    })
                    .to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        response.len(),
                        response
                    )
                    .unwrap();
                    stream.flush().unwrap();
                }
            }
        });
        let mut panel = panel_with_mock(&format!("http://{address}"));
        let map = MindMap::new("Test", "Root");
        let context = egui::Context::default();
        panel.send(&context, &map);

        let deadline = Instant::now() + Duration::from_secs(5);
        while panel.streaming_text().is_empty() {
            panel.poll(&context, &map);
            assert!(Instant::now() < deadline, "no streamed delta arrived");
            thread::sleep(Duration::from_millis(10));
        }
        panel.cancel_request();
        assert!(!panel.is_busy());
        assert!(panel.retry.is_some());
        assert!(panel.pending().is_none());
        assert!(panel.streaming_text().is_empty());
        assert_eq!(panel.error, None);
        assert_eq!(
            panel.messages.last().map(|entry| entry.text.as_str()),
            Some("Request cancelled.")
        );

        panel.retry_last(&context, &map);
        let deadline = Instant::now() + Duration::from_secs(5);
        while panel.pending().is_none() {
            panel.poll(&context, &map);
            assert!(Instant::now() < deadline, "retry worker timed out");
            thread::sleep(Duration::from_millis(20));
        }
        let user_messages = panel
            .messages
            .iter()
            .filter(|entry| entry.kind == EntryKind::User)
            .count();
        assert_eq!(user_messages, 1, "retry must not duplicate the user turn");
        let (preview, _) = panel.take_pending().unwrap();
        assert_eq!(preview.reply, "Riprova ok");
        assert_eq!(preview.result.title, "Retried");
        server.join().unwrap();
    }
}
