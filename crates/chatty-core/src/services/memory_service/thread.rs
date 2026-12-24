use super::*;

/// Runs on the dedicated memory thread. All Memvid operations happen here,
/// ensuring tantivy's lexical index state is always on the same OS thread.
#[cfg(feature = "memory")]
pub(super) fn run_memory_thread(
    path: PathBuf,
    mut cmd_rx: mpsc::Receiver<MemoryCommand>,
    init_tx: oneshot::Sender<Result<Vec<String>>>,
) {
    // Phase 1: Open/create + enable lex — all on this thread
    // Declared first, so it is released last.
    let _claim = match claim_memory_file(&path) {
        Ok(claim) => claim,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    let mut notices = Vec::new();
    let mut memvid = match init_memvid(&path, &mut notices) {
        Ok(m) => {
            let _ = init_tx.send(Ok(notices));
            m
        }
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    // What a rewrite (delete, purge) has to restore on the new file.
    let mut vec_state = VecState::default();

    // Phase 2: Process commands until all senders are dropped
    while let Some(cmd) = cmd_rx.blocking_recv() {
        match cmd {
            MemoryCommand::Search {
                query,
                top_k,
                reply,
            } => {
                let result = handle_search(&mut memvid, &query, top_k);
                let _ = reply.send(result);
            }
            MemoryCommand::Remember {
                content,
                title,
                tags,
                reply,
            } => {
                let (store, result) = write_with_recovery(memvid, &path, &content, |m| {
                    handle_remember(m, &content, title.as_deref(), &tags)
                });
                let _ = reply.send(result);
                match store {
                    Some(m) => memvid = m,
                    None => break,
                }
            }
            MemoryCommand::RememberWithEmbedding {
                content,
                embedding,
                title,
                tags,
                reply,
            } => {
                let (store, result) = write_with_recovery(memvid, &path, &content, |m| {
                    handle_remember_with_embedding(
                        m,
                        &content,
                        embedding.clone(),
                        title.as_deref(),
                        &tags,
                    )
                });
                let _ = reply.send(result);
                match store {
                    Some(m) => memvid = m,
                    None => break,
                }
            }
            MemoryCommand::EnableVec { reply } => {
                let result = memvid
                    .enable_vec()
                    .context("Failed to enable vector search");
                if result.is_ok() {
                    vec_state.enabled = true;
                }
                let _ = reply.send(result);
            }
            MemoryCommand::SetVecModel { model, reply } => {
                let result = memvid
                    .set_vec_model(&model)
                    .context("Failed to set vector model");
                if result.is_ok() {
                    vec_state.model = Some(model);
                }
                let _ = reply.send(result);
            }
            MemoryCommand::SearchVec {
                query_embedding,
                limit,
                reply,
            } => {
                let result = handle_search_vec(&mut memvid, &query_embedding, limit);
                let _ = reply.send(result);
            }
            MemoryCommand::Clear { reply } => {
                let (store, result) = rewrite_store(memvid, &path, Rewrite::Empty, &mut vec_state);
                let _ = reply.send(result);
                match store {
                    Some(m) => memvid = m,
                    None => break,
                }
            }
            MemoryCommand::Stats { reply } => {
                let result = handle_stats(&mut memvid, &path);
                let _ = reply.send(result);
            }
            MemoryCommand::List {
                query,
                limit,
                reply,
            } => {
                let result = if query.is_empty() {
                    handle_list_all(&mut memvid, limit)
                } else {
                    handle_search(&mut memvid, &query, limit)
                };
                let _ = reply.send(result);
            }
            MemoryCommand::Delete { frame_id, reply } => {
                let (store, result) =
                    rewrite_store(memvid, &path, Rewrite::Without(frame_id), &mut vec_state);
                let _ = reply.send(result);
                match store {
                    Some(m) => memvid = m,
                    None => break,
                }
            }
            MemoryCommand::DeleteChecked {
                frame_id,
                expected_text,
                reply,
            } => {
                let needle = expected_text.trim_matches(|c: char| c == '…' || c == '.' || c == ' ');
                let matches = !needle.is_empty()
                    && read_live_frame(&mut memvid, frame_id)
                        .is_some_and(|f| f.text.contains(needle));
                if !matches {
                    let _ = reply.send(Err(anyhow::anyhow!(
                        "Memory changed since it was listed; reload and try again"
                    )));
                } else {
                    let (store, result) =
                        rewrite_store(memvid, &path, Rewrite::Without(frame_id), &mut vec_state);
                    let _ = reply.send(result);
                    match store {
                        Some(m) => memvid = m,
                        None => break,
                    }
                }
            }
            MemoryCommand::DeleteByEntryId { id, reply } => {
                match handle_find_by_tag(&mut memvid, ID_TAG, &id) {
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                    Ok(None) => {
                        let _ = reply.send(Ok(false));
                    }
                    Ok(Some(frame)) => {
                        let (store, result) = rewrite_store(
                            memvid,
                            &path,
                            Rewrite::Without(frame.frame_id),
                            &mut vec_state,
                        );
                        let _ = reply.send(result.map(|()| true));
                        match store {
                            Some(m) => memvid = m,
                            None => break,
                        }
                    }
                }
            }
            MemoryCommand::ListFrames {
                offset,
                limit,
                reply,
            } => {
                let _ = reply.send(handle_list_frames(&mut memvid, offset, limit));
            }
            MemoryCommand::ReadFrame { frame_id, reply } => {
                let _ = reply.send(Ok(read_live_frame(&mut memvid, frame_id)));
            }
            MemoryCommand::FindByTag { key, value, reply } => {
                let _ = reply.send(handle_find_by_tag(&mut memvid, &key, &value));
            }
        }
    }

    info!("Memory thread shutting down");
}

/// Without the `memory` feature there is no store: opening fails, so callers
/// run as they do when the memory file cannot be opened.
#[cfg(not(feature = "memory"))]
pub(super) fn run_memory_thread(
    _path: PathBuf,
    _cmd_rx: mpsc::Receiver<MemoryCommand>,
    init_tx: oneshot::Sender<Result<Vec<String>>>,
) {
    let _ = init_tx.send(Err(anyhow::anyhow!(
        "agent memory is not compiled in (feature `memory`)"
    )));
}
