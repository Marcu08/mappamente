//! The `mappamente` console binary: subcommands plus GUI fallback.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use mappamente_core::export::svg::{self, SvgOptions};
use mappamente_core::io::{self, json};
use mappamente_core::{LayoutKind, MindMap};

#[derive(Debug, Parser)]
#[command(
    name = "mappamente",
    version,
    about = "Lightweight, open-source mind maps",
    long_about = "Create, convert and render .mappa mind maps.\n\
                  With no subcommand, opens the editor window."
)]
struct Cli {
    /// Map to open when no subcommand is given. Windows file associations pass
    /// the path as a bare argument, so the console binary must accept it too.
    file: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a new .mappa file
    New(NewArgs),
    /// Convert between .mappa, .md, .opml, .mm and .svg
    Convert(ConvertArgs),
    /// Render a map to SVG
    Render(RenderArgs),
    /// Open the editor window
    Gui(GuiArgs),
}

#[derive(Debug, Args)]
struct NewArgs {
    /// Destination file (`.mappa` is added when the extension is missing)
    path: PathBuf,

    /// Map title
    #[arg(long, default_value = "Untitled map")]
    title: String,

    /// Text of the root node
    #[arg(long, default_value = "Central idea")]
    root: String,

    /// Layout algorithm
    #[arg(long, value_enum, default_value = "radial")]
    layout: LayoutArg,

    /// Overwrite an existing file
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct ConvertArgs {
    /// Input file (.mappa, .json, .md, .markdown, .opml, .mm)
    input: PathBuf,

    /// Output file (.mappa, .json, .md, .markdown, .opml, .mm, .svg)
    output: PathBuf,

    /// Override the layout stored in the map
    #[arg(long, value_enum)]
    layout: Option<LayoutArg>,

    /// Override the theme stored in the map
    #[arg(long)]
    theme: Option<String>,

    /// Overwrite an existing file
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct RenderArgs {
    /// Input file (.mappa, .json, .md, .markdown, .opml, .mm)
    input: PathBuf,

    /// Output SVG file (`.svg` is added when the extension is missing)
    output: PathBuf,

    /// Override the layout stored in the map
    #[arg(long, value_enum)]
    layout: Option<LayoutArg>,

    /// Theme: dark, light, paper or ocean
    #[arg(long)]
    theme: Option<String>,

    /// Padding around the drawing, in pixels
    #[arg(long, default_value_t = 40.0)]
    margin: f32,

    /// Overwrite an existing file
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct GuiArgs {
    /// Map to open (.mappa, .json, .md, .markdown, .opml, .mm)
    file: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum LayoutArg {
    Tree,
    Radial,
    Logical,
    Down,
}

impl From<LayoutArg> for LayoutKind {
    fn from(value: LayoutArg) -> Self {
        match value {
            LayoutArg::Tree => Self::Tree,
            LayoutArg::Radial => Self::Radial,
            LayoutArg::Logical => Self::Logical,
            LayoutArg::Down => Self::Down,
        }
    }
}

/// Parses arguments and runs the requested command.
pub fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        None => crate::gui::run(cli.file),
        Some(Command::Gui(args)) => crate::gui::run(args.file),
        Some(Command::New(args)) => new_map(args),
        Some(Command::Convert(args)) => convert(args),
        Some(Command::Render(args)) => render(args),
    }
}

fn new_map(args: NewArgs) -> Result<()> {
    let path = with_default_extension(args.path, "mappa");
    if !matches!(io::extension(&path).as_deref(), Some("mappa" | "json")) {
        bail!("{}: `mappamente new` writes .mappa files", path.display());
    }
    ensure_writable(&path, args.force)?;
    create_parent(&path)?;

    let mut map = MindMap::new(args.title, args.root);
    map.set_layout(args.layout.into());
    json::save(&path, &map).with_context(|| format!("cannot write {}", path.display()))?;
    println!("Created {}", path.display());
    Ok(())
}

fn convert(args: ConvertArgs) -> Result<()> {
    let mut map = io::load_path(&args.input)
        .with_context(|| format!("cannot read {}", args.input.display()))?;
    let original_revision = map.modified_at;
    let before = map.clone();

    let output = with_default_extension(args.output, "mappa");
    ensure_supported_output(&output)?;
    ensure_writable(&output, args.force)?;
    create_parent(&output)?;

    if let Some(layout) = args.layout {
        map.set_layout(layout.into());
    }
    if let Some(theme) = args.theme {
        map.theme = theme;
    }
    // Only an effective document change should advance the revision. Copying
    // an unchanged map to another path must not create a new revision.
    if map.layout != before.layout || map.theme != before.theme || map.root != before.root {
        map.touch();
    }

    let output_extension = io::extension(&output);
    if output_extension.as_deref() == Some("svg") {
        let svg = svg::to_svg(
            &map,
            &SvgOptions {
                margin: 40.0,
                ..SvgOptions::default()
            },
        );
        json::write_atomic(&output, svg.as_bytes())
            .with_context(|| format!("cannot write {}", output.display()))?;
    } else if matches!(output_extension.as_deref(), Some("mappa" | "json"))
        && same_file(&output, &args.input)
    {
        // In-place native conversion must not overwrite a concurrent edit.
        match json::save_if_current(&output, &map, Some(original_revision)) {
            Ok(json::SaveResult::Saved(_)) => {}
            Ok(json::SaveResult::Conflict { .. }) => bail!(
                "{} changed on disk during conversion; retry",
                output.display()
            ),
            Err(error) => {
                return Err(error).with_context(|| format!("cannot write {}", output.display()));
            }
        }
    } else {
        io::save_path(&output, &map)
            .with_context(|| format!("cannot write {}", output.display()))?;
    }

    println!("Converted {} -> {}", args.input.display(), output.display());
    Ok(())
}

fn same_file(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn render(args: RenderArgs) -> Result<()> {
    let map = io::load_path(&args.input)
        .with_context(|| format!("cannot read {}", args.input.display()))?;
    let output = with_default_extension(args.output, "svg");
    if io::extension(&output).as_deref() != Some("svg") {
        bail!(
            "{}: `mappamente render` writes .svg files",
            output.display()
        );
    }
    ensure_writable(&output, args.force)?;
    create_parent(&output)?;

    let options = SvgOptions {
        layout: args.layout.map(Into::into),
        theme: args.theme,
        margin: args.margin.max(0.0),
        ..SvgOptions::default()
    };
    let svg = svg::to_svg(&map, &options);
    json::write_atomic(&output, svg.as_bytes())
        .with_context(|| format!("cannot write {}", output.display()))?;
    println!("Rendered {}", output.display());
    Ok(())
}

fn ensure_supported_output(path: &Path) -> Result<()> {
    match io::extension(path).as_deref() {
        Some("mappa" | "json" | "md" | "markdown" | "opml" | "mm" | "svg") => Ok(()),
        Some(other) => bail!(
            "{}: unsupported output format .{other} (expected .mappa, .json, .md, .markdown, .opml, .mm or .svg)",
            path.display()
        ),
        None => bail!("{}: the output file has no extension", path.display()),
    }
}

fn ensure_writable(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite",
            path.display()
        );
    }
    Ok(())
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    Ok(())
}

fn with_default_extension(mut path: PathBuf, extension: &str) -> PathBuf {
    if path.extension().is_none() {
        path.set_extension(extension);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_extensions_only_when_missing() {
        assert_eq!(
            with_default_extension(PathBuf::from("map"), "mappa"),
            PathBuf::from("map.mappa")
        );
        assert_eq!(
            with_default_extension(PathBuf::from("map.md"), "mappa"),
            PathBuf::from("map.md")
        );
    }

    #[test]
    fn a_bare_file_argument_opens_the_editor() {
        let cli = Cli::parse_from(["mappamente", "demo.mappa"]);
        assert_eq!(cli.file, Some(PathBuf::from("demo.mappa")));
        assert!(cli.command.is_none());

        let cli = Cli::parse_from(["mappamente", "gui", "demo.mappa"]);
        assert!(cli.file.is_none());
        assert!(matches!(cli.command, Some(Command::Gui(_))));
    }

    #[test]
    fn layout_argument_converts() {
        assert_eq!(LayoutKind::from(LayoutArg::Tree), LayoutKind::Tree);
        assert_eq!(LayoutKind::from(LayoutArg::Radial), LayoutKind::Radial);
        assert_eq!(LayoutKind::from(LayoutArg::Logical), LayoutKind::Logical);
        assert_eq!(LayoutKind::from(LayoutArg::Down), LayoutKind::Down);
    }
}
