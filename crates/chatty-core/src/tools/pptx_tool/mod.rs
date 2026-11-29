mod read;
pub(crate) mod write;

pub use read::{PptxSlide, ReadPptxTool, pptx_slides_to_text, read_pptx_slides};
pub use write::WritePptxTool;

#[derive(Debug, thiserror::Error)]
pub enum PptxToolError {
    #[error("PPTX error: {0}")]
    OperationError(#[from] anyhow::Error),
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rig_agent::tool::{Tool, ToolContext};

    use crate::services::filesystem_service::FileSystemService;

    use super::read::ReadPptxArgs;
    use super::write::{PptxShapeSpec, PptxSlideSpec, TextStyleSpec, WritePptxArgs};
    use super::*;

    #[tokio::test]
    async fn test_write_then_read_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );

        let path = tmp.path().join("deck.pptx").to_str().unwrap().to_string();

        let write_tool = WritePptxTool::new(service.clone());
        let write_output = write_tool
            .call(
                &mut ToolContext::new(),
                WritePptxArgs {
                    theme: None,
                    widescreen: None,
                    path: path.clone(),
                    slides: vec![PptxSlideSpec {
                        background: None,
                        title: Some("Quarterly Review".to_string()),
                        shapes: vec![
                            PptxShapeSpec::BulletList {
                                x: 0.8,
                                y: 1.7,
                                width: 8.0,
                                height: 2.2,
                                items: vec![
                                    "Revenue grew 18%".into(),
                                    "Enterprise led expansion".into(),
                                ],
                                style: Some(TextStyleSpec {
                                    font: None,
                                    align: None,
                                    font_size: Some(20.0),
                                    bold: None,
                                    italic: None,
                                    color: None,
                                }),
                            },
                            PptxShapeSpec::Table {
                                x: 0.8,
                                y: 4.3,
                                width: 8.0,
                                height: 1.2,
                                rows: vec![
                                    vec!["Metric".into(), "Value".into()],
                                    vec!["ARR".into(), "$2.1M".into()],
                                ],
                            },
                        ],
                    }],
                },
            )
            .await
            .unwrap();

        assert_eq!(write_output.slide_count, 1);
        assert_eq!(write_output.shapes_written, 3);
        assert!(write_output.bytes_written > 0);
        assert!(std::path::Path::new(&path).exists());

        let read_tool = ReadPptxTool::new(service);
        let read_output = read_tool
            .call(
                &mut ToolContext::new(),
                ReadPptxArgs {
                    path,
                    include_notes: None,
                    max_chars: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(read_output.slide_count, 1);
        assert!(read_output.text.contains("## Slide 1: Quarterly Review"));
        assert!(read_output.text.contains("Revenue grew 18%"));
        assert!(read_output.text.contains("Enterprise led expansion"));
        assert!(read_output.text.contains("| Metric | Value |"));
        assert!(read_output.text.contains("| ARR | $2.1M |"));
    }

    /// Slide spec helper for the extraction tests: a titled slide with one
    /// bullet list.
    fn bulleted_slide(title: &str, items: &[&str]) -> PptxSlideSpec {
        PptxSlideSpec {
            background: None,
            title: Some(title.to_string()),
            shapes: vec![PptxShapeSpec::BulletList {
                x: 0.8,
                y: 1.7,
                width: 8.0,
                height: 2.2,
                items: items.iter().map(|s| s.to_string()).collect(),
                style: None,
            }],
        }
    }

    /// AGE-138: the artifact panel pages a deck a slide at a time, so it needs
    /// the slide list — not just the flattened markdown `read_pptx` returns.
    #[tokio::test]
    async fn slides_extract_title_bullets_and_tables_per_slide() {
        let tmp = tempfile::tempdir().unwrap();
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let path = tmp.path().join("deck.pptx");

        WritePptxTool::new(service)
            .call(
                &mut ToolContext::new(),
                WritePptxArgs {
                    theme: None,
                    widescreen: None,
                    path: path.to_str().unwrap().to_string(),
                    slides: vec![
                        bulleted_slide("Opening", &["First point", "Second point"]),
                        PptxSlideSpec {
                            background: None,
                            title: Some("Numbers".to_string()),
                            shapes: vec![PptxShapeSpec::Table {
                                x: 0.8,
                                y: 4.3,
                                width: 8.0,
                                height: 1.2,
                                rows: vec![
                                    vec!["Metric".into(), "Value".into()],
                                    vec!["ARR".into(), "$2.1M".into()],
                                ],
                            }],
                        },
                        bulleted_slide("Closing", &["Thanks"]),
                    ],
                },
            )
            .await
            .unwrap();

        let slides = read_pptx_slides(&path, false).expect("extract slides");
        assert_eq!(slides.len(), 3, "one entry per slide, in deck order");
        assert_eq!(
            slides.iter().map(|s| s.number).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );

        assert_eq!(slides[0].title.as_deref(), Some("Opening"));
        assert_eq!(slides[0].body.len(), 1, "one bullet-list shape");
        assert_eq!(
            slides[0].body[0], "First point\nSecond point",
            "each bullet stays its own line, not one run-on paragraph"
        );
        assert!(slides[0].tables.is_empty());

        assert_eq!(slides[1].title.as_deref(), Some("Numbers"));
        assert_eq!(slides[1].tables.len(), 1);
        assert!(slides[1].tables[0].contains("| Metric | Value |"));
        assert!(slides[1].tables[0].contains("| ARR | $2.1M |"));

        assert_eq!(slides[2].title.as_deref(), Some("Closing"));
    }

    /// `read_pptx`'s wire format, pinned to a literal.
    ///
    /// Comparing the tool's output against `pptx_slides_to_text` would be true
    /// by construction — after AGE-138 the tool *is* that composition — so the
    /// expected text is written out here instead. Every byte of the section
    /// header, the blank-line spacing and the markdown table is part of what
    /// the model and the panel's Source tab see; changing any of it is a
    /// behaviour change to `read_pptx` and must fail here.
    const GOLDEN_DECK_TEXT: &str = "\
## Slide 1: Opening

First point
Second point

## Slide 2: Numbers

| Metric | Value |
| --- | --- |
| ARR | $2.1M |
";

    #[tokio::test]
    async fn read_pptx_text_format_is_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let path = tmp.path().join("deck.pptx");

        WritePptxTool::new(service.clone())
            .call(
                &mut ToolContext::new(),
                WritePptxArgs {
                    theme: None,
                    widescreen: None,
                    path: path.to_str().unwrap().to_string(),
                    slides: vec![
                        bulleted_slide("Opening", &["First point", "Second point"]),
                        PptxSlideSpec {
                            background: None,
                            title: Some("Numbers".to_string()),
                            shapes: vec![PptxShapeSpec::Table {
                                x: 0.8,
                                y: 4.3,
                                width: 8.0,
                                height: 1.2,
                                rows: vec![
                                    vec!["Metric".into(), "Value".into()],
                                    vec!["ARR".into(), "$2.1M".into()],
                                ],
                            }],
                        },
                    ],
                },
            )
            .await
            .unwrap();

        let read_output = ReadPptxTool::new(service)
            .call(
                &mut ToolContext::new(),
                ReadPptxArgs {
                    path: path.to_str().unwrap().to_string(),
                    include_notes: None,
                    max_chars: None,
                },
            )
            .await
            .unwrap();

        assert_eq!(read_output.slide_count, 2);
        assert_eq!(read_output.text, GOLDEN_DECK_TEXT);
        assert_eq!(read_output.char_count, GOLDEN_DECK_TEXT.chars().count());
        assert!(!read_output.truncated);

        // The panel's Source tab renders the same bytes from the slide list.
        let slides = read_pptx_slides(&path, false).expect("extract slides");
        assert_eq!(pptx_slides_to_text(&slides), GOLDEN_DECK_TEXT);
    }

    /// A truncated/garbage file must surface an error the panel can show as a
    /// muted one-liner, never a panic.
    #[test]
    fn unreadable_pptx_is_an_error_not_a_panic() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("broken.pptx");
        std::fs::write(&path, b"not a zip at all").unwrap();
        let err = read_pptx_slides(&path, false).expect_err("garbage is not a deck");
        assert!(
            err.to_string().contains("Failed to read PPTX")
                && err.to_string().contains("broken.pptx"),
            "the panel shows this verbatim, so it has to name the file: {err}"
        );

        let missing = tmp.path().join("gone.pptx");
        assert!(read_pptx_slides(&missing, false).is_err());
    }

    #[tokio::test]
    async fn test_read_nonexistent_file() {
        let tmp = tempfile::tempdir().unwrap();
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let tool = ReadPptxTool::new(service);
        let result = tool
            .call(
                &mut ToolContext::new(),
                ReadPptxArgs {
                    path: tmp.path().join("nope.pptx").to_str().unwrap().to_string(),
                    include_notes: None,
                    max_chars: None,
                },
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn write_pptx_refuses_a_non_pptx_path() {
        let tmp = tempfile::tempdir().unwrap();
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let config = tmp.path().join("config");
        std::fs::write(&config, "[core]").unwrap();
        let slides = || {
            vec![PptxSlideSpec {
                background: None,
                title: Some("Hello".to_string()),
                shapes: vec![],
            }]
        };

        let tool = WritePptxTool::new(service.clone());
        let err = tool
            .call(
                &mut ToolContext::new(),
                WritePptxArgs {
                    theme: None,
                    widescreen: None,
                    path: config.to_str().unwrap().to_string(),
                    slides: slides(),
                },
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(".pptx"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "[core]");

        let upper = tmp.path().join("deck.PPTX");
        tool.call(
            &mut ToolContext::new(),
            WritePptxArgs {
                theme: None,
                widescreen: None,
                path: upper.to_str().unwrap().to_string(),
                slides: slides(),
            },
        )
        .await
        .unwrap();
        assert!(upper.exists());
    }

    #[tokio::test]
    async fn write_pptx_asks_before_writing_under_always_ask() {
        use std::time::Duration;

        use crate::models::write_approval_store::{WriteApprovalDecision, WriteApprovalStore};
        use crate::settings::models::execution_settings::ApprovalMode;

        let tmp = tempfile::tempdir().unwrap();
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let target = tmp.path().join("deck.pptx");
        let path = target.to_str().unwrap().to_string();

        let mut store = WriteApprovalStore::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (resolution_tx, _resolution_rx) = tokio::sync::mpsc::unbounded_channel();
        store.set_notifiers(tx, resolution_tx);
        let tool = WritePptxTool::new(service)
            .with_write_approval(ApprovalMode::AlwaysAsk, store.get_pending_approvals());

        // Denied: the call fails and nothing is written.
        let denied = {
            let tool = tool.clone();
            let path = path.clone();
            tokio::spawn(async move {
                tool.call(
                    &mut ToolContext::new(),
                    WritePptxArgs {
                        theme: None,
                        widescreen: None,
                        path,
                        slides: vec![PptxSlideSpec {
                            background: None,
                            title: Some("Title".to_string()),
                            shapes: vec![],
                        }],
                    },
                )
                .await
                .map(|_| ())
            })
        };
        let asked = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the write is asked about")
            .expect("notifier open");
        assert!(store.resolve(&asked.id, WriteApprovalDecision::Denied));
        assert!(denied.await.unwrap().is_err(), "a denied write fails");
        assert!(!target.exists(), "a denied write writes nothing");

        // Approved: the call succeeds and the file exists.
        let approved = {
            let tool = tool.clone();
            let path = path.clone();
            tokio::spawn(async move {
                tool.call(
                    &mut ToolContext::new(),
                    WritePptxArgs {
                        theme: None,
                        widescreen: None,
                        path,
                        slides: vec![PptxSlideSpec {
                            background: None,
                            title: Some("Title".to_string()),
                            shapes: vec![],
                        }],
                    },
                )
                .await
                .map(|_| ())
            })
        };
        let asked = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the second write is asked about")
            .expect("notifier open");
        assert!(store.resolve(&asked.id, WriteApprovalDecision::Approved));
        approved.await.unwrap().unwrap();
        assert!(target.exists(), "an approved write is written");
    }

    /// AGE-1113: a symlink at the target (out of the workspace, or
    /// dangling) is refused and nothing is written where it points; the
    /// approval card shows the link as an overwrite, not as its target.
    #[cfg(unix)]
    #[tokio::test]
    async fn write_pptx_refuses_a_symlink_at_the_target() {
        use std::time::Duration;

        use crate::models::write_approval_store::{WriteApprovalDecision, WriteApprovalStore};
        use crate::settings::models::execution_settings::ApprovalMode;

        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.pptx");
        std::fs::write(&victim, "keep").unwrap();
        let link = tmp.path().join("link.pptx");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        let would_be = outside.path().join("created.pptx");
        let dangling = tmp.path().join("dangling.pptx");
        std::os::unix::fs::symlink(&would_be, &dangling).unwrap();

        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let tool = WritePptxTool::new(service.clone());
        for target in [&link, &dangling] {
            let err = tool
                .call(
                    &mut ToolContext::new(),
                    WritePptxArgs {
                        theme: None,
                        widescreen: None,
                        path: target.to_str().unwrap().to_string(),
                        slides: one_slide(),
                    },
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("not a regular file"), "{err}");
        }
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(!would_be.exists());

        // The approval card: the dangling link is shown as an overwrite.
        let mut store = WriteApprovalStore::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (resolution_tx, _resolution_rx) = tokio::sync::mpsc::unbounded_channel();
        store.set_notifiers(tx, resolution_tx);
        let tool = WritePptxTool::new(service)
            .with_write_approval(ApprovalMode::AlwaysAsk, store.get_pending_approvals());
        let path = dangling.to_str().unwrap().to_string();
        let call = tokio::spawn(async move {
            tool.call(
                &mut ToolContext::new(),
                WritePptxArgs {
                    theme: None,
                    widescreen: None,
                    path,
                    slides: one_slide(),
                },
            )
            .await
            .map(|_| ())
        });
        let asked = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the write is asked about")
            .expect("notifier open");
        assert!(
            asked.command.starts_with("Overwrite file:"),
            "{}",
            asked.command
        );
        assert!(store.resolve(&asked.id, WriteApprovalDecision::Approved));
        assert!(call.await.unwrap().is_err(), "approved, but still refused");
        assert!(!would_be.exists());
    }

    fn one_slide() -> Vec<PptxSlideSpec> {
        vec![PptxSlideSpec {
            background: None,
            title: Some("Hi".to_string()),
            shapes: vec![],
        }]
    }

    #[tokio::test]
    async fn write_pptx_overwrites_a_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let target = tmp.path().join("deck.pptx");
        std::fs::write(&target, "old").unwrap();
        WritePptxTool::new(service)
            .call(
                &mut ToolContext::new(),
                WritePptxArgs {
                    theme: None,
                    widescreen: None,
                    path: target.to_str().unwrap().to_string(),
                    slides: one_slide(),
                },
            )
            .await
            .unwrap();
        assert_ne!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    /// A rect's text is part of the deck like any other text, and a style
    /// with an alignment the tool does not know is refused, not ignored.
    #[tokio::test]
    async fn a_block_carries_its_text_and_a_bad_alignment_is_refused() {
        use super::write::{TextStyleSpec, ThemeSpec};
        let tmp = tempfile::tempdir().unwrap();
        let service = Arc::new(
            FileSystemService::new(tmp.path().to_str().unwrap())
                .await
                .unwrap(),
        );
        let path = tmp.path().join("blocks.pptx").to_str().unwrap().to_string();
        let slide = |align: &str| PptxSlideSpec {
            background: Some("FFFFFF".to_string()),
            title: Some("Three teams".to_string()),
            shapes: vec![PptxShapeSpec::Rect {
                x: 1.0,
                y: 2.0,
                width: 3.0,
                height: 2.0,
                fill: "#1F6FEB".to_string(),
                rounded: Some(true),
                text: Some("research · deck · video".to_string()),
                style: Some(TextStyleSpec {
                    font_size: Some(24.0),
                    bold: None,
                    italic: None,
                    color: Some("FFFFFF".to_string()),
                    font: Some("Inter".to_string()),
                    align: Some(align.to_string()),
                }),
            }],
        };
        let write = |align: &str| WritePptxArgs {
            path: path.clone(),
            widescreen: Some(true),
            theme: Some(ThemeSpec {
                accent: Some("F5B700".to_string()),
                ..ThemeSpec::default()
            }),
            slides: vec![slide(align)],
        };
        let tool = WritePptxTool::new(service.clone());
        let written = tool
            .call(&mut ToolContext::new(), write("left"))
            .await
            .expect("a themed deck with a block writes");
        assert_eq!(written.slide_count, 1);
        let read = ReadPptxTool::new(service)
            .call(
                &mut ToolContext::new(),
                ReadPptxArgs {
                    path: path.clone(),
                    include_notes: None,
                    max_chars: None,
                },
            )
            .await
            .unwrap();
        assert!(
            read.text.contains("research · deck · video"),
            "{}",
            read.text
        );

        let refused = tool
            .call(&mut ToolContext::new(), write("middle"))
            .await
            .expect_err("an unknown alignment is refused");
        assert!(
            refused.to_string().contains("left, center or right"),
            "{refused}"
        );
    }
}
