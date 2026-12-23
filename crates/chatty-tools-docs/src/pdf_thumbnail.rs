use pdfium_render::prelude::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;

use super::pdfium_utils::{PdfiumHandle, create_pdfium};

const THUMBNAIL_SIZE: u32 = 64;
/// Width used by the artifact-panel page preview (fits a ~380px dock at 2x).
pub const PREVIEW_WIDTH: u32 = 720;

/// Session-scoped temp directory for PDF thumbnails
static THUMBNAIL_DIR: std::sync::LazyLock<Arc<Mutex<Option<PathBuf>>>> =
    std::sync::LazyLock::new(|| Arc::new(Mutex::new(None)));

#[derive(Debug)]
pub enum PdfThumbnailError {
    Pdfium(String),
    Io(std::io::Error),
    Image(String),
}

impl std::fmt::Display for PdfThumbnailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PdfThumbnailError::Pdfium(e) => write!(f, "Pdfium error: {}", e),
            PdfThumbnailError::Io(e) => write!(f, "IO error: {}", e),
            PdfThumbnailError::Image(e) => write!(f, "Image error: {}", e),
        }
    }
}

impl From<PdfiumError> for PdfThumbnailError {
    fn from(err: PdfiumError) -> Self {
        PdfThumbnailError::Pdfium(format!("{:?}", err))
    }
}

impl From<std::io::Error> for PdfThumbnailError {
    fn from(err: std::io::Error) -> Self {
        PdfThumbnailError::Io(err)
    }
}

impl From<image::ImageError> for PdfThumbnailError {
    fn from(err: image::ImageError) -> Self {
        PdfThumbnailError::Image(format!("{:?}", err))
    }
}

/// Get or create the session temp directory for PDF thumbnails
pub fn get_thumbnail_dir() -> Result<PathBuf, PdfThumbnailError> {
    let mut dir = THUMBNAIL_DIR.lock();

    if let Some(ref path) = *dir {
        return Ok(path.clone());
    }

    // Create a unique session directory
    let session_id = std::process::id();
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let mut temp_dir = std::env::temp_dir();
    temp_dir.push(format!("chatty_thumbnails_{}_{}", session_id, timestamp));

    std::fs::create_dir_all(&temp_dir)?;
    *dir = Some(temp_dir.clone());

    Ok(temp_dir)
}

/// Clean up the session temp directory and all thumbnails
pub fn cleanup_thumbnails() {
    let mut dir = THUMBNAIL_DIR.lock();

    if let Some(ref path) = *dir {
        if path.exists() {
            match std::fs::remove_dir_all(path) {
                Err(e) => tracing::warn!("Failed to cleanup thumbnail directory: {}", e),
                Ok(()) => tracing::debug!("Cleaned up thumbnail directory: {:?}", path),
            }
        }
        // Clear the cached path so next call to get_thumbnail_dir creates a new one
        *dir = None;
    }
}

/// Serializes tests that use the process-global thumbnail directory:
/// `cleanup_thumbnails()` deletes it under any other test using it
/// (AGE-176, AGE-509).
#[cfg(test)]
pub(crate) fn thumbnail_dir_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Render PDF first page to a temporary thumbnail PNG file
pub fn render_pdf_thumbnail(pdf_path: &Path) -> Result<PathBuf, PdfThumbnailError> {
    let pdfium = create_pdfium()
        .map_err(|e| PdfThumbnailError::Pdfium(format!("Failed to bind pdfium: {}", e)))?;

    let document = pdfium.load_pdf_from_file(pdf_path, None)?;
    let page = document.pages().get(0)?;

    let render_config = PdfRenderConfig::new()
        .set_target_width(THUMBNAIL_SIZE as i32)
        .set_maximum_height(THUMBNAIL_SIZE as i32);

    let bitmap = page.render_with_config(&render_config)?;
    let image = bitmap.as_image()?;

    // Use session temp directory
    let thumbnail_dir = get_thumbnail_dir()?;

    // Use a unique filename per PDF path to support concurrent thumbnails
    let hash = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(pdf_path.to_string_lossy().as_bytes());
        hex::encode(hasher.finalize())
    };

    let temp_path = thumbnail_dir.join(format!("thumb_{}.png", hash));
    image.save_with_format(&temp_path, image::ImageFormat::Png)?;

    Ok(temp_path)
}

fn bind_pdfium() -> Result<PdfiumHandle, PdfThumbnailError> {
    create_pdfium().map_err(|e| PdfThumbnailError::Pdfium(format!("Failed to bind pdfium: {}", e)))
}

pub fn path_hash(pdf_path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(pdf_path.to_string_lossy().as_bytes());
    hex::encode(hasher.finalize())
}

/// Number of pages in `pdf_path`.
pub fn pdf_page_count(pdf_path: &Path) -> Result<u32, PdfThumbnailError> {
    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_file(pdf_path, None)?;
    Ok(document.pages().len() as u32)
}

/// File name of the cached preview PNG for `pdf_path`, `page_idx` and `width`.
///
/// Includes the PDF's modification time (milliseconds since the epoch) and
/// length, so a file rewritten at the same path gets a new name instead of
/// the stale PNG. Both are 0 when the metadata cannot be read.
fn preview_cache_name(pdf_path: &Path, page_idx: u32, width: i32) -> String {
    let (mtime_ms, len) = match std::fs::metadata(pdf_path) {
        Ok(meta) => {
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            (mtime_ms, meta.len())
        }
        Err(_) => (0, 0),
    };
    let hash = path_hash(pdf_path);
    format!(
        "preview_{}_{}_{}_{}_{}.png",
        &hash[..12.min(hash.len())],
        page_idx,
        width,
        mtime_ms,
        len
    )
}

/// Render one page to a PNG in the session temp directory.
///
/// Files are named by path hash, page, width, and the PDF's modification time
/// (ms) and length, so a later call for the same unchanged page is a cache hit
/// (checked before pdfium is bound) while a PDF rewritten at the same path is
/// rendered again. A miss writes to `<name>.tmp` and renames it into place.
pub fn render_pdf_page(
    pdf_path: &Path,
    page_idx: u32,
    target_width: u32,
) -> Result<PathBuf, PdfThumbnailError> {
    let width = target_width.max(64) as i32;
    let preview_dir = get_thumbnail_dir()?;
    let final_path = preview_dir.join(preview_cache_name(pdf_path, page_idx, width));
    if final_path.exists() {
        return Ok(final_path);
    }

    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_file(pdf_path, None)?;
    let total = document.pages().len() as u32;
    if page_idx >= total {
        return Err(PdfThumbnailError::Pdfium(format!(
            "Page {page_idx} is out of range ({total} page(s))"
        )));
    }
    let page = document.pages().get(page_idx as i32)?;
    let page_w = page.width().value;
    let aspect = if page_w > 0.0 {
        page.height().value / page_w
    } else {
        1.0
    };
    let height = ((width as f32) * aspect).max(1.0) as i32;
    let render_config = PdfRenderConfig::new()
        .set_target_width(width)
        .set_maximum_height(height);
    let bitmap = page.render_with_config(&render_config)?;
    let image = bitmap.as_image()?;
    let mut tmp_name = final_path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp_path = PathBuf::from(tmp_name);
    if let Err(e) = image.save_with_format(&tmp_path, image::ImageFormat::Png) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    Ok(final_path)
}

/// Extract plain text from the first `max_pages` pages.
///
/// Returns `(total_pages, text)`. Pages are labelled when more than one is read.
#[cfg(test)]
pub fn extract_pdf_plain_text(
    pdf_path: &Path,
    max_pages: u32,
) -> Result<(u32, String), PdfThumbnailError> {
    let pdfium = bind_pdfium()?;
    let document = pdfium.load_pdf_from_file(pdf_path, None)?;
    let total = document.pages().len() as u32;
    let limit = total.min(max_pages.max(1));
    let mut parts = Vec::with_capacity(limit as usize);
    for page_idx in 0..limit {
        let page = document.pages().get(page_idx as i32)?;
        let text = page.text().map(|t| t.all()).unwrap_or_default();
        if limit > 1 {
            parts.push(format!("--- page {} ---\n{text}", page_idx + 1));
        } else {
            parts.push(text);
        }
    }
    Ok((total, parts.join("\n\n")))
}

#[cfg(test)]
mod tests {
    use super::{
        PREVIEW_WIDTH, PdfThumbnailError, cleanup_thumbnails, extract_pdf_plain_text,
        get_thumbnail_dir, pdf_page_count, render_pdf_page, render_pdf_thumbnail,
    };
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::MutexGuard;

    /// Every test here goes through the process-global `THUMBNAIL_DIR` session
    /// directory (`super::THUMBNAIL_DIR`), and most end with `cleanup_thumbnails()`,
    /// which deletes and resets it: run in parallel, one test's cleanup removes the
    /// PNG another has just rendered (AGE-176). Serialize the module. pdfium itself
    /// needs no extra care here; `PdfiumHandle` already serializes it.
    /// `pptx_render`'s tests take the same lock (AGE-509).
    fn serialized() -> MutexGuard<'static, ()> {
        super::thumbnail_dir_test_lock()
    }

    /// Helper to create a minimal valid PDF file for testing
    fn create_test_pdf(path: &PathBuf) -> std::io::Result<()> {
        // Minimal PDF structure with one empty page
        let pdf_content = b"%PDF-1.4
1 0 obj
<<
/Type /Catalog
/Pages 2 0 R
>>
endobj
2 0 obj
<<
/Type /Pages
/Kids [3 0 R]
/Count 1
>>
endobj
3 0 obj
<<
/Type /Page
/Parent 2 0 R
/MediaBox [0 0 612 792]
/Contents 4 0 R
/Resources <<
/ProcSet [/PDF /Text]
>>
>>
endobj
4 0 obj
<<
/Length 44
>>
stream
BT
/F1 12 Tf
100 700 Td
(Test) Tj
ET
endstream
endobj
xref
0 5
0000000000 65535 f
0000000009 00000 n
0000000058 00000 n
0000000115 00000 n
0000000261 00000 n
trailer
<<
/Size 5
/Root 1 0 R
>>
startxref
354
%%EOF";

        let mut file = fs::File::create(path)?;
        file.write_all(pdf_content)?;
        Ok(())
    }

    /// Helper to create an invalid PDF file
    fn create_invalid_pdf(path: &PathBuf) -> std::io::Result<()> {
        let mut file = fs::File::create(path)?;
        file.write_all(b"This is not a valid PDF file")?;
        Ok(())
    }

    #[test]
    fn test_render_valid_pdf() {
        let _serial = serialized();
        let temp_dir = std::env::temp_dir();
        let pdf_path = temp_dir.join("test_valid.pdf");

        // Create a valid PDF
        create_test_pdf(&pdf_path).expect("Failed to create test PDF");

        // Render thumbnail
        let result = render_pdf_thumbnail(&pdf_path);

        // Clean up test PDF
        let _ = fs::remove_file(&pdf_path);

        // Assertions
        assert!(result.is_ok(), "Expected valid PDF to render successfully");

        let thumbnail_path = result.unwrap();
        assert!(
            thumbnail_path.exists(),
            "Thumbnail file should exist at {:?}",
            thumbnail_path
        );
        assert_eq!(
            thumbnail_path.extension().and_then(|s| s.to_str()),
            Some("png"),
            "Thumbnail should be a PNG file"
        );

        // Verify it's in the session temp directory
        let session_dir = get_thumbnail_dir().expect("Should get thumbnail dir");
        assert!(
            thumbnail_path.starts_with(&session_dir),
            "Thumbnail should be in session directory"
        );

        cleanup_thumbnails();
    }

    #[test]
    fn test_render_invalid_pdf() {
        let _serial = serialized();
        let temp_dir = std::env::temp_dir();
        let pdf_path = temp_dir.join("test_invalid.pdf");

        // Create an invalid PDF
        create_invalid_pdf(&pdf_path).expect("Failed to create invalid PDF");

        // Attempt to render thumbnail
        let result = render_pdf_thumbnail(&pdf_path);

        // Clean up test file
        let _ = fs::remove_file(&pdf_path);

        // Assertions
        assert!(result.is_err(), "Expected invalid PDF to return an error");

        match result.unwrap_err() {
            PdfThumbnailError::Pdfium(_) => {
                // Expected error type
            }
            other => panic!("Expected PdfiumError, got {:?}", other),
        }

        cleanup_thumbnails();
    }

    #[test]
    fn test_render_missing_file() {
        let _serial = serialized();
        let temp_dir = std::env::temp_dir();
        let pdf_path = temp_dir.join("nonexistent_file.pdf");

        // Ensure file doesn't exist
        let _ = fs::remove_file(&pdf_path);

        // Attempt to render thumbnail
        let result = render_pdf_thumbnail(&pdf_path);

        // Assertions
        assert!(result.is_err(), "Expected missing file to return an error");

        // Should be either IO error or Pdfium error depending on implementation
        assert!(
            matches!(
                result.unwrap_err(),
                PdfThumbnailError::Io(_) | PdfThumbnailError::Pdfium(_)
            ),
            "Expected IO or Pdfium error for missing file"
        );

        cleanup_thumbnails();
    }

    #[test]
    fn test_thumbnail_dir_creation() {
        let _serial = serialized();
        // Clear any existing thumbnail dir
        // Cleanup omitted to avoid interfering with parallel tests

        // Get thumbnail directory (should create it)
        let dir_result = get_thumbnail_dir();
        assert!(dir_result.is_ok(), "Should successfully create temp dir");

        let dir = dir_result.unwrap();
        assert!(dir.exists(), "Thumbnail directory should exist");
        assert!(
            dir.starts_with(std::env::temp_dir()),
            "Should be in system temp directory"
        );

        // Verify directory name contains session ID
        let dir_name = dir.file_name().unwrap().to_string_lossy();
        assert!(
            dir_name.starts_with("chatty_thumbnails_"),
            "Directory should have correct prefix"
        );

        cleanup_thumbnails();
    }

    #[test]
    fn test_cleanup_thumbnails() {
        let _serial = serialized();
        // Create a thumbnail to verify cleanup
        let temp_dir = std::env::temp_dir();
        let pdf_path = temp_dir.join("test_cleanup.pdf");
        create_test_pdf(&pdf_path).expect("Failed to create test PDF");

        let thumbnail_result = render_pdf_thumbnail(&pdf_path);
        assert!(thumbnail_result.is_ok());

        let thumbnail_path = thumbnail_result.unwrap();
        let session_dir = thumbnail_path.parent().unwrap().to_path_buf();

        assert!(
            thumbnail_path.exists(),
            "Thumbnail should exist before cleanup"
        );
        assert!(
            session_dir.exists(),
            "Session dir should exist before cleanup"
        );

        // Cleanup
        cleanup_thumbnails();

        // Verify cleanup
        assert!(
            !session_dir.exists(),
            "Session directory should be removed after cleanup"
        );
        assert!(
            !thumbnail_path.exists(),
            "Thumbnail should be removed after cleanup"
        );

        // Clean up test PDF
        let _ = fs::remove_file(&pdf_path);
    }

    #[test]
    fn test_multiple_thumbnails_unique_names() {
        let _serial = serialized();
        let temp_dir = std::env::temp_dir();
        let pdf_path1 = temp_dir.join("test_unique1.pdf");
        let pdf_path2 = temp_dir.join("test_unique2.pdf");

        create_test_pdf(&pdf_path1).expect("Failed to create PDF 1");
        create_test_pdf(&pdf_path2).expect("Failed to create PDF 2");

        let thumb1 = render_pdf_thumbnail(&pdf_path1).expect("Failed to render PDF 1");
        let thumb2 = render_pdf_thumbnail(&pdf_path2).expect("Failed to render PDF 2");

        // Store existence checks immediately before any potential cleanup from other tests
        let thumb1_exists = thumb1.exists();
        let thumb2_exists = thumb2.exists();

        // Verify both thumbnails exist and have different names
        assert!(thumb1_exists, "Thumbnail 1 should exist");
        assert!(thumb2_exists, "Thumbnail 2 should exist");
        assert_ne!(
            thumb1, thumb2,
            "Thumbnails for different PDFs should have different names"
        );

        // Clean up test PDFs
        let _ = fs::remove_file(&pdf_path1);
        let _ = fs::remove_file(&pdf_path2);
        cleanup_thumbnails();
    }

    #[test]
    fn test_thumbnail_idempotency() {
        let _serial = serialized();
        let temp_dir = std::env::temp_dir();
        let pdf_path = temp_dir.join("test_idempotent.pdf");

        create_test_pdf(&pdf_path).expect("Failed to create test PDF");

        // Render thumbnail twice with the same PDF
        let thumb1 = render_pdf_thumbnail(&pdf_path).expect("Failed first render");
        let thumb2 = render_pdf_thumbnail(&pdf_path).expect("Failed second render");

        // Should produce the same path (hash-based naming)
        assert_eq!(
            thumb1, thumb2,
            "Same PDF should produce same thumbnail path"
        );

        cleanup_thumbnails();
    }

    #[test]
    fn test_page_count_and_preview_render() {
        let _serial = serialized();
        let temp_dir = std::env::temp_dir();
        let pdf_path = temp_dir.join("test_preview_page.pdf");
        create_test_pdf(&pdf_path).expect("Failed to create test PDF");

        let count = pdf_page_count(&pdf_path).expect("page count");
        assert_eq!(count, 1);

        let preview = render_pdf_page(&pdf_path, 0, PREVIEW_WIDTH).expect("preview render");
        assert!(preview.exists(), "preview PNG should exist at {preview:?}");
        assert_eq!(preview.extension().and_then(|s| s.to_str()), Some("png"));

        let again = render_pdf_page(&pdf_path, 0, PREVIEW_WIDTH).expect("cached preview");
        assert_eq!(preview, again, "same page should reuse the cached PNG");

        let missing = render_pdf_page(&pdf_path, 3, PREVIEW_WIDTH);
        assert!(missing.is_err(), "out-of-range page should fail");

        let (_total, text) = extract_pdf_plain_text(&pdf_path, 4).expect("extract text");
        // The fixture is a one-page PDF; extracted text may be empty if the
        // font is missing, but the call itself must succeed.
        let _ = text;

        let _ = fs::remove_file(&pdf_path);
        cleanup_thumbnails();
    }

    /// Writes a one-page PDF with the given MediaBox size and a correct xref.
    fn write_sized_pdf(path: &PathBuf, width: u32, height: u32) -> std::io::Result<()> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] >>"),
        ];
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{body}\nendobj\n", i + 1));
        }
        let xref_at = out.len();
        out.push_str(&format!("xref\n0 {}\n", objects.len() + 1));
        out.push_str("0000000000 65535 f \n");
        for off in offsets {
            out.push_str(&format!("{off:010} 00000 n \n"));
        }
        out.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
            objects.len() + 1
        ));
        fs::write(path, out)
    }

    #[test]
    fn test_preview_rerenders_pdf_rewritten_at_same_path() {
        let _serial = serialized();
        let pdf_path = std::env::temp_dir().join("test_preview_rewrite.pdf");

        write_sized_pdf(&pdf_path, 612, 792).expect("write portrait PDF");
        let name_before = super::preview_cache_name(&pdf_path, 0, 720);
        let first = render_pdf_page(&pdf_path, 0, 720).expect("first render");
        let again = render_pdf_page(&pdf_path, 0, 720).expect("cached render");
        assert_eq!(first, again, "unchanged PDF should reuse the cached PNG");

        let old_mtime = fs::metadata(&pdf_path)
            .and_then(|m| m.modified())
            .expect("first mtime");
        write_sized_pdf(&pdf_path, 792, 612).expect("write landscape PDF");
        // Both fixtures have the same length; only the mtime tells them apart.
        // Pin it past the old one so a coarse-mtime filesystem cannot collide.
        fs::File::options()
            .write(true)
            .open(&pdf_path)
            .and_then(|f| f.set_modified(old_mtime + std::time::Duration::from_secs(2)))
            .expect("set mtime");
        assert_ne!(
            name_before,
            super::preview_cache_name(&pdf_path, 0, 720),
            "rewritten PDF should get a new cache name"
        );
        let second = render_pdf_page(&pdf_path, 0, 720).expect("second render");
        assert_ne!(first, second, "rewritten PDF must not reuse the old PNG");

        let (w, h) = image::image_dimensions(&second).expect("read second PNG");
        assert!(w > h, "second PNG should be landscape, got {w}x{h}");

        let dir = get_thumbnail_dir().expect("thumbnail dir");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("read thumbnail dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .map(|e| e.path())
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

        let _ = fs::remove_file(&pdf_path);
        cleanup_thumbnails();
    }
}
