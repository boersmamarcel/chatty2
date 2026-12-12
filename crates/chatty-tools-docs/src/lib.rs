//! `chatty-tools-docs` holds the document and data tools. It depends on
//! `chatty-tool-api` and `chatty-guard`, never on `chatty-core`.
//! `chatty-core` re-exports each tool at its old path.

#![forbid(unsafe_code)]

#[cfg(feature = "archive")]
pub mod archive_tool;

#[cfg(feature = "docx")]
pub mod docx_tool;

#[cfg(feature = "excel")]
pub mod excel_tool;

#[cfg(feature = "pdf")]
pub mod pdf_extract_text_tool;
#[cfg(feature = "pdf")]
pub mod pdf_info_tool;
#[cfg(feature = "pdf")]
pub mod pdf_thumbnail;
#[cfg(feature = "pdf")]
pub mod pdf_to_image_tool;
#[cfg(feature = "pdf")]
pub mod pdfium_utils;
#[cfg(feature = "pptx")]
pub mod pptx_render;
#[cfg(feature = "pptx")]
pub mod pptx_tool;

#[cfg(feature = "duckdb")]
pub mod data_query_tool;

#[cfg(feature = "math-render")]
pub mod typst_compiler_service;
#[cfg(feature = "math-render")]
pub mod typst_tool;
