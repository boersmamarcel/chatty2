use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};
use typst_pdf::PdfOptions;

/// Inter (SIL Open Font License 1.1, `assets/fonts/inter/LICENSE.txt`), the
/// house font of Hive's documents: a report that sets `font: "Inter"` gets it
/// here as on a desktop with Inter installed, not a fallback serif. Regular,
/// semibold and bold, each with its italic.
const INTER: [&[u8]; 6] = [
    include_bytes!("../assets/fonts/inter/Inter-Regular.ttf"),
    include_bytes!("../assets/fonts/inter/Inter-Italic.ttf"),
    include_bytes!("../assets/fonts/inter/Inter-SemiBold.ttf"),
    include_bytes!("../assets/fonts/inter/Inter-SemiBoldItalic.ttf"),
    include_bytes!("../assets/fonts/inter/Inter-Bold.ttf"),
    include_bytes!("../assets/fonts/inter/Inter-BoldItalic.ttf"),
];

/// Full World implementation for compiling complete Typst documents.
///
/// Unlike `MathWorld` (used for inline math rendering), this supports:
/// - Arbitrary typst source content (headings, tables, figures, math, etc.)
/// - Loading additional files from a base directory (`#include`, `#import`, images)
/// - Real system date for `today()`
struct FullWorld {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    fonts: Vec<Font>,
    main_id: FileId,
    source: Source,
    base_dir: Option<PathBuf>,
}

impl FullWorld {
    fn new(content: &str, base_dir: Option<&Path>) -> Self {
        let library = LazyHash::new(Library::builder().build());

        let fonts = typst_assets::fonts()
            .chain(INTER)
            .filter_map(|data| Font::new(Bytes::new(data), 0))
            .collect::<Vec<_>>();

        let book = LazyHash::new(FontBook::from_fonts(fonts.iter()));

        let vpath = VirtualPath::new("main.typ").expect("valid virtual path");
        let main_id = FileId::new(RootedPath::new(VirtualRoot::Project, vpath));
        let source = Source::new(main_id, content.to_string());

        Self {
            library,
            book,
            fonts,
            main_id,
            source,
            base_dir: base_dir.map(|p| p.to_path_buf()),
        }
    }

    /// Resolve a Typst file id to a real path inside the base directory.
    ///
    /// The joined path is canonicalized, so a symlink in the workspace that
    /// points outside it (e.g. to `~/.ssh`) is refused rather than read
    /// (AGE-1289). Returns `None` for a missing file or one outside the base.
    fn resolve_path(&self, id: FileId) -> Option<PathBuf> {
        let base = self.base_dir.as_deref()?.canonicalize().ok()?;
        let rel = id.vpath().get_without_slash();
        let real = base.join(rel).canonicalize().ok()?;
        real.starts_with(&base).then_some(real)
    }
}

impl World for FullWorld {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }

    fn main(&self) -> FileId {
        self.main_id
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main_id {
            return Ok(self.source.clone());
        }

        let path = self
            .resolve_path(id)
            .ok_or_else(|| FileError::NotFound(id.vpath().get_without_slash().into()))?;

        let text = std::fs::read_to_string(&path)
            .map_err(|_| FileError::NotFound(id.vpath().get_without_slash().into()))?;

        Ok(Source::new(id, text))
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        let path = self
            .resolve_path(id)
            .ok_or_else(|| FileError::NotFound(id.vpath().get_without_slash().into()))?;

        let bytes = std::fs::read(&path)
            .map_err(|_| FileError::NotFound(id.vpath().get_without_slash().into()))?;

        Ok(Bytes::new(bytes))
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.get(index).cloned()
    }

    fn today(&self, offset: Option<Duration>) -> Option<Datetime> {
        use chrono::{Datelike, Local, Utc};

        let now = if let Some(offset) = offset {
            let offset_secs = (offset.hours() * 3600.0) as i32;
            let fixed = chrono::FixedOffset::east_opt(offset_secs)?;
            Utc::now().with_timezone(&fixed).naive_local()
        } else {
            Local::now().naive_local()
        };

        Datetime::from_ymd(now.year(), now.month() as u8, now.day() as u8)
    }
}

/// Service for compiling full Typst documents to PDF.
pub struct TypstCompilerService;

impl TypstCompilerService {
    /// Compile typst source content to PDF bytes.
    ///
    /// `base_dir` is used to resolve `#include` and image references. If `None`,
    /// only inline content is supported (no file references).
    ///
    /// Returns the PDF bytes and the number of pages produced.
    pub fn compile_to_pdf(content: &str, base_dir: Option<&Path>) -> Result<(Vec<u8>, u32)> {
        let world = FullWorld::new(content, base_dir);

        // Compile the typst source
        let warned_result = typst::compile::<typst_layout::PagedDocument>(&world);

        let document = warned_result.output.map_err(|errors| {
            let messages: Vec<String> = errors.iter().map(|e| e.message.to_string()).collect();
            anyhow::anyhow!("Typst compilation failed:\n{}", messages.join("\n"))
        })?;

        let page_count = document.pages().len() as u32;

        // Export to PDF
        let pdf_bytes = typst_pdf::pdf(&document, &PdfOptions::default())
            .map_err(|errors| {
                let messages: Vec<String> = errors.iter().map(|e| e.message.to_string()).collect();
                anyhow::anyhow!("PDF export failed:\n{}", messages.join("\n"))
            })
            .context("Failed to export Typst document to PDF")?;

        Ok((pdf_bytes, page_count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compile_simple_document() {
        let content = "= Hello World\n\nThis is a simple typst document.";
        let (pdf, pages) = TypstCompilerService::compile_to_pdf(content, None).unwrap();
        assert!(!pdf.is_empty());
        assert_eq!(pages, 1);
        // PDF files start with %PDF-
        assert!(pdf.starts_with(b"%PDF-"));
    }

    /// The house font is there: a document set in Inter embeds Inter, in each
    /// weight the reports use, rather than falling back to a built-in serif.
    #[test]
    fn test_inter_is_available_in_its_weights() {
        let world = FullWorld::new("", None);
        for (weight, italic) in [
            (400, false),
            (400, true),
            (600, false),
            (700, false),
            (700, true),
        ] {
            let found = world.book.select_family("inter").any(|i| {
                let info = world.book.info(i).expect("info");
                info.variant.weight.to_number() == weight
                    && (info.variant.style == typst::text::FontStyle::Italic) == italic
            });
            assert!(found, "Inter {weight} italic={italic}");
        }
        let content = "#set text(font: \"Inter\")\n= Report\n\n#text(weight: \"semibold\")[Key points] and _a note_.";
        let (pdf, _) = TypstCompilerService::compile_to_pdf(content, None).unwrap();
        let named = |n: &[u8]| pdf.windows(n.len()).any(|w| w == n);
        assert!(named(b"Inter"), "the PDF embeds Inter");
    }

    #[test]
    fn test_compile_document_with_math() {
        let content = "= Math Document\n\n$ E = m c^2 $\n\n$ sum_(i=0)^n i = (n(n+1))/2 $";
        let (pdf, pages) = TypstCompilerService::compile_to_pdf(content, None).unwrap();
        assert!(!pdf.is_empty());
        assert_eq!(pages, 1);
    }

    #[test]
    fn test_compile_invalid_typst_returns_error() {
        // Invalid typst syntax should produce an error
        let content = "#invalid-function-that-does-not-exist()";
        let result = TypstCompilerService::compile_to_pdf(content, None);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Typst compilation failed") || err.contains("unknown variable"));
    }

    /// AGE-1289: `read()` works inside the base directory but refuses a
    /// symlink that points outside it.
    #[cfg(unix)]
    #[test]
    fn test_read_refuses_symlink_out_of_base() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "TOPSECRET").unwrap();
        let base = tempfile::tempdir().unwrap();
        std::fs::write(base.path().join("inside.txt"), "hello").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), base.path().join("k"))
            .unwrap();

        let ok =
            TypstCompilerService::compile_to_pdf("#raw(read(\"inside.txt\"))", Some(base.path()));
        assert!(ok.is_ok(), "in-base read failed: {:?}", ok.err());

        let escaped = TypstCompilerService::compile_to_pdf("#raw(read(\"k\"))", Some(base.path()));
        assert!(escaped.is_err(), "symlink out of the base was read");
    }

    #[test]
    fn test_compile_multipage_document() {
        let content = "#set page(height: 50pt)\n\n= Page 1\n\nSome content here.\n\n= Page 2\n\nMore content.";
        let (pdf, pages) = TypstCompilerService::compile_to_pdf(content, None).unwrap();
        assert!(!pdf.is_empty());
        assert!(pages >= 1);
    }
}
