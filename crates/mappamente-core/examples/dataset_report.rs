//! Prints the M5 dataset inventory: `cargo run -p mappamente-core --example dataset_report`.

use mappamente_core::bench_data::{DatasetSpec, Shape, generate, stats};

fn main() {
    println!("shape,nodes,links,max_depth,json_bytes,avg_text_chars,max_text_chars");
    for nodes in [100, 500, 1_000, 5_000] {
        for shape in Shape::ALL {
            let stats = stats(&generate(DatasetSpec::new(nodes, shape)));
            println!(
                "{},{},{},{},{},{},{}",
                shape.name(),
                stats.nodes,
                stats.links,
                stats.max_depth,
                stats.json_bytes,
                stats.average_text_chars,
                stats.max_text_chars
            );
        }
    }
}
