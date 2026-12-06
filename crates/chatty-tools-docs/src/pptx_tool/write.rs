use std::fs;
use std::sync::Arc;

use anyhow::{Context, anyhow};
use pptx_writer::Presentation;
use pptx_writer::WriteXml;
use pptx_writer::dml::color::ColorFormat;
use pptx_writer::dml::fill::FillFormat;
use pptx_writer::dml::line::LineFormat;
use pptx_writer::enums::preset_geometry::PresetGeometry;
use pptx_writer::enums::shapes::PpPlaceholderType;
use pptx_writer::enums::text::{MsoVerticalAnchor, PpParagraphAlignment};
use pptx_writer::shapes::{AutoShape, PlaceholderFormat, ShapeTree};
use pptx_writer::table::Table;
use pptx_writer::text::{BulletFormat, Paragraph, RgbColor, TextFrame};
use pptx_writer::units::{Emu, Inches, PlaceholderIndex, ShapeId};
use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};

use chatty_guard::filesystem_service::FileSystemService;
use chatty_tool_api::execution_types::ApprovalMode;
use chatty_tool_api::write_approval_store::request_write_approval;
use chatty_tool_api::write_approval_store::{PendingWriteApprovals, WriteOperation};

use super::PptxToolError;

const DEFAULT_TITLE_X: f64 = 0.6;
const DEFAULT_TITLE_Y: f64 = 0.4;
const DEFAULT_TITLE_WIDTH: f64 = 8.2;
const DEFAULT_TITLE_HEIGHT: f64 = 0.7;
const DEFAULT_TITLE_FONT_SIZE: f64 = 28.0;

/// The default 4:3 slide, 10 in by 7.5 in.
const STANDARD_SLIDE: (f64, f64) = (10.0, 7.5);
/// A 16:9 slide, 13.333 in by 7.5 in (`widescreen`).
const WIDE_SLIDE: (f64, f64) = (13.333, 7.5);
const EMU_PER_INCH: f64 = 914_400.0;

#[derive(Deserialize, Serialize)]
pub struct WritePptxArgs {
    pub path: String,
    pub slides: Vec<PptxSlideSpec>,
    /// One look for every slide: background, title and text colours, an
    /// accent and a font. A slide's own `background` and a shape's own
    /// `style` win over it.
    #[serde(default)]
    pub theme: Option<ThemeSpec>,
    /// 16:9 slides (13.333 in by 7.5 in) instead of 4:3 (10 in by 7.5 in).
    #[serde(default)]
    pub widescreen: Option<bool>,
}

/// A deck's look (`write_pptx`'s `theme`).
#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct ThemeSpec {
    /// Every slide's background, hex RGB.
    #[serde(default)]
    pub background: Option<String>,
    /// Slide titles' colour, hex RGB.
    #[serde(default)]
    pub title_color: Option<String>,
    /// The colour of text that names none, hex RGB.
    #[serde(default)]
    pub text_color: Option<String>,
    /// A thin bar under every title, hex RGB.
    #[serde(default)]
    pub accent: Option<String>,
    /// The typeface of text that names none, e.g. "Inter".
    #[serde(default)]
    pub font: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct PptxSlideSpec {
    #[serde(default)]
    pub title: Option<String>,
    /// This slide's background, hex RGB; over the theme's.
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub shapes: Vec<PptxShapeSpec>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PptxShapeSpec {
    TextBox {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        text: String,
        #[serde(default)]
        style: Option<TextStyleSpec>,
    },
    BulletList {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        items: Vec<String>,
        #[serde(default)]
        style: Option<TextStyleSpec>,
    },
    Table {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        rows: Vec<Vec<String>>,
    },
    /// A filled block, optionally rounded, with optional text centred in it:
    /// a colour band, a card behind a number, a pill.
    Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        fill: String,
        #[serde(default)]
        rounded: Option<bool>,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        style: Option<TextStyleSpec>,
    },
}

#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct TextStyleSpec {
    #[serde(default)]
    pub font_size: Option<f64>,
    #[serde(default)]
    pub bold: Option<bool>,
    #[serde(default)]
    pub italic: Option<bool>,
    #[serde(default)]
    pub color: Option<String>,
    /// Typeface, e.g. "Inter"; over the theme's.
    #[serde(default)]
    pub font: Option<String>,
    /// `left`, `center` or `right`.
    #[serde(default)]
    pub align: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct WritePptxOutput {
    pub path: String,
    pub slide_count: usize,
    pub shapes_written: usize,
    pub bytes_written: usize,
}

#[derive(Clone)]
pub struct WritePptxTool {
    service: Arc<FileSystemService>,
    write_approval: Option<(ApprovalMode, PendingWriteApprovals)>,
    /// Where a relative `path` goes, inside the workspace (AGE-1747).
    /// `None`: relative to the workspace root, as always.
    output_root: Option<std::path::PathBuf>,
}

impl WritePptxTool {
    pub fn new(service: Arc<FileSystemService>) -> Self {
        Self {
            service,
            write_approval: None,
            output_root: None,
        }
    }

    /// Place a relative `path` under `output_root` (the execution
    /// settings' `output_root`, AGE-1747); `None` keeps today's behaviour.
    pub fn with_output_root(mut self, output_root: Option<std::path::PathBuf>) -> Self {
        self.output_root = output_root;
        self
    }

    /// Ask for write approval under `mode` before every write (AGE-1096,
    /// ADR-0023 § 2). The agent factory always sets this; `new` alone is for
    /// callers that are not an agent (deck rendering, tests).
    pub fn with_write_approval(
        mut self,
        mode: ApprovalMode,
        pending: PendingWriteApprovals,
    ) -> Self {
        self.write_approval = Some((mode, pending));
        self
    }
}

impl Tool for WritePptxTool {
    const NAME: &'static str = "write_pptx";
    type Error = PptxToolError;
    type Args = WritePptxArgs;
    type Output = WritePptxOutput;

    fn description(&self) -> String {
        "Create a PowerPoint presentation (.pptx) from structured JSON slides.\n\
                         The path must end in .pptx.\n\
                         Supports slide titles plus four shape types: text_box, bullet_list, table and rect.\n\
                         Shape coordinates and sizes use inches; slides are 10 x 7.5 in, or 13.333 x 7.5 in with widescreen: true.\n\
                         A theme gives every slide its background, title and text colours, an accent bar under the title and a font; a slide's background and a shape's style win over it.\n\
                         \n\
                         Supported shape payloads:\n\
                         - text_box: positioned multi-paragraph text\n\
                         - bullet_list: positioned bullet items\n\
                         - table: positioned rows/columns of string data\n\
                         - rect: a filled block (fill, rounded) with optional centred text: a colour band, a card behind a big number\n\
                         Text styles take font_size, bold, italic, color, font and align (left, center, right).\n\
                         \n\
                         Example:\n\
                         {\"path\":\"deck.pptx\",\"slides\":[{\"title\":\"Quarterly Review\",\"shapes\":[{\"type\":\"bullet_list\",\"x\":0.8,\"y\":1.7,\"width\":8.0,\"height\":2.2,\"items\":[\"Revenue grew 18%\",\"Enterprise led expansion\"]},{\"type\":\"table\",\"x\":0.8,\"y\":4.3,\"width\":8.0,\"height\":1.2,\"rows\":[[\"Metric\",\"Value\"],[\"ARR\",\"$2.1M\"]]}]}]}"
                .to_string()
            + &chatty_tool_api::path_utils::output_root_note(self.output_root.as_deref(), "path")
    }

    fn parameters(&self) -> serde_json::Value {
        // Built in parts: one `json!` literal this deep passes the macro's
        // recursion limit.
        let style = serde_json::json!({
            "type": "object",
            "properties": {
                "font_size": { "type": "number" },
                "bold": { "type": "boolean" },
                "italic": { "type": "boolean" },
                "color": { "type": "string", "description": "Hex RGB, with or without leading #, e.g. FF0000" },
                "font": { "type": "string", "description": "Typeface, e.g. Inter" },
                "align": { "type": "string", "enum": ["left", "center", "right"] }
            }
        });
        let placed = |kind: &str, extra: serde_json::Value, required: &[&str]| {
            let mut properties = serde_json::json!({
                "type": { "type": "string", "enum": [kind] },
                "x": { "type": "number" },
                "y": { "type": "number" },
                "width": { "type": "number" },
                "height": { "type": "number" }
            });
            if let (Some(base), Some(extra)) = (properties.as_object_mut(), extra.as_object()) {
                base.extend(extra.clone());
            }
            let mut all = vec!["type", "x", "y", "width", "height"];
            all.extend_from_slice(required);
            serde_json::json!({ "type": "object", "properties": properties, "required": all })
        };
        let text_box = placed(
            "text_box",
            serde_json::json!({ "text": { "type": "string" }, "style": style.clone() }),
            &["text"],
        );
        let bullet_list = placed(
            "bullet_list",
            serde_json::json!({
                "items": { "type": "array", "items": { "type": "string" } },
                "style": style.clone()
            }),
            &["items"],
        );
        let table = placed(
            "table",
            serde_json::json!({
                "rows": { "type": "array", "items": { "type": "array", "items": { "type": "string" } } }
            }),
            &["rows"],
        );
        let rect = placed(
            "rect",
            serde_json::json!({
                "fill": { "type": "string", "description": "Hex RGB fill colour" },
                "rounded": { "type": "boolean", "description": "Rounded corners" },
                "text": { "type": "string", "description": "Optional text, centred in the block" },
                "style": style
            }),
            &["fill"],
        );
        let slide = serde_json::json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Optional slide title rendered near the top of the slide"
                },
                "background": {
                    "type": "string",
                    "description": "This slide's background, hex RGB; over the theme's"
                },
                "shapes": {
                    "type": "array",
                    "items": { "anyOf": [text_box, bullet_list, table, rect] }
                }
            },
            "required": ["shapes"]
        });
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to write the .pptx file, relative to workspace root or absolute within workspace"
                },
                "widescreen": {
                    "type": "boolean",
                    "description": "16:9 slides, 13.333 x 7.5 inches (default: 4:3, 10 x 7.5 inches)"
                },
                "theme": {
                    "type": "object",
                    "description": "One look for every slide; a slide's background and a shape's style win over it",
                    "properties": {
                        "background": { "type": "string", "description": "Hex RGB" },
                        "title_color": { "type": "string", "description": "Hex RGB" },
                        "text_color": { "type": "string", "description": "Hex RGB, for text that names no colour" },
                        "accent": { "type": "string", "description": "Hex RGB: a short bar under every title" },
                        "font": { "type": "string", "description": "Typeface for text that names none, e.g. Inter" }
                    }
                },
                "slides": {
                    "type": "array",
                    "description": "Slides to include in the presentation",
                    "items": slide
                }
            },
            "required": ["path", "slides"]
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        chatty_tool_api::tool_error::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        if args.slides.is_empty() {
            return Err(anyhow!("slides must contain at least one slide").into());
        }

        let is_pptx = std::path::Path::new(&args.path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pptx"));
        if !is_pptx {
            return Err(anyhow::anyhow!(
                "write_pptx only writes .pptx files; '{}' does not end in .pptx",
                args.path
            )
            .into());
        }

        let path =
            chatty_tool_api::path_utils::under_output_root(self.output_root.as_deref(), &args.path);
        let canonical = self.service.resolve_new_path(&path).await?;

        if let Some((mode, pending)) = &self.write_approval {
            let approved = request_write_approval(
                pending,
                mode,
                WriteOperation::WriteFile {
                    path: canonical.display().to_string(),
                    // `symlink_metadata`: a link is not shown as its target (AGE-1113).
                    is_overwrite: chatty_guard::no_follow_write::entry_exists(&canonical),
                    content_preview: format!("PowerPoint deck with {} slide(s)", args.slides.len()),
                },
            )
            .await?;
            if !approved {
                return Err(anyhow::anyhow!("Write denied by user").into());
            }
        }
        if let Some(parent) = canonical.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory '{}'", parent.display()))?;
        }

        let (pptx_bytes, shapes_written) = build_presentation(&args)?;
        let bytes_written = pptx_bytes.len();

        // Never through a symlink at the target (AGE-1113).
        chatty_guard::no_follow_write::write_no_follow(&canonical, &pptx_bytes)
            .map_err(|e| anyhow::anyhow!("Failed to write '{}': {e}", canonical.display()))?;

        Ok(WritePptxOutput {
            path: canonical.display().to_string(),
            slide_count: args.slides.len(),
            shapes_written,
            bytes_written,
        })
    }
}

/// How a deck's slides look: the theme and the slide size, in inches.
struct Look<'a> {
    theme: &'a ThemeSpec,
    width: f64,
    height: f64,
}

impl Look<'_> {
    /// `style` with the theme's colour and font where it names none.
    fn style(&self, style: Option<&TextStyleSpec>) -> TextStyleSpec {
        let mut style = style.cloned().unwrap_or_default();
        if style.color.is_none() {
            style.color.clone_from(&self.theme.text_color);
        }
        if style.font.is_none() {
            style.font.clone_from(&self.theme.font);
        }
        style
    }
}

fn build_presentation(args: &WritePptxArgs) -> Result<(Vec<u8>, usize), PptxToolError> {
    let mut presentation = Presentation::new().context("Failed to create PPTX presentation")?;
    let (width, height) = if args.widescreen == Some(true) {
        WIDE_SLIDE
    } else {
        STANDARD_SLIDE
    };
    if args.widescreen == Some(true) {
        presentation
            .set_slide_width((width * EMU_PER_INCH).round() as i64)
            .context("Failed to set the slide width")?;
        presentation
            .set_slide_height((height * EMU_PER_INCH).round() as i64)
            .context("Failed to set the slide height")?;
    }
    let default_theme = ThemeSpec::default();
    let look = Look {
        theme: args.theme.as_ref().unwrap_or(&default_theme),
        width,
        height,
    };
    let layouts = presentation
        .slide_layouts()
        .context("Failed to load PPTX slide layouts")?;
    let layout = layouts
        .first()
        .ok_or_else(|| anyhow!("The PPTX template does not expose any slide layouts"))?
        .clone();

    let mut shapes_written = 0usize;

    for slide in &args.slides {
        let slide_ref = presentation
            .add_slide(&layout)
            .context("Failed to add slide to presentation")?;
        let existing_xml = presentation
            .slide_xml(&slide_ref)
            .context("Failed to read slide XML")?
            .to_vec();
        let (updated_xml, written_for_slide) = populate_slide(existing_xml, slide, &look)?;
        *presentation
            .slide_xml_mut(&slide_ref)
            .context("Failed to update slide XML")? = updated_xml;
        shapes_written += written_for_slide;
    }

    let bytes = presentation
        .to_bytes()
        .context("Failed to serialize PPTX presentation")?;
    Ok((bytes, shapes_written))
}

fn populate_slide(
    slide_xml: Vec<u8>,
    slide: &PptxSlideSpec,
    look: &Look<'_>,
) -> Result<(Vec<u8>, usize), PptxToolError> {
    let tree = ShapeTree::from_slide_xml(&slide_xml).context("Failed to parse slide XML")?;
    let mut next_shape_id = tree.max_shape_id().0.saturating_add(1);
    let mut updated_xml = slide_xml;
    let mut shapes_written = 0usize;

    // The background first, so everything else is drawn over it: a block
    // the size of the slide, which every renderer shows the same way.
    if let Some(background) = slide
        .background
        .as_deref()
        .or(look.theme.background.as_deref())
    {
        let shape = filled_block(
            next_shape_id,
            "Background",
            (0.0, 0.0, look.width, look.height),
            background,
            false,
        )?;
        updated_xml = insert_shape_xml(&updated_xml, &shape.to_xml_string())?;
        next_shape_id += 1;
    }

    if let Some(title) = slide
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        let shape = build_title_shape(next_shape_id, title, look)?;
        updated_xml = insert_shape_xml(&updated_xml, &shape.to_xml_string())?;
        next_shape_id += 1;
        shapes_written += 1;
        if let Some(accent) = look.theme.accent.as_deref() {
            let bar = filled_block(
                next_shape_id,
                "Accent",
                (
                    DEFAULT_TITLE_X,
                    DEFAULT_TITLE_Y + DEFAULT_TITLE_HEIGHT + 0.05,
                    1.2,
                    0.08,
                ),
                accent,
                false,
            )?;
            updated_xml = insert_shape_xml(&updated_xml, &bar.to_xml_string())?;
            next_shape_id += 1;
        }
    }

    for shape in &slide.shapes {
        let shape_xml = build_shape_xml(next_shape_id, shape, look)?;
        updated_xml = insert_shape_xml(&updated_xml, &shape_xml)?;
        next_shape_id += 1;
        shapes_written += 1;
    }

    Ok((updated_xml, shapes_written))
}

/// A filled rectangle (rounded when asked) with no outline, at `(x, y,
/// width, height)` in inches.
fn filled_block(
    shape_id: u32,
    name: &str,
    (x, y, width, height): (f64, f64, f64, f64),
    fill: &str,
    rounded: bool,
) -> Result<AutoShape, PptxToolError> {
    let mut shape = AutoShape::with_geometry(
        ShapeId(shape_id),
        format!("{name} {shape_id}"),
        inches_to_emu(x, "rect.x", false)?,
        inches_to_emu(y, "rect.y", false)?,
        inches_to_emu(width, "rect.width", true)?,
        inches_to_emu(height, "rect.height", true)?,
        if rounded {
            PresetGeometry::RoundRect
        } else {
            PresetGeometry::Rect
        },
    );
    let color = parse_rgb_color(fill)?;
    shape.set_fill(FillFormat::solid(ColorFormat::rgb(
        color.r, color.g, color.b,
    )));
    shape.set_line(LineFormat {
        fill: Some(FillFormat::no_fill()),
        ..LineFormat::new()
    });
    Ok(shape)
}

fn build_title_shape(
    shape_id: u32,
    title: &str,
    look: &Look<'_>,
) -> Result<AutoShape, PptxToolError> {
    let mut shape = AutoShape::textbox(
        ShapeId(shape_id),
        format!("Title {shape_id}"),
        inches_to_emu(DEFAULT_TITLE_X, "slide.title.x", false)?,
        inches_to_emu(DEFAULT_TITLE_Y, "slide.title.y", false)?,
        inches_to_emu(
            DEFAULT_TITLE_WIDTH.max(look.width - 2.0 * DEFAULT_TITLE_X),
            "slide.title.width",
            true,
        )?,
        inches_to_emu(DEFAULT_TITLE_HEIGHT, "slide.title.height", true)?,
    );
    shape.placeholder = Some(PlaceholderFormat {
        ph_type: Some(PpPlaceholderType::Title),
        idx: PlaceholderIndex(0),
        orient: None,
        sz: None,
    });
    shape.set_fill(FillFormat::no_fill());
    shape.set_line(LineFormat {
        fill: Some(FillFormat::no_fill()),
        ..LineFormat::new()
    });
    shape.text_frame = Some(build_text_frame(
        title,
        &TextStyleSpec {
            font_size: Some(DEFAULT_TITLE_FONT_SIZE),
            bold: Some(true),
            italic: None,
            color: look
                .theme
                .title_color
                .clone()
                .or_else(|| look.theme.text_color.clone()),
            font: look.theme.font.clone(),
            align: None,
        },
    )?);
    Ok(shape)
}

fn build_shape_xml(
    shape_id: u32,
    shape: &PptxShapeSpec,
    look: &Look<'_>,
) -> Result<String, PptxToolError> {
    match shape {
        PptxShapeSpec::TextBox {
            x,
            y,
            width,
            height,
            text,
            style,
        } => {
            let mut shape = AutoShape::textbox(
                ShapeId(shape_id),
                format!("TextBox {shape_id}"),
                inches_to_emu(*x, "text_box.x", false)?,
                inches_to_emu(*y, "text_box.y", false)?,
                inches_to_emu(*width, "text_box.width", true)?,
                inches_to_emu(*height, "text_box.height", true)?,
            );
            shape.set_fill(FillFormat::no_fill());
            shape.set_line(LineFormat {
                fill: Some(FillFormat::no_fill()),
                ..LineFormat::new()
            });
            shape.text_frame = Some(build_text_frame(text, &look.style(style.as_ref()))?);
            Ok(shape.to_xml_string())
        }
        PptxShapeSpec::BulletList {
            x,
            y,
            width,
            height,
            items,
            style,
        } => {
            if items.is_empty() {
                return Err(anyhow!("bullet_list.items must contain at least one entry").into());
            }

            let mut shape = AutoShape::textbox(
                ShapeId(shape_id),
                format!("BulletList {shape_id}"),
                inches_to_emu(*x, "bullet_list.x", false)?,
                inches_to_emu(*y, "bullet_list.y", false)?,
                inches_to_emu(*width, "bullet_list.width", true)?,
                inches_to_emu(*height, "bullet_list.height", true)?,
            );
            shape.set_fill(FillFormat::no_fill());
            shape.set_line(LineFormat {
                fill: Some(FillFormat::no_fill()),
                ..LineFormat::new()
            });
            shape.text_frame = Some(build_bullet_list_frame(items, &look.style(style.as_ref()))?);
            Ok(shape.to_xml_string())
        }
        PptxShapeSpec::Table {
            x,
            y,
            width,
            height,
            rows,
        } => build_table_shape_xml(shape_id, *x, *y, *width, *height, rows),
        PptxShapeSpec::Rect {
            x,
            y,
            width,
            height,
            fill,
            rounded,
            text,
            style,
        } => {
            let mut shape = filled_block(
                shape_id,
                "Rect",
                (*x, *y, *width, *height),
                fill,
                *rounded == Some(true),
            )?;
            if let Some(text) = text.as_deref().filter(|text| !text.is_empty()) {
                let mut style = look.style(style.as_ref());
                if style.align.is_none() {
                    style.align = Some("center".to_string());
                }
                let mut frame = build_text_frame(text, &style)?;
                frame.vertical_anchor = Some(MsoVerticalAnchor::Middle);
                shape.text_frame = Some(frame);
            }
            Ok(shape.to_xml_string())
        }
    }
}

fn build_text_frame(text: &str, style: &TextStyleSpec) -> Result<TextFrame, PptxToolError> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut frame = TextFrame::new();
    frame.paragraphs_mut()[0].clear();

    if lines.is_empty() {
        return Ok(frame);
    }

    let align = alignment(style)?;
    for (index, line) in lines.iter().enumerate() {
        if index == 0 {
            let paragraph = &mut frame.paragraphs_mut()[0];
            if let Some(align) = align {
                paragraph.set_alignment(align);
            }
            if !line.is_empty() {
                let run = paragraph.add_run();
                apply_text_style(run.font_mut(), style)?;
                run.set_text(line);
            }
        } else {
            let paragraph = frame.add_paragraph();
            if let Some(align) = align {
                paragraph.set_alignment(align);
            }
            if !line.is_empty() {
                let run = paragraph.add_run();
                apply_text_style(run.font_mut(), style)?;
                run.set_text(line);
            }
        }
    }

    Ok(frame)
}

fn build_bullet_list_frame(
    items: &[String],
    style: &TextStyleSpec,
) -> Result<TextFrame, PptxToolError> {
    let mut frame = TextFrame::new();
    frame.paragraphs_mut()[0].clear();

    for (index, item) in items.iter().enumerate() {
        if index == 0 {
            populate_bullet_paragraph(&mut frame.paragraphs_mut()[0], item, style)?;
        } else {
            let paragraph = frame.add_paragraph();
            populate_bullet_paragraph(paragraph, item, style)?;
        }
    }

    Ok(frame)
}

fn populate_bullet_paragraph(
    paragraph: &mut Paragraph,
    text: &str,
    style: &TextStyleSpec,
) -> Result<(), PptxToolError> {
    paragraph.set_bullet(BulletFormat::Character('•'));
    let run = paragraph.add_run();
    apply_text_style(run.font_mut(), style)?;
    run.set_text(text);
    Ok(())
}

fn build_table_shape_xml(
    shape_id: u32,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    rows: &[Vec<String>],
) -> Result<String, PptxToolError> {
    if rows.is_empty() {
        return Err(anyhow!("table.rows must contain at least one row").into());
    }
    let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
    if col_count == 0 {
        return Err(anyhow!("table.rows must contain at least one column").into());
    }

    let width_emu = inches_to_emu(width, "table.width", true)?;
    let height_emu = inches_to_emu(height, "table.height", true)?;
    let row_height = Emu(height_emu.0 / rows.len() as i64);
    let mut table = Table::new(rows.len(), col_count, width_emu, row_height);

    for (row_index, row) in rows.iter().enumerate() {
        for col_index in 0..col_count {
            let value = row.get(col_index).map(String::as_str).unwrap_or("");
            table.cell_mut(row_index, col_index).set_text(value);
        }
    }

    Ok(format!(
        r#"<p:graphicFrame xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main"><p:nvGraphicFramePr><p:cNvPr id="{shape_id}" name="Table {shape_id}"/><p:cNvGraphicFramePr><a:graphicFrameLocks noGrp="1"/></p:cNvGraphicFramePr><p:nvPr/></p:nvGraphicFramePr><p:xfrm><a:off x="{}" y="{}"/><a:ext cx="{}" cy="{}"/></p:xfrm>{}</p:graphicFrame>"#,
        inches_to_emu(x, "table.x", false)?.0,
        inches_to_emu(y, "table.y", false)?.0,
        width_emu.0,
        height_emu.0,
        table.to_graphic_data_xml(),
    ))
}

fn apply_text_style(
    font: &mut pptx_writer::text::Font,
    style: &TextStyleSpec,
) -> Result<(), PptxToolError> {
    if let Some(size) = style.font_size {
        font.set_size(size).map_err(anyhow::Error::from)?;
    }
    font.bold = style.bold;
    font.italic = style.italic;
    if let Some(color) = style.color.as_deref() {
        font.color = Some(parse_rgb_color(color)?);
    }
    if let Some(name) = style
        .font
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        font.name = Some(name.to_string());
    }
    Ok(())
}

/// A style's `align` as a paragraph alignment; `None` keeps the default.
fn alignment(style: &TextStyleSpec) -> Result<Option<PpParagraphAlignment>, PptxToolError> {
    match style.align.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some("left") => Ok(Some(PpParagraphAlignment::Left)),
        Some("center" | "centre") => Ok(Some(PpParagraphAlignment::Center)),
        Some("right") => Ok(Some(PpParagraphAlignment::Right)),
        Some(other) => {
            Err(anyhow!("style.align must be left, center or right, not {other:?}").into())
        }
    }
}

fn parse_rgb_color(color: &str) -> Result<RgbColor, PptxToolError> {
    let normalized = color.trim().trim_start_matches('#');
    RgbColor::from_hex(normalized)
        .map_err(anyhow::Error::from)
        .map_err(Into::into)
}

fn inches_to_emu(value: f64, field: &str, strictly_positive: bool) -> Result<Emu, PptxToolError> {
    if !value.is_finite() {
        return Err(anyhow!("{field} must be a finite number").into());
    }
    if value < 0.0 {
        return Err(anyhow!("{field} must be 0 or greater").into());
    }
    if strictly_positive && value <= 0.0 {
        return Err(anyhow!("{field} must be greater than 0").into());
    }
    Ok(Inches(value).into())
}

fn insert_shape_xml(slide_xml: &[u8], shape_xml: &str) -> Result<Vec<u8>, PptxToolError> {
    let slide_str = std::str::from_utf8(slide_xml).context("Slide XML is not valid UTF-8")?;
    let insert_at = slide_str
        .find("</p:spTree>")
        .ok_or_else(|| anyhow!("Slide XML does not contain </p:spTree>"))?;

    let mut updated = Vec::with_capacity(slide_xml.len() + shape_xml.len());
    updated.extend_from_slice(&slide_xml[..insert_at]);
    updated.extend_from_slice(shape_xml.as_bytes());
    updated.extend_from_slice(&slide_xml[insert_at..]);
    Ok(updated)
}
