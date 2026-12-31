//! End-to-end tests for the `mappamente` console binary.

use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use mappamente_core::bench_data::{DatasetSpec, Shape, generate};
use mappamente_core::io;
use mappamente_core::model::LayoutKind;

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_mappamente")
}

fn temporary_directory(label: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "mappamente-cli-{label}-{}-{}",
        std::process::id(),
        fastrand::u64(..)
    ));
    fs::create_dir_all(&directory).unwrap();
    directory
}

fn run<I, S>(args: I) -> Output
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new(binary()).args(args).output().unwrap()
}

fn assert_success(output: Output) -> String {
    assert!(
        output.status.success(),
        "command failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn assert_failure(output: Output, needle: &str) {
    assert!(!output.status.success(), "command unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.to_lowercase().contains(&needle.to_lowercase()),
        "stderr did not contain {needle:?}: {stderr}"
    );
}

#[test]
fn smoke_cli_help_loads_and_runs_without_a_display() {
    let stdout = assert_success(run([OsStr::new("--help")]));
    assert!(stdout.contains("mappamente"), "{stdout}");
    assert!(stdout.contains("render"), "{stdout}");
}

fn deep_document(version: Option<u32>, depth: usize) -> Vec<u8> {
    let mut text = String::with_capacity(depth * 2 + 64);
    text.push('{');
    if let Some(version) = version {
        text.push_str(&format!("\"version\":{version},"));
    }
    text.push_str("\"x\":");
    for _ in 0..depth {
        text.push('[');
    }
    text.push('0');
    for _ in 0..depth {
        text.push(']');
    }
    text.push('}');
    text.into_bytes()
}

fn assert_deep_json_is_rejected_without_overflow(label: &str, version: Option<u32>) {
    let directory = temporary_directory(label);
    let input = directory.join("deep.json");
    let output = directory.join("out.mappa");
    fs::write(&input, deep_document(version, 200_000)).unwrap();

    let result = run([OsStr::new("convert"), input.as_os_str(), output.as_os_str()]);
    assert!(!result.status.success());
    let stderr = String::from_utf8_lossy(&result.stderr).to_ascii_lowercase();
    assert!(stderr.contains("version"), "unexpected stderr: {stderr}");
    assert!(
        !stderr.contains("overflow"),
        "CLI overflowed on deep JSON: {stderr}"
    );
    assert!(!output.exists(), "partial output was created");
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn deep_unsupported_json_is_rejected_without_stack_overflow() {
    assert_deep_json_is_rejected_without_overflow("deep-unsupported", Some(99));
}

#[test]
fn deep_missing_version_json_is_rejected_without_stack_overflow() {
    assert_deep_json_is_rejected_without_overflow("deep-missing", None);
}

#[test]
fn deep_current_version_map_still_converts() {
    let directory = temporary_directory("deep-current");
    let input = directory.join("deep.mappa");
    let output = directory.join("out.mappa");
    io::json::save(&input, &generate(DatasetSpec::new(500, Shape::Deep))).unwrap();

    assert_success(run([
        OsStr::new("convert"),
        input.as_os_str(),
        output.as_os_str(),
    ]));
    assert!(output.exists());
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn smoke_bundled_demo_can_be_loaded_saved_and_exported() {
    let directory = temporary_directory("smoke");
    let bundled = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/demo.mappa")
        .canonicalize()
        .expect("bundled demo map");
    // Loading takes a shared lock and creates a sibling lock file. Work on a
    // copy so the test never writes into the tracked docs directory.
    let demo = directory.join("demo.mappa");
    fs::copy(&bundled, &demo).unwrap();
    let copy = directory.join("saved.mappa");
    let svg = directory.join("saved.svg");

    // Load and save through the same persistence code the GUI uses.
    assert_success(run([
        OsStr::new("convert"),
        demo.as_os_str(),
        copy.as_os_str(),
    ]));
    let map = io::json::load(&copy).unwrap();
    assert!(map.node_count() > 1);

    // Export to SVG and confirm the document is complete and well formed.
    assert_success(run([
        OsStr::new("render"),
        copy.as_os_str(),
        svg.as_os_str(),
    ]));
    let markup = fs::read_to_string(&svg).unwrap();
    let document = roxmltree::Document::parse(&markup).unwrap();
    assert_eq!(document.root_element().tag_name().name(), "svg");
    assert!(markup.contains(&format!("<title>{}</title>", map.title)));
    assert!(
        document
            .descendants()
            .filter(|node| node.has_tag_name("text"))
            .count()
            > 1
    );

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn new_creates_a_map_and_protects_existing_files() {
    let directory = temporary_directory("new");
    let path = directory.join("demo.mappa");

    let stdout = assert_success(run([
        OsStr::new("new"),
        path.as_os_str(),
        OsStr::new("--title"),
        OsStr::new("Demo"),
        OsStr::new("--root"),
        OsStr::new("Central"),
        OsStr::new("--layout"),
        OsStr::new("tree"),
    ]));
    assert!(stdout.contains("Created"));

    let map = io::json::load(&path).unwrap();
    assert_eq!(map.title, "Demo");
    assert_eq!(map.root.text, "Central");
    assert_eq!(map.layout, LayoutKind::Tree);

    let without_force = run([OsStr::new("new"), path.as_os_str()]);
    assert_failure(without_force, "already exists");

    let forced = run([
        OsStr::new("new"),
        path.as_os_str(),
        OsStr::new("--title"),
        OsStr::new("Replaced"),
        OsStr::new("--force"),
    ]);
    assert_success(forced);
    assert_eq!(io::json::load(&path).unwrap().title, "Replaced");

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn new_adds_the_native_extension_and_creates_parent_directories() {
    let directory = temporary_directory("extension");
    let path = directory.join("nested").join("map");
    let expected = path.with_extension("mappa");

    assert_success(run([OsStr::new("new"), path.as_os_str()]));
    assert!(expected.exists());

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn convert_handles_markdown_json_and_svg() {
    let directory = temporary_directory("convert");
    let markdown_path = directory.join("input.md");
    fs::write(
        &markdown_path,
        "# Converted map\n\n- Root\n  - Alpha\n    - Detail\n  - Beta\n",
    )
    .unwrap();

    let mappamente_path = directory.join("output.mappa");
    assert_success(run([
        OsStr::new("convert"),
        markdown_path.as_os_str(),
        mappamente_path.as_os_str(),
    ]));

    let map = io::json::load(&mappamente_path).unwrap();
    assert_eq!(map.title, "Converted map");
    assert_eq!(map.outline(), "- Root\n  - Alpha\n    - Detail\n  - Beta");

    let back_path = directory.join("back.md");
    assert_success(run([
        OsStr::new("convert"),
        mappamente_path.as_os_str(),
        back_path.as_os_str(),
    ]));
    let markdown = fs::read_to_string(&back_path).unwrap();
    assert!(markdown.starts_with("# Converted map"));
    assert!(markdown.contains("    - Detail"));

    let svg_path = directory.join("preview.svg");
    assert_success(run([
        OsStr::new("convert"),
        mappamente_path.as_os_str(),
        svg_path.as_os_str(),
        OsStr::new("--theme"),
        OsStr::new("light"),
    ]));
    let svg = fs::read_to_string(&svg_path).unwrap();
    roxmltree::Document::parse(&svg).expect("valid SVG");
    assert!(svg.contains("Alpha"));

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn convert_handles_opml_and_freemind_round_trips() {
    let directory = temporary_directory("convert-xml");
    let source = directory.join("source.mappa");
    let mut map = mappamente_core::MindMap::new("Interop", "Root");
    let root = map.root.id.clone();
    let branch = map.add_child(&root, "Branch & <tag>").unwrap();
    map.set_note(&branch, "Line one\nLine two").unwrap();
    map.set_link(&branch, Some("https://example.com/docs?a=1&b=2"))
        .unwrap();
    map.set_color(&branch, Some("#ff8800")).unwrap();
    map.set_collapsed(&branch, true).unwrap();
    map.add_child(&branch, "Leaf").unwrap();
    io::json::save(&source, &map).unwrap();

    let opml = directory.join("out.opml");
    assert_success(run([
        OsStr::new("convert"),
        source.as_os_str(),
        opml.as_os_str(),
    ]));
    let opml_text = fs::read_to_string(&opml).unwrap();
    assert!(opml_text.contains("<opml version=\"2.0\">"));
    assert!(opml_text.contains("_note=\"Line one&#10;Line two\""));
    let from_opml = io::load_path(&opml).unwrap();
    assert_eq!(from_opml.title, "Interop");
    assert_eq!(from_opml.root.children[0].text, "Branch & <tag>");
    assert_eq!(from_opml.root.children[0].note, "Line one\nLine two");
    assert_eq!(
        from_opml.root.children[0].link.as_deref(),
        Some("https://example.com/docs?a=1&b=2")
    );
    assert_eq!(from_opml.root.children[0].children[0].text, "Leaf");

    let freemind = directory.join("out.mm");
    assert_success(run([
        OsStr::new("convert"),
        source.as_os_str(),
        freemind.as_os_str(),
    ]));
    let mm_text = fs::read_to_string(&freemind).unwrap();
    assert!(mm_text.contains("FOLDED=\"true\""));
    let from_mm = io::load_path(&freemind).unwrap();
    let imported = &from_mm.root.children[0];
    assert_eq!(imported.color.as_deref(), Some("#ff8800"));
    assert!(imported.collapsed);
    assert_eq!(imported.note, "Line one\nLine two");
    assert_eq!(imported.children[0].text, "Leaf");

    let back = directory.join("back.mappa");
    assert_success(run([
        OsStr::new("convert"),
        freemind.as_os_str(),
        back.as_os_str(),
    ]));
    let restored = io::json::load(&back).unwrap();
    assert_eq!(restored.root.children[0].color.as_deref(), Some("#ff8800"));
    assert!(restored.root.children[0].collapsed);

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn convert_applies_layout_override() {
    let directory = temporary_directory("convert-layout");
    let source = directory.join("source.md");
    fs::write(&source, "# Layout\n\n- Root\n  - A\n  - B\n").unwrap();
    let target = directory.join("target.mappa");

    assert_success(run([
        OsStr::new("convert"),
        source.as_os_str(),
        target.as_os_str(),
        OsStr::new("--layout"),
        OsStr::new("logical"),
    ]));

    assert_eq!(io::json::load(&target).unwrap().layout, LayoutKind::Logical);
    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn convert_in_place_updates_revisions_and_cas_detects_the_change() {
    let directory = temporary_directory("convert-revision");
    let path = directory.join("map.mappa");
    let mut map = mappamente_core::MindMap::new("CLI", "Root");
    map.add_child(&map.root.id.clone(), "Child").unwrap();
    io::json::save(&path, &map).unwrap();

    let original = io::json::load(&path).unwrap();
    let original_revision = original.modified_at;

    assert_success(run([
        OsStr::new("convert"),
        path.as_os_str(),
        path.as_os_str(),
        OsStr::new("--layout"),
        OsStr::new("logical"),
        OsStr::new("--force"),
    ]));
    let after_layout = io::json::load(&path).unwrap();
    assert_eq!(after_layout.layout, LayoutKind::Logical);
    assert!(after_layout.modified_at > original_revision);

    let conflict = io::json::save_if_current(&path, &original, Some(original_revision)).unwrap();
    assert!(matches!(
        conflict,
        io::json::SaveResult::Conflict {
            expected: Some(expected),
            actual: Some(actual),
        } if expected == original_revision && actual == after_layout.modified_at
    ));

    assert_success(run([
        OsStr::new("convert"),
        path.as_os_str(),
        path.as_os_str(),
        OsStr::new("--theme"),
        OsStr::new("ocean"),
        OsStr::new("--force"),
    ]));
    let after_theme = io::json::load(&path).unwrap();
    assert_eq!(after_theme.theme, "ocean");
    assert!(after_theme.modified_at > after_layout.modified_at);

    assert_success(run([
        OsStr::new("convert"),
        path.as_os_str(),
        path.as_os_str(),
        OsStr::new("--force"),
    ]));
    let unchanged = io::json::load(&path).unwrap();
    assert_eq!(unchanged.modified_at, after_theme.modified_at);
    assert_eq!(unchanged, after_theme);

    let target = directory.join("converted.mappa");
    assert_success(run([
        OsStr::new("convert"),
        path.as_os_str(),
        target.as_os_str(),
        OsStr::new("--layout"),
        OsStr::new("radial"),
    ]));
    let converted = io::json::load(&target).unwrap();
    assert_eq!(converted.layout, LayoutKind::Radial);
    assert!(converted.modified_at > after_theme.modified_at);

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn convert_in_place_requires_force_and_errors_leave_the_file_intact() {
    let directory = temporary_directory("convert-force");
    let path = directory.join("map.mappa");
    let map = mappamente_core::MindMap::new("CLI", "Root");
    io::json::save(&path, &map).unwrap();
    let before = fs::read(&path).unwrap();

    let without_force = run([
        OsStr::new("convert"),
        path.as_os_str(),
        path.as_os_str(),
        OsStr::new("--layout"),
        OsStr::new("logical"),
    ]);
    assert_failure(without_force, "already exists");
    assert_eq!(fs::read(&path).unwrap(), before);

    let unsupported = directory.join("out.txt");
    let failed = run([
        OsStr::new("convert"),
        path.as_os_str(),
        unsupported.as_os_str(),
        OsStr::new("--layout"),
        OsStr::new("logical"),
    ]);
    assert_failure(failed, "unsupported output");
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(io::json::load(&path).unwrap().modified_at, map.modified_at);

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn render_writes_standalone_svg() {
    let directory = temporary_directory("render");
    let map_path = directory.join("map.mappa");
    let mut map = mappamente_core::MindMap::new("Render", "Root label");
    map.add_child(&map.root.id.clone(), "A branch & more")
        .unwrap();
    io::json::save(&map_path, &map).unwrap();

    let svg_without_extension = directory.join("drawing");
    let stdout = assert_success(run([
        OsStr::new("render"),
        map_path.as_os_str(),
        svg_without_extension.as_os_str(),
        OsStr::new("--theme"),
        OsStr::new("ocean"),
        OsStr::new("--layout"),
        OsStr::new("radial"),
    ]));
    assert!(stdout.contains("Rendered"));

    let svg_path = svg_without_extension.with_extension("svg");
    let svg = fs::read_to_string(&svg_path).unwrap();
    roxmltree::Document::parse(&svg).expect("valid SVG");
    assert!(svg.starts_with("<?xml"));
    assert!(svg.contains("Root label"));
    assert!(svg.contains("A branch &amp; more"));
    assert!(svg.contains("#071a23"), "ocean theme background");

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn errors_are_clear_for_unsupported_formats() {
    let directory = temporary_directory("errors");
    let source = directory.join("notes.txt");
    fs::write(&source, "hello").unwrap();
    let target = directory.join("out.mappa");

    assert_failure(
        run([
            OsStr::new("convert"),
            source.as_os_str(),
            target.as_os_str(),
        ]),
        "unsupported input format",
    );

    let map_path = directory.join("map.mappa");
    assert_success(run([OsStr::new("new"), map_path.as_os_str()]));
    let bad_output = directory.join("bad.png");
    assert_failure(
        run([
            OsStr::new("convert"),
            map_path.as_os_str(),
            bad_output.as_os_str(),
        ]),
        "unsupported output format",
    );

    fs::remove_dir_all(&directory).unwrap();
}

#[test]
fn help_and_version_work() {
    let help = assert_success(run([OsStr::new("--help")]));
    assert!(help.contains("Usage"));
    assert!(help.contains("new"));
    assert!(help.contains("convert"));
    assert!(help.contains("render"));

    let version = assert_success(run([OsStr::new("--version")]));
    assert!(version.contains("mappa"));
}
