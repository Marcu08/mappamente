# Changelog

All notable changes to Mappamente are documented here.

## [0.7.0] - 2026-12-31

### Added

- **Cross-branch links**: the reserved `links` field is now a full feature.
  Nodes can be connected with an optional label (up to 500 characters, distinct
  existing endpoints, unique pairs). Links render as dashed accent curves with
  label pills on the canvas and in SVG export, are edited from the node panel
  (add, relabel, remove), and survive unrelated node edits while removed
  subtrees purge their links.
- **Cross-link MCP and AI support**: new MCP tools `add_link`, `remove_link`
  and `set_link_label`; `get_map` and mutation responses include a `links`
  array; the AI assistant can use `add_cross_link`, `remove_cross_link` and
  `set_cross_link_label` with preview diff entries.
- **Cancellable AI requests**: a **Cancel** button stops streaming responses at
  the next read or SSE event and ignores late results, including OpenCode local
  responses.
- **AI retry**: failed or cancelled requests show **Retry**, which re-sends the
  last request and mode without duplicating the user message.
- **Persisted AI session**: the selected provider, base URL, model, mode and chat
  transcript are saved to `ai.json` in the user config directory and restored on
  restart. API keys remain in the OS keyring/environment and are never written to
  the file.
- **Shared tool registry (`mappamente-tools`)**: map actions, previews,
  execution limits, prompt examples and the native AI tool schema now live in
  one crate used by both the AI panel and the MCP server. MCP adds an atomic
  `apply_actions` tool with the same schema as `apply_map_plan`.
- **Repeatable Windows GUI smoke test**: `scripts/gui-smoke.ps1` runs real CLI
  OPML/FreeMind round trips, launches the desktop app, captures canvas and AI
  panel screenshots, checks non-blank rendering and verifies a clean close.

### Changed

- MCP mutation handlers (`add_node`, `add_subtree_from_markdown`, `update_node`,
  `move_node`, `delete_node`, `set_layout`, cross-link tools) now execute through
  the shared action layer instead of duplicating edit logic.
- The AI system prompt action examples and provider tool schema are generated
  from the shared registry; MCP now exposes 14 tools.
- `json` maps continue to be schema version 1; `links` remains optional and is
  omitted when empty.

## [0.6.0] - 2026-12-31

### Added

- **OPML 2.0 import/export**: maps convert to and from `<opml version="2.0">`
  files with nested `<outline>` trees. The document title lives in
  `<head><title>`, notes and links round-trip through `_note` and `_link`
  attributes, a single top-level outline becomes the root, and multiple
  top-level outlines are wrapped under a synthetic root. Available in the GUI
  open filter and export menu, the `convert` CLI command and the MCP `export`
  tool.
- **FreeMind `.mm` import/export**: reads and writes `<map version="1.0.1">`
  with `TEXT`, `COLOR`, `FOLDED` and `LINK` attributes plus
  `<richcontent TYPE="NOTE">` notes (flattened to plain text on import).
  Available in the GUI open filter and export menu, the `convert` CLI command
  and the MCP `export` tool.
- **Streaming AI responses**: OpenAI-compatible and Anthropic providers stream
  server-sent events; the assistant panel shows the reply as it grows while
  the preview is still built from the complete validated plan. OpenCode local
  and servers without SSE keep the non-streaming fallback.
- **Native AI tool calling**: OpenAI-compatible and Anthropic requests offer an
  `apply_map_plan` tool with the full map-action schema and parse tool calls
  back into the existing preview workflow, keeping JSON-in-content plans as a
  fallback.
- **AI link editing**: new `set_node_link` map action (with preview support,
  validation and prompt instructions) lets the assistant attach, change or
  clear node links using the same `http`/`https` or local-path rules as the
  node panel.

### Changed

- Imported text formats (Markdown, OPML and FreeMind) share content-hash
  revision tracking, skip autosave over the source file and require an explicit
  native Save As.
- MCP `export` accepts `opml` and `freemind` formats in addition to `svg`,
  `markdown` and `mappa`.

## [0.5.0] - 2026-12-31

### Added

- **Untitled draft recovery**: new maps that have not been saved yet write an
  autosaved draft to `draft.mappa` in the user config directory, including
  uncommitted inline text. On the next start Mappamente offers to restore it;
  the draft is removed after a successful Save/Save As or an explicit discard.
- **Node inspector panel**: the toolbar sliders button (`Ctrl+Shift+I`) opens a
  panel for the selected node with its note, eight accent color swatches plus
  automatic reset, and fold/unfold for the branch. Notes are saved in `.mappa`,
  shared with MCP/AI, and marked by a small dot on the canvas.
- **Branch clipboard**: copy, cut, paste and duplicate subtrees (`Ctrl+C`,
  `Ctrl+X`, `Ctrl+V`, `Ctrl+D` and the **⋯** menu). Copies receive fresh IDs,
  preserve notes/colors/collapsed state, clear manual positions, expand a
  folded paste target, and commit as one undo step; the root cannot be cut.
- **Search bar**: `Ctrl+F` searches node labels and notes case-insensitively,
  highlights matches on the canvas, reports `1 di N` / `Nessun risultato`, and
  navigates with `Enter`/`Shift+Enter` or `F3`/`Shift+F3`, expanding folded
  ancestors and centring the view on the match.
- **Drag sibling reorder**: dropping on the outer bands of a node inserts the
  dragged branch before/after it as a sibling with a drawn insertion line; the
  central band keeps reparenting as a child with a highlight ring, expanding a
  folded target. No-op drops leave history untouched.
- **Multi-selection**: `Ctrl+click`/`Shift+click` toggles nodes and `Ctrl+A`
  selects all; selected groups can be dragged, colored from the node panel,
  copied, cut, pasted, duplicated and deleted in one undo step. Only root-most
  selected branches are moved/copied; hidden descendants are pruned on collapse
  or delete.
- **UI localization (English / Italian)**: all user-facing strings live in a
  typed `i18n` catalogue with English and Italian translations. The UI follows
  the OS locale and can be switched from **⋯ → Language → System / Italiano /
  English**; the choice is stored in `ui.conf`.
- **PNG export and Copy as image**: the export menu adds `Export PNG…` (lossless
  raster at the same bounded 2× size as JPEG) and `Copy as image`, which renders
  the map to RGBA and puts it on the system clipboard through `arboard`.
- **Clickable node links**: optional `link` field on nodes (`http`/`https` URL
  or local path, validated, 4,096 characters max, other schemes rejected). The
  node panel edits/opens/removes the link, nodes with a link show a clickable
  arrow badge on the canvas that opens the target with the system default app,
  and the MCP `update_node` tool accepts the same field. `.mappa` stays schema
  version 1 because the field is optional and omitted when absent.
- **Settings window**: `Ctrl+,` (or **⋯ → Settings…**) opens a single window
  with default theme (including follow-system), dot grid, animations, UI
  language and a localized keyboard-shortcut reference. Changes apply
  immediately and persist in `ui.conf`.
- **Canvas fold handle**: every branching node shows a screen-space circular
  handle on its right edge; clicking it collapses or expands the branch
  (plus/minus glyph, accent fill when folded, pointing-hand cursor) without
  opening the node panel. The old collapsed-only dot and the note indicator
  were moved so the handle never covers them.
- **Distribution**: `packaging/windows/mappamente.iss` (per-user Inno Setup
  installer with shortcuts and `.mappa` association),
  `packaging/macos/build-app.sh` + `Info.plist.in` (`.app` with `.icns`,
  document type, ad-hoc or Developer ID signing, optional notarisation, ZIP and
  DMG), and `packaging/linux/build-deb.sh` + `.desktop`/MIME files (`.deb`
  package). CI builds all packages, supports optional Authenticode/macOS/GPG
  signing secrets, and a new `release` job publishes a GitHub Release with
  `SHA256SUMS.txt` when a `v*` tag is pushed.

## [0.4.0] - 2026-12-03

### Added

- **AI document modes**: the assistant panel now distinguishes **Modifica**
  (incremental preview applied to the live document), **Nuovo documento**
  (generate an independent document from a blank base) and **Sostituisci**
  (generate a replacement while preserving the current path). All three modes
  require an explicit preview confirmation.
- **Safer replacement lifecycle**: ReplaceDocument keeps the original path,
  watcher and revision tracking, leaves the new content dirty, and suspends
  autosave until an explicit Save/Save As.
- **Preview safety**: document previews carry the source-document snapshot;
  edits, undo/redo or a save/reload make the preview stale and its confirmation
  is rejected.
- **PDF end-to-end coverage** for a real 2340×1212 drawing and explicit
  fail-closed behaviour when extreme geometry cannot be rendered at a readable
  scale within the page limit.
- **AI response size limit**: provider chat and model-list bodies are capped at
  8 MiB with an explicit error, independent of `Content-Length`.
- **Recovery revision tracking**: a recovered document records the disk
  revision it was based on, stays dirty, and does not autosave over a file that
  changed while the recovery prompt was open.
- **Idle external-change detection**: a slow heartbeat runs the existing
  watcher/revision poll while a document is open, so an external edit is
  surfaced without requiring mouse or keyboard input.
- **Responsive AI panel and toolbar**: provider form and transcript share one
  scroll area; the composer remains fixed; the toolbar wraps at the minimum
  window size instead of painting over the AI panel.

### Changed

- Release identity is **0.4.0** across the workspace; the README and this
  changelog describe the implemented 0.4.0 behaviour.
- AI previews are always confirmed explicitly. Edit remains one undoable step;
  NewDocument and ReplaceDocument are document-level operations that start a
  fresh editor history.
- Atomic external saves are treated as content changes when the target still
  exists, avoiding a spurious "deleted or renamed" message during a rename.
- The lockfile updates the yanked `pin-project-lite` 0.2.18 to 0.2.19 and moves
  the workspace package versions to 0.4.0. It records new deep-JSON runtime
  support (`serde_stacker` with its `stacker`/`psm` chain and the `serde_json`
  `unbounded_depth` feature) and the benchmark-only `criterion` stack
  (`plotters`, `rayon`, `tinytemplate`, ...). No other existing runtime
  dependency was upgraded. The remaining `cargo audit` warnings are transitive
  unmaintained crates with no fixed upgrade available.
- The Windows archive contract now includes the desktop app, CLI, MCP server,
  the shipped icon and an icon embedded in `mappamente-desktop.exe` before
  archiving, plus the linked documentation paths; source-tree helper scripts
  are excluded. Packaging fails if the PE icon resources are missing. Windows
  archives document the Microsoft Visual C++ runtime requirement separately
  from the bundled files.
- Windows was verified locally. Linux tests, build and packaging were verified
  on Ubuntu 26.04.1 in WSL2 (GUI only with software rendering); macOS was not
  verified. The GitHub Actions workflow has not run on this candidate because
  no push was performed.

### Fixed

- PDF export no longer produces apparently valid but empty/illegible documents
  for unrepresentable geometry; a failed export leaves the previous PDF intact.
- NewDocument no longer discards a dirty document: the normal Save/Save As path
  runs first, and cancellation or failure aborts the document switch.
- ReplaceDocument no longer loses the path or silently overwrites an externally
  modified file.
- Stale document previews can no longer be applied after the source changes.
- Export worker panics become a user-visible error with a repaint instead of
  leaving the UI in `Running`.
- Recovery no longer shows an immediate false external conflict or autosaves
  the recovered content before the user reviews it.
- The AI panel no longer clips provider fields or preview confirmation buttons
  at 1000×600/125% and 720×480; the toolbar no longer overlaps the panel.
- AI responses over the size limit produce an error and no preview.
- Markdown load and reload hash and parse the same bytes, so the recorded
  revision always describes the loaded document. A 30-second forced hash also
  covers changes that preserve size and timestamp when the watcher misses an
  event.

### Security

- Provider response bodies are limited to 8 MiB even when `Content-Length` is
  missing, chunked or incorrect; reading stops at the limit.
- API keys remain in the OS credential store or environment and are never
  written to map files or logs.
- CI pins every external GitHub Action to a verified commit SHA and checkout
  does not persist credentials.

## [0.3.0] - 2026-11-29

### Added

- **Home launcher**: a first-run Home screen with *Nuova mappa*, *Apri mappa*,
  *Guida rapida* and a **Recenti** section. The editor stays in memory while the
  Home is visible, so unsaved work is never discarded; Esc returns to the editor.
- **Recent documents**: up to 12 paths in `recent.json` in the user config
  directory, deduplicated and newest-first. Removed or moved files stay as
  *non disponibile* and can be removed without deleting the document.
- AI panel: **Carica modelli** fetches the model list from the selected provider
  with the current API key and shows it in a dropdown, with display names when
  the provider reports them. The model field still accepts a manual id.
- AI provider clients: `ProviderClient::models` and `models_endpoint` for
  OpenAI-compatible and Anthropic providers, plus tests for auth headers and
  response parsing.
- Map sources: attach PDFs, images, documents or URLs (title + location) from
  the **Fonti** window (Ctrl+Shift+F), open them with the system default app and
  remove them. Sources are stored in `.mappa` as references; files are never
  copied or uploaded.
- Windows: the GUI refreshes the per-user `.mappa` file association on startup
  (`HKCU\Software\Classes`, no admin rights), pointing it at the executable that
  was launched. Double-clicking a saved map now opens Mappamente; the **⋯** menu
  also exposes **Associa file .mappa…**. The console binary also accepts a bare
  file path so the association works whichever binary was launched.
- Layout: new **down** mode (`LayoutKind::Down`) arranges the tree from top to
  bottom. It is available in the toolbar layout cycle, the view menu, the CLI
  (`--layout down`) and the MCP/AI layout arguments.
- Export: toolbar export icon with **SVG**, **PDF** and **JPEG** output. PDF keeps
  selectable text; large maps are tiled on A3 landscape pages (at most 32). JPEG
  is rendered at 2×. All three formats share the core layout and palettes.

### Changed

- Home is responsive: a centred column, wrapping action buttons and vertical
  scrolling; recent entries use a card with the title and a separate metadata
  line. Window titles keep the dirty asterisk while the Home is visible.
- The AI prompt now sends map data as delimited untrusted user data, separate
  from the system instructions, and includes cross-links and source metadata.
  The context limit now measures the complete prompt instead of the outline only.
- Layout changes clear manual position overrides, with a view-menu action to
  restore automatic positions without changing the layout.
- Documentation and architecture notes were updated for recent documents and
  the export/watcher/association modules.
- **Compatibility note:** `.mappa` remains schema version 1 and 0.2.0 documents
  still load. Opening a 0.3.0 document that uses the new `down` layout in an
  older 0.2.0 build may fail or lose that property; downgrade only after
  switching such documents back to a pre-0.3.0 layout.

### Fixed

- Recovery messages showed an absolute Unix timestamp as an age ("20783 days
  ago"); now report the correct relative time. Recovery is also offered when the
  saved file is missing, and snapshots include text typed but not yet committed.
- Removing a node with cross-links left dangling links and made the document
  impossible to save; links in the removed subtree are now purged.
- Autosave on Home continues independently of editor visibility, records failed
  attempts to avoid retrying every frame, and no longer loses the dirty marker.
- Save As updates the current path and recent list only after a successful save;
  failed writes leave the document, path and recent list unchanged.
- AI plans are parsed from the first complete JSON value; trailing prose, a
  duplicated closing brace or a second JSON object no longer fail parsing.
- Extreme maps no longer bypass the 32-page PDF limit or the 16,384 px JPEG side
  limit. The Windows file association works with both the desktop and CLI binary.

### Security

- Map text, titles, notes and source metadata are escaped so they cannot break
  out of the `<untrusted_map_data>` block or act as system instructions; links are
  included in the bounded context.
- AI plans are limited to 100 actions, 2,000 created nodes, 8 delete actions and
  at most 10% of the map (64 nodes) removed per turn; budgets are checked before
  any mutation and failures roll back the whole plan.
- MCP mutations re-check symlinks under the advisory lock and enforce the 5 MiB
  file-size limit; the TOCTOU race in path resolution was removed without
  weakening symlink confinement.
- Atomic saves, advisory locks and compare-and-save remain the only write paths
  for `.mappa` documents, including Save As and autosave on the Home screen.

## [0.2.0] - 2026-11-25

### Added

- **Reliable persistence:**
  - Autosave in the GUI after a short idle delay; saves are skipped when the
    document is clean or has no path.
  - Crash-recovery snapshots written while a document is dirty; the next open
    offers to restore a newer snapshot instead of silently replacing the saved
    file.
  - Recovery metadata tracks the original path and the saved `modified_at`, so
    outdated or invalid recovery files are ignored automatically.
  - Recovery is also offered when the original saved file is missing.
- **GUI/MCP synchronization:**
  - The GUI watches the open `.mappa` file and auto-reloads external changes
    when there are no local unsaved changes.
  - When external changes conflict with local unsaved edits, a dialog lets the
    user reload the file, keep the local version, or save local changes under a
    new name.
  - "Keep Local" records the ignored disk revision so autosave and later saves
    cannot silently overwrite the external version.
  - Save As uses atomic compare-and-save with an empty expected revision, so an
    existing destination cannot be silently overwritten and a destination created
    by another process between the check and the write is still detected.
  - Deleted or renamed files are surfaced in the status line.
  - File watcher stops the previous watch when switching paths and cleans up on
    drop.
- **Concurrency and conflict protection:**
  - Advisory file locking (`fs2`) on every map read and write in
    `mappamente-core`.
  - The MCP server holds the lock across the entire read-check-write mutation,
    eliminating the check-then-write race.
  - `expected_modified_at` still returns a clear `modified_at_mismatch` error for
    stale MCP clients.
  - New core helpers: `io::json::modified_at`, `io::lock::FileLock`,
    `io::recovery::write_recovery` / `read_recovery` / `cleanup_recovery`.
  - New GUI module: `file_watch::FileWatcher` backed by `notify`.
- Core: transactional `MindMap::edit`, `outline_with_ids`, Markdown subtree
  insertion with fresh ids, JSON migration hook and a 5 MiB map-file limit.
- `mappamente-mcp`: stdio MCP server with sandboxed `--dir`, ten map tools,
  optimistic concurrency via `modified_at`/`expected_modified_at`, atomic
  writes, advisory locking and tool-level errors.
- AI assistant side panel with OpenAI, Anthropic, OpenCode Console/Go/local,
  OpenRouter, Groq, DeepSeek, Mistral, Gemini, xAI, Ollama, LM Studio and custom
  OpenAI-compatible providers. Keys use the OS keyring with environment
  fallbacks; returned JSON actions are applied to the live canvas in one undo
  step.
- AI: new **OpenCode Go** provider preset for Go / Go Plus subscriptions
  (`https://opencode.ai/inference/go/openai/v1`) with the required stable
  `x-opencode-session` header. A Console 402 insufficient-balance error now
  explains that Go keys belong on the OpenCode Go provider instead.
- Visual redesign: semantic style tokens, a floating vector-icon toolbar with
  symmetric 24×24 glyphs, pill nodes with a curated accent and eight branch
  hues, branch-coloured Bézier connectors, an adaptive dot grid, animated
  selection/hover/fit, a minimal status line and a restyled AI panel with
  collapsed provider settings.
- User-local preferences for theme, grid and motion in the platform config
  directory; new/welcome maps follow the OS theme by default.
- Optional portable install: `install-shortcut.ps1 -Destination <folder>
  -Portable` copies `Mappamente.exe`, embeds the application icon into it and
  creates an icon shortcut next to it.
- SVG export now shares the branch palette, readable text colors and pill
  geometry with the canvas.
- README, design notes, file-format, architecture and decision documentation
  updates.

### Changed

- Release profile no longer aborts on panic, so the long-running MCP server and
  future tool loops can unwind.
- 176 tests, including persistence, locking, concurrent-write, file-watcher,
  recovery, Save As safety and local mock HTTP coverage for all three AI
  protocols.

### Visual changes

- Toolbar icons are drawn on a 24×24 logical grid so every glyph is symmetric,
  straight and balanced; the icon canvas is larger and the stroke is slightly
  heavier for better readability at toolbar size.  Save, Save As and the AI
  assistant icons were refined to be immediately readable.
- Node labels are vertically centered using real font metrics instead of a fixed
  line height, so single-line and wrapped text both sit cleanly inside pills.
- Trackpad pinch-to-zoom now zooms the canvas in addition to the scroll-wheel
  zoom; both zoom toward the pointer position.
- The window title dirty marker is unchanged; the bottom status line now shows
  only file state, zoom and node count.
- Layout and theme remain document properties; switching them still participates
  in undo and is saved with the map.
- SVG output changed consciously: node fills, branch-colored edges, text
  contrast and radii now match the redesigned canvas. The `.mappa` schema is
  unchanged.

## [0.1.0] - 2026-11-25

First public version.

### Added

- Native editing canvas built with `egui`/`eframe`:
  - inline node text editing with `F2` or double-click;
  - `Tab` adds a child, `Enter` inserts a sibling, `Delete` removes a branch;
  - drag to move a node or reparent it onto another node;
  - pan, zoom and fit-to-view;
  - layout (`tree`, `radial`, `logical`) and theme (`dark`, `light`, `paper`,
    `ocean`) switching, persisted in the document;
  - undo/redo with transactions and coalesced drags;
  - open/save/save-as, drag & drop, unsaved-change guard and window icon.
- Headless CLI: `new`, `convert`, `render`, `gui`.
- Markdown outline import/export.
- Standalone SVG export with shared layout, palettes, shadows and wrapped text.
- Core model with short stable IDs, atomic JSON persistence, schema validation
  and forward-compatible loading.
- Deterministic layouts with overlap guarantees, tested on 1,111 nodes.
- Desktop/Start Menu shortcut installer with a custom icon.
- CI for Linux, Windows and macOS; 88 tests; fmt, clippy and rustdoc checks.

### Known limitations

- No autosave, notes/colors editing UI or collapse toggle in the canvas yet.
- OPML, FreeMind, PNG and PDF are not implemented.
- MCP server and AI panel are planned for later milestones.
- Windows binaries are the only pre-built release artifacts; other platforms
  build from source.

[0.5.0]: https://github.com/Marcu08/mappamente/releases/tag/v0.5.0
[0.4.0]: https://github.com/Marcu08/mappamente/releases/tag/v0.4.0
[0.3.0]: https://github.com/Marcu08/mappamente/releases/tag/v0.3.0
[0.2.0]: https://github.com/Marcu08/mappamente/releases/tag/v0.2.0
[0.1.0]: https://github.com/Marcu08/mappamente/releases/tag/v0.1.0
