use super::*;

/// Vector-index state of the open store, kept so a rewrite can restore it.
#[cfg(feature = "memory")]
#[derive(Debug, Default)]
pub(super) struct VecState {
    pub(super) enabled: bool,
    pub(super) model: Option<String>,
}

/// What a rewrite of the store keeps.
#[cfg(feature = "memory")]
pub(super) enum Rewrite {
    /// Every live entry except this frame.
    Without(u64),
    /// Nothing: a fresh empty store.
    Empty,
}

/// Where the new store is built, next to the real one so the final rename
/// stays on one filesystem.
#[cfg(feature = "memory")]
fn rewrite_path(path: &Path) -> PathBuf {
    path.with_extension("mv2.rewrite")
}

/// Replace the store by a new file that holds `mode`'s entries, so the dropped
/// entries leave no bytes behind (delete and purge, AGE-2307).
///
/// memvid's `delete_frame` appends a tombstone that copies the title, and its
/// `vacuum` does not shrink the file, so neither forgets. Instead a new `.mv2`
/// is built next to the old one from every kept entry (text, title, tags
/// including the `chatty.` ones, timestamp and embedding), flushed, and
/// renamed over the old file. An old entry without a `chatty.id` tag (written
/// before the `MemoryStore` trait) gets a new UUID and the default `chatty.`
/// tags on the way.
///
/// On failure before the rename, the old file is untouched and its handle is
/// returned. Returns `None` for the handle only when no store could be opened
/// at all; the memory thread then stops.
#[cfg(feature = "memory")]
pub(super) fn rewrite_store(
    mut memvid: Memvid,
    path: &Path,
    mode: Rewrite,
    vec: &mut VecState,
) -> (Option<Memvid>, Result<()>) {
    let tmp = rewrite_path(path);
    // Building commits a new file, so it can lose the tantivy lock race too
    // (AGE-1637); a retry starts from a clean temporary file.
    let built = retry_on_writer_lock_race(path, || build_rewrite(&mut memvid, &tmp, &mode, vec));
    if let Err(e) = built {
        let _ = std::fs::remove_file(&tmp);
        return (Some(memvid), Err(e));
    }
    // Release the old handle (and, on Windows, its hold on the file) first.
    drop(memvid);

    let swapped = std::fs::rename(&tmp, path)
        .with_context(|| format!("Failed to move {} over {}", tmp.display(), path.display()))
        .and_then(|()| sync_dir(path));
    if let Err(e) = swapped {
        let _ = std::fs::remove_file(&tmp);
        // If the rename failed, this reopens the old file; if only the
        // directory sync failed, the rename went through and it is the new
        // file. Either way the vector index must be enabled again.
        return match retry_on_writer_lock_race(path, || open_memvid(path)) {
            Ok(mut m) => {
                let e = match restore_vec(&mut m, vec) {
                    Ok(()) => e,
                    Err(r) => e.context(format!("and restoring vector search failed: {r:#}")),
                };
                (Some(m), Err(e))
            }
            Err(reopen) => (
                None,
                Err(e.context(format!("and reopening failed: {reopen:#}"))),
            ),
        };
    }

    // A copy left by an interrupted open still holds the old content.
    let _ = std::fs::remove_file(path.with_extension("mv2.open-backup"));

    match retry_on_writer_lock_race(path, || open_memvid(path)) {
        Ok(mut m) => {
            if let Rewrite::Empty = mode {
                // A purge also lets the user switch embedding models.
                vec.model = None;
            }
            let restored = restore_vec(&mut m, vec);
            (Some(m), restored)
        }
        Err(e) => (
            None,
            Err(e.context("Rewritten memory store could not be reopened")),
        ),
    }
}

/// Enable the vector index again on a reopened file, and bind its model.
#[cfg(feature = "memory")]
fn restore_vec(memvid: &mut Memvid, vec: &VecState) -> Result<()> {
    if vec.enabled {
        memvid
            .enable_vec()
            .context("Failed to enable vector search")?;
        if let Some(model) = &vec.model {
            memvid
                .set_vec_model(model)
                .context("Failed to set vector model")?;
        }
    }
    Ok(())
}

/// Flush the directory entry of a renamed file (a no-op where unsupported).
#[cfg(feature = "memory")]
fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .context("Failed to flush the memory directory")?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Build the new store at `tmp` from `old`, committed and flushed.
#[cfg(feature = "memory")]
fn build_rewrite(old: &mut Memvid, tmp: &Path, mode: &Rewrite, vec: &VecState) -> Result<()> {
    if let Rewrite::Without(frame_id) = mode
        && read_live_frame(old, *frame_id).is_none()
    {
        anyhow::bail!("No live memory frame {frame_id}");
    }
    if tmp.exists() {
        std::fs::remove_file(tmp).context("Failed to remove a stale temporary memory file")?;
    }

    let mut fresh = Memvid::create(tmp).context("Failed to create the new memory file")?;
    fresh
        .enable_lex()
        .context("Failed to enable lexical search on the new memory file")?;
    let mut vec_on = false;
    let mut enable_vec = |fresh: &mut Memvid| -> Result<()> {
        if !vec_on {
            let state = VecState {
                enabled: true,
                model: match mode {
                    Rewrite::Without(_) => vec.model.clone(),
                    Rewrite::Empty => None,
                },
            };
            restore_vec(fresh, &state)?;
            vec_on = true;
        }
        Ok(())
    };
    if vec.enabled {
        enable_vec(&mut fresh)?;
    }

    if let Rewrite::Without(skip) = mode {
        // Read every kept entry first, so the new file's WAL can be sized once.
        let mut kept = Vec::new();
        for frame_id in 0..old.frame_count() as u64 {
            if frame_id == *skip {
                continue;
            }
            let Some(mut frame) = read_live_frame(old, frame_id) else {
                continue;
            };
            let embedding = old
                .frame_embedding(frame_id)
                .with_context(|| format!("Failed to read the embedding of frame {frame_id}"))?;
            add_legacy_tags(&mut frame);
            kept.push((frame, embedding));
        }

        // One batch: no fsync and no checkpoint per entry (a put costs a
        // fsync otherwise, which adds up over thousands of entries). The new
        // file is flushed as a whole below, and thrown away if anything fails.
        let wal_bytes: usize = kept
            .iter()
            .map(|(f, e)| {
                let tags: usize = f.tags.iter().map(|(k, v)| k.len() + v.len()).sum();
                2 * (f.text.len() + f.title.as_ref().map_or(0, String::len) + tags + 1024)
                    + e.as_ref().map_or(0, |e| e.len() * 4)
            })
            .sum();
        fresh
            .begin_batch(PutManyOpts {
                skip_sync: true,
                wal_pre_size_bytes: wal_bytes as u64,
                ..PutManyOpts::default()
            })
            .context("Failed to start the batch on the new memory file")?;
        for (frame, embedding) in kept {
            let mut opts = remember_put_options(&frame.text, frame.title.as_deref(), &frame.tags);
            opts.timestamp = Some(frame.timestamp);
            // The triplet extraction `remember` leaves on costs about 0.2 s per
            // entry and only derives memory cards from the text; a rewrite of
            // thousands of entries would take minutes.
            opts.extract_triplets = false;
            match embedding {
                Some(embedding) => {
                    enable_vec(&mut fresh)?;
                    fresh
                        .put_with_embedding_and_options(frame.text.as_bytes(), embedding, opts)
                        .context("Failed to copy a memory with its embedding")?;
                }
                None => {
                    fresh
                        .put_bytes_with_options(frame.text.as_bytes(), opts)
                        .context("Failed to copy a memory")?;
                }
            }
        }
        fresh
            .end_batch()
            .context("Failed to end the batch on the new memory file")?;
    }
    fresh
        .commit()
        .context("Failed to commit the new memory file")?;
    drop(fresh);

    std::fs::File::open(tmp)
        .and_then(|f| f.sync_all())
        .context("Failed to flush the new memory file")?;
    Ok(())
}
