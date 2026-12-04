//! The one-time offer to upload the memories on this computer, asked once at
//! startup after the first sign-in (AGE-2544). The state and the upload live
//! in `chatty_core::memory::sync::offer`; this is only the terminal prompt.
//! Counts only: no memory text is printed or logged here.

use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chatty_core::memory::mv2::Mv2MemoryStore;
use chatty_core::memory::sync::offer::{OfferAnswer, OfferView, UploadOffer, UploadRun};
use chatty_core::memory::sync::{ImportError, ImportReport, MemorySyncService};

use crate::events::AppEvent;

type Service = MemorySyncService<Mv2MemoryStore>;

static SERVICE: Mutex<Option<Arc<Service>>> = Mutex::new(None);
static SETTLED: AtomicBool = AtomicBool::new(false);

/// Keep the service the startup built, for the prompt.
pub fn remember(service: Arc<Service>) {
    *SERVICE.lock().unwrap() = Some(service);
}

/// Memory loading ended (with or without a service).
pub fn settled() {
    SETTLED.store(true, Ordering::SeqCst);
}

/// Wait (at most 15 s) for memory loading, then hand back the service when
/// a signed-in one was built.
pub async fn wait_for_service() -> Option<Arc<Service>> {
    for _ in 0..750 {
        if SETTLED.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    SERVICE.lock().unwrap().clone()
}

/// Only a run with a person at it asks: never --headless, --pipe, a
/// participant or ACP.
pub fn may_prompt(non_interactive: bool) -> bool {
    !non_interactive
}

pub fn prompt_text(view: &OfferView) -> String {
    format!(
        "You have {} memories on this computer. Upload them to your Hive account? \
         [u]pload / [k]eep here / [l]ater",
        view.to_upload
    )
}

/// `u`pload, `k`eep here; anything else (or nothing) is later.
pub fn parse_answer(line: &str) -> OfferAnswer {
    match line.trim().to_ascii_lowercase().as_str() {
        "u" | "upload" => OfferAnswer::Upload,
        "k" | "keep" | "keep here" => OfferAnswer::KeepLocal,
        _ => OfferAnswer::Later,
    }
}

/// The line shown when a run ends: counts only.
pub fn result_line(result: &Result<ImportReport, ImportError>) -> String {
    match result {
        Ok(report) if report.refused.is_empty() => {
            format!("Uploaded {} memories to your Hive account.", report.done)
        }
        Ok(report) => format!(
            "Uploaded {} memories to your Hive account; {} were refused.",
            report.done,
            report.refused.len()
        ),
        Err(ImportError::Interrupted { done, left }) => format!(
            "Memory upload interrupted after {done}; {left} are left and go on at the next start."
        ),
        Err(_) => "Memory upload stopped; it goes on at the next start.".to_string(),
    }
}

/// Ask once, when the service says to, and start the upload on `u`. With no
/// `input` (stdin is not a terminal) the answer is Later and nothing is
/// printed. Not interactive: nothing is asked, printed or sent, not even the
/// resume of an earlier upload.
pub async fn ask(
    service: &Service,
    interactive: bool,
    input: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
) -> Option<UploadRun> {
    ask_with(service, interactive, input, out).await
}

async fn ask_with<S: chatty_core::memory::SyncableStore + 'static>(
    service: &MemorySyncService<S>,
    interactive: bool,
    input: Option<&mut dyn BufRead>,
    out: &mut dyn Write,
) -> Option<UploadRun> {
    if !interactive {
        return None;
    }
    let Some(view) = UploadOffer::check(service).await else {
        return UploadOffer::resume(service).await;
    };
    let input = input?;
    let _ = writeln!(out, "{}", prompt_text(&view));
    let _ = out.flush();
    let mut line = String::new();
    let answer = match input.read_line(&mut line) {
        Ok(_) => parse_answer(&line),
        Err(_) => OfferAnswer::Later,
    };
    match UploadOffer::answer(service, answer).await {
        Ok(run) => run,
        Err(_) => {
            let _ = writeln!(out, "Could not save your choice; nothing was uploaded.");
            None
        }
    }
}

/// Show one line when the upload ends.
pub fn report_when_done(run: UploadRun, events: tokio::sync::mpsc::UnboundedSender<AppEvent>) {
    tokio::spawn(async move {
        let line = result_line(&run.finish().await);
        let _ = events.send(AppEvent::Notice(line));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatty_core::memory::sync::SyncIntervals;
    use chatty_core::memory::sync::SyncState;
    use chatty_core::memory::sync::fake::FakeHiveMemory;
    use chatty_core::memory::{InMemoryStore, MemoryEntry, MemoryId, Provenance, SyncableStore};

    async fn service(fake: &FakeHiveMemory) -> MemorySyncService<InMemoryStore> {
        let store = InMemoryStore::new();
        store
            .put(MemoryEntry {
                id: MemoryId("one".into()),
                text: "alpha".into(),
                title: None,
                tags: Default::default(),
                provenance: Provenance::default(),
            })
            .await
            .unwrap();
        MemorySyncService::from_parts(
            store,
            Some(Arc::new(fake.clone())),
            SyncState::in_memory(),
            SyncIntervals::default(),
        )
    }

    #[test]
    fn answers_parse_and_default_to_later() {
        assert_eq!(parse_answer("u\n"), OfferAnswer::Upload);
        assert_eq!(parse_answer(" K "), OfferAnswer::KeepLocal);
        assert_eq!(parse_answer("l"), OfferAnswer::Later);
        assert_eq!(parse_answer(""), OfferAnswer::Later);
        assert_eq!(parse_answer("what"), OfferAnswer::Later);
    }

    #[test]
    fn prompt_has_the_count_and_the_three_choices() {
        let text = prompt_text(&OfferView {
            to_upload: 7,
            skipped_secret: 1,
            skipped_project: 2,
        });
        assert!(text.starts_with("You have 7 memories on this computer."));
        assert!(text.ends_with("[u]pload / [k]eep here / [l]ater"));
    }

    #[test]
    fn headless_and_pipe_never_prompt() {
        assert!(!may_prompt(true));
        assert!(may_prompt(false));
    }

    #[tokio::test]
    async fn a_non_interactive_run_says_nothing_and_sends_nothing() {
        let fake = FakeHiveMemory::new();
        let svc = service(&fake).await;
        let mut out = Vec::new();
        let mut input: &[u8] = b"u\n";
        let run = ask_with(&svc, may_prompt(true), Some(&mut input), &mut out).await;
        assert!(run.is_none());
        assert!(out.is_empty());
        assert_eq!(fake.calls(), 0);
        assert_eq!(UploadOffer::check(&svc).await.unwrap().to_upload, 1);
    }

    #[tokio::test]
    async fn no_terminal_means_later_without_a_prompt() {
        let fake = FakeHiveMemory::new();
        let svc = service(&fake).await;
        let mut out = Vec::new();
        assert!(ask_with(&svc, true, None, &mut out).await.is_none());
        assert!(out.is_empty());
        assert_eq!(fake.calls(), 0);
        assert!(UploadOffer::check(&svc).await.is_some());
    }

    #[tokio::test]
    async fn upload_answer_prints_the_prompt_and_uploads() {
        let fake = FakeHiveMemory::new();
        let svc = service(&fake).await;
        let mut out = Vec::new();
        let mut input: &[u8] = b"u\n";
        let run = ask_with(&svc, true, Some(&mut input), &mut out)
            .await
            .unwrap();
        let line = result_line(&run.finish().await);
        assert_eq!(line, "Uploaded 1 memories to your Hive account.");
        let shown = String::from_utf8(out).unwrap();
        assert!(shown.contains("You have 1 memories on this computer."));
        assert!(!shown.contains("alpha"));
        assert!(UploadOffer::check(&svc).await.is_none());
    }
}
