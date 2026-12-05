//! The archive tools reading what the document tools wrote (AGE-1785). This
//! test stays in `chatty-core` because it needs the pdf and docx tools, which
//! the archive tools' crate does not depend on.

use std::io::{Cursor, Write};
use std::sync::Arc;

use chatty_guard::filesystem_service::FileSystemService;
use rig_agent::tool::{Tool, ToolContext};
use zip::write::SimpleFileOptions;

use super::archive_tool::{
    ExtractArchiveArgs, ExtractArchiveTool, ListArchiveArgs, ListArchiveTool,
};

async fn workspace() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    Arc<FileSystemService>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let service = Arc::new(
        FileSystemService::new(root.to_str().unwrap())
            .await
            .unwrap(),
    );
    (tmp, root, service)
}

/// A zip of `(name, bytes)` members, deflated.
fn zip_of(members: &[(&str, &[u8])]) -> Vec<u8> {
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in members {
        writer.start_file(*name, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

/// AGE-1785's done-when: a zip holding a PDF and a docx lists both,
/// extracts both into a fresh folder, and the document readers read
/// what was extracted.
#[tokio::test]
async fn a_zip_with_a_pdf_and_a_docx_is_listed_extracted_and_read() {
    use crate::tools::docx_tool::{ReadDocxTool, WriteDocxTool};
    use crate::tools::pdf_extract_text_tool::{PdfExtractTextArgs, PdfExtractTextTool};

    let (_tmp, root, service) = workspace().await;
    // Make the docx with write_docx, then move both into a zip.
    let made = tempfile::tempdir().unwrap();
    let maker = Arc::new(
        FileSystemService::new(made.path().to_str().unwrap())
            .await
            .unwrap(),
    );
    WriteDocxTool::new(maker)
        .call(
            &mut ToolContext::new(),
            serde_json::from_value(serde_json::json!({
                "path": "memo.docx",
                "content": "# Memo\n\nThe answer is forty-two."
            }))
            .unwrap(),
        )
        .await
        .unwrap();
    let docx = std::fs::read(made.path().join("memo.docx")).unwrap();
    let pdf = one_page_pdf("Revenue grew 12 percent");
    std::fs::write(
        root.join("task.zip"),
        zip_of(&[("files/report.pdf", &pdf), ("files/memo.docx", &docx)]),
    )
    .unwrap();

    let listed = ListArchiveTool::new(service.clone())
        .call(
            &mut ToolContext::new(),
            ListArchiveArgs {
                path: "task.zip".into(),
            },
        )
        .await
        .unwrap();
    let names: Vec<&str> = listed.members.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, vec!["files/report.pdf", "files/memo.docx"]);
    assert_eq!(listed.members[0].size, pdf.len() as u64);
    assert_eq!(listed.members[1].size, docx.len() as u64);

    assert!(!root.join("task").exists());
    let out = ExtractArchiveTool::new(service.clone())
        .call(
            &mut ToolContext::new(),
            ExtractArchiveArgs {
                path: "task.zip".into(),
                dest: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        out.files,
        vec!["task/files/report.pdf", "task/files/memo.docx"]
    );

    let text = PdfExtractTextTool::new(service.clone())
        .call(
            &mut ToolContext::new(),
            PdfExtractTextArgs {
                path: out.files[0].clone(),
                pages: None,
            },
        )
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&text)
            .unwrap()
            .contains("Revenue grew 12 percent"),
        "{:?}",
        serde_json::to_string(&text)
    );
    let memo = ReadDocxTool::new(service)
        .call(
            &mut ToolContext::new(),
            serde_json::from_value(serde_json::json!({ "path": out.files[1] })).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        memo.text.contains("The answer is forty-two."),
        "{}",
        memo.text
    );
}

/// A one-page PDF with correct xref offsets and `text` on the page.
fn one_page_pdf(text: &str) -> Vec<u8> {
    let content = format!("BT /F1 12 Tf 72 700 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    pdf
}
