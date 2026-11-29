//! Export the current map to SVG, PDF or JPEG.
//!
//! SVG is rendered by the headless core renderer. PDF keeps vectors and text
//! through `svg2pdf`; JPEG is rasterised from the same SVG with `resvg` so the
//! three formats share one layout and one palette.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use mappamente_core::MindMap;
use mappamente_core::export::svg::{self, SvgOptions};
use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref};
use svg2pdf::ConversionOptions;

/// Raster scale used for JPEG exports (2x keeps labels crisp on screens).
const JPEG_SCALE: f32 = 2.0;
/// Maximum JPEG side, to keep memory use and file size bounded.
const MAX_JPEG_SIDE: f32 = 16_384.0;

/// A3 landscape in PDF points (420 × 297 mm).
const PDF_PAGE_WIDTH: f32 = 1_190.55;
const PDF_PAGE_HEIGHT: f32 = 841.89;
const PDF_MARGIN: f32 = 18.0;
/// Refuse pathological maps instead of writing thousands of pages.
const MAX_PDF_PAGES: usize = 32;

pub fn export_svg(map: &MindMap, path: &Path) -> Result<()> {
    let markup = svg::to_svg(map, &SvgOptions::default());
    std::fs::write(path, markup).with_context(|| format!("cannot write {}", path.display()))
}

pub fn export_pdf(map: &MindMap, path: &Path) -> Result<()> {
    let markup = svg::to_svg(map, &SvgOptions::default());
    let tree = svg_tree(&markup)?;
    let pdf = tiled_pdf(&tree)?;
    std::fs::write(path, pdf).with_context(|| format!("cannot write {}", path.display()))
}

/// Small drawings become one snug page; larger drawings are tiled on A3
/// landscape pages at 1:1 scale so labels stay readable when printed.
fn tiled_pdf(tree: &resvg::usvg::Tree) -> Result<Vec<u8>> {
    let size = tree.size();
    let width = size.width().max(1.0);
    let height = size.height().max(1.0);
    let page_width = if width + PDF_MARGIN * 2.0 <= PDF_PAGE_WIDTH {
        width + PDF_MARGIN * 2.0
    } else {
        PDF_PAGE_WIDTH
    };
    let page_height = if height + PDF_MARGIN * 2.0 <= PDF_PAGE_HEIGHT {
        height + PDF_MARGIN * 2.0
    } else {
        PDF_PAGE_HEIGHT
    };
    let usable_width = (page_width - PDF_MARGIN * 2.0).max(1.0);
    let usable_height = (page_height - PDF_MARGIN * 2.0).max(1.0);
    let (columns, rows, scale) = pdf_page_layout(width, height, usable_width, usable_height);
    let page_count = columns * rows;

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

    let mut page_index = 0;
    for row in 0..rows {
        for column in 0..columns {
            let page_id = page_ids[page_index];
            let content_id = content_ids[page_index];
            page_index += 1;

            let mut page = pdf.page(page_id);
            page.media_box(Rect::new(0.0, 0.0, page_width, page_height));
            page.parent(pages_id);
            page.contents(content_id);
            let mut resources = page.resources();
            resources.x_objects().pair(svg_name, svg_id);
            resources.finish();
            page.finish();

            let x = if columns == 1 {
                (page_width - width * scale) / 2.0
            } else {
                PDF_MARGIN - column as f32 * usable_width
            };
            let y = if rows == 1 {
                (page_height - height * scale) / 2.0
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
    Ok(pdf.finish())
}

/// Chooses the tiling grid, shrinking very large drawings just enough to keep
/// the PDF under [`MAX_PDF_PAGES`] pages.
fn pdf_page_layout(
    width: f32,
    height: f32,
    usable_width: f32,
    usable_height: f32,
) -> (usize, usize, f32) {
    let mut scale = 1.0_f32;
    loop {
        let columns = ((width * scale) / usable_width).ceil().max(1.0) as usize;
        let rows = ((height * scale) / usable_height).ceil().max(1.0) as usize;
        // Keep shrinking until the page cap is actually met. Stopping at a
        // minimum scale silently allowed thousands of pages for huge maps.
        if columns.saturating_mul(rows) <= MAX_PDF_PAGES {
            return (columns, rows, scale);
        }
        scale *= 0.95;
    }
}

/// Scale used for JPEG export. Never floor it: a minimum scale would defeat
/// `MAX_JPEG_SIDE` and could request a multi-gigapixel buffer.
fn jpeg_scale(maxdim: f32) -> f32 {
    JPEG_SCALE.min(MAX_JPEG_SIDE / maxdim.max(1.0))
}

pub fn export_jpeg(map: &MindMap, path: &Path) -> Result<()> {
    let markup = svg::to_svg(map, &SvgOptions::default());
    let tree = svg_tree(&markup)?;
    let size = tree.size();
    let scale = jpeg_scale(size.width().max(size.height()));
    let width = ((size.width() * scale).ceil().max(1.0) as u32).min(MAX_JPEG_SIDE as u32);
    let height = ((size.height() * scale).ceil().max(1.0) as u32).min(MAX_JPEG_SIDE as u32);
    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(width, height) else {
        return Err(anyhow!(
            "the map is too large to export as JPEG ({width}×{height} pixels)"
        ));
    };
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let Some(image) = image::RgbaImage::from_raw(width, height, pixmap.take()) else {
        return Err(anyhow!("cannot build the JPEG image buffer"));
    };
    image::DynamicImage::ImageRgba8(image)
        .to_rgb8()
        .save_with_format(path, image::ImageFormat::Jpeg)
        .with_context(|| format!("cannot write {}", path.display()))
}

fn svg_tree(markup: &str) -> Result<resvg::usvg::Tree> {
    let mut options = resvg::usvg::Options::default();
    options.fontdb_mut().load_system_fonts();
    resvg::usvg::Tree::from_str(markup, &options)
        .map_err(|error| anyhow!("cannot prepare the drawing: {error}"))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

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

    #[test]
    fn export_caps_hold_for_extreme_geometry() {
        let (columns, rows, _) = pdf_page_layout(1_000_000.0, 1_000_000.0, 1_000.0, 1_000.0);
        assert!(columns.saturating_mul(rows) <= MAX_PDF_PAGES);
        assert!(jpeg_scale(500_000.0) * 500_000.0 <= MAX_JPEG_SIDE);
    }

    #[test]
    fn exports_svg_pdf_and_jpeg() {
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

        let jpeg_path = temp_path("jpg");
        export_jpeg(&map, &jpeg_path).unwrap();
        let jpeg = std::fs::read(&jpeg_path).unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(jpeg.len() > 1_000);

        for path in [svg_path, pdf_path, jpeg_path] {
            let _ = std::fs::remove_file(path);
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
        );
        columns * rows
    }
}
