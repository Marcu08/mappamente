<div align="center">

<img src="docs/logo.svg" width="96" alt="Mappamente logo">

# Mappamente

**Mind maps, charted.**

[![CI](https://github.com/Marcu08/mappamente/actions/workflows/ci.yml/badge.svg)](https://github.com/Marcu08/mappamente/actions/workflows/ci.yml)
[![Version](https://img.shields.io/badge/version-0.7.0-blue)](CHANGELOG.md)
[![Rust](https://img.shields.io/badge/Rust-2024-orange?logo=rust)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)

</div>

<p align="center">
  <img src="docs/preview.png" alt="Mappamente editor showing a mind map" width="900">
</p>
<p align="center">
  <a href="docs/preview-dark.png">Dark theme</a> ·
  <a href="docs/design.md">Design notes</a>
</p>

Mappamente is a lightweight, open-source mind map editor written in Rust. The
name combines *mappa* (map) and *mente* (mind). It is built to stay small: a
native window, no WebView, plain JSON files you can read and diff, and a CLI
you can script. Editing, layout, themes and undo are local and instant.

> **v0.7.0** adds cross-branch connectors (rendered in the canvas and SVG,
> editable from the node panel, MCP and AI), cancellable/retryable AI requests
> with persisted provider settings and chat history, and one shared map-action
> registry used by both the AI panel and the MCP server. Every AI change is
> still preview-confirmed, and the `.mappa` schema stays at version 1.

## Highlights

| | |
| --- | --- |
| **Edit in place** | Double-click a node (or press `F2`), then type. `Tab` adds a child, `Enter` adds a sibling, `Delete` removes a branch. |
| **Drag to organise** | Drag a branch to move it, or drop it on another node to reparent it. Drag the background to pan. |
| **Your data** | `.mappa` is readable JSON with a schema version. Writes are atomic and validated; autosave and recovery snapshots protect recent work. |
| **Interop, not lock-in** | Import and export Markdown outlines, OPML 2.0 and FreeMind `.mm`; export standalone SVG, PNG, PDF and JPEG with four themes, or copy the map as an image. |
| **Agent-ready** | A stdio MCP server exposes reading and editing to Claude Desktop, Claude Code and other MCP clients; the GUI watches and reloads external edits. The MCP server and in-app AI share one action registry. |
| **AI assistant** | A built-in panel edits the live canvas through OpenAI, Anthropic, OpenCode and other providers. Responses stream, can be cancelled or retried, and the provider/model/chat persist between sessions; every change is previewed first. Edit turns are one undo step, while NewDocument and ReplaceDocument are explicit document-level operations. |
| **Calm chrome** | Floating icon toolbar, branch-coloured curved connectors, adaptive dot grid and a minimal status line. Short transitions can be disabled. |
| **Small by design** | Native `egui` canvas, no WebView, no Electron, no background services. |
| **Open source** | MIT OR Apache-2.0, no telemetry, no account. |

## Visual design

The editor uses a quiet visual language without changing the `.mappa` format or
the editing model:

- one semantic token module (`crates/mappamente/src/style.rs`) owns colors,
  radii, spacing, typography and shadows;
- a floating vector-icon toolbar replaces the dense text bar, and the map is
  the main surface; undo/redo, layout, theme and grid each have a distinct
  painted glyph;
- nodes are pills: the root uses the accent, each first-level branch has its
  own hue, and descendants fade toward the surface; explicit `node.color` still
  wins;
- connectors are branch-coloured cubic Béziers whose width decreases with depth;
- the dot grid is adaptive and can be toggled; selection, hover, fit and new
  nodes use short transitions controlled by the **Animations** option;
- the status line shows only file state, zoom and node count;
- the theme follows the OS for new/welcome maps, while a manual choice, grid and
  motion settings persist in the user config directory, never next to maps;
- SVG, PNG, PDF and JPEG exports reuse the same branch palette, text contrast and pill geometry. Use the toolbar export icon; PDF keeps vectors and selectable text and splits large maps into readable A3 pages (maximum 32), PNG and JPEG are rendered at 2× for crisp labels (PNG is lossless), and **Copy as image** puts the same rendering on the system clipboard. If a map's geometry cannot be represented as a readable PDF within the page limit, the export fails explicitly and leaves any previous PDF untouched instead of writing an empty-looking file.

See [docs/design.md](docs/design.md) for the rationale and token values.

## Quick start

### Windows shortcut from the source tree (no terminal)

From the repository root:

```powershell
cargo build --release
powershell -ExecutionPolicy Bypass -File scripts/install-shortcut.ps1
```

This creates **Mappamente** on your Desktop with its own icon. Double-click it
to open the editor. The script accepts `-StartMenu` or `-Destination <folder>`
and can be re-run after `cargo clean`.

To copy a directly launchable `Mappamente.exe` and its icon shortcut into a
folder (for example the repository root):

```powershell
powershell -ExecutionPolicy Bypass -File scripts/install-shortcut.ps1 -Destination . -Portable -SkipBuild
```

The `Mappamente.lnk` shortcut carries the application icon, and the copied
`Mappamente.exe` is self-contained apart from the map files you open. The
`-Portable` step embeds `assets/mappamente.ico` into the copied executable.

On Windows the GUI registers `.mappa` for the current user every time it starts,
so double-clicking a saved map opens Mappamente without administrator rights.
The association always follows the executable you launched; refresh it manually
from the **⋯** menu → **Associa file .mappa…** if needed.

Portable launch:

```powershell
.\target\release\mappamente-desktop.exe
.\target\release\mappamente-desktop.exe docs\demo.mappa
```

The first release build takes a few minutes because eframe/egui are compiled
from source; incremental builds are much faster.

### Platforms and source builds

Mappamente targets Windows x64, Linux x64 and macOS (arm64). Minimum Rust is
**1.95**; `Cargo.lock` is committed and all CI commands use `--locked`. Windows
builds and tests were verified locally. Linux tests, build and packaging were
verified on Ubuntu 26.04.1 in WSL2; the GUI was started only with WSLg software
rendering, not with hardware acceleration. macOS was not verified.

CI produces, with the version read from `cargo pkgid -p mappamente`:

- **Windows x64:** a ZIP, a per-user Inno Setup installer
  (`Mappamente-<version>-windows-x64-setup.exe`) that installs the application,
  Start Menu/Desktop shortcuts and the `.mappa` association without admin
  rights;
- **Linux x64:** a `.tar.gz` and a Debian package (`.deb`) with desktop entry,
  MIME type, icon and documentation;
- **macOS arm64:** a ZIP and a DMG containing a proper `Mappamente.app` bundle
  with `Info.plist`, `.icns` icon and `.mappa` document type (ad-hoc signed by
  default; Developer ID signing and notarisation are enabled when the signing
  secrets are configured).

Each file has a sibling SHA-256 checksum. Pushing a **`v*` tag** runs the
`release` job, which downloads the artifacts, writes `SHA256SUMS.txt` (with an
optional GPG `.asc` when `RELEASE_SIGNING_KEY` is set) and publishes a GitHub
Release. Without the optional signing secrets, the Windows and macOS artifacts
are unsigned.

See [docs/BUILDING.md](docs/BUILDING.md) for Linux system dependencies, build
commands, signing secrets and packaging details.

### Packaged Windows archive

The Windows archive contains `mappamente-desktop.exe` (desktop, with the
application icon embedded), `mappamente.exe` (CLI), `mappamente-mcp.exe`, the
`assets/mappamente.ico` icon, the linked `docs/` files, README, CHANGELOG and
both licenses. The Inno Setup installer wraps the same files and registers the
per-user `.mappa` association. The Linux/macOS archives contain
`mappamente-desktop`, `mappamente`, `mappamente-mcp` and the same documentation
and licenses; the Linux `.deb` installs the binaries in `/usr/bin` with a
desktop entry and MIME type, while the macOS ZIP/DMG contain
`Mappamente.app` alongside the CLI binaries. The helper scripts under
`scripts/` and `packaging/` are source-tree tools and are not part of the binary
archives.

The Windows executables require the Microsoft Visual C++ 2015-2022
Redistributable (x64); `VCRUNTIME140.dll` and the UCRT are not bundled. A clean
Windows installation without that runtime was not tested in this environment.

### Keyboard

| Action | Shortcut |
| --- | --- |
| Edit selected node / double-click | `F2` |
| Add child | `Tab` |
| Add sibling | `Enter` |
| Delete branch | `Delete` / `Backspace` |
| Undo / redo | `Ctrl+Z` / `Ctrl+Shift+Z` (or `Ctrl+Y`) |
| AI assistant panel | `Ctrl+Shift+A` |
| Sources (Fonti) | `Ctrl+Shift+F` |
| Node panel | `Ctrl+Shift+I` |
| Copy / cut / paste / duplicate branch | `Ctrl+C` / `Ctrl+X` / `Ctrl+V` / `Ctrl+D` |
| Multi-select node | `Ctrl+click` or `Shift+click` |
| Select all nodes | `Ctrl+A` |
| Search | `Ctrl+F` |
| Next / previous match | `F3` or `Enter` / `Shift+F3` or `Shift+Enter` |
| Settings | `Ctrl+,` |
| Save / save as | `Ctrl+S` / `Ctrl+Shift+S` |
| Open / new | `Ctrl+O` / `Ctrl+N` |
| Fit the map | `F` |
| Navigate | arrow keys |
| Pan / zoom | drag the background / mouse wheel |

### CLI

`mappamente.exe` is the console binary.

```powershell
# create a map
.\target\release\mappamente.exe new ideas.mappa --title "Project ideas" --root "Launch" --layout tree

# Markdown outline -> native JSON
.\target\release\mappamente.exe convert notes.md ideas.mappa

# native JSON -> Markdown outline
.\target\release\mappamente.exe convert ideas.mappa notes.md

# OPML 2.0 and FreeMind .mm interchange
.\target\release\mappamente.exe convert ideas.mappa ideas.opml
.\target\release\mappamente.exe convert ideas.mappa ideas.mm

# standalone SVG with a theme and layout override
.\target\release\mappamente.exe render ideas.mappa ideas.svg --theme light --layout tree

# open the editor
.\target\release\mappamente.exe gui ideas.mappa
```

Install it on your `PATH` with `cargo install --path crates/mappamente`, then
drop the `.\target\release\` prefix. Run `mappamente --help` for every option.
More in [docs/cli.md](docs/cli.md).

## Persistence and synchronization

### Opening, saving and Save As

Open a `.mappa`/`.json` file from the toolbar, the Home screen, the command line
or by dropping it on the window. Save writes to the current path; Save As lets
you choose a new native `.mappa` path. A successful Save As makes the new path
current and updates the recent list; cancel it or let it fail and the previous
path, document and recent entry remain unchanged. Saving checks the revision
recorded when the file was opened, so a file changed by another process is not
silently overwritten. Document-level AI operations use the same rule: a dirty
document is saved before NewDocument/ReplaceDocument, and a cancelled or failed
save aborts the switch.

### Autosave and crash recovery

The editor autosaves a dirty document a few seconds after the last edit. You can
still press `Ctrl+S` to save immediately; the status pill shows **saved** or
**unsaved** and the window title shows an asterisk when there are unsaved
changes.

While a document is dirty, Mappamente writes a recovery snapshot next to the
original file (`.{name}.mappamente-recovery`). If the app crashes or is killed,
the next time you open that file you will be asked whether to restore the
snapshot. Recovery is never applied silently: if the saved file is already
newer, the recovery file is ignored. A restored document stays dirty and
autosave is suspended until you explicitly save it; if the file changed while
the recovery prompt was open, that change is reported as a conflict rather than
being overwritten.

Untitled documents have no file path for a sibling snapshot, so their draft is
written to `draft.mappa` in the user config directory after the same idle
delay, including uncommitted inline text. On the next start, if a draft exists,
Mappamente asks whether to restore it. The draft is removed once the document is
saved to a file or its discard is confirmed; it is never written next to maps.

### Recent documents

The Home screen lists the last 12 maps you opened or saved, newest first. The
list lives in `recent.json` in the same user config directory as `ui.conf`, so
it survives restarts and is never written next to your maps. Reopening a map
moves it to the top without creating duplicates; removing an entry only forgets
the shortcut and never deletes the `.mappa` file. Moved or deleted files stay
in the list as **non disponibile** until you remove them. Save As makes the new
file current and updates the list only after a successful save.

### GUI and MCP synchronization

When a `.mappa` file is open in the editor, the GUI watches it for external
changes. If the file is modified by an MCP client, another process or a sync
tool:

- when your local copy has no unsaved changes, the GUI reloads the file
  automatically and shows a status message;
- when you have unsaved changes, a dialog asks whether to reload the external
  version, keep yours, or save yours under a new name.

Choosing **Keep local** leaves the document dirty and records the external
revision; later saves show the conflict again instead of silently overwriting
the other file. Delete or rename events for a file that still exists (the
normal atomic-save rename sequence) are treated as content changes, not as a
deletion. A genuinely missing file is reported in the status line so you can
save your local copy under a new name.

### Concurrent edits and conflicts

Both the GUI and the MCP server acquire an advisory lock on the target file
while reading or writing. This closes the check-then-write race where two
writers load the same file, both see the same `modified_at`, and then both save.

MCP mutations still accept the optional `expected_modified_at` token. Passing a
stale token returns a `modified_at_mismatch` tool error so the client can reload
and retry. Omitting the token means last write wins, but the lock guarantees the
write is atomic with respect to other locked writers.

## MCP server

`mappamente-mcp` is a [Model Context Protocol](https://modelcontextprotocol.io)
server that speaks JSON-RPC over stdin/stdout. It edits the `.mappa`/`.json`
maps in a single directory and never opens a network port.

### Build

```powershell
cargo build --release -p mappamente-mcp
# binary: .\target\release\mappamente-mcp.exe

# optional: put it on PATH
cargo install --path crates/mappamente-mcp
```

### Run

```powershell
.\target\release\mappamente-mcp.exe --dir .\maps
```

`--dir` is required and must already exist. All map names are resolved inside
that directory; subdirectories, absolute paths, `..` and non-map extensions are
rejected. Diagnostics go to stderr, so stdout remains a clean MCP channel.

### Claude Desktop

Add the server to `claude_desktop_config.json`
(`%APPDATA%\Claude\` on Windows, `~/Library/Application Support/Claude/` on
macOS), then restart Claude Desktop:

```json
{
  "mcpServers": {
    "mappamente": {
      "command": "C:\\path\\to\\mappamente\\target\\release\\mappamente-mcp.exe",
      "args": ["--dir", "C:\\path\\to\\maps"]
    }
  }
}
```

### Claude Code

Register the server for the current project:

```powershell
claude mcp add mappamente -- "C:\path\to\mappamente\target\release\mappamente-mcp.exe" --dir "C:\path\to\maps"
```

The equivalent project `.mcp.json` entry is:

```json
{
  "mcpServers": {
    "mappamente": {
      "command": "C:\\path\\to\\mappamente\\target\\release\\mappamente-mcp.exe",
      "args": ["--dir", "C:\\path\\to\\maps"]
    }
  }
}
```

### Tools

| Tool | What it does |
| --- | --- |
| `list_maps` | List maps with title, node count, layout and `modified_at`. Corrupt files are reported separately. |
| `get_map` | Return metadata, an indented outline with node ids, and cross-links. |
| `create_map` | Create a map; never overwrites an existing file. |
| `add_node` | Add a child below an existing node, optionally at an index. |
| `add_subtree_from_markdown` | Parse a Markdown outline and insert its bullets as a subtree. |
| `update_node` | Change text, note, link, color and/or collapsed state. |
| `move_node` | Reparent a branch, rejecting cycles and root moves. |
| `delete_node` | Delete a node and its whole subtree; the root is protected. |
| `add_link` | Add a cross-link between two nodes, with an optional label. |
| `remove_link` | Remove the cross-link between two nodes. |
| `set_link_label` | Change or clear the label of an existing cross-link. |
| `set_layout` | Set `radial`, `logical`, `tree` (bilateral) or `down` (top-down). |
| `apply_actions` | Apply an ordered batch of the same map actions offered to the AI assistant; the whole batch is atomic. |
| `export` | Write `svg`, `markdown`, `opml`, `freemind` or native `mappa` output next to the map. |

Read tools return `modified_at`; pass it back as `expected_modified_at` on any
mutation to get an `isError` result instead of overwriting a concurrent change.
The server also acquires an advisory file lock for every mutation, so two
writers cannot race between the read, check and write. Omitting the token means
last write wins, but the lock still serializes the actual write. Text and notes
are limited to 10,000 characters, Markdown input to 100,000 characters, and map
files to 5 MiB.

### Security

- **No network:** the server is launched by the MCP client and only uses stdin,
  stdout and the filesystem. It also sends no telemetry.
- **Sandboxed names:** map names must be simple file names with `.mappa` or
  `.json`; existing paths are canonicalized and must stay below `--dir`, so
  symlinks and traversal attempts outside the directory are rejected.
- **Explicit overwrites:** `create_map` never replaces a file, and `export`
  requires `overwrite: true`; native export refuses to overwrite its source.
- **Crash-safe writes:** every save goes through the core atomic writer
  (temporary file, sync, rename) and holds an advisory lock while writing.
- **Recovery snapshots:** while a document is dirty, a sibling recovery file is
  written periodically; if Mappamente did not shut down cleanly, the next open
  offers to restore the latest snapshot.
- **Least privilege:** point `--dir` at a maps folder, not at your home
  directory; any MCP client you connect can edit every map inside it.

## AI assistant

Click **AI** in the toolbar to open the assistant panel. Ask it to create a
branch, reorganise the map, rename nodes or summarise the current structure.
The current map is sent as an outline with stable node ids; the model returns a
short reply and a JSON list of actions. The app shows the proposed changes first:
nothing is applied until you press the confirmation button. «Rifiuta» closes the
preview and leaves the document unchanged. Plans that delete nodes are marked
as destructive before confirmation.

The three modes have different semantics:

- **Modifica** (Edit) applies the preview to the live document as one undoable
  transaction; **Ctrl+Z** undoes the entire AI turn.
- **Nuovo documento** (NewDocument) generates a separate new document from a
  blank base. The current document is saved first if it is dirty, and remains
  untouched on disk until you choose to save the generated document.
- **Sostituisci** (ReplaceDocument) generates a complete replacement based on a
  blank base, but keeps the current file path and watcher. The replacement stays
  dirty and autosave is suspended until you explicitly Save or Save As; an
  external change to the file is treated as a conflict.

Responses stream incrementally: OpenAI-compatible and Anthropic providers use
server-sent events and provider-native tool calling (`apply_map_plan`), with a
plain JSON-plan fallback in the message content. While a turn runs, the reply
text grows in the panel; the preview is still built only from the complete,
validated plan. OpenCode's local server protocol falls back to a normal
non-streaming request. During a turn, **Cancel** stops the stream and
**Retry** re-sends the last failed or cancelled request without duplicating the
user message. The selected provider, model, base URL, mode and chat transcript
are stored in `ai.json` in the user config directory (never API keys), so the
conversation and settings survive restarts.

A turn can add nodes and subtrees, update text, notes, links, colors and
collapsed state, add/remove/relabel cross-links between branches, move or
delete branches, and change layout, title or theme. `set_node_link` accepts only
`http`/`https` URLs or local paths; an empty link removes it. The AI panel and
MCP server execute the same shared action protocol from `mappamente-tools`.
When a document-level mode replaces the editor history, the previous document's
undo history is no longer active.

### Providers

Select a provider, model and base URL in the panel. API keys are saved in the
OS credential store (Windows Credential Manager, macOS Keychain or Secret
Service) and can be overridden by the environment variable shown below.

| Provider | Key | Notes |
| --- | --- | --- |
| OpenAI | `OPENAI_API_KEY` | OpenAI chat completions. |
| Anthropic | `ANTHROPIC_API_KEY` | Anthropic Messages API. |
| OpenCode Console | `OPENCODE_API_KEY` | OpenCode Zen/Console pay-as-you-go gateway. |
| OpenCode Go | `OPENCODE_API_KEY` | OpenCode Go / Go Plus subscription gateway (not the Console balance). |
| OpenCode local | `OPENCODE_PASSWORD` | Local `opencode serve`, optional model as `provider/model`. |
| OpenRouter | `OPENROUTER_API_KEY` | Model router. |
| Groq | `GROQ_API_KEY` | Fast inference. |
| DeepSeek | `DEEPSEEK_API_KEY` | DeepSeek API. |
| Mistral | `MISTRAL_API_KEY` | Mistral API. |
| Google Gemini | `GEMINI_API_KEY` | Gemini OpenAI-compatible endpoint. |
| xAI | `XAI_API_KEY` | Grok API. |
| Ollama | — | Local, no key; default `http://localhost:11434/v1`. |
| LM Studio | — | Local, no key; default `http://127.0.0.1:1234/v1`. |
| Custom / local | `MAPPAMENTE_API_KEY` | Any OpenAI-compatible endpoint. |

OpenCode Go and Console are separate gateways: a Go subscription key only works
on **OpenCode Go** (`https://opencode.ai/inference/go/openai/v1`), while the
Console preset bills the pay-as-you-go balance. Using a Go key on the Console
preset returns HTTP 402 "insufficient balance" because the Console wallet is
empty. Go requests also carry a stable `x-opencode-session` header, which the
gateway requires.

Paste the key (or leave it stored in the keyring) and press **Carica modelli**
next to the model field: the panel asks that provider for the models the key can
use and offers them in a dropdown. The field still accepts a custom id typed by
hand. Model discovery only reads the provider's model-list endpoint; map
contents are never sent. The local OpenCode server has no standard model list,
so there you keep typing `provider/model`.

For a local OpenCode server:

```powershell
opencode serve --port 4096
```

Select **OpenCode local**, keep `http://localhost:4096`, optionally enter a
model in `provider/model` form, and store `OPENCODE_PASSWORD` (or
`OPENCODE_SERVER_PASSWORD`) as the key if the server uses Basic authentication.
The adapter calls OpenCode's one-shot `/api/experimental/generate/text` endpoint,
so it uses the server's configured providers and models.

### Sources

The toolbar document icon (or **Ctrl+Shift+F**) opens the **Fonti** window, where
you can attach PDFs, images, documents or web links to the current map. Each
source has a title (optional for URLs; the file name is used for local files)
and a location. Sources are references: the files are not copied into the map,
not uploaded, and their contents are not sent to the AI provider. Use **Apri**
to launch the URL or open the local file with the system default app, and
**Rimuovi** to detach it.

### Privacy and limits

- **On demand:** the panel contacts the provider you select only when you send a
  message or press **Carica modelli**. There is no telemetry or background
  network traffic.
- **Map contents leave the app:** the current map outline is sent to that
  provider. Remote endpoints must use HTTPS; plain `http` is accepted only for
  localhost/loopback addresses.
- **Source metadata in AI requests:** when the AI assistant is used, the titles
  and locations of attached sources are included in the prompt for context.
  Source file contents are never read or uploaded.
- **No secrets in files:** keys live in the OS keyring or environment, never in
  `.mappa` files or logs.
- **Context limit:** maps whose outline exceeds 120,000 characters are refused
  rather than truncated silently. Text/notes are capped at 10,000 characters.
- **Response limit:** provider response bodies are capped at 8 MiB, including
  responses without a usable `Content-Length`; an oversized response becomes an
  error and cannot leave a partial preview.
- **Undo:** an Edit turn is one undo step. NewDocument and ReplaceDocument start
  a new document history. Manual positions are not exposed by the action
  protocol.

## What works today

- **Editor:** inline labels, add/delete nodes, sibling ordering, drag to move or
  reparent, pan/zoom/fit, layout and theme switching, undo/redo, save and save
  as, open dialog, drag & drop, unsaved-change guard, floating toolbar, adaptive
  grid and branch-aware node/connector colors.
- **Node panel:** select a node and press `Ctrl+Shift+I` (or the sliders icon)
  to edit its note, link, pick one of the eight accent colors or reset it to
  automatic, and fold/unfold its branch. Nodes with a note show a small dot on
  the canvas and nodes with a link show a clickable arrow badge that opens the
  URL or local file with the system default application. Every node with
  children shows a round **fold handle** on its right edge: click it to
  collapse the branch (plus sign) or expand it again (minus sign) without
  opening the panel.
- **Branch clipboard:** copy, cut, paste and duplicate whole subtrees with
  `Ctrl+C`/`Ctrl+X`/`Ctrl+V`/`Ctrl+D` or from the **⋯** menu. Pasted copies get
  fresh IDs, keep notes, colors and folded state, drop manual positions so the
  layout places them next to the new parent, and are one undo step. The root
  cannot be cut; pasting into a folded node expands it.
- **Search:** `Ctrl+F` filters nodes and notes case-insensitively, highlights
  matches on the canvas and jumps to them with `Enter`/`Shift+Enter` or
  `F3`/`Shift+F3`; jumping to a hidden match expands its folded ancestors.
- **Drag reorder:** while dragging, the outer bands of a node show an insertion
  line before/after it (top/bottom in vertical layouts, left/right in the
  top-down layout) and drop the branch as its sibling; the central band
  highlights the node and drops the branch as its child.
- **Multi-selection:** `Ctrl+click`/`Shift+click` toggles nodes, `Ctrl+A`
  selects all. Selected groups can be dragged, colored, copied, cut, pasted,
  duplicated and deleted as one undoable step; only root-most selected branches
  are moved or copied, and the node panel shows the count and applies colors to
  every selected node.
- **Node links:** each node can store an `http`/`https` URL or a local file
  path in its optional `link` field (validated, 4,096 characters max; other URL
  schemes are rejected). Edit it from the node panel, open it from the panel
  button or by clicking the arrow badge on the canvas; the MCP `update_node`
  tool accepts the same field. The model is shared with nodes, so links survive
  copy/paste, duplicate, undo/redo, recovery and exports of the `.mappa` file.
- **Cross-links between branches:** the node panel lists connectors touching the
  selected node and lets you add a target, edit its label and remove it. They
  render as dashed accent-coloured curves with optional label pills on the
  canvas and in SVG export, survive deletion of unrelated nodes (links touching
  a removed subtree are purged), and are editable through MCP (`add_link`,
  `remove_link`, `set_link_label`) and AI actions (`add_cross_link`,
  `remove_cross_link`, `set_cross_link_label`).
- **Documents:** tree model, short stable IDs, notes, links, colors, collapsed
  branches, manual positions, validation, forward-compatible JSON.
- **Layouts:** bilateral tree, radial, logical and top-down; wrapped labels with Unicode
  widths; deterministic output; no overlaps.
- **CLI:** `new`, `convert`, `render`, `gui`.
- **MCP:** stdio server with sandboxed map access, fourteen tools, optimistic
  concurrency, tool-level errors and the shared `apply_actions` protocol.
- **AI:** side panel with OpenAI, Anthropic, OpenCode Console/Go/local, OpenRouter,
  Groq, DeepSeek, Mistral, Gemini, xAI, Ollama, LM Studio and custom endpoints;
  OS keyring storage, streaming responses, cancellation/retry, persisted
  provider/model/chat, native tool calling and preview-confirmed Edit,
  NewDocument and ReplaceDocument.
- **Formats:** native `.mappa`/`.json`, Markdown outlines, OPML 2.0, FreeMind
  `.mm`, SVG, PNG, PDF and JPEG with the shared branch palette, plus **Copy as
  image** to the system clipboard. PDF uses
  selectable vector text and tiles large maps onto A3 pages, up to 32 pages;
  unreadable extreme geometry fails explicitly instead of producing an empty
  document. PNG and JPEG are capped at 16,384 px per side and 64,000,000 pixels
  total.
- **Interface language:** the whole UI is available in English and Italian. It
  follows the OS language by default and can be switched from **⋯ → Language**
  or the settings window; the choice is stored in `ui.conf`.
- **Settings window:** `Ctrl+,` or **⋯ → Settings…** opens one window for the
  default theme (including follow-system), dot grid, animations, language and
  a localized keyboard-shortcut reference. Changes apply immediately and are
  persisted in `ui.conf`.
- **Engineering:** CI matrix for Linux/Windows/macOS, `clippy -D warnings`,
  rustdoc clean, dual license.

Not implemented yet: cloud sync and multiple editor windows. See the
[roadmap](#roadmap).

## File format

`.mappa` is UTF-8 JSON with a version, stable field order and a trailing
newline:

```json
{
  "version": 1,
  "id": "m_pd289a2w",
  "title": "Project ideas",
  "theme": "light",
  "layout": "tree",
  "created_at": 1795594643981,
  "modified_at": 1795594643981,
  "root": {
    "id": "n_gq596zks",
    "text": "Launch",
    "children": [
      { "id": "n_2qb1123j", "text": "First branch", "children": [] }
    ]
  }
}
```

Writes go to a temporary file, are synced, then renamed over the target. Read
[docs/file-format.md](docs/file-format.md) for every field and invariant.

Why JSON and not XML? Internally XML would add verbosity and parsing overhead
without any structural benefit. XML remains an **interop** format at the edges:
OPML 2.0 and FreeMind `.mm` are imported and exported, and SVG is exported.

## Architecture

```
crates/
  mappamente-core/     no GUI dependencies
    model.rs           document tree, IDs, validation, operations
    layout.rs          tree / radial / logical / down layouts, text wrapping
    history.rs         snapshot undo/redo, transactions, coalescing
    io/                native JSON, Markdown, OPML and FreeMind, atomic writes, locking, recovery
    export/svg.rs      deterministic SVG renderer
    theme.rs           four shared palettes
  mappamente/          lib + two binaries
    cli.rs             new | convert | render | gui
    gui.rs             editing canvas (eframe)
    export.rs          SVG, PNG, PDF and JPEG pipeline, OPML and FreeMind wrappers
    file_assoc.rs      per-user .mappa association on Windows
    file_watch.rs      watches the open file for external changes
    style.rs           semantic visual tokens and egui theme
    icons.rs           painted vector toolbar icons
    ui_prefs.rs        theme, grid and motion preferences in the config dir
    recent_docs.rs     recently opened maps in the config dir
    ai_panel.rs        AI side panel, worker thread and chat
    bin/mappamente     console CLI
    bin/mappamente-desktop  GUI-subsystem launcher for double-click
  mappamente-mcp/      stdio MCP server
    store.rs           sandboxed map directory, mutations, export
    server.rs          rmcp tools and server metadata
    main.rs            --dir parsing, stdio transport
  mappamente-tools/    shared map-action layer (no GUI/network dependencies)
    action.rs          action model, previews and transactional application
    registry.rs        action catalogue, prompt examples and JSON schema
  mappamente-ai/       AI provider layer (no GUI)
    provider.rs        provider presets and protocols
    client.rs          OpenAI-compatible, Anthropic and OpenCode local clients, SSE streaming, tool calling
    action.rs          AI-facing wrapper around mappamente-tools
    prompt.rs          system prompt and map context
    credential.rs      OS keyring with environment fallback
scripts/                shortcut installer, icon embedding and GUI smoke test
assets/                 application icon and shortcut icon
docs/                   demo map, format and CLI docs, screenshots
```

The core owns layout and persistence, so the editor, the SVG exporter and the
MCP server all agree on geometry, colors and serialization. The editor's
`style` module maps the four document palettes to neutral surfaces, branch hues
and accessible text colors; the SVG exporter consumes the same branch palette.
The console and desktop binaries share the same library; the desktop one has no
console window on Windows release builds.

The MCP server is a separate binary that writes files atomically while holding
an advisory file lock; the GUI watches the open file and reloads or warns about
external changes. The AI panel uses `mappamente-ai` to call the selected provider,
validates the returned plan and shows a preview. Edit applies the plan through
the same `Editor`, so the canvas, undo history and dirty tracking stay
consistent; NewDocument and ReplaceDocument install a new confirmed document
and start a fresh editor history. Both the AI panel and the MCP server execute
the same action definitions and validation from `mappamente-tools`, so the
native AI tool schema, prompt examples, MCP `apply_actions` schema and all
individual MCP mutation handlers cannot drift apart.

## Roadmap

| Milestone | Scope | Status |
| --- | --- | --- |
| 1 | Core model, JSON, layout, undo, CI, licenses | Done |
| 2 | CLI, Markdown, SVG, preview window, shortcut | Done |
| 3 | Editing canvas: inline edit, add/delete, drag/reparent, save, undo | Done |
| 4 | OPML / FreeMind, PNG export | Done: OPML 2.0 and FreeMind import/export, plus PNG, PDF and JPEG export |
| 5 | MCP server, live reload, client setup | Done |
| 6 | AI panel with provider selection, keyring and live edits | Done |
| 7 | Installer, file associations, packaging | Done: per-user Inno Setup installer, `.app`/DMG, `.deb`, tag-driven GitHub Releases; code signing/notarization enabled when repository secrets are set |

PDF/PNG/JPEG export, OPML 2.0 and FreeMind import/export, per-user `.mappa`
associations, installers, packages and tag-driven Releases are available.

## Development

```bash
cargo test --all
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

On Windows, after `cargo build`, a repeatable smoke test launches the real GUI,
checks CLI OPML/FreeMind round trips, captures screenshots and verifies a clean
close:

```powershell
pwsh -NoProfile -File scripts/gui-smoke.ps1
```

Demo assets are reproducible:

```powershell
.\target\release\mappamente.exe convert docs\demo.md docs\demo.mappa --theme light --layout tree --force
.\target\release\mappamente.exe render docs\demo.mappa docs\screenshot.svg --force
```

Contributions are welcome. Keep changes focused, add tests for behaviour, and
run the three commands above before opening a pull request.

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. Unless you explicitly state otherwise, any contribution
intentionally submitted for inclusion in this project by you, as defined in the
Apache-2.0 license, shall be dual licensed as above, without any additional
terms or conditions.
