//! The desktop's memory follows the Hive sign-in (AGE-2584).
//!
//! While the person is signed in, the `memory.mv2` is kept in step with the memory Hive
//! holds for them (the same service the TUI starts, AGE-2543): pulled and pushed in the
//! background, offline-safe. Signed out, nothing runs: no loop, no sidecar, no request.
//! The agent factory picks the synced store up from the process-wide install, so no
//! agent-building call site changes.

use std::sync::Arc;

use chatty_core::hive::{HiveSession, SessionState};
use chatty_core::memory::mv2::Mv2MemoryStore;
use chatty_core::memory::sync::offer::{OfferAnswer, OfferView, UploadOffer, UploadRun};
use chatty_core::memory::sync::{MemorySyncService, service};
use chatty_core::settings::models::hive_settings::HiveSettingsModel;
use gpui::prelude::*;
use gpui::{App, AsyncApp, Global, Window, px};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{ActiveTheme as _, WindowExt as _, v_flex};
use tracing::{info, warn};

use crate::settings::controllers::extensions_controller::hive_session;

/// The running sync service, for the upload offer and the settings line.
pub struct MemorySyncHandle(pub Arc<MemorySyncService<Mv2MemoryStore>>);

impl Global for MemorySyncHandle {}

/// Follow the Hive session for the life of the app: start the sync when it is signed in,
/// stop it when it is not. Call once, after the Hive session is installed.
pub fn watch(cx: &mut App) {
    let Some(session) = hive_session(cx) else {
        return;
    };
    let mut states = session.subscribe();
    cx.spawn(async move |cx: &mut AsyncApp| {
        loop {
            let signed_in = matches!(&*states.borrow_and_update(), SessionState::SignedIn(_));
            if signed_in {
                start(cx, session.clone()).await;
            } else {
                stop(cx).await;
            }
            if states.changed().await.is_err() {
                break;
            }
        }
    })
    .detach();
}

async fn start(cx: &mut AsyncApp, session: Arc<HiveSession>) {
    // A refreshed token is a new `SignedIn`: the service already runs.
    if service::installed_store().is_some() {
        return;
    }
    let Some(memory) = crate::chatty::controllers::app_controller::await_memory_service(cx).await
    else {
        return;
    };
    let Some(data_dir) = chatty_core::services::memory_service::memory_data_dir() else {
        return;
    };
    let hive_url = cx
        .update(|cx| cx.global::<HiveSettingsModel>().hive_url.clone())
        .ok();
    let Some(hive_url) = hive_url else {
        return;
    };
    // The same secret scan the memory tools use: saved secret values never leave the device.
    let secrets = match chatty_core::user_secrets_repository().load().await {
        Ok(secrets) => secrets
            .as_env_pairs()
            .into_iter()
            .map(|(_, value)| value)
            .collect(),
        Err(_) => Vec::new(),
    };
    let store = Mv2MemoryStore::new(memory).with_saved_secrets(secrets);
    let sync = Arc::new(MemorySyncService::with_store(
        store,
        &hive_url,
        Some(session),
        &data_dir,
    ));
    sync.start();
    service::install(sync.clone());
    let sync_for_offer = sync.clone();
    cx.update(|cx| cx.set_global(MemorySyncHandle(sync)))
        .map_err(|e| warn!(error = ?e, "Failed to set the memory sync global"))
        .ok();
    info!("Memory sync with Hive started");
    offer(cx, sync_for_offer).await;
}

/// How long to wait for the app window before giving up on showing the offer (it comes
/// again at the next start: nothing was answered).
const WINDOW_WAIT_SECS: u64 = 60;

/// The one-time offer after the first sign-in (AGE-2544's state, shown here): a dialog
/// with counts only. An upload the person chose earlier that did not end resumes first.
async fn offer(cx: &mut AsyncApp, sync: Arc<MemorySyncService<Mv2MemoryStore>>) {
    if let Some(run) = UploadOffer::resume(&sync).await {
        finish_upload(run);
        return;
    }
    let Some(view) = UploadOffer::check(&sync).await else {
        return;
    };
    for _ in 0..WINDOW_WAIT_SECS {
        let shown = cx
            .update(|cx| {
                let handle = cx
                    .active_window()
                    .or_else(|| cx.windows().first().copied())?;
                handle
                    .update(cx, |_, window, cx| {
                        open_offer(view, sync.clone(), window, cx)
                    })
                    .ok()
            })
            .ok()
            .flatten();
        if shown.is_some() {
            return;
        }
        cx.background_executor()
            .timer(std::time::Duration::from_secs(1))
            .await;
    }
}

/// Send the upload to its end in the background; only counts are logged.
fn finish_upload(run: UploadRun) {
    tokio::spawn(async move {
        match run.finish().await {
            Ok(_) => info!("Memory upload to Hive finished"),
            Err(_) => warn!("Memory upload to Hive did not finish; it resumes at the next start"),
        }
    });
}

/// Record the answer (the choice is saved before anything is sent), then run the upload.
fn answer(sync: Arc<MemorySyncService<Mv2MemoryStore>>, answer: OfferAnswer) {
    tokio::spawn(async move {
        match UploadOffer::answer(&sync, answer).await {
            Ok(Some(run)) => finish_upload(run),
            Ok(None) => {}
            Err(_) => warn!("The memory upload choice could not be saved"),
        }
    });
}

fn open_offer(
    view: OfferView,
    sync: Arc<MemorySyncService<Mv2MemoryStore>>,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |dialog, _window, cx| {
        let upload = sync.clone();
        let keep = sync.clone();
        let later = sync.clone();
        let stay = view.skipped_project + view.skipped_secret;
        let what = if view.to_upload == 1 {
            "1 memory".to_string()
        } else {
            format!("{} memories", view.to_upload)
        };
        dialog
            .title("Keep your memories in your Hive account?")
            .w(px(460.0))
            .child(
                v_flex()
                    .gap_2()
                    .p_4()
                    .child(format!(
                        "You have {what} on this computer. Upload them so they are on the web too, and so a change on one device shows on the other."
                    ))
                    .when(stay > 0, |this| {
                        this.child(
                            gpui::div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "{stay} stay on this computer: notes tied to a project, and anything that looks like a secret."
                                )),
                        )
                    }),
            )
            .footer(move |_, _window, _, _cx| {
                let (upload, keep, later) = (upload.clone(), keep.clone(), later.clone());
                vec![
                    Button::new("memory-offer-upload")
                        .primary()
                        .label("Upload")
                        .on_click(move |_, window, cx| {
                            answer(upload.clone(), OfferAnswer::Upload);
                            window.close_dialog(cx);
                        }),
                    Button::new("memory-offer-keep")
                        .label("Keep here")
                        .on_click(move |_, window, cx| {
                            answer(keep.clone(), OfferAnswer::KeepLocal);
                            window.close_dialog(cx);
                        }),
                    Button::new("memory-offer-later")
                        .label("Later")
                        .on_click(move |_, window, cx| {
                            answer(later.clone(), OfferAnswer::Later);
                            window.close_dialog(cx);
                        }),
                ]
            })
    });
}

async fn stop(cx: &mut AsyncApp) {
    if service::installed_store().is_none() {
        return;
    }
    service::stop_installed().await;
    cx.update(|cx| {
        if cx.has_global::<MemorySyncHandle>() {
            cx.remove_global::<MemorySyncHandle>();
        }
    })
    .ok();
    info!("Memory sync with Hive stopped (signed out)");
}
