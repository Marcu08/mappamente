//! Export the current map to SVG, PDF, PNG or JPEG.
//!
//! SVG is rendered by the headless core renderer. PDF keeps vectors and text
//! through `svg2pdf`; PNG and JPEG are rasterised from the same SVG with
//! `resvg` so all formats share one layout and one palette.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Cursor, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use mappamente_core::MindMap;
use mappamente_core::export::svg::{self, FONT_FAMILY_NAMES, SvgOptions};
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref};
use resvg::usvg::fontdb::{Database, Family, ID, Source};
use svg2pdf::ConversionOptions;

/// Raster scale used for JPEG exports (2x keeps labels crisp on screens).
const JPEG_SCALE: f32 = 2.0;
/// Maximum JPEG side, to keep memory use and file size bounded.
const MAX_JPEG_SIDE: f32 = 16_384.0;
/// Maximum total JPEG pixels.
///
/// 64 Mpx is 244 MiB as RGBA; the measured process peak is roughly 1.77x that
/// surface once the RGB and encoder buffers are included.
const MAX_JPEG_PIXELS: u64 = 64_000_000;

/// A3 landscape in PDF points (420 × 297 mm).
const PDF_PAGE_WIDTH: f32 = 1_190.55;
const PDF_PAGE_HEIGHT: f32 = 841.89;
const PDF_MARGIN: f32 = 18.0;
/// Refuse pathological maps instead of writing thousands of pages.
const MAX_PDF_PAGES: usize = 32;
/// A tiled page must contain at least this fraction of a usable page. A
/// smaller remainder is folded into the previous row/column by reducing the
/// shared scale slightly, instead of producing a nearly blank page.
const MIN_PDF_TILE_COVERAGE: f32 = 0.20;

/// Windows may keep a destination open briefly after another process touched
/// it. Rename is retried instead of deleting the destination up front.
const RENAME_ATTEMPTS: usize = 8;
const RENAME_BACKOFF_MS: u64 = 20;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub fn export_svg(map: &MindMap, path: &Path) -> Result<()> {
    let markup = svg::to_svg(map, &SvgOptions::default());
    write_export(path, markup.as_bytes())
}

pub fn export_pdf(map: &MindMap, path: &Path) -> Result<()> {
    export_pdf_with_info(map, path).map(|_| ())
}

/// Exports a PDF and returns the metadata of the generated pages.
///
/// The metadata is derived from the same page layout and transform used to
/// write the PDF, so it describes the actual file rather than the map's
/// requested dimensions.
pub fn export_pdf_with_info(map: &MindMap, path: &Path) -> Result<PdfExportInfo> {
    let options = SvgOptions::default();
    let markup = svg::to_svg(map, &options);
    let tree = svg_tree(&markup)?;
    let (pdf, info) = tiled_pdf_with_info(&tree, options.metrics.font_size)?;
    write_export(path, &pdf)?;
    Ok(info)
}

/// Writes complete output through a sibling temporary file.
///
/// The temporary file keeps the destination extension, so format sniffing and
/// tools that look at the file name see the right type even before the rename.
/// The destination is only replaced after the temporary file is fully written
/// and synchronised; it is never removed before that point.
fn write_export(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow!("the destination path has no valid file name"))?;
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| {
            !extension.is_empty() && extension.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .unwrap_or("bin");
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{name}.{}.{sequence}.{extension}",
        std::process::id()
    ));
    write_new_then_replace(&temporary, path, bytes)
        .with_context(|| format!("cannot write {}", path.display()))
}

/// Creates `temporary`, syncs it, then replaces `destination` by renaming it.
/// Leaves `destination` untouched on any failure and removes the temporary.
fn write_new_then_replace(temporary: &Path, destination: &Path, bytes: &[u8]) -> Result<()> {
    let created = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temporary)?;
        file.write_all(bytes)?;
        file.sync_all()
            .with_context(|| format!("cannot sync {}", temporary.display()))?;
        Ok(())
    })();

    if let Err(error) = created {
        let _ = fs::remove_file(temporary);
        return Err(error);
    }

    // Both paths live in the same directory, so rename stays on one filesystem.
    // On Windows `fs::rename` uses MoveFileEx with MOVEFILE_REPLACE_EXISTING;
    // on Unix it is an atomic replacement within the same directory.
    let mut last_error = None;
    for attempt in 0..RENAME_ATTEMPTS {
        match fs::rename(temporary, destination) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt + 1 < RENAME_ATTEMPTS {
                    thread::sleep(Duration::from_millis(RENAME_BACKOFF_MS));
                }
            }
        }
    }

    let _ = fs::remove_file(temporary);
    Err(match last_error {
        Some(error) => error.into(),
        None => anyhow!("cannot replace {}", destination.display()),
    })
}

/// Metadata describing the PDF that was actually generated.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PdfExportInfo {
    /// Total pages in the PDF.
    pub pages: usize,
    /// Horizontal tile count.
    pub columns: usize,
    /// Vertical tile count.
    pub rows: usize,
    /// Page width in PDF points.
    pub page_width_pt: f32,
    /// Page height in PDF points.
    pub page_height_pt: f32,
    /// PDF points per SVG user unit. All pages share this scale.
    pub effective_scale: f32,
    /// Estimated text size in PDF points (`font_size * effective_scale`).
    pub text_size_pt: f32,
}

/// Coarse readability classification for normal print size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PdfReadability {
    /// Estimated text is at least 9 pt.
    Readable,
    /// Estimated text is between 6 and 9 pt.
    Small,
    /// Estimated text is below 6 pt; the PDF is mainly an overview.
    Overview,
}

const PDF_READABLE_TEXT_PT: f32 = 9.0;
const PDF_SMALL_TEXT_PT: f32 = 6.0;

impl PdfExportInfo {
    /// Whether the PDF uses more than one page.
    #[must_use]
    pub fn is_tiled(self) -> bool {
        self.pages > 1
    }

    /// Percentage of the natural SVG size (100% means one SVG unit per point).
    #[must_use]
    pub fn scale_percent(self) -> f32 {
        self.effective_scale * 100.0
    }

    /// Estimated readability at normal print size.
    ///
    /// This is deliberately a coarse classification based on the transformed
    /// font size, not a guarantee: font metrics and printer resolution can
    /// change the perceived size.
    #[must_use]
    pub fn readability(self) -> PdfReadability {
        if self.text_size_pt >= PDF_READABLE_TEXT_PT {
            PdfReadability::Readable
        } else if self.text_size_pt >= PDF_SMALL_TEXT_PT {
            PdfReadability::Small
        } else {
            PdfReadability::Overview
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PdfLayout {
    page_width_pt: f32,
    page_height_pt: f32,
    columns: usize,
    rows: usize,
    scale: f32,
}

impl PdfLayout {
    fn pages(self) -> usize {
        self.columns * self.rows
    }

    fn info(self, font_size: f32) -> PdfExportInfo {
        // `to_chunk` normalises the SVG XObject to a unit square; the page
        // content transform then scales it by `width * scale` and
        // `height * scale` PDF points. The composite SVG-to-PDF scale is
        // therefore `scale` points per SVG user unit on every page.
        PdfExportInfo {
            pages: self.pages(),
            columns: self.columns,
            rows: self.rows,
            page_width_pt: self.page_width_pt,
            page_height_pt: self.page_height_pt,
            effective_scale: self.scale,
            text_size_pt: font_size * self.scale,
        }
    }
}

/// Computes page size, tiling grid and effective scale for a drawing.
///
/// All pages use one uniform scale. The grid only changes the page offsets;
/// it does not introduce per-page scale differences.
fn pdf_layout(width: f32, height: f32) -> Result<PdfLayout> {
    if !width.is_finite() || !height.is_finite() || width < 0.0 || height < 0.0 {
        return Err(anyhow!(
            "cannot export this drawing to PDF: invalid dimensions {width} x {height}"
        ));
    }
    let width = width.max(1.0);
    let height = height.max(1.0);
    let page_width_pt = if width + PDF_MARGIN * 2.0 <= PDF_PAGE_WIDTH {
        width + PDF_MARGIN * 2.0
    } else {
        PDF_PAGE_WIDTH
    };
    let page_height_pt = if height + PDF_MARGIN * 2.0 <= PDF_PAGE_HEIGHT {
        height + PDF_MARGIN * 2.0
    } else {
        PDF_PAGE_HEIGHT
    };
    let usable_width = (page_width_pt - PDF_MARGIN * 2.0).max(1.0);
    let usable_height = (page_height_pt - PDF_MARGIN * 2.0).max(1.0);
    let (columns, rows, scale) = pdf_page_layout(width, height, usable_width, usable_height)?;
    Ok(PdfLayout {
        page_width_pt,
        page_height_pt,
        columns,
        rows,
        scale,
    })
}

/// Small drawings become one snug page; larger drawings are tiled on A3
/// landscape pages. The page cap can reduce the shared scale.
fn tiled_pdf_with_info(
    tree: &resvg::usvg::Tree,
    font_size: f32,
) -> Result<(Vec<u8>, PdfExportInfo)> {
    let size = tree.size();
    let raw_width = size.width();
    let raw_height = size.height();
    let layout = pdf_layout(raw_width, raw_height)?;
    let width = raw_width.max(1.0);
    let height = raw_height.max(1.0);
    let page_count = layout.pages();
    let scale = layout.scale;

    let (chunk, svg_ref) = svg2pdf::to_chunk(tree, ConversionOptions::default())
        .map_err(|error| anyhow!("cannot convert the drawing to PDF: {error}"))?;

    let mut alloc = Ref::new(1);
    let catalog_id = alloc.bump();
    let pages_id = alloc.bump();
    let mut page_ids = Vec::with_capacity(page_count);
    let mut content_ids = Vec::with_capacity(page_count);
    for _ in 0..page_count {
        page_ids.push(alloc.bump());
        content_ids.push(alloc.bump());
    }
    let mut remap = HashMap::with_capacity(page_count * 8);
    let chunk = chunk.renumber(|old| *remap.entry(old).or_insert_with(|| alloc.bump()));
    let svg_id = *remap
        .get(&svg_ref)
        .ok_or_else(|| anyhow!("cannot embed the drawing in the PDF"))?;
    let svg_name = Name(b"S1");

    let mut pdf = Pdf::new();
    pdf.catalog(catalog_id).pages(pages_id);
    pdf.pages(pages_id)
        .kids(page_ids.iter().copied())
        .count(page_count as i32);

    let usable_width = (layout.page_width_pt - PDF_MARGIN * 2.0).max(1.0);
    let usable_height = (layout.page_height_pt - PDF_MARGIN * 2.0).max(1.0);
    let mut page_index = 0;
    for row in 0..layout.rows {
        for column in 0..layout.columns {
            let page_id = page_ids[page_index];
            let content_id = content_ids[page_index];
            page_index += 1;

            let mut page = pdf.page(page_id);
            page.media_box(Rect::new(
                0.0,
                0.0,
                layout.page_width_pt,
                layout.page_height_pt,
            ));
            page.parent(pages_id);
            page.contents(content_id);
            let mut resources = page.resources();
            resources.x_objects().pair(svg_name, svg_id);
            resources.finish();
            page.finish();

            let x = if layout.columns == 1 {
                (layout.page_width_pt - width * scale) / 2.0
            } else {
                PDF_MARGIN - column as f32 * usable_width
            };
            let y = if layout.rows == 1 {
                (layout.page_height_pt - height * scale) / 2.0
            } else {
                PDF_MARGIN - height * scale + (row as f32 + 1.0) * usable_height
            };

            let mut content = Content::new();
            content.save_state();
            content.rect(PDF_MARGIN, PDF_MARGIN, usable_width, usable_height);
            content.clip_nonzero();
            content.end_path();
            content.transform([width * scale, 0.0, 0.0, height * scale, x, y]);
            content.x_object(svg_name);
            content.restore_state();
            pdf.stream(content_id, &content.finish());
        }
    }

    pdf.extend(&chunk);
    Ok((pdf.finish(), layout.info(font_size)))
}

/// Chooses the tiling grid, shrinking very large drawings just enough to keep
/// the PDF under [`MAX_PDF_PAGES`] pages.
///
/// `ceil` can leave a very thin final row or column (for example a third
/// column containing only 31 pt of a 2340 pt drawing). Such a page is
/// technically non-empty but visually blank. When the final tile is below
/// [`MIN_PDF_TILE_COVERAGE`], reduce the shared scale just enough to fold that
/// remainder into the previous tile. The reduction is uniform and never
/// removes content; it only avoids a near-empty page.
fn pdf_page_layout(
    width: f32,
    height: f32,
    usable_width: f32,
    usable_height: f32,
) -> Result<(usize, usize, f32)> {
    let mut scale = 1.0_f32;
    // The loop is bounded: each iteration either shrinks the scale or returns.
    // If the bound is exhausted we fail instead of emitting a one-page PDF
    // with a microscopic scale and clipped content.
    for _ in 0..128 {
        let columns = ((width * scale) / usable_width).ceil().max(1.0) as usize;
        let rows = ((height * scale) / usable_height).ceil().max(1.0) as usize;

        if columns.saturating_mul(rows) > MAX_PDF_PAGES {
            scale *= 0.95;
            continue;
        }

        let mut reduced = false;
        if columns > 1 {
            let last = width * scale - (columns - 1) as f32 * usable_width;
            if last < usable_width * MIN_PDF_TILE_COVERAGE {
                let target = ((columns - 1) as f32 * usable_width / width).max(f32::MIN_POSITIVE);
                let next = target * (1.0 - 8.0 * f32::EPSILON);
                if next < scale {
                    scale = next;
                    reduced = true;
                }
            }
        }
        if rows > 1 {
            let last = height * scale - (rows - 1) as f32 * usable_height;
            if last < usable_height * MIN_PDF_TILE_COVERAGE {
                let target = ((rows - 1) as f32 * usable_height / height).max(f32::MIN_POSITIVE);
                let next = target * (1.0 - 8.0 * f32::EPSILON);
                if next < scale {
                    scale = next;
                    reduced = true;
                }
            }
        }

        if !reduced {
            return Ok((columns, rows, scale));
        }
    }

    Err(anyhow!(
        "cannot export this drawing to PDF within {MAX_PDF_PAGES} pages: \
         the required scale is too small for a reliable document"
    ))
}

/// Initial scale used for JPEG export. Never floor it: a minimum scale would
/// defeat `MAX_JPEG_SIDE` and could request a multi-gigapixel buffer.
///
/// The pixel budget can reduce this scale further.
fn jpeg_scale(maxdim: f32) -> f32 {
    JPEG_SCALE.min(MAX_JPEG_SIDE / maxdim.max(1.0))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct JpegSize {
    width: u32,
    height: u32,
    scale: f32,
}

impl JpegSize {
    fn pixels(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// Computes a JPEG surface that satisfies both the side and the total-pixel
/// budgets, preserving the map's aspect ratio.
///
/// The search is done on the uniform scale before any raster allocation. The
/// final dimensions are the ceiling of the scaled SVG size, with a minimum of
/// one pixel per side. Because the scale is uniform, a one-pixel ceiling
/// difference is the only possible aspect-ratio deviation.
fn jpeg_size(width: f32, height: f32) -> Option<JpegSize> {
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let initial_scale = jpeg_scale(width.max(height));
    if !initial_scale.is_finite() || initial_scale <= 0.0 {
        return None;
    }
    if let Some((width, height)) = jpeg_dimensions_at(width, height, initial_scale) {
        let size = JpegSize {
            width,
            height,
            scale: initial_scale,
        };
        if size.pixels() <= MAX_JPEG_PIXELS {
            return Some(size);
        }
    }

    // The scale is monotonic in the pixel count. Binary search the largest
    // representable scale whose ceiled surface fits the pixel budget.
    let mut low = 0.0_f32;
    let mut high = initial_scale;
    for _ in 0..48 {
        let middle = (low + high) * 0.5;
        if middle <= low || middle >= high {
            break;
        }
        match jpeg_dimensions_at(width, height, middle) {
            Some((width, height)) if u64::from(width) * u64::from(height) <= MAX_JPEG_PIXELS => {
                low = middle;
            }
            _ => high = middle,
        }
    }
    if low <= 0.0 {
        return None;
    }

    let (width, height) = jpeg_dimensions_at(width, height, low)?;
    let size = JpegSize {
        width,
        height,
        scale: low,
    };
    (size.pixels() <= MAX_JPEG_PIXELS).then_some(size)
}

fn jpeg_dimensions_at(width: f32, height: f32, scale: f32) -> Option<(u32, u32)> {
    let side_limit = f64::from(MAX_JPEG_SIDE);
    let width = (f64::from(width) * f64::from(scale)).ceil().max(1.0);
    let height = (f64::from(height) * f64::from(scale)).ceil().max(1.0);
    if !width.is_finite() || !height.is_finite() || width > side_limit || height > side_limit {
        return None;
    }
    Some((width as u32, height as u32))
}

pub fn export_jpeg(map: &MindMap, path: &Path) -> Result<()> {
    let markup = svg::to_svg(map, &SvgOptions::default());
    let tree = svg_tree(&markup)?;
    let (size, rgba) = render_jpeg_surface(&tree)?;
    let bytes = encode_jpeg_rgba(size.width, size.height, rgba)?;
    write_export(path, &bytes)
}

/// Exports the map as a lossless PNG at the same bounded raster size as JPEG.
pub fn export_png(map: &MindMap, path: &Path) -> Result<()> {
    let markup = svg::to_svg(map, &SvgOptions::default());
    let tree = svg_tree(&markup)?;
    let (size, rgba) = render_jpeg_surface(&tree)?;
    let bytes = encode_png_rgba(size.width, size.height, rgba)?;
    write_export(path, &bytes)
}

/// Exports the map as an OPML 2.0 document.
pub fn export_opml(map: &MindMap, path: &Path) -> Result<()> {
    let text = mappamente_core::io::opml::to_opml(map);
    write_export(path, text.as_bytes())
}

/// Exports the map as a FreeMind `.mm` document.
pub fn export_freemind(map: &MindMap, path: &Path) -> Result<()> {
    let text = mappamente_core::io::freemind::to_freemind(map);
    write_export(path, text.as_bytes())
}

/// Renders the map to RGBA pixels for the system clipboard ("copy as image").
pub fn render_map_rgba(map: &MindMap) -> Result<(u32, u32, Vec<u8>)> {
    let markup = svg::to_svg(map, &SvgOptions::default());
    let tree = svg_tree(&markup)?;
    let (size, rgba) = render_jpeg_surface(&tree)?;
    Ok((size.width, size.height, rgba))
}

fn render_jpeg_surface(tree: &resvg::usvg::Tree) -> Result<(JpegSize, Vec<u8>)> {
    let tree_size = tree.size();
    let Some(size) = jpeg_size(tree_size.width(), tree_size.height()) else {
        return Err(anyhow!("cannot determine a valid JPEG export size"));
    };
    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(size.width, size.height) else {
        return Err(anyhow!(
            "cannot allocate the JPEG image buffer ({}×{} pixels)",
            size.width,
            size.height
        ));
    };
    resvg::render(
        tree,
        resvg::tiny_skia::Transform::from_scale(size.scale, size.scale),
        &mut pixmap.as_mut(),
    );
    Ok((size, pixmap.take()))
}

fn encode_jpeg_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<Vec<u8>> {
    let Some(image) = image::RgbaImage::from_raw(width, height, rgba) else {
        return Err(anyhow!("cannot build the JPEG image buffer"));
    };
    let mut encoded = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut encoded, image::ImageFormat::Jpeg)
        .context("cannot encode the JPEG image")?;
    Ok(encoded.into_inner())
}

fn encode_png_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<Vec<u8>> {
    let Some(image) = image::RgbaImage::from_raw(width, height, rgba) else {
        return Err(anyhow!("cannot build the PNG image buffer"));
    };
    let mut encoded = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut encoded, image::ImageFormat::Png)
        .context("cannot encode the PNG image")?;
    Ok(encoded.into_inner())
}

fn svg_tree(markup: &str) -> Result<resvg::usvg::Tree> {
    tree_from_markup(markup, std::sync::Arc::new(export_font_db()))
}

fn tree_from_markup(markup: &str, fontdb: Arc<Database>) -> Result<resvg::usvg::Tree> {
    // usvg calls the fallback selector once for every missing glyph. The
    // default selector scans the whole database and checks coverage by
    // opening font files. The same (character, used-font list) pair is common
    // in repeated labels, so cache the resolver result for the duration of
    // this export. The cache never changes the selected ID: it replays the
    // default resolver for the same immutable database and inputs.
    type FallbackKey = (char, Vec<ID>);
    type FallbackCache = Mutex<HashMap<FallbackKey, Option<ID>>>;
    let cache: Arc<FallbackCache> = Arc::new(Mutex::new(HashMap::new()));
    let default_fallback = resvg::usvg::FontResolver::default_fallback_selector();
    let resolver = resvg::usvg::FontResolver {
        select_font: resvg::usvg::FontResolver::default_font_selector(),
        select_fallback: Box::new(move |character, used, db| {
            let key = (character, used.to_vec());
            if let Some(cached) = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&key)
                .copied()
            {
                return cached;
            }
            let selected = default_fallback(character, used, db);
            cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(key, selected);
            selected
        }),
    };
    let options = resvg::usvg::Options {
        fontdb,
        font_resolver: resolver,
        ..Default::default()
    };
    resvg::usvg::Tree::from_str(markup, &options)
        .map_err(|error| anyhow!("cannot prepare the drawing: {error}"))
}

/// Builds the font database for a single export.
///
/// `fontdb` memory-maps a `Source::File` on every `with_face_data` call. usvg
/// calls it for every text run, so a map with thousands of labels opens the
/// same font file thousands of times. The export therefore rebuilds the
/// system database with the faces named by the SVG stack held as owned bytes;
/// all other faces stay file-backed so fallback, collections, styles and
/// weights keep the system selection order.
///
/// The database is local to the export and dropped afterwards. It is not a
/// global cache: the system database itself is still loaded per export.
fn export_font_db() -> Database {
    let mut system = Database::new();
    system.load_system_fonts();
    build_export_database(system)
}

/// Rebuilds a loaded system database for one export.
fn build_export_database(mut system: Database) -> Database {
    let preload_families = preload_families(&system);
    let preload_paths: HashSet<&Path> = system
        .faces()
        .filter(|face| {
            face.families
                .iter()
                .any(|(name, _)| family_is_preloaded(name, &preload_families))
        })
        .filter_map(|face| source_path(&face.source))
        .collect();

    let mut export = Database::new();
    copy_default_families(&system, &mut export);

    let mut loaded_paths = HashSet::new();
    let mut loaded_binary = HashSet::new();
    for face in system.faces() {
        match &face.source {
            Source::File(path) | Source::SharedFile(path, _) => {
                if !loaded_paths.insert(path.clone()) {
                    continue;
                }
                if preload_paths.contains(path.as_path()) {
                    match fs::read(path) {
                        Ok(bytes) => {
                            export.load_font_data(bytes);
                        }
                        Err(_) => {
                            let _ = export.load_font_file(path);
                        }
                    }
                } else {
                    // Keep the face available for fallback without copying the
                    // whole system font collection into memory.
                    let _ = export.load_font_file(path);
                }
            }
            Source::Binary(data) => {
                let bytes = data.as_ref().as_ref();
                let key = (bytes.as_ptr() as usize, bytes.len());
                if loaded_binary.insert(key) {
                    export.load_font_data(bytes.to_vec());
                }
            }
        }
    }

    // If rebuilding changed the number of faces, the selection could differ.
    // Fall back to the system database, but repair its generic defaults first:
    // the raw database may still point at Arial/Times New Roman on a host where
    // those families are absent. Returning it unresolved would reintroduce the
    // P25 bug in exactly this degraded path.
    if system.faces().next().is_some() && export.faces().count() != system.faces().count() {
        let families = resolved_default_families(&system);
        apply_default_families(&mut system, &families);
        return system;
    }
    export
}

/// Families whose files are copied into owned memory for one export.
///
/// The named families come from the SVG font stack. The generic names are the
/// database defaults for `sans-serif`, `serif` (usvg's final fallback) and the
/// remaining generics, so any face reachable from the stack is covered.
fn preload_families(system: &Database) -> Vec<String> {
    let mut families: Vec<String> = FONT_FAMILY_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    for family in [
        Family::Serif,
        Family::SansSerif,
        Family::Cursive,
        Family::Fantasy,
        Family::Monospace,
    ] {
        families.push(resolve_generic_family(system, family));
    }
    families
}

fn family_is_preloaded(name: &str, families: &[String]) -> bool {
    families
        .iter()
        .any(|family| name.eq_ignore_ascii_case(family))
}

/// Resolves a generic font family to a family that actually exists.
///
/// `fontdb` starts with Arial/Times New Roman/etc. as generic defaults. Those
/// names exist on Windows and macOS but not on a typical Linux host. Copying
/// the unresolved default would leave `sans-serif` pointing at a missing
/// family, so usvg would fail to select text and svg2pdf would emit outlines.
fn resolve_generic_family(database: &Database, family: Family<'_>) -> String {
    let preferred = database.family_name(&family).to_owned();
    if family_exists(database, &preferred) {
        return preferred;
    }

    let candidates: &[&str] = match family {
        Family::Serif => &[
            "DejaVu Serif",
            "Liberation Serif",
            "Noto Serif",
            "Times New Roman",
            "Georgia",
        ],
        Family::SansSerif => &[
            "DejaVu Sans",
            "Liberation Sans",
            "Noto Sans",
            "Ubuntu",
            "Cantarell",
            "Arial",
            "Helvetica",
            "Segoe UI",
        ],
        Family::Cursive => &["Comic Sans MS", "DejaVu Sans", "Noto Sans", "Arial"],
        Family::Fantasy => &["Impact", "Papyrus", "DejaVu Sans", "Noto Sans", "Arial"],
        Family::Monospace => &[
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Noto Sans Mono",
            "Courier New",
            "Menlo",
            "Consolas",
        ],
        Family::Name(_) => &[],
    };
    for candidate in candidates {
        if family_exists(database, candidate) {
            return (*candidate).to_owned();
        }
    }

    // Last resort: keep the system's preferred name, or use the first face if
    // the database has one. An empty database keeps its configured names.
    database
        .faces()
        .find_map(|face| face.families.first().map(|(name, _)| name.clone()))
        .unwrap_or(preferred)
}

fn family_exists(database: &Database, name: &str) -> bool {
    database.faces().any(|face| {
        face.families
            .iter()
            .any(|(family, _)| family.eq_ignore_ascii_case(name))
    })
}

fn resolved_default_families(database: &Database) -> [String; 5] {
    [
        resolve_generic_family(database, Family::Serif),
        resolve_generic_family(database, Family::SansSerif),
        resolve_generic_family(database, Family::Cursive),
        resolve_generic_family(database, Family::Fantasy),
        resolve_generic_family(database, Family::Monospace),
    ]
}

fn apply_default_families(database: &mut Database, families: &[String; 5]) {
    database.set_serif_family(families[0].clone());
    database.set_sans_serif_family(families[1].clone());
    database.set_cursive_family(families[2].clone());
    database.set_fantasy_family(families[3].clone());
    database.set_monospace_family(families[4].clone());
}

fn copy_default_families(from: &Database, to: &mut Database) {
    let families = resolved_default_families(from);
    apply_default_families(to, &families);
}

fn source_path(source: &Source) -> Option<&Path> {
    match source {
        Source::File(path) | Source::SharedFile(path, _) => Some(path.as_path()),
        Source::Binary(_) => None,
    }
}

/// Phase hooks for the permanent export benchmarks.
///
/// These are not part of the application API; they exist so Criterion can
/// measure the exact production functions instead of duplicating the pipeline.
#[doc(hidden)]
pub mod bench {
    use std::sync::Arc;

    use super::*;

    /// Measures the real per-export font database initialization.
    pub fn font_database() -> Database {
        export_font_db()
    }

    /// Parses SVG with a font database prepared outside the measured region.
    pub fn svg_tree_with_database(
        markup: &str,
        database: Arc<Database>,
    ) -> Result<resvg::usvg::Tree> {
        tree_from_markup(markup, database)
    }

    /// Builds the tiled PDF and its actual metadata.
    pub fn pdf_bytes_with_info(
        tree: &resvg::usvg::Tree,
        font_size: f32,
    ) -> Result<(Vec<u8>, PdfExportInfo)> {
        tiled_pdf_with_info(tree, font_size)
    }

    /// Renders the production JPEG surface and returns its RGBA pixels.
    pub fn jpeg_surface(tree: &resvg::usvg::Tree) -> Result<(u32, u32, Vec<u8>)> {
        let (size, rgba) = render_jpeg_surface(tree)?;
        Ok((size.width, size.height, rgba))
    }

    /// Encodes RGBA pixels with the production JPEG encoder.
    pub fn encode_jpeg(width: u32, height: u32, rgba: Vec<u8>) -> Result<Vec<u8>> {
        encode_jpeg_rgba(width, height, rgba)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use resvg::usvg::fontdb::{FaceInfo, Query, Stretch, Style, Weight};

    use super::*;

    fn sample() -> MindMap {
        let mut map = MindMap::new("Export", "Root");
        let root = map.root.id.clone();
        map.add_child(&root, "Child").unwrap();
        map
    }

    fn temp_path(extension: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        std::env::temp_dir().join(format!(
            "mappamente-export-{}-{nanos}.{extension}",
            std::process::id()
        ))
    }

    fn temp_dir(label: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-export-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn atomic_write_replaces_an_existing_file() {
        let directory = temp_dir("replace");
        let destination = directory.join("map.pdf");
        std::fs::write(&destination, b"old").unwrap();

        write_new_then_replace(&directory.join("temporary.pdf"), &destination, b"new").unwrap();

        assert_eq!(std::fs::read(&destination).unwrap(), b"new");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn atomic_write_keeps_the_destination_when_the_temporary_cannot_be_created() {
        let directory = temp_dir("failure");
        let destination = directory.join("map.svg");
        std::fs::write(&destination, b"valid").unwrap();
        let blocked = directory.join("temporary.svg");
        std::fs::create_dir(&blocked).unwrap();

        assert!(write_new_then_replace(&blocked, &destination, b"replacement").is_err());

        assert_eq!(std::fs::read(&destination).unwrap(), b"valid");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn atomic_write_does_not_leave_a_temporary_after_a_failed_rename() {
        let directory = temp_dir("rename-failure");
        let destination = directory.join("map.jpg");
        std::fs::write(&destination, b"valid").unwrap();
        let temporary = directory.join("temporary.jpg");
        std::fs::write(&temporary, b"partial").unwrap();
        // A directory cannot be replaced by renaming a file onto it.
        std::fs::remove_file(&destination).unwrap();
        std::fs::create_dir(&destination).unwrap();

        assert!(write_new_then_replace(&temporary, &destination, b"new").is_err());

        assert!(!temporary.exists());
        assert!(destination.is_dir());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn export_replaces_a_previous_valid_file_only_after_generation() {
        let directory = temp_dir("export-replace");
        let path = directory.join("map.svg");
        export_svg(&MindMap::new("First", "Original"), &path).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("Original"));

        export_svg(&MindMap::new("Second", "Updated"), &path).unwrap();
        let svg = std::fs::read_to_string(&path).unwrap();
        assert!(svg.contains("Updated"));
        assert!(!svg.contains("Original"));
        assert_eq!(
            std::fs::read_dir(&directory).unwrap().count(),
            1,
            "no temporary export files must remain"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn export_failure_in_a_missing_directory_creates_nothing() {
        let directory = temp_dir("missing-parent");
        let path = directory.join("absent").join("map.pdf");

        assert!(export_pdf(&sample(), &path).is_err());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn export_caps_hold_for_extreme_geometry() {
        let (columns, rows, _) =
            pdf_page_layout(1_000_000.0, 1_000_000.0, 1_000.0, 1_000.0).unwrap();
        assert!(columns.saturating_mul(rows) <= MAX_PDF_PAGES);
        let jpeg = jpeg_size(1_000_000.0, 1_000_000.0).unwrap();
        assert!(jpeg.width <= MAX_JPEG_SIDE as u32);
        assert!(jpeg.height <= MAX_JPEG_SIDE as u32);
        assert!(jpeg.pixels() <= MAX_JPEG_PIXELS);
        assert!(jpeg_scale(500_000.0) * 500_000.0 <= MAX_JPEG_SIDE);
    }

    fn assert_jpeg_budget(width: f32, height: f32) -> JpegSize {
        let size = jpeg_size(width, height).expect("valid geometry");
        assert!(size.width >= 1);
        assert!(size.height >= 1);
        assert!(size.width <= MAX_JPEG_SIDE as u32);
        assert!(size.height <= MAX_JPEG_SIDE as u32);
        assert!(size.pixels() <= MAX_JPEG_PIXELS);
        size
    }

    #[test]
    fn jpeg_size_keeps_small_maps_below_the_budget() {
        let size = assert_jpeg_budget(500.0, 250.0);

        assert_eq!(size.width, 1_000);
        assert_eq!(size.height, 500);
        assert_eq!(size.scale, 2.0);
        assert!(size.pixels() < MAX_JPEG_PIXELS);
    }

    #[test]
    fn jpeg_size_enforces_the_pixel_budget() {
        for side in [10_000.0, 100_000.0, 1_000_000.0] {
            let size = assert_jpeg_budget(side, side);
            assert!(
                size.pixels() >= MAX_JPEG_PIXELS - 1_000_000,
                "square downscale is too conservative: {size:?}"
            );
        }
    }

    #[test]
    fn jpeg_size_applies_the_side_limit_to_wide_and_deep_maps() {
        let wide = assert_jpeg_budget(20_000.0, 1_000.0);
        assert_eq!(wide.width, 16_384);
        assert!(wide.height <= 820);

        let deep = assert_jpeg_budget(100.0, 1_000_000.0);
        assert_eq!(deep.height, 16_384);
        assert!(deep.width <= 2);
    }

    #[test]
    fn jpeg_size_preserves_the_aspect_ratio_after_downscaling() {
        for (width, height) in [
            (12_345.0, 6_789.0),
            (3_000.0, 1_000.0),
            (20_000.0, 1_000.0),
            (1_000_000.0, 300_000.0),
        ] {
            let size = assert_jpeg_budget(width, height);
            let original = f64::from(width) / f64::from(height);
            let exported = f64::from(size.width) / f64::from(size.height);
            let relative = (exported - original).abs() / original;
            assert!(
                relative < 0.01,
                "aspect changed for {width}x{height}: {size:?} ({relative:.4})"
            );
        }
    }

    #[test]
    fn jpeg_size_rounds_up_and_keeps_at_least_one_pixel() {
        let rounded = jpeg_size(1.2, 0.4).unwrap();
        assert_eq!((rounded.width, rounded.height), (3, 1));

        let minimum = jpeg_size(0.1, 0.1).unwrap();
        assert_eq!((minimum.width, minimum.height), (1, 1));
    }

    #[test]
    fn jpeg_size_rejects_invalid_geometry() {
        for (width, height) in [
            (0.0, 1.0),
            (-1.0, 1.0),
            (1.0, 0.0),
            (f32::NAN, 1.0),
            (1.0, f32::NAN),
            (f32::INFINITY, 1.0),
            (1.0, f32::INFINITY),
        ] {
            assert!(
                jpeg_size(width, height).is_none(),
                "accepted {width}x{height}"
            );
        }
    }

    #[test]
    fn jpeg_size_handles_huge_finite_geometry_without_overflow() {
        let square = assert_jpeg_budget(f32::MAX, f32::MAX);
        assert!(square.pixels() <= MAX_JPEG_PIXELS);

        let strip = assert_jpeg_budget(f32::MAX, 1.0);
        assert_eq!(strip.height, 1);
        assert!(strip.width <= MAX_JPEG_SIDE as u32);
    }

    #[test]
    fn jpeg_size_allows_the_exact_budget_and_reduces_above_it() {
        let exact = assert_jpeg_budget(4_000.0, 4_000.0);
        assert_eq!((exact.width, exact.height), (8_000, 8_000));
        assert_eq!(exact.pixels(), MAX_JPEG_PIXELS);

        let over = assert_jpeg_budget(4_000.1, 4_000.1);
        assert!(over.pixels() <= MAX_JPEG_PIXELS);
        assert!(over.width <= 8_000);
    }

    #[test]
    fn jpeg_size_never_exceeds_limits_across_geometries() {
        for (width, height) in [
            (1.0, 1.0),
            (64.0, 64.0),
            (16_384.0, 16_384.0),
            (100_000.0, 1_000.0),
            (1_000.0, 100_000.0),
            (12_345.6, 7_890.1),
            (1.0, 16_384.0),
            (16_384.0, 1.0),
        ] {
            assert_jpeg_budget(width, height);
        }
    }

    #[test]
    fn exports_svg_pdf_png_and_jpeg() {
        let map = sample();

        let svg_path = temp_path("svg");
        export_svg(&map, &svg_path).unwrap();
        let svg = std::fs::read_to_string(&svg_path).unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("Root"));

        let pdf_path = temp_path("pdf");
        export_pdf(&map, &pdf_path).unwrap();
        let pdf = std::fs::read(&pdf_path).unwrap();
        assert!(pdf.starts_with(b"%PDF"));
        assert!(pdf.len() > 1_000);

        let png_path = temp_path("png");
        export_png(&map, &png_path).unwrap();
        let png = std::fs::read(&png_path).unwrap();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        assert!(png.len() > 1_000);
        let image = image::open(&png_path).unwrap();
        assert!(u64::from(image.width()) * u64::from(image.height()) <= MAX_JPEG_PIXELS);

        let jpeg_path = temp_path("jpg");
        export_jpeg(&map, &jpeg_path).unwrap();
        let jpeg = std::fs::read(&jpeg_path).unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(jpeg.len() > 1_000);
        let image = image::open(&jpeg_path).unwrap();
        assert!(u64::from(image.width()) * u64::from(image.height()) <= MAX_JPEG_PIXELS);

        for path in [svg_path, pdf_path, png_path, jpeg_path] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn png_matches_the_jpeg_raster_and_clipboard_surface() {
        let mut map = sample();
        map.theme = "light".to_owned();
        let path = temp_path("png");
        export_png(&map, &path).unwrap();
        let decoded = image::open(&path).unwrap().to_rgba8();
        let (width, height, rgba) = render_map_rgba(&map).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (width, height));
        assert_eq!(decoded.as_raw().len(), width as usize * height as usize * 4);
        assert_eq!(decoded.as_raw(), &rgba);
        let [expected, ..] = mappamente_core::theme::parse_hex("#f7f8fb").unwrap();
        let pixel = decoded.get_pixel(2, 2);
        assert!(
            i32::from(pixel[0]).abs_diff(i32::from(expected)) <= 2,
            "PNG is lossless: unexpected background pixel {pixel:?}"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn empty_maps_export_in_all_three_formats() {
        let map = MindMap::new("Empty", "");
        let svg_path = temp_path("svg");
        let pdf_path = temp_path("pdf");
        let jpeg_path = temp_path("jpg");

        export_svg(&map, &svg_path).unwrap();
        export_pdf(&map, &pdf_path).unwrap();
        export_jpeg(&map, &jpeg_path).unwrap();

        assert!(roxmltree::Document::parse(&std::fs::read_to_string(&svg_path).unwrap()).is_ok());
        assert!(std::fs::read(&pdf_path).unwrap().starts_with(b"%PDF-"));
        assert!(image::open(&jpeg_path).is_ok());
        for path in [svg_path, pdf_path, jpeg_path] {
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn svg_carries_labels_theme_colors_and_dimensions() {
        let mut map = sample();
        map.theme = "ocean".to_owned();
        let path = temp_path("svg");
        export_svg(&map, &path).unwrap();
        let markup = std::fs::read_to_string(&path).unwrap();
        let document = roxmltree::Document::parse(&markup).unwrap();
        let root = document.root_element();
        assert_eq!(root.tag_name().name(), "svg");
        let width: f32 = root.attribute("width").unwrap().parse().unwrap();
        let height: f32 = root.attribute("height").unwrap().parse().unwrap();
        assert!(width > 64.0 && height > 64.0, "{width}x{height}");
        assert_eq!(
            root.attribute("viewBox"),
            Some(format!("0 0 {width:.1} {height:.1}").as_str())
        );
        assert!(markup.contains("Root"));
        assert!(markup.contains("Child"));
        assert!(markup.contains(mappamente_core::theme::Palette::by_name("ocean").background));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn jpeg_decodes_with_expected_dimensions_and_theme_background() {
        let mut map = sample();
        map.theme = "light".to_owned();
        let path = temp_path("jpg");
        export_jpeg(&map, &path).unwrap();
        let image = image::open(&path).unwrap().to_rgb8();
        let (width, height) = image.dimensions();
        assert!(width > 100 && height > 100, "{width}x{height}");
        let [expected, ..] = mappamente_core::theme::parse_hex("#f7f8fb").unwrap();
        let pixel = image.get_pixel(2, 2);
        assert!(
            (i32::from(pixel[0]) - i32::from(expected)).abs() <= 6,
            "unexpected background pixel: {pixel:?}"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn jpeg_of_a_large_map_stays_within_the_pixel_budget() {
        let mut map = MindMap::new("Large", "Root");
        map.set_layout(mappamente_core::LayoutKind::Down);
        let root = map.root.id.clone();
        for index in 0..200 {
            map.add_child(&root, format!("Branch {index}")).unwrap();
        }
        let markup = svg::to_svg(&map, &SvgOptions::default());
        let tree = svg_tree(&markup).unwrap();
        let expected = jpeg_size(tree.size().width(), tree.size().height()).unwrap();

        let path = temp_path("jpg");
        export_jpeg(&map, &path).unwrap();
        let image = image::open(&path).unwrap();
        assert_eq!(image.width(), expected.width);
        assert_eq!(image.height(), expected.height);
        assert!(image.width() <= MAX_JPEG_SIDE as u32);
        assert!(image.height() <= MAX_JPEG_SIDE as u32);
        assert!(u64::from(image.width()) * u64::from(image.height()) <= MAX_JPEG_PIXELS);
        assert!(image.width() > 100);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn pdf_info_single_page_uses_natural_scale() {
        let info = pdf_layout(100.0, 50.0).unwrap().info(15.0);

        assert_eq!(info.pages, 1);
        assert_eq!((info.columns, info.rows), (1, 1));
        assert!(!info.is_tiled());
        assert_eq!(info.page_width_pt, 136.0);
        assert_eq!(info.page_height_pt, 86.0);
        assert_eq!(info.effective_scale, 1.0);
        assert_eq!(info.text_size_pt, 15.0);
        assert_eq!(info.scale_percent(), 100.0);
        assert_eq!(info.readability(), PdfReadability::Readable);
    }

    #[test]
    fn pdf_layout_folds_a_sliver_column_into_the_previous_tile() {
        let info = pdf_layout(2340.0, 1212.0).unwrap().info(15.0);

        assert_eq!((info.columns, info.rows), (2, 2));
        assert_eq!(info.pages, 4);
        assert!(info.effective_scale < 1.0);
        assert!(info.effective_scale > 0.98);
        assert_eq!(info.readability(), PdfReadability::Readable);

        let usable_width = PDF_PAGE_WIDTH - PDF_MARGIN * 2.0;
        let usable_height = PDF_PAGE_HEIGHT - PDF_MARGIN * 2.0;
        assert!(2340.0 * info.effective_scale <= usable_width * 2.0);
        assert!(1212.0 * info.effective_scale <= usable_height * 2.0);
        assert!(2340.0 * info.effective_scale > usable_width);
        assert!(1212.0 * info.effective_scale > usable_height);
    }

    #[test]
    fn pdf_layout_never_leaves_a_tile_below_the_coverage_floor() {
        let cases = [
            (2340.0_f32, 1212.0_f32),
            (5_000.0, 100.0),
            (100.0, 5_000.0),
            (5_000.0, 5_000.0),
            (41_879.0, 41_744.8),
            (3_000.0, 3_000.0),
            (1_000_000.0, 1_000_000.0),
        ];

        for (width, height) in cases {
            let layout = pdf_layout(width, height).unwrap();
            let usable_width = (layout.page_width_pt - PDF_MARGIN * 2.0).max(1.0);
            let usable_height = (layout.page_height_pt - PDF_MARGIN * 2.0).max(1.0);
            if layout.columns > 1 {
                let last = width * layout.scale - (layout.columns - 1) as f32 * usable_width;
                assert!(
                    last >= usable_width * MIN_PDF_TILE_COVERAGE - 0.01,
                    "columns={} width={width} height={height} coverage={}",
                    layout.columns,
                    last / usable_width
                );
            }
            if layout.rows > 1 {
                let last = height * layout.scale - (layout.rows - 1) as f32 * usable_height;
                assert!(
                    last >= usable_height * MIN_PDF_TILE_COVERAGE - 0.01,
                    "rows={} width={width} height={height} coverage={}",
                    layout.rows,
                    last / usable_height
                );
            }
            assert!(layout.pages() <= MAX_PDF_PAGES);
        }
    }

    #[test]
    fn pdf_layout_rejects_unrepresentable_geometry() {
        assert!(pdf_layout(f32::NAN, 100.0).is_err());
        assert!(pdf_layout(f32::INFINITY, 100.0).is_err());
        assert!(pdf_layout(100.0, f32::NAN).is_err());
        assert!(pdf_layout(-1.0, 100.0).is_err());
        assert!(pdf_layout(1.0e30, 1.0e30).is_err());
        assert!(pdf_layout(-1.0e30, -1.0e30).is_err());

        let almost_zero = pdf_layout(0.0, 0.0).unwrap();
        assert_eq!(almost_zero.pages(), 1);
        let tiny = pdf_layout(f32::MIN_POSITIVE, f32::MIN_POSITIVE).unwrap();
        assert_eq!(tiny.pages(), 1);
    }

    #[test]
    fn pdf_coverage_threshold_has_no_scale_discontinuity_at_the_boundary() {
        let usable = PDF_PAGE_WIDTH - PDF_MARGIN * 2.0;
        let below = pdf_layout(usable * 2.199, 100.0).unwrap();
        let exactly = pdf_layout(usable * 2.200, 100.0).unwrap();
        let above = pdf_layout(usable * 2.201, 100.0).unwrap();

        assert_eq!(below.columns, 2);
        assert_eq!(exactly.columns, 3);
        assert_eq!(above.columns, 3);
        assert!(below.scale < exactly.scale);
        assert!(exactly.scale > 0.0);
    }

    #[test]
    fn pdf_2340x1212_end_to_end_has_four_pages_and_media_box() {
        let markup = r##"<svg xmlns="http://www.w3.org/2000/svg" width="2340" height="1212" viewBox="0 0 2340 1212">
            <rect x="40" y="40" width="500" height="300" fill="#226699"/>
            <rect x="760" y="40" width="500" height="300" fill="#992266"/>
            <rect x="40" y="760" width="500" height="300" fill="#229966"/>
            <rect x="1500" y="760" width="500" height="300" fill="#996622"/>
        </svg>"##;
        let tree = svg_tree(markup).unwrap();
        let (pdf, info) = tiled_pdf_with_info(&tree, 15.0).unwrap();

        assert_eq!((info.columns, info.rows), (2, 2));
        assert_eq!(info.pages, 4);
        assert!((info.effective_scale - 0.98679394).abs() < 0.00001);
        assert!(info.text_size_pt > 14.0);
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Count 4"));
        let pages = text.matches("/Type /Page").count() - text.matches("/Type /Pages").count();
        assert_eq!(pages, 4);
        let (width, height) = pdf_media_box(&pdf);
        assert!((width - PDF_PAGE_WIDTH).abs() < 0.01);
        assert!((height - PDF_PAGE_HEIGHT).abs() < 0.01);
    }

    #[test]
    fn non_exportable_geometry_keeps_the_previous_pdf_intact() {
        let directory = temp_dir("unexportable");
        let path = directory.join("map.pdf");
        std::fs::write(&path, b"previous-valid-pdf").unwrap();
        let mut map = MindMap::new("Huge", "Root");
        let root = map.root.id.clone();
        let child = map.add_child(&root, "Far away").unwrap();
        map.set_pos(&child, Some([1.0e30, 1.0e30])).unwrap();

        let error = export_pdf_with_info(&map, &path).unwrap_err();
        assert!(error.to_string().contains("cannot export") || error.to_string().contains("PDF"));
        assert_eq!(std::fs::read(&path).unwrap(), b"previous-valid-pdf");
        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pdf_info_tiled_map_reports_grid_and_reduced_text() {
        let info = pdf_layout(41_879.0, 41_744.8).unwrap().info(15.0);

        assert_eq!((info.columns, info.rows), (4, 6));
        assert_eq!(info.pages, 24);
        assert!(info.is_tiled());
        assert_eq!(info.page_width_pt, PDF_PAGE_WIDTH);
        assert_eq!(info.page_height_pt, PDF_PAGE_HEIGHT);
        assert!(info.effective_scale > 0.0 && info.effective_scale < 0.2);
        assert!((info.text_size_pt - 15.0 * info.effective_scale).abs() < f32::EPSILON);
        assert_eq!(info.readability(), PdfReadability::Overview);
    }

    #[test]
    fn pdf_info_handles_extreme_wide_and_deep_maps() {
        let wide = pdf_layout(1_000_000.0, 100.0).unwrap().info(15.0);
        assert!(wide.columns > 1);
        assert_eq!(wide.rows, 1);
        assert_eq!(wide.pages, wide.columns);
        assert!(wide.pages <= MAX_PDF_PAGES);
        assert_eq!(wide.page_width_pt, PDF_PAGE_WIDTH);
        assert_eq!(wide.page_height_pt, 136.0);
        assert!(wide.effective_scale < 0.1);
        assert!(wide.text_size_pt < 1.5);

        let deep = pdf_layout(100.0, 1_000_000.0).unwrap().info(15.0);
        assert_eq!(deep.columns, 1);
        assert!(deep.rows > 1);
        assert_eq!(deep.pages, deep.rows);
        assert!(deep.pages <= MAX_PDF_PAGES);
        assert_eq!(deep.page_width_pt, 136.0);
        assert_eq!(deep.page_height_pt, PDF_PAGE_HEIGHT);
        assert!(deep.effective_scale < 0.1);
        assert!(deep.text_size_pt < 1.5);
    }

    #[test]
    fn pdf_info_non_square_page_keeps_one_uniform_scale() {
        let info = pdf_layout(1_000.0, 500.0).unwrap().info(15.0);

        assert_eq!((info.columns, info.rows), (1, 1));
        assert_eq!(info.page_width_pt, 1_036.0);
        assert_eq!(info.page_height_pt, 536.0);
        assert_eq!(info.effective_scale, 1.0);
        assert_eq!(info.text_size_pt, 15.0);
    }

    #[test]
    fn pdf_info_readability_thresholds_are_explicit() {
        let base = PdfExportInfo {
            pages: 1,
            columns: 1,
            rows: 1,
            page_width_pt: 100.0,
            page_height_pt: 100.0,
            effective_scale: 1.0,
            text_size_pt: 15.0,
        };
        assert_eq!(base.readability(), PdfReadability::Readable);

        let small = PdfExportInfo {
            text_size_pt: 8.99,
            ..base
        };
        assert_eq!(small.readability(), PdfReadability::Small);

        let threshold = PdfExportInfo {
            text_size_pt: 6.0,
            ..base
        };
        assert_eq!(threshold.readability(), PdfReadability::Small);

        let overview = PdfExportInfo {
            text_size_pt: 5.99,
            ..base
        };
        assert_eq!(overview.readability(), PdfReadability::Overview);
    }

    #[test]
    fn pdf_metadata_matches_the_generated_pdf() {
        let mut map = MindMap::new("Large", "Root");
        let root = map.root.id.clone();
        for index in 0..40 {
            map.add_child(
                &root,
                format!("Branch {index} with a reasonably long label"),
            )
            .unwrap();
        }
        map.set_layout(mappamente_core::LayoutKind::Down);

        let path = temp_path("pdf");
        let info = export_pdf_with_info(&map, &path).unwrap();
        let pdf = std::fs::read(&path).unwrap();
        assert!(pdf.starts_with(b"%PDF"));

        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains(&format!("/Count {}", info.pages)));
        assert!(info.is_tiled());
        assert!(info.pages > 1);
        assert!(info.effective_scale > 0.0 && info.effective_scale <= 1.0);
        assert!((info.text_size_pt - 15.0 * info.effective_scale).abs() < f32::EPSILON);

        let (box_width, box_height) = pdf_media_box(&pdf);
        assert!((box_width - info.page_width_pt).abs() < 0.01);
        assert!((box_height - info.page_height_pt).abs() < 0.01);

        let _ = std::fs::remove_file(path);
    }

    fn pdf_media_box(pdf: &[u8]) -> (f32, f32) {
        let text = String::from_utf8_lossy(pdf);
        let start = text.find("/MediaBox").expect("MediaBox");
        let open = text[start..].find('[').expect("MediaBox array") + start;
        let close = text[open..].find(']').expect("MediaBox end") + open;
        let values: Vec<f32> = text[open + 1..close]
            .split_whitespace()
            .filter_map(|value| value.parse().ok())
            .collect();
        assert_eq!(
            values.len(),
            4,
            "unexpected MediaBox: {:?}",
            &text[open..=close]
        );
        (values[2], values[3])
    }

    #[test]
    fn pdf_has_media_box_catalog_and_embedded_text() {
        let path = temp_path("pdf");
        export_pdf(&sample(), &path).unwrap();
        let pdf = std::fs::read(&path).unwrap();
        assert!(pdf.starts_with(b"%PDF-"));
        assert!(pdf.ends_with(b"%%EOF\n") || pdf.windows(5).any(|w| w == b"%%EOF"));
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/MediaBox"));
        assert!(text.contains("/Type /Catalog"), "missing PDF catalog");
        assert!(text.contains("/Count 1"));
        assert!(
            text.contains("/Type /Font"),
            "PDF text should be selectable"
        );
        assert!(
            text.contains("/ToUnicode"),
            "PDF text should carry a Unicode map"
        );
        assert!(
            text.contains("/FontFile")
                || text.contains("/FontFile2")
                || text.contains("/FontFile3"),
            "PDF text font should be embedded"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fallback_pdf_keeps_text_operators_without_inter() {
        let Some(system) = common_sans_database() else {
            return;
        };
        let export = build_export_database(system);
        let family = export.family_name(&Family::SansSerif).to_owned();
        assert!(
            family_exists(&export, &family),
            "sans-serif fallback family is missing"
        );

        let markup = svg::to_svg(&sample(), &SvgOptions::default());
        let tree = tree_from_markup(&markup, Arc::new(export)).unwrap();
        let pdf = svg2pdf::to_pdf(
            &tree,
            svg2pdf::ConversionOptions {
                compress: false,
                ..Default::default()
            },
            svg2pdf::PageOptions::default(),
        )
        .unwrap();
        let text = String::from_utf8_lossy(&pdf);

        assert!(text.contains("/Type /Font"), "missing embedded font");
        assert!(text.contains("/ToUnicode"), "missing ToUnicode map");
        assert!(text.contains("BT"), "missing PDF text object");
        assert!(
            text.contains("Tj") || text.contains("TJ"),
            "missing PDF text-showing operator"
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn fallback_database_keeps_bold_and_oblique_faces_when_available() {
        let Some(system) = common_sans_database() else {
            return;
        };
        let export = build_export_database(system);
        let family = export.family_name(&Family::SansSerif).to_owned();
        let bold = export.query(&Query {
            families: &[Family::Name(&family)],
            weight: Weight::BOLD,
            stretch: Stretch::Normal,
            style: Style::Normal,
        });
        let family_has_oblique = export.faces().any(|face| {
            face.families
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case(&family))
                && face.style != Style::Normal
        });

        if let Some(id) = bold {
            let face = export.face(id).unwrap();
            assert!(face.weight >= Weight::BOLD, "bold fallback lost its weight");
        }
        if family_has_oblique {
            let id = export
                .query(&Query {
                    families: &[Family::Name(&family)],
                    weight: Weight::NORMAL,
                    stretch: Stretch::Normal,
                    style: Style::Oblique,
                })
                .expect("slanted face should be selectable");
            let face = export.face(id).unwrap();
            assert_ne!(face.style, Style::Normal, "oblique fallback lost its style");
        }
    }

    #[test]
    fn large_maps_are_tiled_on_multiple_pdf_pages() {
        let mut map = MindMap::new("Large", "Root");
        let root = map.root.id.clone();
        for index in 0..40 {
            map.add_child(
                &root,
                format!("Branch {index} with a reasonably long label"),
            )
            .unwrap();
        }
        map.set_layout(mappamente_core::LayoutKind::Down);

        let path = temp_path("pdf");
        export_pdf(&map, &path).unwrap();
        let pdf = std::fs::read(&path).unwrap();
        assert!(pdf.starts_with(b"%PDF"));
        let text = String::from_utf8_lossy(&pdf);
        let expected = tiled_page_count(&map);
        assert!(
            text.contains(&format!("/Count {expected}")),
            "expected {expected} pages"
        );
        assert!(expected > 1, "this map should need multiple pages");
        let _ = std::fs::remove_file(path);
    }

    fn tiled_page_count(map: &MindMap) -> usize {
        let markup = svg::to_svg(map, &SvgOptions::default());
        let tree = svg_tree(&markup).unwrap();
        let size = tree.size();
        let usable_width = PDF_PAGE_WIDTH - PDF_MARGIN * 2.0;
        let usable_height = PDF_PAGE_HEIGHT - PDF_MARGIN * 2.0;
        let (columns, rows, _) = pdf_page_layout(
            size.width().max(1.0),
            size.height().max(1.0),
            usable_width,
            usable_height,
        )
        .unwrap();
        columns * rows
    }

    #[test]
    fn preload_families_cover_the_svg_stack_and_generic_defaults() {
        let system = Database::new();
        let families = preload_families(&system);

        for name in FONT_FAMILY_NAMES {
            assert!(
                families.iter().any(|family| family == name),
                "missing SVG family {name}"
            );
        }
        for family in [
            Family::Serif,
            Family::SansSerif,
            Family::Cursive,
            Family::Fantasy,
            Family::Monospace,
        ] {
            let name = system.family_name(&family);
            assert!(
                families.iter().any(|candidate| candidate == name),
                "missing generic family {name}"
            );
        }
    }

    #[test]
    fn preload_matching_is_case_insensitive_and_exact() {
        let families = vec!["Segoe UI".to_owned(), "Arial".to_owned()];

        assert!(family_is_preloaded("segoe ui", &families));
        assert!(family_is_preloaded("ARIAL", &families));
        assert!(!family_is_preloaded("Segoe UI Symbol", &families));
        assert!(!family_is_preloaded("Arial Black", &families));
    }

    #[test]
    fn dedicated_database_copies_the_generic_family_defaults() {
        let mut source = Database::new();
        source.set_serif_family("Custom Serif");
        source.set_sans_serif_family("Custom Sans");
        source.set_cursive_family("Custom Cursive");
        source.set_fantasy_family("Custom Fantasy");
        source.set_monospace_family("Custom Mono");

        let mut target = Database::new();
        copy_default_families(&source, &mut target);

        assert_eq!(target.family_name(&Family::Serif), "Custom Serif");
        assert_eq!(target.family_name(&Family::SansSerif), "Custom Sans");
        assert_eq!(target.family_name(&Family::Cursive), "Custom Cursive");
        assert_eq!(target.family_name(&Family::Fantasy), "Custom Fantasy");
        assert_eq!(target.family_name(&Family::Monospace), "Custom Mono");
    }

    #[test]
    fn generic_family_defaults_resolve_to_present_faces() {
        let system = system_database();
        if system.faces().next().is_none() {
            return;
        }
        let export = build_export_database(system);

        for family in [
            Family::Serif,
            Family::SansSerif,
            Family::Cursive,
            Family::Fantasy,
            Family::Monospace,
        ] {
            let name = export.family_name(&family);
            assert!(
                family_exists(&export, name),
                "generic family {name} has no matching face"
            );
        }
    }

    #[test]
    fn failed_reconstruction_fallback_resolves_generic_families() {
        let Some(source_font) = system_font_path() else {
            return;
        };
        let directory = temp_dir("fallback-mismatch");
        let copied = directory.join("fallback-font.ttf");
        fs::copy(&source_font, &copied).unwrap();

        let mut system = Database::new();
        system.load_font_file(&copied).unwrap();
        let expected_faces = system.faces().count();
        // Make the rebuild fail after the database has captured the path: the
        // fallback must then repair the generic names on the original database.
        fs::remove_file(&copied).unwrap();
        system.set_serif_family("P26 Missing Serif");
        system.set_sans_serif_family("P26 Missing Sans");
        system.set_cursive_family("P26 Missing Cursive");
        system.set_fantasy_family("P26 Missing Fantasy");
        system.set_monospace_family("P26 Missing Mono");

        let fallback = build_export_database(system);

        assert!(fallback.faces().next().is_some());
        assert_eq!(fallback.faces().count(), expected_faces);
        for family in [
            Family::Serif,
            Family::SansSerif,
            Family::Cursive,
            Family::Fantasy,
            Family::Monospace,
        ] {
            let name = fallback.family_name(&family);
            assert!(
                family_exists(&fallback, name),
                "fallback generic family {name} has no matching face"
            );
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn empty_system_database_still_produces_a_usable_export_database() {
        let mut source = Database::new();
        source.set_sans_serif_family("Portable Sans");
        source.set_serif_family("Portable Serif");

        let export = build_export_database(source);

        assert_eq!(export.faces().count(), 0);
        assert_eq!(export.family_name(&Family::SansSerif), "Portable Sans");
        assert_eq!(export.family_name(&Family::Serif), "Portable Serif");
    }

    fn system_database() -> Database {
        let mut database = Database::new();
        database.load_system_fonts();
        database
    }

    fn system_font_path() -> Option<PathBuf> {
        let system = system_database();
        system
            .faces()
            .find_map(|face| source_path(&face.source).map(Path::to_path_buf))
    }

    #[cfg(target_os = "linux")]
    fn common_sans_database() -> Option<Database> {
        const DIRS: &[&str] = &[
            "/usr/share/fonts/truetype/dejavu",
            "/usr/share/fonts/truetype/liberation",
            "/usr/share/fonts/truetype/noto",
        ];
        let directory = DIRS.iter().find(|path| Path::new(path).is_dir())?;
        let mut database = Database::new();
        database.load_fonts_dir(directory);
        Some(database)
    }

    fn face_signature(face: &FaceInfo) -> (String, Weight, Style, String) {
        (
            face.families
                .first()
                .map_or_else(String::new, |(name, _)| name.clone()),
            face.weight,
            face.style,
            face.post_script_name.clone(),
        )
    }

    fn query_signature(
        database: &Database,
        family: Family<'_>,
        weight: Weight,
        style: Style,
    ) -> Option<(String, String, Weight, Style)> {
        let query = Query {
            families: &[family],
            weight,
            stretch: Stretch::Normal,
            style,
        };
        database
            .query(&query)
            .and_then(|id| database.face(id))
            .map(|face| {
                (
                    face.families
                        .first()
                        .map_or_else(String::new, |(name, _)| name.clone()),
                    face.post_script_name.clone(),
                    face.weight,
                    face.style,
                )
            })
    }

    fn special_character_map() -> MindMap {
        let mut map = MindMap::new("Special characters", "Root");
        let root = map.root.id.clone();
        for text in [
            "Città ÀÈÌÒÙ",
            "Ελληνικά",
            "Кириллица",
            "日本語",
            "こんにちは カタカナ",
            "한국어",
            "😀🎉",
            "→ ✓ €",
        ] {
            map.add_child(&root, text).unwrap();
        }
        map
    }

    fn render_pixels(markup: &str, database: Database) -> (u32, u32, Vec<u8>, usize) {
        let options = resvg::usvg::Options {
            fontdb: std::sync::Arc::new(database),
            ..Default::default()
        };
        let tree = resvg::usvg::Tree::from_str(markup, &options).unwrap();
        render_tree_pixels(&tree, 0.5)
    }

    fn render_tree_pixels(tree: &resvg::usvg::Tree, scale: f32) -> (u32, u32, Vec<u8>, usize) {
        let glyphs = text_glyph_paths(tree.root());
        let width = (tree.size().width() * scale).ceil().max(1.0) as u32;
        let height = (tree.size().height() * scale).ceil().max(1.0) as u32;
        let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height).unwrap();
        resvg::render(
            tree,
            resvg::tiny_skia::Transform::from_scale(scale, scale),
            &mut pixmap.as_mut(),
        );
        (width, height, pixmap.take(), glyphs)
    }

    fn count_paths(group: &resvg::usvg::Group) -> usize {
        group
            .children()
            .iter()
            .map(|node| match node {
                resvg::usvg::Node::Group(group) => count_paths(group),
                resvg::usvg::Node::Path(_) => 1,
                _ => 0,
            })
            .sum()
    }

    fn text_glyph_paths(group: &resvg::usvg::Group) -> usize {
        group
            .children()
            .iter()
            .map(|node| match node {
                resvg::usvg::Node::Text(text) => count_paths(text.flattened()),
                resvg::usvg::Node::Group(group) => text_glyph_paths(group),
                _ => 0,
            })
            .sum()
    }

    #[test]
    #[ignore = "requires system fonts; run with --ignored on a desktop host"]
    fn dedicated_database_keeps_every_system_face_in_order() {
        let system = system_database();
        if system.faces().next().is_none() {
            return;
        }
        let export = export_font_db();

        let system_faces: Vec<_> = system.faces().map(face_signature).collect();
        let export_faces: Vec<_> = export.faces().map(face_signature).collect();
        assert_eq!(export_faces, system_faces);

        for family in [
            Family::Serif,
            Family::SansSerif,
            Family::Cursive,
            Family::Fantasy,
            Family::Monospace,
        ] {
            let system_name = system.family_name(&family);
            let export_name = export.family_name(&family);
            assert!(
                family_exists(&export, export_name),
                "generic family {export_name} has no matching face"
            );
            if family_exists(&system, system_name) {
                assert_eq!(export_name, system_name, "present generic family changed");
            }
        }
    }

    #[test]
    #[ignore = "requires system fonts; run with --ignored on a desktop host"]
    fn dedicated_database_promotes_stack_faces_and_keeps_fallback_faces() {
        let system = system_database();
        if system.faces().next().is_none() {
            return;
        }
        let export = export_font_db();
        let families = preload_families(&system);

        let promoted: Vec<_> = export
            .faces()
            .filter(|face| {
                face.families
                    .iter()
                    .any(|(name, _)| family_is_preloaded(name, &families))
            })
            .collect();
        assert!(!promoted.is_empty(), "no stack face was preloaded");
        assert!(
            promoted
                .iter()
                .all(|face| matches!(face.source, Source::Binary(_))),
            "a stack face is still file-backed"
        );

        let has_fallback_face = system.faces().any(|face| {
            !face
                .families
                .iter()
                .any(|(name, _)| family_is_preloaded(name, &families))
        });
        if has_fallback_face {
            assert!(
                export
                    .faces()
                    .any(|face| matches!(face.source, Source::File(_))),
                "fallback faces are missing from the dedicated database"
            );
        }
    }

    #[test]
    #[ignore = "requires system fonts; run with --ignored on a desktop host"]
    fn dedicated_database_preserves_bold_italic_and_serif_selection() {
        let system = system_database();
        if system.faces().next().is_none() {
            return;
        }
        let export = export_font_db();

        let cases = [
            (Family::SansSerif, Weight::NORMAL, Style::Normal),
            (Family::SansSerif, Weight::BOLD, Style::Normal),
            (Family::SansSerif, Weight::NORMAL, Style::Italic),
            (Family::SansSerif, Weight::BOLD, Style::Italic),
            (Family::Serif, Weight::NORMAL, Style::Normal),
            (Family::Serif, Weight::BOLD, Style::Italic),
            (Family::Name("Segoe UI"), Weight::NORMAL, Style::Normal),
            (Family::Name("Inter"), Weight::BOLD, Style::Italic),
        ];
        for (family, weight, style) in cases {
            let system_selection = query_signature(&system, family, weight, style);
            let export_selection = query_signature(&export, family, weight, style);
            let generic = matches!(
                family,
                Family::Serif
                    | Family::SansSerif
                    | Family::Cursive
                    | Family::Fantasy
                    | Family::Monospace
            );
            if generic && !family_exists(&system, system.family_name(&family)) {
                assert!(
                    export_selection.is_some(),
                    "generic fallback missing for {family:?} {weight:?} {style:?}"
                );
            } else {
                assert_eq!(
                    export_selection, system_selection,
                    "font selection changed for {family:?} {weight:?} {style:?}"
                );
            }
        }
    }

    #[test]
    #[ignore = "requires system fonts; run with --ignored on a desktop host"]
    fn special_characters_render_identically_with_the_dedicated_database() {
        let mut system = system_database();
        if system.faces().next().is_none() {
            return;
        }
        let markup = svg::to_svg(&special_character_map(), &SvgOptions::default());
        let export = export_font_db();
        // The system database still has fontdb's unresolved defaults (Arial
        // etc.) on Linux. Give it the resolved fallback names so this compares
        // the dedicated database with an equivalent correctly configured one.
        system.set_serif_family(export.family_name(&Family::Serif).to_owned());
        system.set_sans_serif_family(export.family_name(&Family::SansSerif).to_owned());
        system.set_cursive_family(export.family_name(&Family::Cursive).to_owned());
        system.set_fantasy_family(export.family_name(&Family::Fantasy).to_owned());
        system.set_monospace_family(export.family_name(&Family::Monospace).to_owned());

        let (system_width, system_height, system_pixels, system_glyphs) =
            render_pixels(&markup, system);
        let (export_width, export_height, export_pixels, export_glyphs) =
            render_pixels(&markup, export);

        assert_eq!(system_width, export_width);
        assert_eq!(system_height, export_height);
        assert!(system_glyphs > 0, "no glyph outlines were produced");
        assert_eq!(export_glyphs, system_glyphs);
        assert!(!system_pixels.is_empty());
        assert_eq!(export_pixels, system_pixels);
    }

    #[test]
    #[ignore = "requires system fonts; run with --ignored on a desktop host"]
    fn fallback_cache_preserves_default_font_selection_and_rendering() {
        let database = export_font_db();
        let markup = svg::to_svg(&special_character_map(), &SvgOptions::default());
        let cached = tree_from_markup(&markup, std::sync::Arc::new(database.clone())).unwrap();
        let default = {
            let options = resvg::usvg::Options {
                fontdb: std::sync::Arc::new(database),
                ..Default::default()
            };
            resvg::usvg::Tree::from_str(&markup, &options).unwrap()
        };

        assert_eq!(cached.size().width(), default.size().width());
        assert_eq!(cached.size().height(), default.size().height());
        let (cached_width, cached_height, cached_pixels, cached_glyphs) =
            render_tree_pixels(&cached, 0.5);
        let (default_width, default_height, default_pixels, default_glyphs) =
            render_tree_pixels(&default, 0.5);
        assert_eq!(
            (cached_width, cached_height),
            (default_width, default_height)
        );
        assert_eq!(cached_glyphs, default_glyphs);
        assert!(cached_glyphs > 0);
        assert_eq!(cached_pixels, default_pixels);

        let (cached_pdf, cached_info) = tiled_pdf_with_info(&cached, 15.0).unwrap();
        let (default_pdf, default_info) = tiled_pdf_with_info(&default, 15.0).unwrap();
        assert_eq!(cached_info, default_info);
        assert!(cached_pdf.starts_with(b"%PDF"));
        assert!(default_pdf.starts_with(b"%PDF"));
        assert_eq!(pdf_media_box(&cached_pdf), pdf_media_box(&default_pdf));
        assert_eq!(
            String::from_utf8_lossy(&cached_pdf)
                .matches(&format!("/Count {}", cached_info.pages))
                .count(),
            String::from_utf8_lossy(&default_pdf)
                .matches(&format!("/Count {}", default_info.pages))
                .count()
        );
    }

    #[test]
    #[ignore = "requires system fonts; run with --ignored on a desktop host"]
    fn fallback_cache_preserves_missing_glyph_behavior() {
        let mut map = MindMap::new("Missing glyphs", "Root");
        let root = map.root.id.clone();
        map.add_child(&root, "Missing: \u{10FFFD}\u{10FFFC}")
            .unwrap();
        let markup = svg::to_svg(&map, &SvgOptions::default());
        let database = export_font_db();
        let cached = tree_from_markup(&markup, std::sync::Arc::new(database.clone())).unwrap();
        let default = {
            let options = resvg::usvg::Options {
                fontdb: std::sync::Arc::new(database),
                ..Default::default()
            };
            resvg::usvg::Tree::from_str(&markup, &options).unwrap()
        };
        let (cached_width, cached_height, cached_pixels, cached_glyphs) =
            render_tree_pixels(&cached, 0.5);
        let (default_width, default_height, default_pixels, default_glyphs) =
            render_tree_pixels(&default, 0.5);
        assert_eq!(
            (cached_width, cached_height),
            (default_width, default_height)
        );
        assert_eq!(cached_glyphs, default_glyphs);
        assert_eq!(cached_pixels, default_pixels);
    }

    #[test]
    #[ignore = "requires system fonts; run with --ignored on a desktop host"]
    fn repeated_fallback_exports_are_deterministic() {
        use mappamente_core::bench_data::generate_mixed;

        let map = generate_mixed(50);
        let first = temp_path("pdf");
        let second = temp_path("pdf");
        let first_info = export_pdf_with_info(&map, &first).unwrap();
        let second_info = export_pdf_with_info(&map, &second).unwrap();

        assert_eq!(first_info, second_info);
        let first_pdf = std::fs::read(&first).unwrap();
        let second_pdf = std::fs::read(&second).unwrap();
        assert_eq!(pdf_media_box(&first_pdf), pdf_media_box(&second_pdf));
        assert_eq!(
            String::from_utf8_lossy(&first_pdf)
                .matches(&format!("/Count {}", first_info.pages))
                .count(),
            String::from_utf8_lossy(&second_pdf)
                .matches(&format!("/Count {}", second_info.pages))
                .count()
        );

        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
    }

    #[test]
    #[ignore = "requires system fonts; run with --ignored on a desktop host"]
    fn special_character_pdf_and_jpeg_exports_remain_valid() {
        let map = special_character_map();
        let pdf_path = temp_path("pdf");
        let jpeg_path = temp_path("jpg");

        export_pdf(&map, &pdf_path).unwrap();
        let pdf = fs::read(&pdf_path).unwrap();
        assert!(pdf.starts_with(b"%PDF"));
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Type /Font"));
        assert!(text.contains("/MediaBox"));

        export_jpeg(&map, &jpeg_path).unwrap();
        let image = image::open(&jpeg_path).unwrap();
        assert!(image.width() > 100 && image.height() > 100);

        let _ = fs::remove_file(pdf_path);
        let _ = fs::remove_file(jpeg_path);
    }
}
