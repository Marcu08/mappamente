# The `.mappa` file format

Status: **version 1** (implemented in `mappamente-core`).

The native format is UTF-8 JSON. It is deliberately boring: a version field, a
tree of nodes, and optional presentation data. Files are written
pretty-printed with two-space indentation and a trailing newline, with a stable
field order, so diffs stay readable.

## Example

```json
{
  "version": 1,
  "id": "m_pd289a2w",
  "title": "Project ideas",
  "theme": "dark",
  "layout": "radial",
  "created_at": 1795594643981,
  "modified_at": 1795594643981,
  "root": {
    "id": "n_gq596zks",
    "text": "Central idea",
    "note": "Optional longer note",
    "link": "https://example.com/reference",
    "color": "#4f8cff",
    "collapsed": false,
    "pos": null,
    "children": [
      {
        "id": "n_2qb1123j",
        "text": "First branch",
        "children": []
      }
    ]
  },
  "sources": [
    {
      "title": "Reference paper",
      "location": "https://example.com/paper.pdf"
    }
  ]
}
```

## Top-level fields

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `version` | integer | yes | Schema version. Version 1 is the only accepted value. |
| `id` | string | yes | Document id, e.g. `m_pd289a2w`. |
| `title` | string | yes | Human-readable document title. May be empty. |
| `theme` | string | no | Theme name: `dark` (default), `light`, `paper`, `ocean`. |
| `layout` | string | no | `tree`, `radial` (default), `logical` or `down` (top-down). |
| `created_at` | integer | yes | Unix timestamp in milliseconds. |
| `modified_at` | integer | yes | Unix timestamp in milliseconds. |
| `root` | object | yes | Root node. Every map has exactly one root. |
| `links` | array | no | Cross-branch links (`from`, `to`, optional `label`). Omitted when empty. |
| `sources` | array | no | Attached references (URLs or local files). Omitted when empty. |

## Node fields

| Field | Type | Required | Meaning |
| --- | --- | --- | --- |
| `id` | string | yes | Unique node id within the document. |
| `text` | string | yes | Label. May contain newlines; shown wrapped. |
| `note` | string | no | Longer note. Omitted when empty. |
| `link` | string | no | Optional `http`/`https` URL or local file path (max 4,096 characters, no control characters, no other URL schemes such as `javascript:` or `mailto:`). Omitted when absent; empty values clear it. |
| `color` | string | no | `#RRGGBB` or `#RRGGBBAA` accent color. Omitted when absent. |
| `collapsed` | boolean | no | Hides the children in the editor. Default `false`. |
| `pos` | array | no | Manual `[x, y]` top-left position. Omitted when automatic. |
| `children` | array | yes | Child nodes, in display order. May be empty. |

### Sources

`sources` is an optional list of references attached to the whole map:

| Field | Type | Meaning |
| --- | --- | --- |
| `title` | string | Display label, 1–500 characters. |
| `location` | string | `http(s)://…` URL or a local file path, up to 4,096 characters. |

At most 200 sources are accepted. Files are never embedded in the document, so
moving or deleting the original file only breaks the **Apri** action; the
reference itself remains valid. Locations are unique (case-insensitive).

### IDs

- Generated ids use a short, URL-safe form: one prefix (`n_` for nodes, `m_`
  for maps) plus eight base-32 characters, for example `n_7k3m9q2x`.
- Ids are unique inside a document, are stable across edits, and are what the
  MCP/AI tool layer uses to address nodes.
- Loading validates that ids are 1–64 ASCII letters, digits, `_` or `-` and
  that no two nodes share an id.

### Colors

Only `#RRGGBB` and `#RRGGBBAA` are accepted. Named CSS colors are rejected so
that every implementation renders the same value.

### Positions and layouts

- `pos: null` means the layout engine decides where the node goes.
- A non-null `pos` is an **absolute top-left coordinate** in canvas space (y
  grows downwards). Moving a node also translates its whole subtree, so a
  branch keeps its internal shape.
- Switching layout algorithms clears manual position overrides and recomputes
  the whole tree, so a branch dragged in the previous layout snaps into the new
  one. The **⋯ → Ripristina posizioni automatiche** action clears overrides
  without changing the algorithm. The available layouts are `tree` (bilateral),
  `radial`, `logical` (left-to-right) and `down` (top-to-bottom tree).

### Collapsed branches

`collapsed: true` is a view state. The children remain in the file and in
outline exports; the layout engine simply does not position them.

### Cross-links

`links` stores cross-branch connections:

```json
"links": [{ "from": "n_a", "to": "n_b", "label": "related" }]
```

Both endpoints must exist and be distinct; self-links, duplicate pairs (in
either direction), labels longer than 500 characters and more than 1,000 links
per map are rejected. Version 1 writes the field only when the list is not
empty. The GUI renders links as dashed accent-coloured curves with optional
label pills, the node panel edits them, SVG export includes them, and removing
a node or subtree purges every link that touches it. Cross-links are also
available through the MCP `add_link`/`remove_link`/`set_link_label` tools and
the AI `add_cross_link`/`remove_cross_link`/`set_cross_link_label` actions.

## Compatibility rules

- Readers ignore unknown fields. This allows newer files to carry extra data
  without breaking older readers.
- A file with a `version` other than `1` is rejected with a clear error instead
  of being guessed at.
- Values are validated on both save and load: duplicate ids, invalid colors,
  non-finite positions, dangling/self/duplicate cross-links are errors.

## Writing safely

`mappamente-core` acquires an advisory exclusive lock, writes to a temporary
file in the same directory, calls `sync_all`, and then renames it over the
target. On Windows the rename is retried briefly because a watcher or another
process may briefly hold the destination open. A failed save leaves the previous
file untouched. Reads acquire an advisory shared lock so they do not race with a
concurrent writer.

Loads reject files larger than 5 MiB (`MAX_MAP_FILE_BYTES`) before reading them,
so a malformed or hostile file cannot exhaust memory. Imported outline text and
text fields have their own limits when edited through the MCP server.

## Recovery files

While a document is dirty, the GUI may write a sibling recovery file named
`.{name}.mappamente-recovery`. The recovery envelope contains metadata (original
path, saved `modified_at`, recovery timestamp) and a full copy of the document.
Recovery files are written atomically and are removed after a successful save.
On startup, if a recovery file is newer than the saved document, Mappamente
offers to restore it; it never silently replaces a newer saved file.

Untitled documents have no path, so their autosaved draft is stored as
`draft.mappa` in the user config directory instead. It uses the same native
format and is offered on the next start; it is removed after a successful save
or a confirmed discard.

## Interoperability

| Format | Direction | Status |
| --- | --- | --- |
| Markdown indented bullets | import/export | Implemented (lossy: labels and tree; notes/colors/positions lost) |
| OPML 2.0 | import/export | Implemented (lossy: labels, notes, links and tree; colors/positions/collapsed lost) |
| FreeMind `.mm` | import/export | Implemented (lossy: labels, notes, colors, links, folded state and tree; manual positions lost) |
| SVG | export | Implemented (`mappamente render`) |
| PNG / JPEG | export | Implemented (2× raster rendering) |
| PDF | export | Implemented (vector text, A3 tiling) |

Markdown parsing requires exactly one root bullet. The first heading, if
present, becomes the map title; otherwise the root label is used. Notes,
colors, positions and collapsed state are not represented.

OPML files use `<opml version="2.0">` with `<head><title>` for the map title
and nested `<outline text>` elements for nodes. Notes and node links are carried
in legacy `_note` and `_link` attributes so standard OPML readers ignore them
safely. A single top-level outline becomes the root; multiple top-level
outlines are attached under a synthetic root named after the document title.

FreeMind files use `<map version="1.0.1">` with nested `<node TEXT>` elements.
Node colors (`COLOR`), folded branches (`FOLDED="true"`), links (`LINK`) and
notes (`<richcontent TYPE="NOTE">` HTML flattened to plain text on import) are
preserved on a round trip. IDs, icons, edges and other FreeMind styling are not
imported. A missing root node is rejected; multiple top-level nodes are wrapped
under a synthetic root.

Markdown, OPML and FreeMind are imported text formats: in the GUI they open like
native maps, but edits are not autosaved over the source and **Save As** writes
a native `.mappa` copy. External changes to the source are detected with a
content-hash revision.

## Media type

Until a registration exists, use `application/vnd.mappa+json` for the native
format. The recommended file extension is `.mappa`.
