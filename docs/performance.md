# M5 — Performance and scalability

This document records the reproducible benchmarks introduced in M5. Numbers
are hardware-specific; they are **not** acceptance thresholds and are not
presented as results for any platform other than the one where they were
measured.

## How to reproduce

```bash
cargo bench -p mappamente-core --bench core_perf --locked
cargo bench -p mappamente --bench export_perf --locked
cargo run -p mappamente-core --example dataset_report --locked
```

Both benchmark suites use Criterion with 100 ms warm-up and 250 ms measurement;
`core_perf` takes 20 samples and `export_perf` takes 10.
Datasets are generated once, outside the measured region, with stable ids,
timestamps and seeds. Criterion reports the median and the 95% confidence
interval for each benchmark.

## Measurement environment

Numbers below were collected on Windows 11, AMD Ryzen 5 5625U, 8 GB RAM,
Rust 1.97.0, release profile (`lto = "thin"`, `codegen-units = 1`, symbols
stripped). Only this host was measured; Linux and macOS benchmarks have **not**
been run.

## Dataset inventory

Produced by `dataset_report`. `many_links` uses at most 2 000 links, all
pointing to existing nodes, so every generated document passes
`MindMap::validate()`.

| Shape | Nodes | Links | Max depth | JSON bytes | Avg/max text chars |
| --- | ---: | ---: | ---: | ---: | ---: |
| balanced | 100 | 0 | 4 | 6 290 | 17 / 18 |
| wide | 100 | 0 | 2 | 6 332 | 17 / 18 |
| deep | 100 | 0 | 100 | 6 234 | 17 / 18 |
| text_heavy | 100 | 0 | 4 | 153 998 | 594 / 600 |
| many_links | 100 | 10 | 4 | 6 700 | 17 / 18 |
| balanced | 500 | 0 | 6 | 30 957 | 17 / 18 |
| wide | 500 | 0 | 2 | 31 132 | 17 / 18 |
| deep | 500 | 0 | 500 | 30 634 | 17 / 18 |
| text_heavy | 500 | 0 | 6 | 775 465 | 598 / 600 |
| many_links | 500 | 50 | 6 | 32 967 | 17 / 18 |
| balanced | 1 000 | 0 | 6 | 61 658 | 17 / 18 |
| wide | 1 000 | 0 | 2 | 62 132 | 17 / 18 |
| deep | 1 000 | 0 | 1 000 | 61 134 | 17 / 18 |
| text_heavy | 1 000 | 0 | 6 | 1 552 166 | 599 / 600 |
| many_links | 1 000 | 100 | 6 | 65 668 | 17 / 18 |
| balanced | 5 000 | 0 | 8 | 308 049 | 17 / 18 |
| wide | 5 000 | 0 | 2 | 310 132 | 17 / 18 |
| deep | 5 000 | 0 | 5 000 | 305 134 | 17 / 18 |
| text_heavy | 5 000 | 0 | 8 | 7 766 557 | 599 / 600 |
| many_links | 5 000 | 500 | 8 | 328 059 | 17 / 18 |

After the post-M6 hardening, `validate`, `node_count`, `find`/`depth_of`,
`outline`, Markdown export, stats, `Clone`, `PartialEq`, `Drop` and JSON
serialization/deserialization use explicit stacks (or `serde_stacker`) and are
tested on 10 000-node chains in `tests/deep_maps.rs`. The pretty JSON format
indents by depth, so a 10 000-node chain exceeds the 5 MB file-size limit with
whitespace; native-format round-trip tests therefore stop at 1 000 nodes.

The layout engine was converted to iterative traversals (including its mirror
tree, height/width passes, branch placement, radial placement and destructor)
and is now stress-tested on 10 000-node chains for all four layouts in
`tests/deep_layout.rs`. Geometry equivalence with the previous implementation
is recorded in `tests/layout_golden.txt`. The AI action-tree `Clone`,
`PartialEq`, `Drop`, apply/add-tree and planned-size traversals use explicit
stacks and are stress-tested on 10 000-node chains in
`crates/mappamente-ai/tests/action_node_deep.rs`. The serde derive paths remain
recursive: deserialization is bounded by serde_json's default recursion limit,
so `parse_plan` rejects overly deep plans before traversal; serialization is
not used on the plan-load path.

## Results (median, 95% CI in the Criterion output)

Original dataset baseline, same host and release profile (measured before the
hardening; repeated after it as noted below):

| Operation | Dataset | Median |
| --- | --- | ---: |
| clone | 100 / 1 000 / 5 000 balanced | 30.2 µs / 341 µs / 1.72 ms |
| validate | 100 / 1 000 / 5 000 balanced | 13.8 µs / 222 µs / 889 µs |
| find (last id) | 5 000 balanced | 79.7 µs |
| outline | 5 000 balanced | 1.05 ms |
| add 100 children | 5 000 balanced | 7.21 ms |
| layout Tree | 5 000 balanced | 12.4 ms |
| layout Radial | 5 000 balanced | 15.2 ms |
| layout Radial | 1 000 deep | 15.7 ms |
| serialize / deserialize | 5 000 balanced | 1.06 ms / 3.36 ms |
| SVG export (incl. I/O) | 100 / 1 000 balanced | 5.63 ms / 18.6 ms |
| PDF export (incl. I/O) | 100 balanced | 2.93 s |
| JPEG export (incl. I/O) | 100 balanced | ~9 s/iter (Criterion estimate) |

After the hardening conversion to iterative walks, medians on the same host
were: validate 16.0 µs / 194 µs / 1.11 ms for 100 / 1 000 / 5 000 nodes
(baseline 13.8 / 222 / 889 µs) and node_count 766 ns / 5.48 µs / 43.9 µs
(baseline 468 ns / 4.13 µs / 37.2 µs). The small cost on shallow maps buys
robustness on deep ones; throughput was not the goal.

After the layout hardening, medians were: Tree 100/1 000/5 000 balanced
293 µs / 4.29 ms / 21.0 ms (baseline 242.9 µs / 3.34 ms / 17.16 ms), Radial
393 µs / 4.32 ms / 30.1 ms (baseline 328.2 µs / 3.45 ms / 21.09 ms), and
Radial 1 000 deep 4.68 ms (post-M5 baseline 3.94 ms; original pre-M5 baseline
18.5 ms). The iterative passes cost 20–40% on shallow maps and preserve the M5
deep-radial improvement. Logical/Down text-heavy cases improved in the same
run (20.8/20.5 ms versus 29.8/29.1 ms), partly due to machine load.

A controlled A/B run with `layout.rs` restored from `HEAD` as baseline and
the final implementation as candidate gave:

| Operation | Baseline | Final | Change |
| --- | ---: | ---: | ---: |
| layout Radial / 1 000 deep | 18.5 ms | 4.3 ms | **−76.6%** (p < 0.05) |
| layout Radial / 1 000 wide | 3.79 ms | 3.16 ms | −16.8% |
| layout Radial / 5 000 balanced | 25.2 ms | 22.0 ms | −12.7% |
| layout Radial / 1 000 balanced | 3.74 ms | 3.09 ms | −17.5% |

Other layout benchmarks improved 8–24% in the same comparison; the machine
was less loaded during the candidate run, so part of that smaller shift is
environmental. The radial/deep change is far larger than the general drift and
is therefore attributed to the algorithmic fix. An attempt to cache the `usvg`
system-font database was measured and **reverted**: it made PDF/JPEG exports
dramatically slower (PDF/100 2.9 s → ~140 s) because `usvg` clones the shared
database. No font caching remains in the code. Final export medians after the
revert: SVG 100/1 000/5 000 = 7.36/19.3/89.8 ms, PDF 100 = 3.08 s,
JPEG 100 = 9.65 s.

Criterion baselines are saved in `target/criterion`; they are regenerated by
`cargo bench ... -- --save-baseline <name>` and compared with
`-- --baseline <name>`.

## P4 - Permanent export phase benchmarks (2026-12-01)

This section is separate from the M5 measurements above: these numbers were
collected after P1 (per-export font database) and P2 (64 Mpx JPEG budget).
They are not a restatement or replacement of the older M5 results.

### Environment

- Windows 11, AMD Ryzen 5 5625U, 7.3 GiB usable RAM.
- Rust 1.97.0, bench profile (`lto = "thin"`, `codegen-units = 1`).
- Criterion 0.5.1: 100 ms warm-up, 250 ms measurement, 10 samples.
- Measurements executed with `-j 1`; the machine had limited free RAM.

### Commands

```powershell
cargo bench -p mappamente --bench export_perf --locked --no-run -j 1
cargo bench -p mappamente --bench export_perf --locked -- "initialize_per_export"
cargo bench -p mappamente --bench export_perf --locked -- "svg_generate/"
cargo bench -p mappamente --bench export_perf --locked -- "usvg_parse/"
cargo bench -p mappamente --bench export_perf --locked -- "pdf_convert/"
cargo bench -p mappamente --bench export_perf --locked -- "jpeg_render/"
cargo bench -p mappamente --bench export_perf --locked -- "jpeg_encode/"
cargo bench -p mappamente --bench export_perf --locked -- "export_end_to_end/pdf"
cargo bench -p mappamente --bench export_perf --locked -- "export_end_to_end/jpeg"
```

The phase hooks in `mappamente::export::bench` call the production functions:
the per-export font database, usvg parsing, `svg2pdf::to_chunk`, JPEG surface
rendering and the JPEG encoder. `svg_generate` includes layout computation
because that is what `export_svg` and the PDF/JPEG paths do.

### Datasets

Deterministic `mappamente_core::bench_data` datasets:

- 100, 500 and 1,000 balanced nodes;
- 1,000 wide nodes;
- 200 text-heavy nodes;
- 500 deep nodes;
- 100 CJK nodes (`generate_cjk(100)`), with labels such as
  `节点 0：地图数据测试 αβγ`, exercising Han and Greek fallback faces.

### Results (Criterion medians, 95% interval in parentheses)

| Phase | Dataset | Median |
| --- | --- | ---: |
| Font database init (real per export) | all | 287.09 ms (281.94–292.62 ms) |
| SVG generation | 100 balanced | 0.809 ms (0.767–0.835 ms) |
| SVG generation | 500 balanced | 4.686 ms (4.415–5.153 ms) |
| SVG generation | 1,000 balanced | 8.912 ms (8.656–9.182 ms) |
| SVG generation | 1,000 wide | 8.988 ms (8.807–9.199 ms) |
| SVG generation | 200 text-heavy | 11.120 ms (10.347–11.885 ms) |
| SVG generation | 500 deep | 4.024 ms (3.816–4.412 ms) |
| SVG generation | 100 CJK | 0.746 ms (0.737–0.757 ms) |
| usvg parse | 100 balanced | 34.909 ms (33.728–36.091 ms) |
| usvg parse | 500 balanced | 240.86 ms (195.36–293.24 ms) |
| usvg parse | 1,000 balanced | 474.85 ms (422.74–529.06 ms) |
| usvg parse | 1,000 wide | 427.80 ms (394.75–461.32 ms) |
| usvg parse | 200 text-heavy | 1.8514 s (1.8053–1.8969 s) |
| usvg parse | 500 deep | 161.15 ms (154.28–168.87 ms) |
| usvg parse | 100 CJK | 7.1275 s (6.9263–7.3495 s) |
| PDF conversion (`to_chunk`) | 100 balanced | 11.975 ms (11.582–12.386 ms) |
| PDF conversion | 500 balanced | 54.022 ms (52.203–56.241 ms) |
| PDF conversion | 1,000 balanced | 112.92 ms (107.47–120.15 ms) |
| PDF conversion | 1,000 wide | 118.17 ms (113.28–122.68 ms) |
| PDF conversion | 200 text-heavy | 328.72 ms (315.19–342.52 ms) |
| PDF conversion | 500 deep | 40.019 ms (38.264–43.024 ms) |
| PDF conversion | 100 CJK | 17.259 ms (16.417–18.097 ms) |
| JPEG render | 100 balanced | 224.07 ms (215.80–232.82 ms) |
| JPEG render | 1,000 balanced | 404.56 ms (388.49–426.72 ms) |
| JPEG render | 1,000 wide | 764.34 ms (751.75–776.32 ms) |
| JPEG render | 200 text-heavy | 1.3824 s (1.3556–1.4079 s) |
| JPEG render | 500 deep | 55.752 ms (54.303–57.386 ms) |
| JPEG encode | 100 balanced | 2.3873 s (2.3567–2.4111 s) |
| JPEG encode | 1,000 balanced | 2.4170 s (2.4013–2.4325 s) |
| JPEG encode | 200 text-heavy | 2.4338 s (2.4104–2.4545 s) |
| End-to-end PDF | 100 balanced | 349.68 ms (341.26–360.20 ms) |
| End-to-end PDF | 1,000 balanced | 736.73 ms (730.22–743.41 ms) |
| End-to-end PDF | 100 CJK | 7.9178 s (7.6023–8.2127 s) |
| End-to-end JPEG (64 Mpx) | 100 balanced | 3.0360 s (3.0005–3.0872 s) |

Notes:

- `jpeg_encode` uses `iter_batched`; the RGBA clone is setup, not measured.
  The production encoder is still the measured function.
- `font_initialize` reloads the system font database and rebuilds the
  dedicated export database on every iteration; it is not a global cache.
  These measurements have a warm OS font cache; a cold first export can be
  slower.
- `svg_generate` includes layout computation; `pdf_convert` measures only
  `svg2pdf::to_chunk`, while end-to-end PDF includes page assembly and I/O.
- CJK fallback faces remain file-backed after P1. The 7.13 s parse for only
  100 CJK labels is the measured cost of those fallback files and is the main
  remaining export bottleneck. It is not a P1 regression; the primary stack
  faces are preloaded and the CJK faces are not.
- End-to-end measurements include atomic file writes. GUI export additionally
  includes the file dialog and UI state; benchmark numbers are not GUI latency.
- The 5,000-node JPEG was deliberately not executed. No cross-platform
  benchmark was run. All benchmark cases defined in `export_perf.rs` at the
  time of the P4 run were compiled and executed for that section.

## P5 - Font fallback performance (2026-12-02)

This section is separate from the M5/P4 history and was collected after the
P5 fallback-resolution optimization.

### Baseline and diagnosis

P4 CJK baseline (100 deterministic labels with Han and Greek characters):

- usvg parse: **7.1275 s** (6.9263–7.3495 s).
- End-to-end PDF: **7.9178 s** (7.6023–8.2127 s).

Temporary instrumentation of the default usvg fallback resolver showed:

- 100 fallback selections, one per label;
- 21,100 candidate face checks in total, maximum 211 per selection;
- 210 distinct candidate font files, 68.0 MiB total;
- 1 selected fallback face: HP Simplified Hans Light
  (`C:\Windows\Fonts\hpsimplifiedhans-light.ttf`).

The cost is not repeated shaping of the selected face alone. The default
selector walks the face list and calls `fontdb.has_char` for coverage, which
opens/memory-maps a file for each candidate. The same 210-file scan was
repeated for every label. That is the measured cause; exact time per file was
not attributed because the library does not expose that counter.

### Strategies evaluated

1. **Targeted preload of the selected fallback face.** A probe with the main
   stack plus the selected HP face as owned bytes measured 2.859 s in a debug
   probe versus 2.99 s for cache-only; the difference was not meaningful.
   Preloading all 210 candidate files would retain 68 MiB and still require
   discovering the candidates safely. Rejected as a primary strategy.
2. **Deduplicated font-file loading.** The 210 candidates are 210 distinct
   paths; P1 already deduplicates by path. No gain for this workload.
3. **Alternative database reconstruction.** Font initialization is 287 ms,
   while the CJK parse is seconds. Rebuilding metadata is not the bottleneck;
   changing it would not fix the repeated coverage scans.
4. **Per-export fallback-selection memoization (chosen).** The resolver caches
   the result of the exact default fallback function for the key
   `(character, ordered used-font IDs)`. The database is immutable during one
   parse, so replaying the same result is behaviorally identical. The cache is
   created inside `tree_from_markup`, lives only for that parse, and stores no
   font bytes or global state.

### After (P5)

| Case | Before | After | Difference |
| --- | ---: | ---: | ---: |
| CJK 100 usvg parse | 7.1275 s | **2.0330 s** | −5.0945 s (−71.5%, 3.51×) |
| CJK 100 end-to-end PDF | 7.9178 s | **2.3562 s** | −5.5616 s (−70.2%, 3.36×) |
| CJK 100 parse, repeated run | — | 1.8435 s | — |
| Mixed 100 usvg parse | — | **1.0467 s** | new case |
| Greek 100 usvg parse | — | **38.483 ms** | new case |
| Mixed text-heavy 100 usvg parse | — | **4.1161 s** | new case |
| Mixed 100 end-to-end PDF | — | **1.5757 s** | new case |
| Mixed 100 PDF exported twice | — | **3.0789 s** | 2× single export |
| 1,000 balanced parse | 474.85 ms | 337.13 ms observed | not attributed to P5; no fallback |
| Font database init | 287.09 ms | 287.09 ms historical | unchanged by P5 |

The CJK improvement is 3.5× on the benchmark case. The cache had 1 miss and
99 hits in the diagnostic probe. The first fallback scan still reads candidate
files; subsequent identical labels do not.

### Memory

- The cache stores only `(char, Vec<fontdb::ID>) -> Option<ID>` entries.
  The CJK probe produced **1 entry**; no font bytes are retained.
- P1 still owns 19.57 MiB of primary/preload font data per export. The 68.0 MiB
  of fallback candidates are **not** loaded by the selected strategy.
- Peak working set measured for a standalone CJK parse benchmark process:
  **391.5 MiB**. This includes the benchmark harness, system database, P1
  database and usvg tree; it is not a before/after delta.
- The cache is per export and drops with the resolver/tree. It is not a global
  cache.

### Equivalence

- Cached versus default resolver, special-script map: same tree size, same
  glyph path count, **identical RGBA pixels**; same PDF info and MediaBox.
- PyMuPDF comparison of cached/default PDFs:
  - special-script map: 1 page, same embedded font set and identical page
    raster; the exact text/font-extraction run preceded the later add of a
    kana label, so the final automated test covers pixels and PDF metadata;
  - mixed 50: 24 pages, 1,093 extracted characters, same font set
    (`SegoeUI`, `HPSimplifiedHans-Regular`, `HPSimplifiedHans-Light`,
    `MalgunGothic`), identical page raster.
- Repeated exports in the same process: same PDF metadata, page count and
  MediaBox; the test does not require byte-identical PDFs because font-subset
  object ordering can vary without changing the rendered document.
- Latin, Greek, Han, Japanese kana, Korean, emoji, punctuation and missing
  private-use glyphs are covered by the tests. Bold/italic and collection face
  identity remain covered by the P1 system tests.
- Missing files and reconstruction mismatch retain the P1 fallback behavior;
  no new file loading or unsafe code was introduced.

### Benchmark additions and commands

Added permanent cases for Greek, mixed Latin/CJK, mixed text-heavy and repeated
PDF export. All existing balanced, wide, text-heavy and deep cases remain.

```powershell
cargo bench -p mappamente --bench export_perf --locked --no-run -j 1
cargo bench -p mappamente --bench export_perf --locked -- "usvg_parse/100_cjk"
cargo bench -p mappamente --bench export_perf --locked -- "usvg_parse/100_mixed"
cargo bench -p mappamente --bench export_perf --locked -- "usvg_parse/100_greek"
cargo bench -p mappamente --bench export_perf --locked -- "usvg_parse/100_mixed_text_heavy"
cargo bench -p mappamente --bench export_perf --locked -- "export_end_to_end/pdf/100_cjk"
cargo bench -p mappamente --bench export_perf --locked -- "export_end_to_end/pdf/100_mixed"
cargo bench -p mappamente --bench export_perf --locked -- "export_end_to_end/pdf/100_mixed/twice"
```

Environment: Windows 11, Ryzen 5 5625U, 7.3 GiB usable RAM, Rust 1.97.0,
Criterion 100 ms warm-up / 250 ms measurement / 10 samples. Only Windows was
measured. The 5,000-node JPEG was not run.

### Limitations

- The cache only helps repeated fallback inputs. The first scan remains; a
  document with many unique missing characters still pays the scan cost.
- Selected fallback faces remain file-backed. Shaping still opens them per text
  run; the cache removes repeated selection/coverage scans, not all font I/O.
- Mixed text-heavy parsing remains expensive (4.1 s) because of shaping volume
  and multiple scripts.
- No cross-platform measurements; Linux/macOS font fallback may differ.
- The cache is not persisted and cannot be shared across exports. This is
  intentional: no global cache and no stale font database.
