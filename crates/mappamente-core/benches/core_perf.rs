//! M5 benchmarks for the core data structure, layout and persistence.
//!
//! Run with `cargo bench -p mappamente-core --bench core_perf`. Datasets are
//! generated once, outside the measured region.

use std::time::Duration;

use criterion::{BatchSize, Criterion, black_box, criterion_group, criterion_main};
use mappamente_core::bench_data::{DatasetSpec, Shape, generate};
use mappamente_core::layout::{Layout, LayoutOptions, Metrics};
use mappamente_core::model::{LayoutKind, MindMap};

const SIZES: [usize; 5] = [37, 100, 1_000, 1_111, 5_000];

fn quick() -> Criterion {
    Criterion::default()
        .warm_up_time(Duration::from_millis(100))
        .measurement_time(Duration::from_millis(250))
        .sample_size(20)
}

fn dataset(nodes: usize, shape: Shape) -> MindMap {
    generate(DatasetSpec::new(nodes, shape))
}

fn structure(c: &mut Criterion) {
    let mut group = c.benchmark_group("structure");
    for &nodes in &SIZES {
        let map = dataset(nodes, Shape::Balanced);
        let last = format!("n_{:08x}", nodes - 1);
        group.bench_function(format!("clone/{nodes}"), |b| {
            b.iter(|| black_box(black_box(&map).clone()));
        });
        group.bench_function(format!("validate/{nodes}"), |b| {
            b.iter(|| black_box(black_box(&map).validate()));
        });
        group.bench_function(format!("find_last/{nodes}"), |b| {
            b.iter(|| black_box(map.find(black_box(&last))));
        });
        group.bench_function(format!("node_count/{nodes}"), |b| {
            b.iter(|| black_box(black_box(&map).node_count()));
        });
        group.bench_function(format!("outline/{nodes}"), |b| {
            b.iter(|| black_box(black_box(&map).outline_with_ids()));
        });

        let seed = dataset(nodes, Shape::Balanced);
        group.bench_function(format!("add_100_children/{nodes}"), |b| {
            b.iter_batched(
                || seed.clone(),
                |mut map| {
                    let root = map.root.id.clone();
                    for index in 0..100 {
                        map.add_child(&root, format!("Bulk {index}")).unwrap();
                    }
                    black_box(map)
                },
                BatchSize::SmallInput,
            );
        });
    }

    let linked = dataset(1_000, Shape::ManyLinks);
    group.bench_function("validate/1000_many_links", |b| {
        b.iter(|| black_box(black_box(&linked).validate()));
    });
    group.finish();
}

fn layout(c: &mut Criterion) {
    let mut group = c.benchmark_group("layout");
    for &nodes in &SIZES {
        let map = dataset(nodes, Shape::Balanced);
        for kind in [LayoutKind::Tree, LayoutKind::Radial] {
            group.bench_function(format!("{kind:?}/{nodes}/balanced"), |b| {
                b.iter(|| {
                    black_box(Layout::compute_with(
                        black_box(&map),
                        kind,
                        Metrics::default(),
                        LayoutOptions::default(),
                    ))
                });
            });
        }
    }

    for shape in [Shape::Wide, Shape::Deep] {
        let map = dataset(1_000, shape);
        for kind in [LayoutKind::Tree, LayoutKind::Radial] {
            group.bench_function(format!("{kind:?}/1000/{}", shape.name()), |b| {
                b.iter(|| {
                    black_box(Layout::compute_with(
                        black_box(&map),
                        kind,
                        Metrics::default(),
                        LayoutOptions::default(),
                    ))
                });
            });
        }
    }

    let map = dataset(1_000, Shape::TextHeavy);
    for kind in [LayoutKind::Logical, LayoutKind::Down] {
        group.bench_function(format!("{kind:?}/1000/text_heavy"), |b| {
            b.iter(|| {
                black_box(Layout::compute_with(
                    black_box(&map),
                    kind,
                    Metrics::default(),
                    LayoutOptions::default(),
                ))
            });
        });
    }
    group.finish();
}

fn persistence(c: &mut Criterion) {
    let mut group = c.benchmark_group("persistence");
    for &nodes in &SIZES {
        let map = dataset(nodes, Shape::Balanced);
        let json = serde_json::to_string(&map).unwrap();
        group.bench_function(format!("serialize/{nodes}"), |b| {
            b.iter(|| black_box(serde_json::to_string(black_box(&map)).unwrap()));
        });
        group.bench_function(format!("deserialize/{nodes}"), |b| {
            b.iter(|| black_box(serde_json::from_str::<MindMap>(black_box(&json)).unwrap()));
        });
    }
    group.finish();
}

fn extreme(c: &mut Criterion) {
    let mut group = c.benchmark_group("extreme");
    for shape in [Shape::Deep, Shape::Wide] {
        let map = dataset(10_000, shape);
        group.bench_function(format!("clone/10000/{}", shape.name()), |b| {
            b.iter(|| black_box(black_box(&map).clone()));
        });
        for kind in [LayoutKind::Tree, LayoutKind::Radial] {
            group.bench_function(format!("{kind:?}/10000/{}", shape.name()), |b| {
                b.iter(|| {
                    black_box(Layout::compute_with(
                        black_box(&map),
                        kind,
                        Metrics::default(),
                        LayoutOptions::default(),
                    ))
                });
            });
        }
    }
    group.finish();
}

criterion_group! {
    name = benches;
    config = quick();
    targets = structure, layout, persistence, extreme
}
criterion_main!(benches);
