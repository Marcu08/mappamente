//! Permanent phase and end-to-end export benchmarks.
//!
//! Run with:
//! `cargo bench -p mappamente --bench export_perf --locked`
//!
//! Phase hooks execute the production functions exported by
//! [`mappamente::export::bench`]. Dataset generation is outside the measured
//! region; end-to-end benchmarks intentionally include file I/O.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use criterion::{BatchSize, Criterion, black_box, criterion_group, criterion_main};
use mappamente::export::{self, bench as export_bench};
use mappamente_core::MindMap;
use mappamente_core::bench_data::{
    DatasetSpec, Shape, generate, generate_cjk, generate_greek, generate_mixed,
    generate_mixed_text_heavy,
};
use mappamente_core::export::svg::{SvgOptions, to_svg};

fn quick() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_millis(100))
        .measurement_time(Duration::from_millis(250))
        .sample_size(10)
}

fn output(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "mappamente-bench-{}-{}-{name}",
        std::process::id(),
        fastrand::u64(..)
    ))
}

struct Dataset {
    name: &'static str,
    map: MindMap,
}

fn datasets() -> Vec<Dataset> {
    vec![
        Dataset {
            name: "100_balanced",
            map: generate(DatasetSpec::new(100, Shape::Balanced)),
        },
        Dataset {
            name: "500_balanced",
            map: generate(DatasetSpec::new(500, Shape::Balanced)),
        },
        Dataset {
            name: "1000_balanced",
            map: generate(DatasetSpec::new(1_000, Shape::Balanced)),
        },
        Dataset {
            name: "1000_wide",
            map: generate(DatasetSpec::new(1_000, Shape::Wide)),
        },
        Dataset {
            name: "200_text_heavy",
            map: generate(DatasetSpec::new(200, Shape::TextHeavy)),
        },
        Dataset {
            name: "500_deep",
            map: generate(DatasetSpec::new(500, Shape::Deep)),
        },
        Dataset {
            name: "100_cjk",
            map: generate_cjk(100),
        },
        Dataset {
            name: "100_greek",
            map: generate_greek(100),
        },
        Dataset {
            name: "100_mixed",
            map: generate_mixed(100),
        },
        Dataset {
            name: "100_mixed_text_heavy",
            map: generate_mixed_text_heavy(100),
        },
    ]
}

fn font_initialization(c: &mut Criterion) {
    let mut group = c.benchmark_group("export_font");
    group.bench_function("initialize_per_export", |b| {
        b.iter(|| black_box(export_bench::font_database()));
    });
    group.finish();
}

fn svg_generation(c: &mut Criterion) {
    let cases = datasets();
    let options = SvgOptions::default();
    let mut group = c.benchmark_group("svg_generate");
    for case in &cases {
        group.bench_function(case.name, |b| {
            b.iter(|| black_box(to_svg(black_box(&case.map), &options)));
        });
    }
    group.finish();
}

fn svg_parsing(c: &mut Criterion) {
    let cases = datasets();
    let database = Arc::new(export_bench::font_database());
    let options = SvgOptions::default();
    let mut group = c.benchmark_group("usvg_parse");
    for case in &cases {
        let markup = to_svg(&case.map, &options);
        group.bench_function(case.name, |b| {
            b.iter(|| {
                black_box(
                    export_bench::svg_tree_with_database(black_box(&markup), Arc::clone(&database))
                        .unwrap(),
                )
            });
        });
    }
    group.finish();
}

fn pdf_conversion(c: &mut Criterion) {
    let cases = datasets();
    let database = Arc::new(export_bench::font_database());
    let options = SvgOptions::default();
    let mut group = c.benchmark_group("pdf_convert");
    for case in &cases {
        let markup = to_svg(&case.map, &options);
        let tree = export_bench::svg_tree_with_database(&markup, Arc::clone(&database)).unwrap();
        group.bench_function(case.name, |b| {
            b.iter(|| {
                black_box(
                    svg2pdf::to_chunk(black_box(&tree), svg2pdf::ConversionOptions::default())
                        .unwrap(),
                )
            });
        });
    }
    group.finish();
}

fn jpeg_rendering(c: &mut Criterion) {
    let cases = datasets();
    let database = Arc::new(export_bench::font_database());
    let options = SvgOptions::default();
    let mut group = c.benchmark_group("jpeg_render");
    for case in &cases {
        // Rendering allocates up to 64 Mpx. Keep the expensive text-heavy case
        // and representative balanced/wide/deep cases in the permanent suite.
        if !matches!(
            case.name,
            "100_balanced" | "1000_balanced" | "1000_wide" | "200_text_heavy" | "500_deep"
        ) {
            continue;
        }
        let markup = to_svg(&case.map, &options);
        let tree = export_bench::svg_tree_with_database(&markup, Arc::clone(&database)).unwrap();
        group.bench_function(case.name, |b| {
            b.iter(|| black_box(export_bench::jpeg_surface(black_box(&tree)).unwrap()));
        });
    }
    group.finish();
}

fn jpeg_encoding(c: &mut Criterion) {
    let cases = datasets();
    let database = Arc::new(export_bench::font_database());
    let options = SvgOptions::default();
    let mut group = c.benchmark_group("jpeg_encode");
    for case in &cases {
        if !matches!(
            case.name,
            "100_balanced" | "1000_balanced" | "200_text_heavy"
        ) {
            continue;
        }
        let markup = to_svg(&case.map, &options);
        let tree = export_bench::svg_tree_with_database(&markup, Arc::clone(&database)).unwrap();
        let (width, height, rgba) = export_bench::jpeg_surface(&tree).unwrap();
        group.bench_function(case.name, |b| {
            b.iter_batched(
                || rgba.clone(),
                |rgba| black_box(export_bench::encode_jpeg(width, height, rgba).unwrap()),
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

fn end_to_end(c: &mut Criterion) {
    let cases = datasets();
    let mut group = c.benchmark_group("export_end_to_end");

    for case in &cases {
        if !matches!(
            case.name,
            "100_balanced" | "1000_balanced" | "100_cjk" | "100_mixed"
        ) {
            continue;
        }
        let path = output(&format!("{}.pdf", case.name));
        group.bench_function(format!("pdf/{}", case.name), |b| {
            b.iter(|| export::export_pdf(black_box(&case.map), black_box(&path)).unwrap());
        });
        let _ = std::fs::remove_file(&path);
    }

    if let Some(case) = cases.iter().find(|case| case.name == "100_mixed") {
        let path = output("100_mixed-twice.pdf");
        group.bench_function("pdf/100_mixed/twice", |b| {
            b.iter(|| {
                export::export_pdf(black_box(&case.map), black_box(&path)).unwrap();
                export::export_pdf(black_box(&case.map), black_box(&path)).unwrap();
            });
        });
        let _ = std::fs::remove_file(&path);
    }

    for case in &cases {
        if case.name != "100_balanced" {
            continue;
        }
        let path = output(&format!("{}.jpg", case.name));
        group.bench_function(format!("jpeg/{}", case.name), |b| {
            b.iter(|| export::export_jpeg(black_box(&case.map), black_box(&path)).unwrap());
        });
        let _ = std::fs::remove_file(&path);
    }

    group.finish();
}

fn all(c: &mut Criterion) {
    font_initialization(c);
    svg_generation(c);
    svg_parsing(c);
    pdf_conversion(c);
    jpeg_rendering(c);
    jpeg_encoding(c);
    end_to_end(c);
}

criterion_group! {
    name = benches;
    config = quick();
    targets = all
}
criterion_main!(benches);
