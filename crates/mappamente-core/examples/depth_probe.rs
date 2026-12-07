//! Isolated depth probe used by the hardening work.
//!
//! `cargo run -p mappamente-core --example depth_probe -- <depth> <operation>`
//! Each operation runs in its own process so a stack overflow is observable.

use mappamente_core::MindMap;
use mappamente_core::bench_data::{DatasetSpec, Shape, generate, stats};

fn main() {
    let mut args = std::env::args().skip(1);
    let depth: usize = args.next().expect("depth").parse().expect("number");
    let operation = args.next().expect("operation");
    let layout_name = args.next().unwrap_or_else(|| "radial".to_owned());
    let kind = match layout_name.as_str() {
        "tree" => mappamente_core::LayoutKind::Tree,
        "logical" => mappamente_core::LayoutKind::Logical,
        "down" => mappamente_core::LayoutKind::Down,
        _ => mappamente_core::LayoutKind::Radial,
    };
    let map: MindMap = generate(DatasetSpec::new(depth, Shape::Deep));
    match operation.as_str() {
        "validate" => assert!(map.validate().is_ok()),
        "count" => assert_eq!(map.node_count(), depth),
        "stats" => assert_eq!(stats(&map).nodes, depth),
        "clone" => assert_eq!(map.clone().node_count(), depth),
        "json" => {
            let text = mappamente_core::io::json::to_string(&map).unwrap();
            let loaded = mappamente_core::io::json::from_str(&text).unwrap();
            assert_eq!(loaded.node_count(), depth);
        }
        "outline" => assert!(!map.outline().is_empty()),
        "oversized_paths" => {
            let directory = std::env::temp_dir().join(format!(
                "mappamente-oversized-{}-{}",
                std::process::id(),
                depth
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let target = directory.join("map.mappa");
            let small = mappamente_core::MindMap::new("Small", "Root");
            let map_text = mappamente_core::io::json::to_string(&small).unwrap();
            let bytes = 6 * 1024 * 1024;
            let padded = format!("{map_text}{}", " ".repeat(bytes));
            std::fs::write(&target, &padded).unwrap();
            let save = mappamente_core::io::json::save_if_current(&target, &small, None);
            println!(
                "oversized save_if_current={:?}",
                save.map(|result| match result {
                    mappamente_core::io::json::SaveResult::Saved(_) => "saved",
                    mappamente_core::io::json::SaveResult::Conflict { .. } => "conflict",
                })
            );

            let recovery = format!(
                "{{\"version\":1,\"original_path\":{:?},\"saved_modified_at\":1,\"recovered_at\":2,\"map\":{}}}",
                target.to_string_lossy().as_ref(),
                map_text
            );
            let padded_recovery = format!("{recovery}{}", " ".repeat(bytes));
            std::fs::write(
                mappamente_core::io::recovery::recovery_path(&target),
                padded_recovery,
            )
            .unwrap();
            let recovered = mappamente_core::io::recovery::read_recovery(&target);
            println!(
                "oversized recovery={}",
                match recovered {
                    Ok(Some(_)) => "accepted",
                    Ok(None) => "none",
                    Err(_) => "error",
                }
            );
        }
        "modified_at" => {
            let directory = std::env::temp_dir().join(format!(
                "mappamente-modified-probe-{}-{}",
                std::process::id(),
                depth
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let target = directory.join("map.mappa");
            std::fs::write(&target, mappamente_core::io::json::to_string(&map).unwrap()).unwrap();
            let result = mappamente_core::io::json::modified_at(&target);
            println!("modified_at depth={depth} result={:?}", result);
        }
        "recovery_write" => {
            let directory = std::env::temp_dir().join(format!(
                "mappamente-recovery-probe-{}-{}",
                std::process::id(),
                depth
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let target = directory.join("map.mappa");
            mappamente_core::io::recovery::write_recovery(&target, &map).unwrap();
            assert!(mappamente_core::io::recovery::recovery_path(&target).is_file());
            println!(
                "recovery bytes={}",
                std::fs::metadata(mappamente_core::io::recovery::recovery_path(&target))
                    .unwrap()
                    .len()
            );
        }
        "recovery_read" => {
            let directory = std::env::temp_dir().join(format!(
                "mappamente-recovery-read-{}-{}",
                std::process::id(),
                depth
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let target = directory.join("map.mappa");
            mappamente_core::io::recovery::write_recovery(&target, &map).unwrap();
            let candidate = mappamente_core::io::recovery::read_recovery(&target).unwrap();
            assert!(candidate.is_some(), "deep recovery was rejected");
            assert_eq!(candidate.unwrap().map.node_count(), depth);
        }
        "layout" => {
            let layout = mappamente_core::Layout::compute_with(
                &map,
                kind,
                mappamente_core::Metrics::default(),
                mappamente_core::LayoutOptions::default(),
            );
            assert_eq!(layout.len(), depth);
            assert!(layout.nodes.iter().all(|node| {
                node.rect.x.is_finite()
                    && node.rect.y.is_finite()
                    && node.rect.w.is_finite()
                    && node.rect.h.is_finite()
            }));
            assert!(layout.bounds.w.is_finite() && layout.bounds.h.is_finite());
        }
        "find" => assert!(map.find(&format!("n_{:08x}", depth - 1)).is_some()),
        "depth" => assert_eq!(
            map.depth_of(&format!("n_{:08x}", depth - 1)),
            Some(depth - 1)
        ),
        other => panic!("unknown operation {other}"),
    }
    println!("ok {operation} {depth}");
}
