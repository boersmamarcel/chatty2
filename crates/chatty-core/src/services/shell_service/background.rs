//! Background shell tasks (AGE-2363): a long command runs on its own while
//! the agent keeps working and the user keeps talking to it.
//!
//! A task is a shell of its own — spawned the way the persistent shell is,
//! so the sandbox, the secrets and the login profile are the same — running
//! one command. There are two ways in:
//!
//! * the agent asks for it (`shell_execute` with `background: true`): a new
//!   shell starts for the command and the call returns its task id at once;
//! * the user moves the agent's running foreground command there
//!   ([`ShellSession::detach_foreground`](super::ShellSession::detach_foreground)):
//!   the persistent shell itself becomes the task and the next command
//!   starts a new one.
//!
//! A driver drains the task's output to a file as it settles, so the full
//! output is on disk however long it gets, and the agent reads it, waits for
//! it or stops it through the `background_task` tool. When the task ends on
//! its own (or the user stops it), its owner hears of it through the
//! channel [`BackgroundTasks::enable`] returned, with a short completion
//! note; the owner hands that note to the conversation's mailbox as an
//! `Arrival::Notice`, which delivers it at the running turn's next step —
//! the drain point a steered message uses (AGE-2329) — or starts a
//! continuation turn when no turn runs. No channel (headless, hosted runs,
//! delegated workers) means no background tasks: the flag is ignored and
//! the command runs in the foreground.
//!
//! Stopping a task kills its shell's process group. Every task is stopped
//! when its [`ShellSession`](super::ShellSession) shuts down or is dropped,
//! which is when its conversation closes.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Result, anyhow};
use serde::Serialize;
use tokio::sync::{Notify, mpsc};
use tokio::time::{Duration, Instant};
use tracing::{info, warn};

use super::{ShellProcess, Tap, TapState};

/// How many tasks may run at once in one conversation.
pub const MAX_RUNNING_TASKS: usize = 4;

/// How much of a task's output its completion note carries: the end, where
/// a build or test run says how it went. The rest is in the output file.
pub const NOTE_TAIL_BYTES: usize = 2_048;

/// How much output one `background_task` read returns at most.
pub const READ_CAP_BYTES: usize = 8_192;

/// How much of a task's output its file keeps from the start. Past it only
/// the last [`OVERFLOW_TAIL_BYTES`] are kept (in memory while the command
/// runs), and written after a `[N bytes cut]` line when it ends: a dev
/// server or `yes` cannot fill the disk.
pub const OUTPUT_FILE_CAP_BYTES: u64 = 16 * 1024 * 1024;

/// How much of the output past [`OUTPUT_FILE_CAP_BYTES`] is kept: the end,
/// where a build says how it went.
pub const OVERFLOW_TAIL_BYTES: usize = 64 * 1024;

/// How often a running task's output is drained.
const POLL: Duration = Duration::from_millis(200);

/// What a completion note starts with: the model reads it as a message from
/// the harness, not as something the user typed.
pub const BACKGROUND_NOTE_PREFIX: &str = "[Background task ";

/// Where a task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum TaskStatus {
    Running,
    /// The command ended with this exit code.
    Exited {
        exit_code: i32,
    },
    /// Stopped (killed) before it ended.
    Stopped,
}

/// Who stopped a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopBy {
    /// The agent, through `background_task`: its tool result says so, so no
    /// note follows.
    Agent,
    /// The user (a stop button, a key): the agent is told by a note.
    User,
    /// The conversation closed: nobody is left to tell.
    Closed,
}

/// One task as a view or a tool result shows it.
#[derive(Debug, Clone, Serialize)]
pub struct TaskInfo {
    pub id: String,
    pub command: String,
    #[serde(flatten)]
    pub status: TaskStatus,
    /// How long it has run, or ran.
    pub seconds: u64,
    /// Output bytes so far.
    pub output_bytes: u64,
    /// The full output, on disk.
    pub output_file: String,
}

/// What a task's owner hears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundEvent {
    /// A task started or was stopped: a view refreshes.
    Changed,
    /// A task ended; `note` is what the agent is told.
    Finished { task_id: String, note: String },
}

/// Output read from a task.
#[derive(Debug, Clone, Serialize)]
pub struct TaskOutput {
    #[serde(flatten)]
    pub task: TaskInfo,
    /// Where `output` starts in the full output.
    pub offset: u64,
    pub output: String,
    /// More output follows `output` (pass `offset` + its length to read on).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
}

struct Task {
    id: String,
    command: String,
    started: Instant,
    ended: Option<Instant>,
    status: TaskStatus,
    log: PathBuf,
    /// Bytes written to `log`.
    logged: u64,
    /// Bytes the command printed so far (drained ones).
    produced: u64,
    /// The end of the output past the file's cap, kept until the task ends
    /// (at most [`OVERFLOW_TAIL_BYTES`]).
    overflow: String,
    /// Bytes dropped between the file's cap and `overflow`.
    cut: u64,
    /// [`BackgroundTasks::finish`] ran: the end is recorded and the
    /// overflow is in the file.
    finished: bool,
    tap: Arc<Tap>,
    /// The shell, until it is stopped; dropping it removes its private dir.
    process: Option<ShellProcess>,
    stopped_by: Option<StopBy>,
    /// `background_task wait` calls in progress: the waiter reports the
    /// end, so no note follows.
    waiters: usize,
}

impl Task {
    fn info(&self) -> TaskInfo {
        let until = self.ended.unwrap_or_else(Instant::now);
        TaskInfo {
            id: self.id.clone(),
            command: self.command.clone(),
            status: self.status,
            seconds: until.duration_since(self.started).as_secs(),
            output_bytes: self.produced + self.live_text().len() as u64,
            output_file: self.log.to_string_lossy().into_owned(),
        }
    }

    /// The output past the file's end, as a read sees it: the overflow
    /// (after its `[N bytes cut]` line) until the task is finished, then
    /// what the driver has not drained yet.
    fn pending_text(&self) -> String {
        let mut text = String::new();
        if !self.finished {
            text.push_str(&overflow_section(self.cut, &self.overflow));
        }
        text.push_str(&self.live_text());
        text
    }

    /// Output the driver has not drained yet (the lines the cursor can
    /// still reach), while the command runs.
    fn live_text(&self) -> String {
        if self.status != TaskStatus::Running {
            return String::new();
        }
        let state = self.tap.lock();
        if state.command.as_ref().is_some_and(|c| c.capturing) {
            state.scanner.text().text()
        } else {
            String::new()
        }
    }
}

#[derive(Default)]
struct Inner {
    tasks: std::sync::Mutex<Vec<Task>>,
    next_id: AtomicU64,
    sink: std::sync::Mutex<Option<mpsc::UnboundedSender<BackgroundEvent>>>,
    /// Private directory holding the tasks' output files.
    dir: std::sync::Mutex<Option<tempfile::TempDir>>,
    /// Woken when a task ends.
    ended: Notify,
    /// Tests: the file cap instead of [`OUTPUT_FILE_CAP_BYTES`] (0 = it).
    log_cap: AtomicU64,
}

/// A conversation's background tasks. A clone shares them.
#[derive(Clone, Default)]
pub(crate) struct BackgroundTasks(Arc<Inner>);

impl BackgroundTasks {
    fn tasks(&self) -> std::sync::MutexGuard<'_, Vec<Task>> {
        self.0.tasks.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sink(&self) -> std::sync::MutexGuard<'_, Option<mpsc::UnboundedSender<BackgroundEvent>>> {
        self.0.sink.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Turn background tasks on: the owner reads what happens to them from
    /// the receiver. A second call replaces the first one's channel.
    pub(crate) fn enable(&self) -> mpsc::UnboundedReceiver<BackgroundEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.sink() = Some(tx);
        rx
    }

    /// Whether someone listens: only then can a task's end reach the agent.
    pub(crate) fn available(&self) -> bool {
        self.sink().as_ref().is_some_and(|tx| !tx.is_closed())
    }

    fn emit(&self, event: BackgroundEvent) {
        if let Some(tx) = self.sink().as_ref()
            && tx.send(event).is_err()
        {
            warn!("Nobody listens for background tasks any more");
        }
    }

    fn log_cap(&self) -> u64 {
        match self.0.log_cap.load(Ordering::Relaxed) {
            0 => OUTPUT_FILE_CAP_BYTES,
            cap => cap,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_log_cap(&self, cap: u64) {
        self.0.log_cap.store(cap, Ordering::Relaxed);
    }

    pub(crate) fn running(&self) -> usize {
        self.tasks()
            .iter()
            .filter(|t| t.status == TaskStatus::Running)
            .count()
    }

    /// Refuse a new task past [`MAX_RUNNING_TASKS`].
    pub(crate) fn check_room(&self) -> Result<()> {
        if self.running() >= MAX_RUNNING_TASKS {
            return Err(anyhow!(
                "{MAX_RUNNING_TASKS} background tasks are already running in this conversation; \
                 stop one (background_task action \"stop\") or wait for one to end first"
            ));
        }
        Ok(())
    }

    /// Every task, oldest first.
    pub(crate) fn list(&self) -> Vec<TaskInfo> {
        self.tasks().iter().map(Task::info).collect()
    }

    /// A new, empty output file for task `id` in the tasks' private
    /// directory.
    fn new_log(&self, id: &str) -> Result<PathBuf> {
        let mut dir = self.0.dir.lock().unwrap_or_else(|e| e.into_inner());
        if dir.is_none() {
            let created = tempfile::Builder::new()
                .prefix("chatty-background-")
                .tempdir()
                .map_err(|e| anyhow!("Failed to create the output directory: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(created.path(), std::fs::Permissions::from_mode(0o700))?;
            }
            *dir = Some(created);
        }
        let path = dir
            .as_ref()
            .expect("created above")
            .path()
            .join(format!("{id}.log"));
        super::write_private(&path, b"")?;
        Ok(path)
    }

    /// Take `process`, which runs `command` (its start mark may not have
    /// been seen yet), as a new task, and start draining it. Takes no lock
    /// on the shell's tap: a command waiting for the foreground slot holds
    /// it while it asks for the slot.
    pub(crate) fn adopt(&self, process: ShellProcess, command: &str) -> TaskInfo {
        let id = self.next_id();
        self.adopt_as(id, process, command)
    }

    /// The id the next task gets.
    pub(crate) fn next_id(&self) -> String {
        let n = self.0.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("bg-{n}")
    }

    /// [`Self::adopt`] under an id from [`Self::next_id`].
    pub(crate) fn adopt_as(&self, id: String, process: ShellProcess, command: &str) -> TaskInfo {
        let log = self.new_log(&id).unwrap_or_else(|e| {
            warn!(task = %id, error = %e, "No output file for a background task");
            PathBuf::new()
        });
        let tap = Arc::clone(&process.tap);
        let info = TaskInfo {
            id: id.clone(),
            command: command.to_string(),
            status: TaskStatus::Running,
            seconds: 0,
            output_bytes: 0,
            output_file: log.to_string_lossy().into_owned(),
        };
        self.tasks().push(Task {
            id: id.clone(),
            command: command.to_string(),
            started: Instant::now(),
            ended: None,
            status: TaskStatus::Running,
            log,
            logged: 0,
            produced: 0,
            overflow: String::new(),
            cut: 0,
            finished: false,
            tap: Arc::clone(&tap),
            process: Some(process),
            stopped_by: None,
            waiters: 0,
        });
        info!(task = %id, command, "Background task started");
        let tasks = self.clone();
        tokio::spawn(async move { tasks.drive(id, tap).await });
        self.emit(BackgroundEvent::Changed);
        info
    }

    /// Drain `id`'s output to its file until its command ends or its shell
    /// is gone, then finish it.
    async fn drive(self, id: String, tap: Arc<Tap>) {
        loop {
            let (chunk, end) = drain(&mut tap.lock());
            if !chunk.is_empty() {
                self.append(&id, &chunk);
            }
            if let Some(exit_code) = end {
                self.finish(&id, exit_code);
                return;
            }
            let notified = tap.changed.notified();
            let _ = tokio::time::timeout(POLL, notified).await;
        }
    }

    /// Add `chunk` to `id`'s output: to its file up to the cap, past it to
    /// the overflow tail.
    fn append(&self, id: &str, chunk: &str) {
        let cap = self.log_cap();
        let mut tasks = self.tasks();
        let Some(task) = tasks.iter_mut().find(|t| t.id == id) else {
            return;
        };
        task.produced += chunk.len() as u64;
        let spilled = task.cut > 0 || !task.overflow.is_empty();
        let room = if spilled {
            0
        } else {
            cap.saturating_sub(task.logged) as usize
        };
        let (head, rest) = if chunk.len() <= room {
            (chunk, "")
        } else {
            chunk.split_at(chunk.floor_char_boundary(room))
        };
        if !head.is_empty() {
            write_to(task, head);
        }
        if !rest.is_empty() {
            task.overflow.push_str(rest);
            if task.overflow.len() > OVERFLOW_TAIL_BYTES {
                let at = task
                    .overflow
                    .ceil_char_boundary(task.overflow.len() - OVERFLOW_TAIL_BYTES);
                task.overflow.drain(..at);
                task.cut += at as u64;
            }
        }
    }

    fn finish(&self, id: &str, exit_code: i32) {
        let (note, info) = {
            let mut tasks = self.tasks();
            let Some(task) = tasks.iter_mut().find(|t| t.id == id) else {
                return;
            };
            task.ended = Some(Instant::now());
            task.status = match task.stopped_by {
                Some(_) => TaskStatus::Stopped,
                None => TaskStatus::Exited { exit_code },
            };
            // The output past the cap goes to the file's end now.
            let overflow = overflow_section(task.cut, &std::mem::take(&mut task.overflow));
            if !overflow.is_empty() {
                write_to(task, &overflow);
            }
            task.finished = true;
            if let Some(process) = task.process.take() {
                // The command ended; its shell goes with it.
                process.kill();
            }
            let info = task.info();
            let tell = task.waiters == 0 && matches!(task.stopped_by, None | Some(StopBy::User));
            (
                tell.then(|| completion_note(&info, &tail(&task.log, NOTE_TAIL_BYTES))),
                info,
            )
        };
        info!(task = %id, status = ?info.status, seconds = info.seconds, "Background task ended");
        self.0.ended.notify_waiters();
        match note {
            Some(note) => self.emit(BackgroundEvent::Finished {
                task_id: id.to_string(),
                note,
            }),
            None => self.emit(BackgroundEvent::Changed),
        }
    }

    /// Stop `id`: kill its shell's process group. The driver finishes it.
    pub(crate) fn stop(&self, id: &str, by: StopBy) -> Result<TaskInfo> {
        let mut tasks = self.tasks();
        let task = tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| unknown_task(id))?;
        if task.status == TaskStatus::Running {
            task.stopped_by.get_or_insert(by);
            if let Some(process) = task.process.take() {
                process.kill();
            }
            // Read as stopped from now on; the driver records the end.
            task.status = TaskStatus::Stopped;
            task.ended = Some(Instant::now());
        }
        Ok(task.info())
    }

    /// Stop every running task (the conversation closes).
    pub(crate) fn stop_all(&self) {
        let ids: Vec<String> = self
            .tasks()
            .iter()
            .filter(|t| t.status == TaskStatus::Running)
            .map(|t| t.id.clone())
            .collect();
        for id in ids {
            let _ = self.stop(&id, StopBy::Closed);
        }
    }

    /// Wait up to `timeout` for `id` to end; the task as it is then. While
    /// a wait runs, the waiter reports the end, so no note is sent; a wait
    /// that is dropped (a cancelled turn) or times out hands that back.
    pub(crate) async fn wait(&self, id: &str, timeout: Duration) -> Result<TaskInfo> {
        let deadline = Instant::now() + timeout;
        let mut waiter = Waiter::new(self, id)?;
        loop {
            let ended = self.0.ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if let Some(info) = waiter.release_if(|task| task.finished) {
                return info;
            }
            if tokio::time::timeout_at(deadline, ended).await.is_err() {
                // Read and let go under one lock: a task that ends just
                // now either is seen ended here or sends its note.
                return waiter
                    .release_if(|_| true)
                    .expect("released unconditionally");
            }
        }
    }

    /// Up to [`READ_CAP_BYTES`] of `id`'s output: from `offset`, or its
    /// last bytes when `offset` is `None`. Reads only that page of the
    /// file.
    pub(crate) fn output(&self, id: &str, offset: Option<u64>) -> Result<TaskOutput> {
        let (task, logged, pending) = {
            let tasks = self.tasks();
            let task = tasks
                .iter()
                .find(|t| t.id == id)
                .ok_or_else(|| unknown_task(id))?;
            (task.info(), task.logged, task.pending_text())
        };
        let total = logged + pending.len() as u64;
        let start = match offset {
            Some(offset) => offset.min(total),
            None => total.saturating_sub(READ_CAP_BYTES as u64),
        };
        let end = (start + READ_CAP_BYTES as u64).min(total);
        let mut bytes = Vec::with_capacity((end - start) as usize);
        if start < logged {
            let path = std::path::Path::new(&task.output_file);
            let mut file = std::fs::File::open(path)
                .map_err(|e| anyhow!("Failed to open {}: {e}", path.display()))?;
            file.seek(SeekFrom::Start(start))?;
            file.take(end.min(logged) - start).read_to_end(&mut bytes)?;
        }
        if end > logged {
            let from = (start.max(logged) - logged) as usize;
            bytes.extend_from_slice(&pending.as_bytes()[from..(end - logged) as usize]);
        }
        // Whole characters only: skip a cut one at the start, leave one cut
        // at the end for the next page.
        let lead = if start > 0 {
            bytes
                .iter()
                .take(3)
                .take_while(|b| (**b & 0xC0) == 0x80)
                .count()
        } else {
            0
        };
        let bytes = &bytes[lead..];
        let valid = match std::str::from_utf8(bytes) {
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            _ => bytes.len(),
        };
        let offset = start + lead as u64;
        Ok(TaskOutput {
            task,
            offset,
            output: String::from_utf8_lossy(&bytes[..valid]).into_owned(),
            more: offset + (valid as u64) < total,
        })
    }
}

/// What the tap holds of the task's command now: output to append, and its
/// exit code once it ended (or its shell did).
fn drain(state: &mut TapState) -> (String, Option<i32>) {
    let capturing = state.command.as_ref().is_some_and(|c| c.capturing);
    if let Some((output, exit_code)) = state.command.as_mut().and_then(|c| c.done.take()) {
        return (output, Some(exit_code));
    }
    if let Some(exit_code) = state.exited {
        let output = if capturing {
            state.scanner.text_mut().take()
        } else {
            String::new()
        };
        return (output, Some(exit_code));
    }
    if capturing {
        (state.scanner.text_mut().take_settled(), None)
    } else {
        (String::new(), None)
    }
}

/// A `background_task wait` in progress on one task: counted in its
/// `waiters` until released, also when the wait is dropped (AGE-2363). A
/// dropped wait on a task that already ended sends the note the wait would
/// have reported.
struct Waiter<'a> {
    tasks: &'a BackgroundTasks,
    id: &'a str,
    armed: bool,
}

impl<'a> Waiter<'a> {
    fn new(tasks: &'a BackgroundTasks, id: &'a str) -> Result<Self> {
        tasks
            .tasks()
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| unknown_task(id))?
            .waiters += 1;
        Ok(Self {
            tasks,
            id,
            armed: true,
        })
    }

    /// When `done` holds for the task: stop waiting and return it as it is,
    /// both under one lock.
    fn release_if(&mut self, done: impl Fn(&Task) -> bool) -> Option<Result<TaskInfo>> {
        let mut tasks = self.tasks.tasks();
        let Some(task) = tasks.iter_mut().find(|t| t.id == self.id) else {
            self.armed = false;
            return Some(Err(unknown_task(self.id)));
        };
        if !done(task) {
            return None;
        }
        task.waiters = task.waiters.saturating_sub(1);
        self.armed = false;
        Some(Ok(task.info()))
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let note = {
            let mut tasks = self.tasks.tasks();
            let Some(task) = tasks.iter_mut().find(|t| t.id == self.id) else {
                return;
            };
            task.waiters = task.waiters.saturating_sub(1);
            // It ended while this wait was to report it: nobody will now.
            let untold = task.finished
                && task.waiters == 0
                && matches!(task.stopped_by, None | Some(StopBy::User));
            untold.then(|| completion_note(&task.info(), &tail(&task.log, NOTE_TAIL_BYTES)))
        };
        if let Some(note) = note {
            self.tasks.emit(BackgroundEvent::Finished {
                task_id: self.id.to_string(),
                note,
            });
        }
    }
}

/// Append `text` to `task`'s output file.
fn write_to(task: &mut Task, text: &str) {
    let written = std::fs::OpenOptions::new()
        .append(true)
        .open(&task.log)
        .and_then(|mut file| file.write_all(text.as_bytes()));
    match written {
        Ok(()) => task.logged += text.len() as u64,
        Err(e) => {
            warn!(task = %task.id, error = %e, "Could not write a background task's output")
        }
    }
}

/// The output past the file's cap as the file ends with it: a line saying
/// how much was cut, then the kept end.
fn overflow_section(cut: u64, overflow: &str) -> String {
    if cut == 0 {
        return overflow.to_string();
    }
    format!("\n[{cut} bytes cut]\n{overflow}")
}

fn unknown_task(id: &str) -> anyhow::Error {
    anyhow!("no background task \"{id}\" in this conversation")
}

fn read_from(path: &std::path::Path, offset: u64) -> Result<String> {
    let mut file =
        std::fs::File::open(path).map_err(|e| anyhow!("Failed to open {}: {e}", path.display()))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last `max` bytes of the file at `path` (whole characters), and how
/// many bytes came before them.
fn tail(path: &std::path::Path, max: usize) -> (String, u64) {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let from = len.saturating_sub(max as u64);
    let text = read_from(path, from).unwrap_or_default();
    // A cut through a character reads as a replacement character: drop it.
    let text = text.trim_start_matches('\u{fffd}').to_string();
    (text, from)
}

/// The note a task's end leaves for the agent: which task, how it ended,
/// the tail of its output, and where the rest is.
pub(crate) fn completion_note(task: &TaskInfo, (tail, before): &(String, u64)) -> String {
    let how = match task.status {
        TaskStatus::Exited { exit_code } => format!("exited with code {exit_code}"),
        TaskStatus::Stopped => "was stopped by the user".to_string(),
        TaskStatus::Running => "is still running".to_string(),
    };
    let mut note = format!(
        "{BACKGROUND_NOTE_PREFIX}{} {how} after {}s]\nCommand: {}\n",
        task.id, task.seconds, task.command
    );
    let tail = tail.trim_end();
    if tail.is_empty() {
        note.push_str("It printed nothing.");
    } else {
        if *before > 0 {
            note.push_str(&format!(
                "Last output ({before} earlier bytes cut; the output is in {} — up to its \
                 first {} MiB and its end — read it with background_task action \"output\" \
                 and an offset):\n",
                task.output_file,
                OUTPUT_FILE_CAP_BYTES / (1024 * 1024)
            ));
        } else {
            note.push_str("Output:\n");
        }
        note.push_str(tail);
    }
    note
}
