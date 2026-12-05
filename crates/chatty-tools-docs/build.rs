// `setup_pdfium` is for the build scripts that download into their own crate.
#![allow(dead_code)]

include!("../../scripts/pdfium_build.rs");

fn main() {
    // Only download pdfium when the "pdf" feature is enabled. The library goes
    // to `crates/chatty-core/libs/lib`, where it lived before the PDF tools
    // moved here and where packaging and the self-check look for it.
    if std::env::var("CARGO_FEATURE_PDF").is_ok() {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        setup_pdfium_in(&std::path::Path::new(&manifest_dir).join("../chatty-core"));
    }
}
