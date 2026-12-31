//! Small UI catalogue for English and Italian.
//!
//! Every user-facing string is a [`Text`] variant with both translations, so a
//! missing translation is a compile error. Parameterized messages use `{0}`,
//! `{1}`, ... placeholders filled by [`fill`].

use serde::{Deserialize, Serialize};

/// UI language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    #[default]
    En,
    It,
}

impl Lang {
    /// Stable code stored in `ui.conf` and used by the language menu.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::It => "it",
        }
    }

    /// Native language name shown in the menu.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::It => "Italiano",
        }
    }

    /// Parses a locale-like code (`it`, `it-IT`, `en_US.UTF-8`, ...).
    #[must_use]
    pub fn from_locale(value: &str) -> Option<Self> {
        let normalized = value.trim().to_ascii_lowercase();
        if normalized.is_empty() || normalized == "c" || normalized == "posix" {
            return None;
        }
        let primary = normalized
            .split(['_', '-', '.', '@'])
            .next()
            .unwrap_or_default();
        match primary {
            "it" => Some(Self::It),
            _ => Some(Self::En),
        }
    }
}

/// Resolves the OS UI language. Tests are pinned to English so assertions do
/// not depend on the machine locale.
#[must_use]
pub fn system_lang() -> Lang {
    if cfg!(test) {
        return Lang::En;
    }
    system_lang_impl()
}

#[cfg(windows)]
fn system_lang_impl() -> Lang {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetUserDefaultUILanguage() -> u16;
    }
    // SAFETY: the Win32 function takes no arguments and always succeeds.
    let lang_id = unsafe { GetUserDefaultUILanguage() };
    if lang_id & 0x03ff == 0x0010 {
        Lang::It
    } else {
        Lang::En
    }
}

#[cfg(not(windows))]
fn system_lang_impl() -> Lang {
    for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(name)
            && let Some(lang) = Lang::from_locale(&value)
        {
            return lang;
        }
    }
    Lang::En
}

macro_rules! texts {
    ($( $name:ident : $en:literal , $it:literal ; )*) => {
        /// A translatable UI message.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Text {
            $($name),*
        }

        impl Text {
            /// Every message, used by tests to check both translations exist.
            pub const ALL: &'static [Text] = &[$(Text::$name),*];

            /// Returns the message in `lang`.
            #[must_use]
            pub fn get(self, lang: Lang) -> &'static str {
                match (self, lang) {
                    $((Text::$name, Lang::En) => $en, (Text::$name, Lang::It) => $it,)*
                }
            }
        }
    };
}

texts! {
    // Document defaults and chrome.
    UntitledMap: "Untitled map", "Mappa senza titolo";
    CentralIdea: "Central idea", "Idea centrale";
    UntitledNode: "Untitled", "Senza titolo";
    LauncherSubtitle: "Create a map or pick up where you left off.", "Crea una mappa o riprendi da dove eri rimasto.";
    NewMap: "New map · Ctrl+N", "Nuova mappa · Ctrl+N";
    OpenMap: "Open map… · Ctrl+O", "Apri mappa… · Ctrl+O";
    QuickGuide: "Quick guide", "Guida rapida";
    BackToEditor: "Back to editor", "Torna all'editor";
    Recent: "Recent", "Recenti";
    NoRecent: "No recent maps. Open one to get started.", "Nessuna mappa recente. Aprine una per iniziare.";
    RemoveRecentHint: "Remove from recent (the file is not deleted)", "Rimuovi dai recenti (il file non viene eliminato)";
    Unavailable: "unavailable", "non disponibile";

    // Toolbar and menus.
    ToolbarNew: "New map · Ctrl+N", "Nuova mappa · Ctrl+N";
    ToolbarOpen: "Open map · Ctrl+O", "Apri mappa… · Ctrl+O";
    ToolbarSave: "Save · Ctrl+S", "Salva · Ctrl+S";
    ToolbarSaveAs: "Save as · Ctrl+Shift+S", "Salva con nome · Ctrl+Shift+S";
    ExportBusy: "Exporting…", "Esportazione in corso…";
    ExportTooltip: "Export or copy the map", "Esporta o copia la mappa";
    ExportSvg: "Export SVG…", "Esporta SVG…";
    ExportPng: "Export PNG…", "Esporta PNG…";
    ExportPdf: "Export PDF…", "Esporta PDF…";
    ExportPdfHint: "Large maps: multiple A3 pages at a readable scale", "Mappe grandi: più pagine A3 a scala leggibile";
    ExportJpeg: "Export JPEG…", "Esporta JPEG…";
    CopyImage: "Copy as image", "Copia come immagine";
    ToolbarUndo: "Undo · Ctrl+Z", "Annulla · Ctrl+Z";
    ToolbarRedo: "Redo · Ctrl+Shift+Z / Ctrl+Y", "Ripeti · Ctrl+Shift+Z / Ctrl+Y";
    ToolbarFit: "Fit map · F", "Adatta mappa · F";
    ToolbarAi: "AI assistant · Ctrl+Shift+A", "Assistente AI · Ctrl+Shift+A";
    ToolbarSources: "Sources ({0}) · Ctrl+Shift+F", "Fonti ({0}) · Ctrl+Shift+F";
    ToolbarNodePanel: "Node panel · Ctrl+Shift+I", "Pannello nodo · Ctrl+Shift+I";
    LayoutTooltip: "Layout: {0} · click to cycle", "Disposizione: {0} · clic per cambiare";
    ThemeTooltip: "Theme: {0} · click to cycle", "Tema: {0} · clic per cambiare";
    DotGrid: "Dot grid", "Griglia a punti";
    Animations: "Animations", "Animazioni";
    ViewOptions: "View options", "Opzioni vista";
    MenuHome: "Home — recent maps", "Home — mappe recenti";
    MenuSaveAs: "Save as…", "Salva con nome…";
    MenuAssociate: "Associate .mappa files…", "Associa file .mappa…";
    MenuEdit: "Edit", "Modifica";
    EditCopy: "Copy", "Copia";
    EditCut: "Cut", "Taglia";
    EditPaste: "Paste", "Incolla";
    EditDuplicate: "Duplicate", "Duplica";
    EditSelectAll: "Select all (Ctrl+A)", "Seleziona tutto (Ctrl+A)";
    MenuSearch: "Search… (Ctrl+F)", "Cerca… (Ctrl+F)";
    MenuSettings: "Settings…", "Impostazioni…";

    // Settings window.
    SettingsTitle: "Settings", "Impostazioni";
    SettingsSectionAppearance: "Appearance", "Aspetto";
    SettingsTheme: "Default theme", "Tema predefinito";
    SettingsThemeSystem: "Follow system", "Segui il sistema";
    SettingsThemeHelp: "A theme chosen here also applies to the current map; Follow system only affects new maps.", "Un tema scelto qui vale anche per la mappa corrente; Segui il sistema vale solo per le nuove mappe.";
    SettingsSectionView: "View", "Vista";
    SettingsSectionLanguage: "Language", "Lingua";
    SettingsLanguageHelp: "The interface changes immediately.", "L'interfaccia cambia subito.";
    SettingsSectionShortcuts: "Keyboard shortcuts", "Scorciatoie da tastiera";
    ShortcutEditNode: "Edit selected node", "Modifica il nodo selezionato";
    ShortcutAddChild: "Add child", "Aggiungi figlio";
    ShortcutAddSibling: "Add sibling", "Aggiungi fratello";
    ShortcutDeleteBranch: "Delete branch", "Elimina ramo";
    ShortcutUndoRedo: "Undo / redo", "Annulla / ripeti";
    ShortcutSave: "Save / save as", "Salva / salva con nome";
    ShortcutOpenNew: "Open / new map", "Apri / nuova mappa";
    ShortcutFit: "Fit map", "Adatta mappa";
    ShortcutNodePanel: "Node panel", "Pannello nodo";
    ShortcutAi: "AI assistant", "Assistente AI";
    ShortcutSources: "Sources", "Fonti";
    ShortcutSearch: "Search / next / previous match", "Cerca / risultato successivo / precedente";
    ShortcutClipboard: "Copy / cut / paste", "Copia / taglia / incolla";
    ShortcutDuplicate: "Duplicate branch", "Duplica ramo";
    ShortcutSelectAll: "Select all nodes", "Seleziona tutto";
    ShortcutMultiSelect: "Toggle node in selection", "Aggiungi/togli nodo dalla selezione";
    ShortcutSettings: "Open / close settings", "Apri / chiudi impostazioni";
    ShortcutPanZoom: "Pan / zoom", "Sposta / zoom";
    MenuLayout: "Layout", "Disposizione";
    ResetPositions: "Reset automatic positions", "Ripristina posizioni automatiche";
    MenuTheme: "Theme", "Tema";
    MenuLanguage: "Language", "Lingua";
    LanguageSystem: "System", "Sistema";
    LayoutTree: "Tree", "Albero";
    LayoutRadial: "Radial", "Radiale";
    LayoutLogical: "Logical", "Logico";
    LayoutDown: "Top-down", "Dall'alto";
    ThemeLight: "Light", "Chiaro";
    ThemeDark: "Dark", "Scuro";
    ThemePaper: "Paper", "Carta";
    ThemeOcean: "Ocean", "Oceano";

    // Status line and notices.
    StatusNodesOne: "1 node", "1 nodo";
    StatusNodesMany: "{0} nodes", "{0} nodi";
    StatusSaved: "saved", "salvato";
    StatusUnsaved: "unsaved", "non salvato";
    ExportRunning: "Exporting {0}…", "Esportazione {0} in corso…";
    ExportSuccess: "{0} exported successfully", "{0} esportato correttamente";
    ExportFailed: "Export failed: {0}", "Esportazione non riuscita: {0}";
    ExportInterrupted: "Export stopped: worker ended without a result", "Esportazione interrotta: worker terminato senza risultato";
    ExportWorkerPanic: "export interrupted by an internal error", "esportazione interrotta da un errore interno";
    PdfPagesOne: "1 page", "1 pagina";
    PdfPagesMany: "{0} pages ({1}×{2})", "{0} pagine ({1}×{2})";
    PdfReadable: "print-readable text", "testo leggibile a stampa";
    PdfSmall: "small print text", "testo piccolo a stampa";
    PdfOverview: "preview: zoom in or use SVG", "anteprima: ingrandisci o usa SVG";
    PdfNotice: "PDF exported: {0}, scale {1}%, text ~{2} pt — {3}.", "PDF esportato: {0}, scala {1}%, testo ~{2} pt — {3}.";
    ImageCopied: "Image copied to the clipboard", "Immagine copiata negli appunti";
    CopyImageFailed: "Could not copy the image: {0}", "Copia immagine non riuscita: {0}";

    // Node panel.
    NodePanelTitle: "Node", "Nodo";
    NodePanelTitleMulti: "Nodes", "Nodi";
    NodePanelClose: "Close panel · Ctrl+Shift+I", "Chiudi pannello · Ctrl+Shift+I";
    NodePanelEmpty: "Select a node on the map to edit its note, color and branch.", "Seleziona un nodo sulla mappa per modificarne nota, colore e ramo.";
    NodePanelRoot: "Central node", "Nodo centrale";
    NodePanelMore: "+{0} other selected nodes", "+{0} altri nodi selezionati";
    NodePanelNote: "Note", "Nota";
    NodePanelNoteHint: "Write a note for this node…", "Scrivi una nota per questo nodo…";
    NodePanelNoteHelp: "The note is saved in the map but does not appear in the node label.", "La nota viene salvata nella mappa ma non compare nel nodo.";
    NodePanelColor: "Color", "Colore";
    NodePanelColorMulti: "The color applies to all selected nodes.", "Il colore si applica a tutti i nodi selezionati.";
    NodePanelAuto: "Automatic", "Automatico";
    NodePanelAutoHint: "Use the branch color", "Usa il colore del ramo";
    NodePanelCurrentColor: "Current color: {0}", "Colore attuale: {0}";
    NodePanelBranch: "Branch", "Ramo";
    NodePanelExpand: "Expand branch", "Espandi ramo";
    NodePanelCollapse: "Collapse branch", "Piega ramo";
    NodePanelNoChildrenHint: "This node has no child nodes", "Questo nodo non ha sotto-nodi";
    NodePanelNoChildren: "No child nodes", "Nessun sotto-nodo";
    NodePanelChildrenOne: "1 child node", "1 sotto-nodo";
    NodePanelChildrenMany: "{0} child nodes", "{0} sotto-nodi";
    NodePanelChildrenOneHidden: "1 hidden child node", "1 sotto-nodo nascosto";
    NodePanelChildrenManyHidden: "{0} hidden child nodes", "{0} sotto-nodi nascosti";
    NodeTextHint: "Node text", "Testo del nodo";
    NodePanelLink: "Link", "Link";
    NodePanelLinkHint: "https://… or file path", "https://… o percorso file";
    NodePanelLinkHelp: "Opened with the default app. http/https URLs or local paths only.", "Aperto con l'app predefinita. Solo URL http/https o percorsi locali.";
    NodePanelLinks: "Cross-links", "Collegamenti tra rami";
    NodePanelLinksEmpty: "No cross-links for this node.", "Nessun collegamento tra rami per questo nodo.";
    NodePanelAddLink: "Add cross-link", "Aggiungi collegamento";
    NodePanelLinkTarget: "Choose a node…", "Scegli un nodo…";
    NodePanelLinkLabelHint: "Label (optional)", "Etichetta (opzionale)";
    NodePanelAddLinkButton: "Add link", "Aggiungi collegamento";
    NodePanelNoLinkCandidates: "No other node available.", "Nessun altro nodo disponibile.";
    NodePanelRemoveLink: "Remove cross-link", "Rimuovi collegamento";
    LinkNotFound: "Link target not found: {0}", "Destinazione del link non trovata: {0}";
    LinkOpenFailed: "Could not open the link: {0}", "Impossibile aprire il link: {0}";

    // Search bar.
    SearchLabel: "Search", "Cerca";
    SearchHint: "Search nodes and notes…", "Cerca nei nodi e nelle note…";
    SearchNoResults: "No results", "Nessun risultato";
    SearchCount: "{0} of {1}", "{0} di {1}";
    SearchPrev: "Previous result · Shift+Enter", "Risultato precedente · Shift+Enter";
    SearchNext: "Next result · Enter", "Risultato successivo · Enter";
    SearchClose: "Close search · Esc", "Chiudi ricerca · Esc";

    // Sources window.
    SourcesWindowTitle: "Sources", "Fonti";
    SourcesTitle: "Map sources", "Fonti della mappa";
    SourcesSubtitle: "Add PDFs, images or links. They stay references: files are not copied into the .mappa file.", "Aggiungi PDF, immagini o link. Restano riferimenti: i file non vengono copiati nel .mappa.";
    SourcesEmpty: "No sources yet.", "Nessuna fonte ancora.";
    SourcesRemove: "Remove", "Rimuovi";
    SourcesOpen: "Open", "Apri";
    SourcesAddFiles: "Add files…", "Aggiungi file…";
    SourcesFilesHint: "PDFs, images and documents", "PDF, immagini e documenti";
    SourcesAddUrl: "Add URL", "Aggiungi URL";
    SourcesTitleHint: "Title (optional)", "Titolo (opzionale)";
    SourcesAdd: "Add", "Aggiungi";
    SourcesInvalidUrl: "Invalid URL: {0}", "URL non valido: {0}";
    SourcesNotFound: "Source not found: {0}", "Fonte non trovata: {0}";
    SourcesOpenFailed: "Could not open the source: {0}", "Impossibile aprire la fonte: {0}";
    SourcesFilter: "Sources", "Fonti";

    // Dialogs and file errors.
    DialogOpenTitle: "Open a map", "Apri una mappa";
    FilterMaps: "Mappamente maps", "Mappe Mappamente";
    FilterMarkdown: "Markdown, OPML and FreeMind", "Markdown, OPML e FreeMind";
    ExportOpml: "Export OPML…", "Esporta OPML…";
    ExportFreemind: "Export FreeMind…", "Esporta FreeMind…";
    DialogSaveTitle: "Save map", "Salva mappa";
    FilterMapSingle: "Mappamente map", "Mappa Mappamente";
    ErrorOpen: "Could not open {0}: {1}", "Impossibile aprire {0}: {1}";
    ErrorSaveExt: "Save the native format with the .mappa extension", "Salva il formato nativo con estensione .mappa";
    ErrorSave: "Could not save {0}: {1}", "Impossibile salvare {0}: {1}";
    ErrorSaveChanged: "Could not save {0}: the file changed before it could be overwritten", "Impossibile salvare {0}: il file è cambiato prima di poterlo sovrascrivere";
    ErrorSaveConflict: "{0} was modified externally. Save manually to resolve the conflict.", "{0} è stato modificato esternamente. Salva manualmente per risolvere il conflitto.";
    DialogReplaceTitle: "Replace existing file?", "Sostituire il file esistente?";
    DialogReplaceBody: "{0} already exists. Replace it with the current document?", "{0} esiste già. Sostituirlo con il documento corrente?";
    DialogUnsavedTitle: "Unsaved changes", "Modifiche non salvate";
    DialogUnsavedBody: "Discard the unsaved changes?", "Scartare le modifiche non salvate?";
    ErrorSaveDraft: "Could not save the draft: {0}", "Impossibile salvare la bozza: {0}";
    ErrorDraftRestored: "Unsaved draft restored (last edited {0}).", "Bozza non salvata ripristinata (ultima modifica {0}).";
    DialogDraftTitle: "Unsaved draft found", "Trovata bozza non salvata";
    DialogDraftBody: "An unsaved draft (last edited {0}) was found.\n\nYes = restore the draft\nNo = discard it permanently", "È stata trovata una bozza non salvata (ultima modifica {0}).\n\nSì = ripristina la bozza\nNo = eliminala definitivamente";
    DialogRecoveryTitle: "Recover unsaved changes?", "Recuperare le modifiche non salvate?";
    DialogRecoveryBody: "A newer recovery snapshot was found for {0}.\n\nIt was saved {1} because Mappamente did not shut down cleanly. Restore it?", "È stato trovato uno snapshot di recupero più recente per {0}.\n\nÈ stato salvato {1} perché Mappamente non è stato chiuso correttamente. Ripristinarlo?";
    ErrorRecovered: "Recovered unsaved changes saved {0}.", "Modifiche non salvate recuperate, salvate {0}.";
    WatcherError: "File watcher error: {0}", "Errore del monitoraggio file: {0}";
    ErrorCheck: "Could not check {0}: {1}", "Impossibile controllare {0}: {1}";
    StatusReloaded: "{0} was updated externally and reloaded.", "{0} è stato aggiornato esternamente e ricaricato.";
    StatusDeleted: "{0} was deleted or renamed externally. Save to keep your changes.", "{0} è stato eliminato o rinominato esternamente. Salva per conservare le modifiche.";
    ErrorReload: "Could not reload {0}: {1}", "Impossibile ricaricare {0}: {1}";
    DialogConflictTitle: "External changes detected", "Rilevate modifiche esterne";
    DialogConflictBody: "{0} was modified externally while you had unsaved changes.\n\nYes = Reload the external version (lose local changes)\nNo = Keep your local version\nCancel = Save your version under a new name", "{0} è stato modificato esternamente mentre avevi modifiche non salvate.\n\nSì = Ricarica la versione esterna (perdi le modifiche locali)\nNo = Mantieni la tua versione locale\nAnnulla = Salva la tua versione con un altro nome";
    ErrorConflictKept: "{0} was modified externally. Your local changes are kept; use Save As to preserve them.", "{0} è stato modificato esternamente. Le modifiche locali sono conservate; usa Salva con nome per salvarle.";
    ErrorRootDelete: "The root node cannot be deleted", "Il nodo centrale non può essere eliminato";
    ErrorRootCut: "The root node cannot be cut.", "Il nodo centrale non può essere tagliato.";
    TheFileLower: "the file", "il file";
    TheFileCap: "The file", "Il file";
    TheOpenFile: "The open file", "Il file aperto";
    AgeJustNow: "just now", "proprio ora";
    AgeMinutesOne: "1 minute ago", "1 minuto fa";
    AgeMinutesMany: "{0} minutes ago", "{0} minuti fa";
    AgeHoursOne: "1 hour ago", "1 ora fa";
    AgeHoursMany: "{0} hours ago", "{0} ore fa";
    AgeDaysOne: "1 day ago", "1 giorno fa";
    AgeDaysMany: "{0} days ago", "{0} giorni fa";

    // AI integration messages emitted by the GUI.
    AiMapChangedEdit: "The map changed after the preview: confirmation refused. No changes applied.", "La mappa è cambiata dopo l'anteprima: conferma rifiutata. Nessuna modifica applicata.";
    AiInvalidChanges: "The AI proposed invalid changes: {0}", "L'AI ha proposto modifiche non valide: {0}";
    AiMapChangedNew: "The map changed after the preview: creation refused. No changes applied.", "La mappa è cambiata dopo l'anteprima: creazione rifiutata. Nessuna modifica applicata.";
    AiSaveCancelled: "Creation cancelled: save the current document before proceeding.", "Creazione annullata: salva il documento corrente prima di procedere.";
    AiMapChangedDuringSave: "The map changed during saving: creation refused.", "La mappa è cambiata durante il salvataggio: creazione rifiutata.";
    AiReplaceRefused: "Replacement refused: {0}", "Sostituzione rifiutata: {0}";

    // Windows file association dialog.
    AssocDoneTitle: "Mappamente", "Mappamente";
    AssocDoneBody: "Done: .mappa files now open with Mappamente.\n\nIf Explorer does not refresh the icon immediately, restart Windows Explorer.", "Fatto: i file .mappa ora si aprono con Mappamente.\n\nSe Explorer non aggiorna subito l'icona, riavvia Esplora risorse.";
    AssocFailed: "Could not associate .mappa files: {0}", "Impossibile associare i file .mappa: {0}";

    // Quick guide map.
    GuideTitle: "Welcome to Mappamente", "Benvenuto in Mappamente";
    GuideRoot: "Mappamente", "Mappamente";
    GuideCreate: "Create", "Crea";
    GuideCreateChild: "Tab: add a child", "Tab: aggiungi un figlio";
    GuideCreateSibling: "Enter: add a sibling", "Invio: aggiungi un fratello";
    GuideCreateEdit: "Double-click: edit text", "Doppio clic: modifica il testo";
    GuideNavigate: "Navigate", "Naviga";
    GuideNavigatePan: "Drag the canvas to pan", "Trascina lo sfondo per spostarti";
    GuideNavigateZoom: "Scroll to zoom", "Scorri per lo zoom";
    GuideNavigateFit: "Fit to frame everything", "Adatta per inquadrare tutto";
    GuideOrganize: "Organize", "Organizza";
    GuideOrganizeMove: "Drag a node to move it", "Trascina un nodo per spostarlo";
    GuideOrganizeReparent: "Drop it on another to reparent", "Rilascialo su un altro per riagganciarlo";
    GuideOrganizeDelete: "Delete removes a branch", "Canc elimina un ramo";
    GuideFiles: "Files", "File";
    GuideFilesNative: "Native .mappa JSON", ".mappa JSON nativo";
    GuideFilesAtomic: "Atomic saves", "Salvataggi atomici";
    GuideFilesMarkdown: "Markdown import", "Importazione Markdown";
    GuideNext: "Next", "Prossimi passi";
    GuideNextMcp: "MCP server", "Server MCP";
    GuideNextAi: "AI panel", "Pannello AI";
    GuideNextLayouts: "More layouts", "Altri layout";

    // AI panel.
    AiWelcome: "Hi! I can create, reorganize or rewrite the map. I always show a preview: changes are applied only after you confirm.", "Ciao! Posso creare, riordinare o riscrivere la mappa. Ti mostro sempre un'anteprima: le modifiche si applicano solo se confermi.";
    AiModeEdit: "Edit", "Modifica";
    AiModeNewDocument: "New document", "Nuovo documento";
    AiModeReplaceDocument: "Replace", "Sostituisci";
    AiModeEditHelp: "Edit the current map with a preview.", "Modifica la mappa corrente con un'anteprima.";
    AiModeNewHelp: "Generate a new map from a blank document.", "Genera una nuova mappa da un documento vuoto.";
    AiModeReplaceHelp: "Generate a new map and replace the current one.", "Genera una nuova mappa e sostituisci quella corrente.";
    AiApplied: "{0} actions applied · Ctrl+Z to undo", "{0} azioni applicate · Ctrl+Z per annullare";
    AiNewCreated: "New document created. The previous map is unchanged.", "Nuovo documento creato. La mappa precedente è rimasta invariata.";
    AiReplaced: "Document replaced. The previous history is no longer active.", "Documento sostituito. La cronologia precedente non è più attiva.";
    AiEditApplied: "Edit applied.", "Modifica applicata.";
    AiPreviewRejected: "Preview rejected: the map was not modified.", "Anteprima rifiutata: la mappa non è stata modificata.";
    AiPreviewStale: "Invalid preview: the map changed. Generate a new preview.", "Anteprima non valida: la mappa è cambiata. Genera una nuova anteprima.";
    AiPreviewChanged: "The map changed after the preview: confirmation refused. No changes applied.", "La mappa è cambiata dopo l'anteprima: conferma rifiutata. Nessuna modifica applicata.";
    AiPanelTitle: "AI assistant", "Assistente AI";
    AiNewChat: "New chat", "Nuova chat";
    AiSubtitle: "Create and reorganize the map with natural language.", "Crea e riordina la mappa con il linguaggio naturale.";
    AiProviderModel: "Provider and model", "Provider e modello";
    AiModel: "Model", "Modello";
    AiLoadModels: "Load models", "Carica modelli";
    AiLoadingModels: "Fetching models from the provider.", "Recupero i modelli dal provider.";
    AiChooseModel: "Choose among {0} available models", "Scegli tra i {0} modelli disponibili";
    AiBaseUrl: "Base URL", "Base URL";
    AiApiKey: "API key", "API key";
    AiPasteKey: "paste the key", "incolla la chiave";
    AiSave: "Save", "Salva";
    AiRemove: "Remove", "Rimuovi";
    AiKeySession: "Key entered for this session (not saved yet).", "Chiave inserita per questa sessione (non ancora salvata).";
    AiKeyKeyring: "Key saved in the system keyring.", "Chiave salvata nel keyring di sistema.";
    AiKeyEnv: "Key read from {0}.", "Chiave letta da {0}.";
    AiKeyMissing: "No key: enter it or set {0}.", "Nessuna chiave: inseriscila o imposta {0}.";
    AiKeyNotNeeded: "No key needed for this provider.", "Nessuna chiave necessaria per questo provider.";
    AiPrivacy: "The current map is sent to the selected provider. Keys are never written to .mappa files.", "La mappa corrente viene inviata al provider scelto. Le chiavi non vengono scritte nei file .mappa.";
    AiWaiting: "Waiting for the provider.", "In attesa del provider.";
    AiCancel: "Cancel", "Annulla";
    AiRetry: "Retry", "Riprova";
    AiCancelled: "Request cancelled.", "Richiesta annullata.";
    AiPreviewEdits: "Proposed changes preview", "Anteprima modifiche proposte";
    AiPreviewNew: "New document preview", "Anteprima nuovo documento";
    AiPreviewReplace: "Document replacement preview", "Anteprima sostituzione documento";
    AiPreviewCounts: "Added {0} · Changed {1} · Moved {2} · Deleted {3} · Other {4}", "Aggiunti {0} · Modificati {1} · Spostati {2} · Eliminati {3} · Altri {4}";
    AiPreviewDestructive: "Warning: {0} destructive deletion(s)", "Attenzione: {0} eliminazione/i distruttive";
    AiNoChanges: "No changes", "Nessuna modifica";
    AiConfirmEdits: "Confirm changes", "Conferma modifiche";
    AiCreateDocument: "Create document", "Crea documento";
    AiReplace: "Replace", "Sostituisci";
    AiReject: "Reject", "Rifiuta";
    AiKeepUnchanged: "The current document stays unchanged until you confirm.", "Il documento corrente resta invariato finché non confermi.";
    AiReplaceAfterConfirm: "Replacement happens only after this confirmation.", "La sostituzione avviene solo dopo questa conferma.";
    AiComposerHint: "Ask for a map change… (Ctrl+Enter to send)", "Chiedi una modifica alla mappa… (Ctrl+Invio per inviare)";
    AiSend: "Send", "Invia";
    AiTokens: "tokens: {0} in / {1} out", "token: {0} in / {1} out";
    AiMessageTooLong: "the message is too long (maximum {0} characters)", "il messaggio è troppo lungo (massimo {0} caratteri)";
    AiResponseIgnored: "AI response ignored: the document changed during the request.", "Risposta AI ignorata: il documento è cambiato durante la richiesta.";
    AiWorkerStopped: "the AI worker stopped without a response", "il worker AI si è fermato senza risposta";
    AiNoMapChange: "(no change)", "(nessuna modifica)";
    AiNoMapChanges: "No changes to the map.", "Nessuna modifica alla mappa.";
    AiPreviewReady: "Preview ready: {0} proposed changes. Confirm or reject.", "Anteprima pronta: {0} modifiche proposte. Conferma o rifiuta.";
    AiModelsWorkerStopped: "the model list worker stopped without a response", "il worker della lista modelli si è fermato senza risposta";
    AiNoUsableModels: "the provider returned no usable models.", "il provider non ha restituito modelli utilizzabili.";
    AiChangeAdded: "Added", "Aggiunto";
    AiChangeModified: "Changed", "Modificato";
    AiChangeMoved: "Moved", "Spostato";
    AiChangeDeleted: "Deleted", "Eliminato";
    AiChangeGeneral: "General", "Generale";
    AiChangeLinkAdded: "Link added", "Collegamento aggiunto";
    AiChangeLinkRemoved: "Link removed", "Collegamento rimosso";
    AiChangeLinkUpdated: "Link updated", "Collegamento aggiornato";
    AiChangeIn: "{0} → in {1}", "{0} → in {1}";
    AiChangeField: "{0} → {1}: {2} → {3}", "{0} → {1}: {2} → {3}";
    AiChangeMoveFromTo: "{0} → from {1}[{2}] to {3}[{4}]", "{0} → da {1}[{2}] a {3}[{4}]";
    AiChangeDeletedItem: "{0} ({1}) → destructive", "{0} ({1}) → distruttivo";
    AiChangeFieldValue: "{0}: {1} → {2}", "{0}: {1} → {2}";
    AiErrorPrefix: "Error: {0}", "Errore: {0}";
    AiYou: "You", "Tu";
    AiAssistant: "AI", "AI";
}

/// Replaces `{0}`, `{1}`, ... placeholders in `text` with `args`.
#[must_use]
pub fn fill(lang: Lang, text: Text, args: &[&str]) -> String {
    let mut out = text.get(lang).to_owned();
    for (index, arg) in args.iter().enumerate() {
        out = out.replace(&format!("{{{index}}}"), arg);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_has_both_translations() {
        for text in Text::ALL {
            let en = text.get(Lang::En);
            let it = text.get(Lang::It);
            assert!(!en.trim().is_empty(), "{text:?} has empty English");
            assert!(!it.trim().is_empty(), "{text:?} has empty Italian");
        }
    }

    #[test]
    fn locale_parsing_maps_italian_and_defaults_to_english() {
        assert_eq!(Lang::from_locale("it_IT.UTF-8"), Some(Lang::It));
        assert_eq!(Lang::from_locale("it-IT"), Some(Lang::It));
        assert_eq!(Lang::from_locale("en_US.UTF-8"), Some(Lang::En));
        assert_eq!(Lang::from_locale("fr_FR"), Some(Lang::En));
        assert_eq!(Lang::from_locale("C"), None);
        assert_eq!(Lang::from_locale("POSIX"), None);
        assert_eq!(Lang::from_locale(""), None);
    }

    #[test]
    fn fill_replaces_positional_placeholders() {
        let text = fill(Lang::En, Text::SearchCount, &["2", "5"]);
        assert_eq!(text, "2 of 5");
        let text = fill(Lang::It, Text::SearchCount, &["2", "5"]);
        assert_eq!(text, "2 di 5");
    }
}
