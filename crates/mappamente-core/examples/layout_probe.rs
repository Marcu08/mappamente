//! Ad-hoc timing probe for the layout and revision-poll hot paths.
//!
//! Run with `cargo run -p mappamente-core --release --example layout_probe`.
//! This is a diagnostic example, not part of the application.

use std::hint::black_box;
use std::time::Instant;

use mappamente_core::bench_data::{DatasetSpec, Shape, generate};
use mappamente_core::model::LayoutKind;
use mappamente_core::{Layout, LayoutOptions, Metrics};

fn median<F: FnMut()>(mut run: F) -> f64 {
    let mut samples = Vec::with_capacity(15);
    for _ in 0..15 {
        let start = Instant::now();
        run();
        samples.push(start.elapsed().as_secs_f64() * 1e3);
    }
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn time<F: FnMut()>(label: &str, run: F) {
    println!("{label:<44} {:>9.3} ms", median(run));
}

fn main() {
    let mut maps = Vec::new();
    for nodes in [100, 1_000] {
        for shape in [Shape::Balanced, Shape::Wide, Shape::Deep, Shape::TextHeavy] {
            maps.push((nodes, shape, generate(DatasetSpec::new(nodes, shape))));
        }
    }

    for (nodes, shape, map) in &maps {
        let label = format!("{nodes}/{}", shape.name());
        time(&format!("node_count {label}"), || {
            black_box(black_box(map).node_count());
        });
        time(&format!("clone {label}"), || {
            black_box(black_box(map).clone());
        });
        time(&format!("validate {label}"), || {
            let _ = black_box(black_box(map).validate());
        });
    }

    for (nodes, shape, map) in &maps {
        let label = format!("{nodes}/{}", shape.name());
        for kind in [
            LayoutKind::Tree,
            LayoutKind::Radial,
            LayoutKind::Logical,
            LayoutKind::Down,
        ] {
            time(&format!("layout {kind:?} {label}"), || {
                black_box(Layout::compute_with(
                    black_box(map),
                    kind,
                    Metrics::default(),
                    LayoutOptions::default(),
                ));
            });
        }
    }

    let directory = std::env::temp_dir().join(format!("mappamente-probe-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    for (nodes, shape, map) in &maps {
        let path = directory.join(format!("{nodes}-{}.mappa", shape.name()));
        mappamente_core::io::json::save(&path, map).unwrap();
        let bytes = std::fs::metadata(&path).unwrap().len();
        let label = format!("{nodes}/{} ({:.1} MB)", shape.name(), bytes as f64 / 1e6);
        time(&format!("modified_at {label}"), || {
            let _ = black_box(mappamente_core::io::json::modified_at(black_box(&path)).unwrap());
        });
        time(&format!("load {label}"), || {
            let _ = black_box(mappamente_core::io::json::load(black_box(&path)).unwrap());
        });
    }
    std::fs::remove_dir_all(directory).unwrap();
}
