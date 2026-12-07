//! AI assistant side panel.
//!
//! Network calls run on a worker thread; the UI polls a channel and applies a
//! parsed plan through the app's `Editor`, so the canvas updates immediately and
//! every turn is one undo step. Plans are simulated on a copy first: the live
//! document changes only after the user explicitly confirms the preview.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use eframe::egui::{self, Align, Key, Margin, RichText, Stroke, StrokeKind};
use mappamente_ai::{
    AiError, ChatMessage, ChatRequest, ChatResponse, KeySource, ModelInfo, PRESETS, PlanPreview,
    PreviewChange, ProviderClient, ProviderPreset, ProviderSettings, Role, build_preview,
    clear_api_key, key_source, load_api_key, map_context, parse_plan, save_api_key, system_prompt,
};
use mappamente_core::MindMap;

use crate::style::{self, Tokens};

const WELCOME: &str = "Ciao! Posso creare, riordinare o riscrivere la mappa. Ti mostro sempre un'anteprima: le modifiche si applicano solo se confermi.";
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
    fn label(self) -> &'static str {
        match self {
            Self::Edit => "Modifica",
            Self::NewDocument => "Nuovo documento",
            Self::ReplaceDocument => "Sostituisci",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Edit => "Modifica la mappa corrente con un'anteprima.",
            Self::NewDocument => "Genera una nuova mappa da un documento vuoto.",
            Self::ReplaceDocument => "Genera una nuova mappa e sostituisci quella corrente.",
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

/// State of the AI side panel.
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
}

impl AiPanel {
    /// Creates the panel with the first provider preset selected.
    #[must_use]
    pub(crate) fn new() -> Self {
        let preset = &PRESETS[0];
        Self {
            provider_index: 0,
            base_url: preset.base_url.to_owned(),
            model: preset.model.to_owned(),
            api_key_input: String::new(),
            session_id: new_session_id(),
            key_status: KeySource::Missing,
            initialized: false,
            settings_open: false,
            messages: vec![ChatEntry::status(WELCOME)],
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
        }
    }

    /// Draws the panel and returns an edit to apply, if one is ready.
    pub(crate) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        map: &MindMap,
        tokens: &Tokens,
    ) -> Option<AiPanelAction> {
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
        self.messages.push(ChatEntry::status(format!(
            "{applied} azioni applicate · Ctrl+Z per annullare"
        )));
        self.error = None;
    }

    /// Reports a successfully created or replaced document.
    pub(crate) fn finish_document(&mut self, reply: String, mode: AiMode) {
        self.busy = false;
        if !reply.trim().is_empty() {
            self.messages.push(ChatEntry::assistant(reply));
        }
        self.messages.push(ChatEntry::status(match mode {
            AiMode::NewDocument => {
                "Nuovo documento creato. La mappa precedente è rimasta invariata."
            }
            AiMode::ReplaceDocument => {
                "Documento sostituito. La cronologia precedente non è più attiva."
            }
            AiMode::Edit => "Modifica applicata.",
        }));
        self.error = None;
        self.pending = None;
        self.pending_mode = AiMode::Edit;
        self.mode = AiMode::Edit;
    }

    /// Reports a plan that could not be applied.
    pub(crate) fn fail(&mut self, reply: String, error: String) {
        self.busy = false;
        if !reply.trim().is_empty() {
            self.messages.push(ChatEntry::assistant(reply));
        }
        self.messages.push(ChatEntry::error(error.clone()));
        self.error = Some(error);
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
        self.request_generation = self.request_generation.wrapping_add(1);
        self.receiver = None;
        self.busy = false;
        self.request_origin = None;
        self.request_base = None;
        self.request_mode = self.mode;
        self.cancel_pending();
    }

    /// Rejects the pending preview, recording it in the chat history.
    pub(crate) fn reject_pending(&mut self) {
        self.cancel_pending();
        self.messages.push(ChatEntry::status(
            "Anteprima rifiutata: la mappa non è stata modificata.",
        ));
    }

    /// Rejects a preview that no longer matches the examined document.
    pub(crate) fn stale_preview(&mut self) {
        self.pending = None;
        self.pending_mode = AiMode::Edit;
        self.messages.push(ChatEntry::error(
            "Anteprima non valida: la mappa è cambiata. Genera una nuova anteprima.".to_owned(),
        ));
        self.error = Some(
            "La mappa è cambiata dopo l'anteprima: conferma rifiutata. Nessuna modifica applicata."
                .to_owned(),
        );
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
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Assistente AI")
                    .strong()
                    .size(style::FONT_TITLE)
                    .color(tokens.text),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !self.busy,
                        egui::Button::new(
                            RichText::new("Nuova chat")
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
            RichText::new("Crea e riordina la mappa con il linguaggio naturale.")
                .size(style::FONT_SMALL)
                .color(tokens.text_muted),
        );
        ui.add_space(style::SPACE_3);
    }

    fn mode_selector(&mut self, ui: &mut egui::Ui, tokens: &Tokens) {
        let mut chosen = self.mode;
        ui.add_enabled_ui(!self.busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                for mode in [AiMode::Edit, AiMode::NewDocument, AiMode::ReplaceDocument] {
                    ui.selectable_value(&mut chosen, mode, mode.label());
                }
            });
        });
        if chosen != self.mode {
            self.mode = chosen;
            // A preview belongs to the mode that created it.
            self.cancel_pending();
        }
        ui.label(
            RichText::new(self.mode.description())
                .size(style::FONT_SMALL)
                .color(tokens.text_faint),
        );
        ui.add_space(style::SPACE_2);
    }

    fn settings(&mut self, ui: &mut egui::Ui, tokens: &Tokens) {
        let mut load_models = false;
        let mut settings_open = self.settings_open;
        egui::Frame::default()
            .fill(tokens.surface_muted)
            .corner_radius(egui::CornerRadius::same(style::RADIUS_CONTROL))
            .inner_margin(Margin::symmetric(10, 6))
            .show(ui, |ui| {
                let label = if settings_open {
                    "▾ Provider e modello"
                } else {
                    "▸ Provider e modello"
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

                    field_label(ui, tokens, "Modello");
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
                                    RichText::new("Carica modelli").size(style::FONT_SMALL),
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
                                RichText::new("Recupero i modelli dal provider…")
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
                            .selected_text(format!(
                                "Scegli tra i {} modelli disponibili",
                                self.models.len()
                            ))
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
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

                    field_label(ui, tokens, "Base URL");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.base_url)
                            .desired_width(f32::INFINITY)
                            .hint_text("https://provider.example/v1"),
                    );

                    field_label(ui, tokens, "API key");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.api_key_input)
                                .password(true)
                                .desired_width(150.0)
                                .hint_text("incolla la chiave"),
                        );
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Salva").size(style::FONT_SMALL),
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
                                    RichText::new("Rimuovi").size(style::FONT_SMALL),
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
                        (
                            "Chiave inserita per questa sessione (non ancora salvata).".to_owned(),
                            tokens.text_muted,
                        )
                    } else {
                        match self.key_status {
                            KeySource::Keyring => (
                                "Chiave salvata nel keyring di sistema.".to_owned(),
                                tokens.text_muted,
                            ),
                            KeySource::Environment => (
                                format!("Chiave letta da {}.", preset.key_env),
                                tokens.text_muted,
                            ),
                            KeySource::Missing if preset.needs_key => (
                                format!(
                                    "Nessuna chiave: inseriscila o imposta {}.",
                                    preset.key_env
                                ),
                                tokens.warning,
                            ),
                            KeySource::Missing => (
                                "Nessuna chiave necessaria per questo provider.".to_owned(),
                                tokens.text_muted,
                            ),
                        }
                    };
                    ui.label(RichText::new(text).size(style::FONT_SMALL).color(color));

                    ui.label(
                        RichText::new(
                            "La mappa corrente viene inviata al provider scelto. Le chiavi non vengono scritte nei file .mappa.",
                        )
                        .size(style::FONT_SMALL)
                        .color(tokens.text_faint),
                    );
                }
            });
        self.settings_open = settings_open;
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
        for entry in &self.messages {
            bubble(ui, entry, tokens);
            ui.add_space(style::SPACE_2);
        }

        let action = self.preview_block(ui, tokens);

        if self.busy {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new("In attesa del provider…")
                        .size(style::FONT_SMALL)
                        .color(tokens.text_muted),
                );
            });
        }
        action
    }

    /// Renders the pending preview and returns a confirm action when clicked.
    /// The preview is removed here so a repeated confirm cannot apply twice.
    fn preview_block(&mut self, ui: &mut egui::Ui, tokens: &Tokens) -> Option<AiPanelAction> {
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
                    AiMode::Edit => "Anteprima modifiche proposte",
                    AiMode::NewDocument => "Anteprima nuovo documento",
                    AiMode::ReplaceDocument => "Anteprima sostituzione documento",
                };
                ui.label(
                    RichText::new(title)
                        .strong()
                        .color(tokens.text),
                );
                ui.label(
                    RichText::new(format!(
                        "Aggiunti {added} · Modificati {updated} · Spostati {moved} · Eliminati {deleted} · Altri {global}"
                    ))
                    .size(style::FONT_SMALL)
                    .color(tokens.text_muted),
                );
                if destructive {
                    ui.label(
                        RichText::new(format!(
                            "Attenzione: {deleted} eliminazione/i distruttive"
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
                                RichText::new("Nessuna modifica")
                                    .size(style::FONT_SMALL)
                                    .color(tokens.text_faint),
                            );
                        }
                        for change in &preview.changes {
                            change_row(ui, change, tokens);
                        }
                    });
                ui.add_space(style::SPACE_2);
                ui.horizontal_wrapped(|ui| {
                    let confirm_label = match mode {
                        AiMode::Edit => "Conferma modifiche",
                        AiMode::NewDocument => "Crea documento",
                        AiMode::ReplaceDocument => "Sostituisci",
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
                                RichText::new("Rifiuta").size(style::FONT_BUTTON),
                            )
                            .fill(tokens.surface)
                            .stroke(Stroke::new(1.0, tokens.border)),
                        )
                        .clicked();
                });
                if document_mode {
                    ui.label(
                        RichText::new(match mode {
                            AiMode::NewDocument => {
                                "Il documento corrente resta invariato finché non confermi."
                            }
                            AiMode::ReplaceDocument => {
                                "La sostituzione avviene solo dopo questa conferma."
                            }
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
                        .hint_text("Chiedi una modifica alla mappa… (Ctrl+Invio per inviare)"),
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
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !self.busy && !self.input.trim().is_empty(),
                    egui::Button::new(
                        RichText::new("Invia")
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
            if self.busy {
                ui.spinner();
            }
            if let Some((input, output)) = self.usage {
                ui.label(
                    RichText::new(format!("token: {input} in / {output} out"))
                        .size(style::FONT_SMALL)
                        .color(tokens.text_faint),
                );
            }
        });

        let shortcut = input.inner.has_focus()
            && ui.input(|input| input.modifiers.command && input.key_pressed(Key::Enter));
        if !self.busy && (send || shortcut) && !self.input.trim().is_empty() {
            self.send(ui.ctx(), map);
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
            self.set_error(AiError::InvalidSettings(format!(
                "the message is too long (maximum {MAX_USER_TEXT_CHARS} characters)"
            )));
            return;
        }

        let mode = self.mode;
        // New-document modes must never use the live map as scratch space.
        // They are generated against an independent blank document; the
        // preview result is the complete document that will be created.
        let base = if mode.creates_document() {
            let mut blank = MindMap::new("Untitled map", "Central idea");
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

        self.messages.push(ChatEntry::user(user_text));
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

        let (sender, receiver) = mpsc::channel();
        self.receiver = Some(receiver);
        thread::spawn(move || {
            let result = ProviderClient::new().and_then(|client| client.send(&request));
            let _ = sender.send(WorkerEvent::Finished { generation, result });
        });
        ctx.request_repaint();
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
            self.messages.push(ChatEntry::status(
                "Risposta AI ignorata: il documento è cambiato durante la richiesta.",
            ));
            ctx.request_repaint();
            return;
        }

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
                self.request_origin = None;
                self.request_base = None;
                self.set_error(AiError::Network(
                    "the AI worker stopped without a response".to_owned(),
                ));
                return;
            }
        };

        let WorkerEvent::Finished { generation, result } = event;
        if generation != self.request_generation {
            // A replaced channel normally makes this impossible, but the
            // generation check keeps the invariant explicit and deterministic.
            self.receiver = None;
            self.busy = false;
            self.request_origin = None;
            self.request_base = None;
            return;
        }

        self.receiver = None;
        self.busy = false;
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
                                "(nessuna modifica)"
                            } else {
                                reply
                            }));
                        self.messages
                            .push(ChatEntry::status("Nessuna modifica alla mappa."));
                        self.error = None;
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
                            self.messages.push(ChatEntry::status(format!(
                                "Anteprima pronta: {total} modifiche proposte. Conferma o rifiuta."
                            )));
                            self.pending = Some(preview);
                            self.pending_mode = mode;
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
            Err(error) => self.set_error(error),
        }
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
                        AiError::Network(
                            "the model list worker stopped without a response".to_owned(),
                        )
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
                    self.models_error =
                        Some("il provider non ha restituito modelli utilizzabili.".to_owned());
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
    }

    fn reset_chat(&mut self) {
        if self.busy {
            return;
        }
        self.session_id = new_session_id();
        self.messages.clear();
        self.messages.push(ChatEntry::status(WELCOME));
        self.usage = None;
        self.error = None;
        self.cancel_pending();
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
            PreviewChange::Global { .. } => result.4 += 1,
        }
    }
    result
}

fn change_row(ui: &mut egui::Ui, change: &PreviewChange, tokens: &Tokens) {
    let (kind, color, detail) = match change {
        PreviewChange::Added { text, parent, .. } => {
            ("Aggiunto", tokens.success, format!("{text} · in {parent}"))
        }
        PreviewChange::Updated {
            id,
            field,
            before,
            after,
        } => (
            "Modificato",
            tokens.accent,
            format!("{id} · {field}: {before} → {after}"),
        ),
        PreviewChange::Moved {
            id,
            from_parent,
            from_index,
            to_parent,
            to_index,
        } => (
            "Spostato",
            tokens.warning,
            format!("{id} · da {from_parent}[{from_index}] a {to_parent}[{to_index}]"),
        ),
        PreviewChange::Deleted { id, text, .. } => (
            "Eliminato",
            tokens.error,
            format!("{text} ({id}) · distruttivo"),
        ),
        PreviewChange::Global {
            field,
            before,
            after,
        } => (
            "Generale",
            tokens.accent,
            format!("{field}: {before} → {after}"),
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

fn bubble(ui: &mut egui::Ui, entry: &ChatEntry, tokens: &Tokens) {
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
                            RichText::new(format!("Errore: {}", entry.text))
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
                                RichText::new("Tu")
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
                        RichText::new("AI")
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
}
