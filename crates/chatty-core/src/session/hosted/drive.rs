use super::*;

/// Upload a turn's attachments to the conversation the turn URL names, so
/// the server has them when the turn starts (HX-15).
pub(super) async fn upload_for_turn(
    http: &reqwest::Client,
    auth: Option<Arc<HiveSession>>,
    turn_url: &str,
    dir: &Path,
    paths: &[PathBuf],
) -> std::result::Result<(), StreamError> {
    // `<server>/api/conversations/<id>/turns`
    let Some((base, remote_id)) = turn_url
        .strip_suffix("/turns")
        .and_then(|rest| rest.rsplit_once("/api/conversations/"))
    else {
        return Err(StreamError::new(
            StreamErrorKind::Transport,
            "the conversation's address is not one the files API can use",
        ));
    };
    let api = crate::services::hive_files::HttpHiveFilesApi::with_client(http.clone(), base, auth);
    crate::services::hive_files::upload_attachments(&api, remote_id, paths, dir)
        .await
        .map(|_| ())
        .map_err(|error| {
            let kind = match error {
                crate::services::hive_files::FilesError::SignedOut => StreamErrorKind::Auth,
                _ => StreamErrorKind::Transport,
            };
            tracing::warn!(target: LOG_TARGET, remote_id, %error, "Could not upload a hosted turn's attachments");
            StreamError::new(kind, format!("could not upload the attachments: {error}"))
        })
}

/// How often a silent turn stream looks at the cancel flag.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(500);

/// POST the turn and drain its SSE body into `emit`.
///
/// Errors returned here become one `Error` event; `TurnEnded` is the caller's
/// responsibility either way. The [`StreamErrorKind`] is what the recovery
/// table reads (AGE-244 / D5), so a server we could not reach has to be
/// `Transport` and not `Other`: the two get different treatment on the
/// headless surface, and a hosted turn is exactly the case where the network
/// is the thing that failed.
#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_turn<F: FnMut(SessionEvent)>(
    http: &reqwest::Client,
    auth: Option<&HiveSession>,
    url: &str,
    remote_id: &str,
    body: serde_json::Value,
    accept_wait: std::time::Duration,
    cancel_flag: &Arc<AtomicBool>,
    emit: &mut F,
    frame_sink: &FrameSink,
    is_follow_up: bool,
) -> std::result::Result<(), StreamError> {
    // The wait bounds the request only: `RequestBuilder::timeout` would run
    // until the body is done and cut off a long answer.
    let sent = tokio::time::timeout(
        accept_wait,
        send_to_server(auth, url, || http.post(url).json(&body)),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("the server did not answer in time")));
    let response = sent.map_err(|error| {
        tracing::warn!(target: LOG_TARGET, remote_id, error = format!("{error:#}"), "Could not send a hosted turn");
        StreamError::new(StreamErrorKind::Transport, format!("{error:#}"))
    })?;

    let status = response.status();
    if !status.is_success() {
        let detail = response.text().await.unwrap_or_default();
        tracing::warn!(
            target: LOG_TARGET,
            remote_id,
            status = status.as_u16(),
            error_code = error_code(&detail).as_deref(),
            "The server refused a hosted turn"
        );
        // The server's status stands in for the provider's here: the client
        // cannot see past it, and 401/429 mean the same thing either way.
        // A spent budget is terminal (AGE-903): `402 cap_exceeded`.
        if let Some(refusal) =
            crate::services::budget_stop::endpoint_refusal(status.as_u16(), &detail)
        {
            return Err(StreamError::new(StreamErrorKind::BudgetExhausted, refusal));
        }
        let kind = match status.as_u16() {
            401 | 403 => StreamErrorKind::Auth,
            429 => StreamErrorKind::RateLimited,
            code => StreamErrorKind::ProviderStatus(code),
        };
        let message = if status == reqwest::StatusCode::UNAUTHORIZED {
            SIGN_IN_TO_HIVE.to_string()
        } else if let Some(held) = held_elsewhere_message(status, &detail) {
            // The server's own words, with the next step already in them.
            held
        } else {
            format!("the server refused the turn ({status}): {}", detail.trim())
        };
        return Err(StreamError::new(kind, message));
    }

    let mut frames = SseFrames::default();
    let mut body = response.bytes_stream();
    let mut turn_ended = false;
    let mut frames_seen = 0usize;
    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            // The cancel POST has already gone out; stop draining rather than
            // replaying a turn the owner has finalized.
            break;
        }
        // Wake up to look at the flag: a connection that died without a
        // close never returns from `next()` on its own.
        let chunk = match tokio::time::timeout(CANCEL_POLL, body.next()).await {
            Err(_) => continue,
            Ok(None) => break,
            Ok(Some(chunk)) => chunk,
        };
        if cancel_flag.load(Ordering::Relaxed) {
            break;
        }
        let chunk = chunk.map_err(|error| {
            StreamError::new(
                StreamErrorKind::Transport,
                format!("the server's response stream failed: {error}"),
            )
        })?;
        let parsed = frames.push(&chunk).map_err(|error| {
            tracing::warn!(target: LOG_TARGET, remote_id, %error, "Stopped reading a hosted turn");
            StreamError::new(StreamErrorKind::Other, error.to_string())
        })?;
        for (name, data) in parsed {
            frames_seen += 1;
            match decode_frame(&name, &data) {
                Ok(HostedFrame::Session(event)) => {
                    turn_ended |= matches!(event, SessionEvent::TurnEnded);
                    emit(event)
                }
                // A frame the server could not serialize is reported: a hole
                // the client cannot see is worse than an error it can.
                Ok(HostedFrame::StreamError(error)) | Err(error) => emit(SessionEvent::Error(
                    StreamError::new(StreamErrorKind::Other, error),
                )),
                Ok(HostedFrame::Unknown(name)) => {
                    tracing::debug!(%name, "skipping an unknown hosted frame");
                }
                Ok(frame) => frame_sink(frame),
            }
        }
    }
    // A stream that closed cleanly before the server ended the turn is half
    // an answer, not a finished one. A cancelled turn stops on purpose.
    // The server answers an echoed protocol follow-up it already ran with an
    // empty stream, on purpose: that is not a lost connection.
    if is_follow_up && frames_seen == 0 {
        return Ok(());
    }
    if !turn_ended && !cancel_flag.load(Ordering::Relaxed) {
        return Err(StreamError::new(
            StreamErrorKind::Transport,
            LOST_CONNECTION,
        ));
    }
    Ok(())
}

/// Follow the server's replay-then-live stream of the running turn into
/// `emit`, re-opening it when it drops. See [`HostedSession::attach`].
#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_attach<F: FnMut(SessionEvent)>(
    http: &reqwest::Client,
    auth: Option<&HiveSession>,
    url: &str,
    remote_id: &str,
    cancel_flag: &Arc<AtomicBool>,
    accept_gap: bool,
    timing: AttachTiming,
    emit: &mut F,
    frame_sink: &FrameSink,
) -> AttachOutcome {
    // What the owner has been given, across every connection of this attach.
    let mut emitted_text = 0usize;
    let mut emitted_other = 0usize;
    let mut first_dropped: Option<u64> = None;
    let mut failures = 0u32;

    let lost = |emit: &mut F, message: String| {
        tracing::warn!(target: LOG_TARGET, remote_id, %message, "Gave up following a cloud turn");
        emit(SessionEvent::Error(StreamError::new(
            StreamErrorKind::Transport,
            message,
        )));
        AttachOutcome::Lost
    };

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return AttachOutcome::Ended;
        }
        let sent = tokio::time::timeout(
            CONNECT_TIMEOUT,
            send_to_server(auth, url, || {
                http.get(url)
                    .header(reqwest::header::ACCEPT, "text/event-stream")
            }),
        )
        .await;
        let response = match sent {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => {
                failures += 1;
                tracing::info!(target: LOG_TARGET, remote_id, attempt = failures, error = format!("{error:#}"), "Could not reach a cloud turn; retrying");
                if failures > timing.retries {
                    return lost(emit, format!("{error:#}"));
                }
                tokio::time::sleep(timing.backoff * 2u32.pow(failures - 1)).await;
                continue;
            }
            Err(_) => {
                failures += 1;
                tracing::info!(target: LOG_TARGET, remote_id, attempt = failures, "A cloud turn did not answer in time; retrying");
                if failures > timing.retries {
                    return lost(emit, "the server did not answer in time".to_string());
                }
                continue;
            }
        };

        let status = response.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            // Never attached: it ended before we got here. Attached before:
            // it ended while we were reconnecting.
            return if first_dropped.is_some() {
                AttachOutcome::Ended
            } else {
                AttachOutcome::NotRunning
            };
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            tracing::info!(target: LOG_TARGET, remote_id, status = 429, "Too many viewers on a cloud turn");
            emit(SessionEvent::Error(StreamError::new(
                StreamErrorKind::RateLimited,
                "This conversation is already open in several places. Close one, then try again."
                    .to_string(),
            )));
            return AttachOutcome::Busy;
        }
        if !status.is_success() {
            tracing::warn!(target: LOG_TARGET, remote_id, status = status.as_u16(), attempt = failures, "The server refused to share a cloud turn");
            let kind = if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                StreamErrorKind::Auth
            } else {
                StreamErrorKind::ProviderStatus(status.as_u16())
            };
            let message = if status == reqwest::StatusCode::UNAUTHORIZED {
                SIGN_IN_TO_HIVE.to_string()
            } else {
                format!("the server refused to share the running turn ({status})")
            };
            emit(SessionEvent::Error(StreamError::new(kind, message)));
            return AttachOutcome::Lost;
        }

        // What this connection has replayed so far, to line up with what the
        // owner already has.
        let mut seen_text = 0usize;
        let mut seen_other = 0usize;
        let mut frames = SseFrames::default();
        let mut body = response.bytes_stream();
        let mut delivered = false;
        let mut ended = false;
        loop {
            if cancel_flag.load(Ordering::Relaxed) {
                return AttachOutcome::Ended;
            }
            let chunk = match tokio::time::timeout(timing.idle, body.next()).await {
                Ok(Some(Ok(chunk))) => chunk,
                // Closed, failed or quiet: reconnect unless the turn ended.
                Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
            };
            let parsed = match frames.push(&chunk) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return lost(
                        emit,
                        format!(
                            "Stopped following the cloud run: {error}. Reopen the conversation to see it."
                        ),
                    );
                }
            };
            for (name, data) in parsed {
                delivered = true;
                match decode_frame(&name, &data) {
                    Ok(HostedFrame::Attached {
                        started_at_ms,
                        dropped,
                    }) => {
                        match first_dropped {
                            None => {
                                if dropped > 0 && !accept_gap {
                                    return AttachOutcome::NeedsDetail;
                                }
                                first_dropped = Some(dropped);
                            }
                            // The buffer moved on while we were away: the
                            // replay no longer lines up with what was shown.
                            Some(first) if first != dropped => {
                                return lost(
                                    emit,
                                    "Lost track of the cloud run while reconnecting. Reopen the conversation to pick it up again."
                                        .to_string(),
                                );
                            }
                            Some(_) => {}
                        }
                        frame_sink(HostedFrame::Attached {
                            started_at_ms,
                            dropped,
                        });
                    }
                    Ok(HostedFrame::Session(SessionEvent::TurnStarted)) => {}
                    Ok(HostedFrame::Session(SessionEvent::TurnEnded)) => ended = true,
                    Ok(HostedFrame::Session(SessionEvent::Text(text))) => {
                        seen_text += text.chars().count();
                        let new = seen_text.saturating_sub(emitted_text);
                        if new > 0 {
                            let total = text.chars().count();
                            let fresh: String = text.chars().skip(total - new).collect();
                            emitted_text += new;
                            emit(SessionEvent::Text(fresh));
                        }
                    }
                    Ok(HostedFrame::Session(event)) => {
                        seen_other += 1;
                        if seen_other > emitted_other {
                            emitted_other = seen_other;
                            emit(event);
                        }
                    }
                    Ok(HostedFrame::StreamError(error)) | Err(error) => emit(SessionEvent::Error(
                        StreamError::new(StreamErrorKind::Other, error),
                    )),
                    Ok(HostedFrame::Unknown(name)) => {
                        tracing::debug!(%name, "skipping an unknown hosted frame");
                    }
                    Ok(frame) => frame_sink(frame),
                }
            }
            if ended {
                return AttachOutcome::Ended;
            }
        }

        // The connection ended without the turn ending.
        if delivered {
            failures = 0;
        } else {
            failures += 1;
        }
        tracing::info!(target: LOG_TARGET, remote_id, attempt = failures, delivered, "A cloud turn's stream closed before the turn ended; reconnecting");
        if failures > timing.retries {
            return lost(emit, LOST_CONNECTION.to_string());
        }
        tokio::time::sleep(timing.backoff * 2u32.pow(failures.saturating_sub(1))).await;
    }
}
