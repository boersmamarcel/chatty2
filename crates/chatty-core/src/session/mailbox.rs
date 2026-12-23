//! What happens to a message sent while a turn is running (AGE-482).
//!
//! Every surface used to refuse it: the session bails with "a turn is
//! already running", the composers hide Send, the TUI ignores Enter. The
//! only thing that queued was the loop's own protocol follow-up, one slot,
//! first wins — and that slot existed three times. The mailbox is the one
//! queue that replaces them.
//!
//! # A pure state machine
//!
//! The mailbox does no I/O, spawns nothing and never touches the session.
//! Its owner — the TUI engine, the headless runner, the desktop controller —
//! feeds it two things, an [`Arrival`] and a [`TurnEnd`], and executes the
//! [`Decision`] it gets back with the verbs it already has: start a turn,
//! cancel a turn. That is what lets one implementation serve a gpui entity
//! and a tokio engine alike, and what lets the rules be tested as a table.
//!
//! It is generic over the message `M` because each owner queues *what it
//! sends*, not a prepared `TurnInput`: the display work a send does (the
//! user bubble, the paste expansion) belongs at dispatch time, not at
//! arrival.
//!
//! # The rules
//!
//! | Arrival | Idle | Running |
//! | -- | -- | -- |
//! | `Message` | dispatch | append; `MailboxFull` past the cap |
//! | `Interrupt` | dispatch | push front, clear the hold, cancel |
//! | `Stop` | nothing | set the hold, cancel; nothing fires on turn end |
//! | `FollowUp` | dispatch | front, one slot; a second is refused |
//! | `Withdraw` | remove | remove; `AlreadyDelivered` once the turn took it |
//! | `Steer` | as `Message` | append and offer to the turn (see Steer) |
//! | `Flush` | dispatch the front | clear the hold, cancel; the queue drains |
//! | `Notice` | dispatch, or wait behind a held queue | as `Steer`, never refused |
//!
//! When the turn ends: `Completed` pops the front unless held; `Cancelled`
//! pops the front only when an `Interrupt` asked for the cancel, otherwise
//! holds; `Error` holds — four queued turns must not run into the same
//! provider failure. *Held* means the queue stays visible and nothing
//! fires. Resume is not a verb: the next `Message` while idle clears the
//! hold, dispatches the queue's front and appends itself.
//!
//! Answers to clarifications and approvals are not mailbox traffic; they
//! keep their own paths.
//!
//! # Steer (AGE-2329)
//!
//! A `Steer` while running is queued like a `Message` *and* offered to the
//! running turn through the mailbox's [`SteerInbox`]: the turn claims it at
//! its next boundary (after the current tool calls return, before the next
//! model call) and sends it there as a user message. Claimed is *landed*: it
//! can no longer be withdrawn, and the owner takes it out of the queue with
//! [`Mailbox::take_landed`] when the turn reports it delivered
//! (`SessionEvent::SteerDelivered`). What the turn never claimed — it ended
//! first, it was its last model call, or it cannot take a steer — is an
//! ordinary queued message when the turn ends, and runs as the next turn.
//! `Interrupt` and `Stop` withdraw the offer: nothing lands in a turn that
//! is being cancelled. Idle, a `Steer` is a `Message`.
//!
//! # Notice (AGE-2363)
//!
//! A `Notice` is the harness telling the agent something happened — a
//! background command ended — rather than the user typing. It takes the
//! steer path: offered to the running turn, it lands at the turn's next
//! step, and when the turn ends first it runs as the next turn, so the agent
//! hears of it exactly once and never not at all. Unlike a message it is
//! never refused for a full queue, and its entry is marked `notice` so an
//! owner shows it as a note, not as the user's bubble. Idle, it starts a
//! turn, unless the queue is held: then it waits there like the rest.
//! [`Mailbox::park`] queues one for an owner that cannot start a turn for
//! the conversation now (the desktop, for a conversation off screen).
//! Notices start at most [`MAX_NOTICE_TURNS`] turns in a row with no
//! message from the user in between; past that a notice waits in the queue
//! until the user sends ([`Mailbox::notice_waits_for_user`]), so a run of
//! background commands cannot keep the agent going with nobody there.

use std::collections::VecDeque;
use std::sync::Arc;

use super::TurnKind;

/// How many messages may wait. A queue that grows without limit is a UI
/// that has stopped reading its own state.
pub const DEFAULT_MAILBOX_CAP: usize = 5;

/// How many turns in a row notices may start with no message from the user
/// in between (AGE-2363). A note starts a turn with nobody watching, and
/// that turn can start another background command whose note starts the
/// next one; past this, a note waits in the queue until the user sends.
pub const MAX_NOTICE_TURNS: usize = 3;

/// Identifies one queued message for the lifetime of a mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueuedId(u64);

/// A message waiting its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued<M> {
    pub id: QueuedId,
    pub message: M,
    /// A protocol follow-up rather than something the user typed: sent
    /// without a user bubble, and it does not reset the todo protocol.
    pub follow_up: bool,
    /// Offered to the running turn: it lands after the turn's next tool
    /// call unless the turn ends first (AGE-2329).
    pub steer: bool,
    /// The harness's note (a background command ended), not the user's
    /// words (AGE-2363).
    pub notice: bool,
}

impl<M> Queued<M> {
    /// The kind of turn this entry starts: a protocol follow-up when
    /// `follow_up` is set, otherwise the user's (a notice stays `Human`).
    pub fn turn_kind(&self) -> TurnKind {
        if self.follow_up {
            TurnKind::ProtocolFollowUp
        } else {
            TurnKind::Human
        }
    }
}

/// Something the owner received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arrival<M> {
    /// The user sent a message.
    Message(M),
    /// The user sent a message that should run *instead of* the current
    /// turn: cancel it, and run this one next.
    Interrupt(M),
    /// The loop wants this sent as the next turn (`SessionEvent::FollowUp`).
    FollowUp(M),
    /// The user pressed Stop. The queue is kept, but nothing fires.
    Stop,
    /// The user took a queued message back.
    Withdraw(QueuedId),
    /// The user sent a message for the running turn to take in at its next
    /// step (AGE-2329). `text` is what the turn sends the model; the owner
    /// keeps `message` for display. Idle, it is a `Message`.
    Steer { message: M, text: String },
    /// Send what is queued right away: cancel the running turn, keeping the
    /// work it did, and run the queue from its front (the TUI's Esc and
    /// Ctrl+Enter on an empty composer). Idle, it dispatches the front.
    Flush,
    /// The harness has news for the agent — a background command ended
    /// (AGE-2363): delivered like a `Steer`, never refused. `text` is what
    /// the model reads.
    Notice { message: M, text: String },
}

/// What the owner should do about an arrival.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision<M> {
    /// Start a turn with this now.
    Dispatch(Queued<M>),
    /// It waits; `position` is 1-based, for display.
    Queued {
        id: QueuedId,
        position: usize,
    },
    /// Cancel the running turn. What happens on its end is already decided
    /// inside the mailbox: [`Mailbox::turn_ended`] says what to run next.
    Cancel,
    Withdrawn(QueuedId),
    Refused(Refusal),
    Nothing,
}

/// Why an arrival was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The queue holds `cap` messages already.
    MailboxFull { cap: usize },
    /// No queued message has that id.
    NothingToWithdraw,
    /// A follow-up is already waiting; the loop's rule is one slot.
    FollowUpAlreadyQueued,
    /// The running turn already took the message in (AGE-2329).
    AlreadyDelivered,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MailboxFull { cap } => {
                write!(f, "the queue is full ({cap} messages waiting)")
            }
            Self::NothingToWithdraw => f.write_str("no queued message to take back"),
            Self::FollowUpAlreadyQueued => f.write_str("a follow-up is already queued"),
            Self::AlreadyDelivered => f.write_str("the agent already received that message"),
        }
    }
}

/// How the turn ended, in the three ways the mailbox tells apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnd {
    Completed,
    Cancelled,
    Error,
}

/// Where the running turn picks up steered messages (AGE-2329): shared by
/// a [`Mailbox`] and the turn it hands it to. Claiming happens under one
/// lock with withdrawing, so a message either lands or is withdrawn, never
/// both.
#[derive(Debug, Clone, Default)]
pub struct SteerInbox(Arc<parking_lot::Mutex<SteerState>>);

#[derive(Debug, Default)]
struct SteerState {
    /// Offered and not yet claimed, oldest first.
    pending: VecDeque<(QueuedId, String)>,
    /// Claimed by the turn; the owner has not taken them out of its queue.
    landed: Vec<QueuedId>,
}

impl SteerInbox {
    /// Whether a message waits for the turn's next boundary.
    pub fn has_pending(&self) -> bool {
        !self.0.lock().pending.is_empty()
    }

    /// Claim what waits — the oldest one, or every one when `all` — for
    /// delivery now. A claimed message has landed: it can no longer be
    /// withdrawn.
    pub fn claim(&self, all: bool) -> Vec<String> {
        let mut state = self.0.lock();
        let take = if all { state.pending.len() } else { 1 };
        let mut texts = Vec::new();
        for _ in 0..take {
            let Some((id, text)) = state.pending.pop_front() else {
                break;
            };
            state.landed.push(id);
            texts.push(text);
        }
        texts
    }
}

/// The per-conversation queue. See the module docs for the rules.
///
/// A clone shares the original's [`SteerInbox`].
#[derive(Debug, Clone)]
pub struct Mailbox<M> {
    queue: VecDeque<Queued<M>>,
    /// The running turn's view of the steered messages.
    steer: SteerInbox,
    /// Nothing fires on turn end until the user sends again.
    held: bool,
    /// The running turn is being cancelled by an `Interrupt`, so its
    /// `Cancelled` end drains rather than holds.
    drain_on_cancel: bool,
    cap: usize,
    next_id: u64,
    /// Turns started by notices since the user last sent something
    /// (AGE-2363); see [`MAX_NOTICE_TURNS`].
    notice_turns: usize,
}

impl<M> Default for Mailbox<M> {
    fn default() -> Self {
        Self::with_cap(DEFAULT_MAILBOX_CAP)
    }
}

impl<M> Mailbox<M> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_cap(cap: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            steer: SteerInbox::default(),
            held: false,
            drain_on_cancel: false,
            cap,
            next_id: 0,
            notice_turns: 0,
        }
    }

    /// Decide what to do with `arrival`, given whether a turn is running.
    pub fn arrive(&mut self, arrival: Arrival<M>, turn_active: bool) -> Decision<M> {
        // The user is there: notices may start turns again.
        if matches!(
            arrival,
            Arrival::Message(_) | Arrival::Interrupt(_) | Arrival::Steer { .. } | Arrival::Flush
        ) {
            self.notice_turns = 0;
        }
        let decision = self.decide(arrival, turn_active);
        if let Decision::Dispatch(entry) = &decision {
            self.count_start(entry.notice);
        }
        decision
    }

    /// A turn starts with a queued entry: count it when a notice started it.
    fn count_start(&mut self, notice: bool) {
        if notice {
            self.notice_turns += 1;
        }
    }

    /// Whether notices have started [`MAX_NOTICE_TURNS`] turns in a row and
    /// only notices wait, so they wait for the user to send something
    /// (AGE-2363): an owner says so. Once anything of the user's is queued
    /// the queue runs in order, notices ahead of it included, so the user's
    /// message never waits behind a capped notice.
    pub fn notice_waits_for_user(&self) -> bool {
        self.notice_turns >= MAX_NOTICE_TURNS
            && !self.queue.is_empty()
            && self.queue.iter().all(|q| q.notice)
    }

    fn decide(&mut self, arrival: Arrival<M>, turn_active: bool) -> Decision<M> {
        if !turn_active {
            // No turn can take anything in. An owner that never told the
            // mailbox its last turn ended (the desktop, for a conversation
            // off screen) must not have that turn's offers claimed by the
            // next one: the message would run twice.
            self.withdraw_steer_offers();
        }
        match arrival {
            Arrival::Message(message) => {
                if turn_active {
                    return self.enqueue_back(message, false);
                }
                // Idle with messages waiting means the queue was held (a
                // Stop, an error). Sending again is how the user resumes:
                // the front goes first, the new message waits behind it.
                if self.queue.is_empty() {
                    self.held = false;
                    return Decision::Dispatch(self.entry(message, false));
                }
                if let Decision::Refused(refusal) = self.enqueue_back(message, false) {
                    return Decision::Refused(refusal);
                }
                self.held = false;
                self.pop_front()
            }
            Arrival::Interrupt(message) => {
                self.held = false;
                if !turn_active {
                    // Nothing to interrupt; it simply goes first.
                    let entry = self.entry(message, false);
                    if self.queue.is_empty() {
                        return Decision::Dispatch(entry);
                    }
                    self.queue.push_front(entry);
                    return self.pop_front();
                }
                let entry = self.entry(message, false);
                self.queue.push_front(entry);
                self.drain_on_cancel = true;
                self.withdraw_pending_offers();
                Decision::Cancel
            }
            Arrival::FollowUp(message) => {
                if !turn_active {
                    return Decision::Dispatch(self.entry(message, true));
                }
                if self.queue.iter().any(|q| q.follow_up) {
                    return Decision::Refused(Refusal::FollowUpAlreadyQueued);
                }
                // The loop's continuation of the turn that is ending goes
                // before anything the user queued for after it.
                let entry = self.entry(message, true);
                let id = entry.id;
                self.queue.push_front(entry);
                Decision::Queued { id, position: 1 }
            }
            Arrival::Stop => {
                if !turn_active {
                    return Decision::Nothing;
                }
                self.held = true;
                self.drain_on_cancel = false;
                self.withdraw_pending_offers();
                Decision::Cancel
            }
            Arrival::Withdraw(id) => {
                let mut steer = self.steer.0.lock();
                if steer.landed.contains(&id) {
                    return Decision::Refused(Refusal::AlreadyDelivered);
                }
                steer.pending.retain(|(pending, _)| *pending != id);
                drop(steer);
                match self.queue.iter().position(|q| q.id == id) {
                    Some(index) => {
                        self.queue.remove(index);
                        Decision::Withdrawn(id)
                    }
                    None => Decision::Refused(Refusal::NothingToWithdraw),
                }
            }
            Arrival::Steer { message, text } => {
                if !turn_active {
                    return self.decide(Arrival::Message(message), false);
                }
                let decision = self.enqueue_back(message, false);
                if let Decision::Queued { id, .. } = decision {
                    if let Some(entry) = self.queue.back_mut() {
                        entry.steer = true;
                    }
                    self.steer.0.lock().pending.push_back((id, text));
                }
                decision
            }
            Arrival::Flush => {
                self.held = false;
                if !turn_active {
                    return self.pop_front();
                }
                self.drain_on_cancel = true;
                self.withdraw_pending_offers();
                Decision::Cancel
            }
            Arrival::Notice { message, text } => {
                if !turn_active {
                    let may_start = self.notice_turns < MAX_NOTICE_TURNS;
                    if self.queue.is_empty() && !self.held && may_start {
                        let mut entry = self.entry(message, false);
                        entry.notice = true;
                        return Decision::Dispatch(entry);
                    }
                    // Held, or too many turns in a row started by notices:
                    // it waits with the rest for the user.
                    let id = self.park(message);
                    return Decision::Queued {
                        id,
                        position: self.queue.len(),
                    };
                }
                let id = self.park(message);
                if let Some(entry) = self.queue.back_mut() {
                    entry.steer = true;
                }
                self.steer.0.lock().pending.push_back((id, text));
                Decision::Queued {
                    id,
                    position: self.queue.len(),
                }
            }
        }
    }

    /// Queue a notice (AGE-2363) at the back without running it now, past
    /// the cap: it is not the user's to send again. It runs when the queue
    /// next drains — the next turn end, or the user's next send.
    pub fn park(&mut self, message: M) -> QueuedId {
        let mut entry = self.entry(message, false);
        entry.notice = true;
        let id = entry.id;
        self.queue.push_back(entry);
        id
    }

    /// The turn's inbox of steered messages, for the owner to hand to a
    /// turn that can take them in (`TurnInput::steer`).
    pub fn steer_inbox(&self) -> SteerInbox {
        self.steer.clone()
    }

    /// The messages the running turn took in since the last call, in the
    /// order they landed, out of the queue: the owner shows each as a user
    /// message where the turn reported it delivered.
    pub fn take_landed(&mut self) -> Vec<Queued<M>> {
        let landed = std::mem::take(&mut self.steer.0.lock().landed);
        landed
            .into_iter()
            .filter_map(|id| {
                let index = self.queue.iter().position(|q| q.id == id)?;
                self.queue.remove(index)
            })
            .collect()
    }

    /// Whether the message `id` waits for the running turn's next step
    /// rather than for the turn to end.
    pub fn is_steering(&self, id: QueuedId) -> bool {
        self.steer.0.lock().pending.iter().any(|(p, _)| *p == id)
    }

    /// Nothing more is offered to this turn (an `Interrupt`, `Stop` or
    /// `Flush` cancels it): pending offers become ordinary queued messages.
    /// A claim already made stays landed — the turn may still report it
    /// delivered before it ends, and the owner takes it out of the queue
    /// then; `turn_ended` forgets a claim that was never delivered.
    fn withdraw_pending_offers(&mut self) {
        let mut steer = self.steer.0.lock();
        let pending: Vec<QueuedId> = steer.pending.drain(..).map(|(id, _)| id).collect();
        drop(steer);
        for entry in &mut self.queue {
            if pending.contains(&entry.id) {
                entry.steer = false;
            }
        }
    }

    /// Nothing more lands in this turn: every offer becomes an ordinary
    /// queued message, and a claim the owner never saw delivered (the turn
    /// ended in between) is one too.
    fn withdraw_steer_offers(&mut self) {
        let mut steer = self.steer.0.lock();
        steer.pending.clear();
        steer.landed.clear();
        drop(steer);
        for entry in &mut self.queue {
            entry.steer = false;
        }
    }

    /// The turn ended; what, if anything, runs next.
    pub fn turn_ended(&mut self, end: TurnEnd) -> Option<Queued<M>> {
        // A steer the turn did not take in runs on its own, in order.
        self.withdraw_steer_offers();
        let drain = match end {
            TurnEnd::Completed => !self.held,
            TurnEnd::Cancelled => self.drain_on_cancel,
            TurnEnd::Error => {
                self.held = true;
                false
            }
        };
        self.drain_on_cancel = false;
        if !drain || self.notice_waits_for_user() {
            return None;
        }
        let next = self.queue.pop_front()?;
        self.count_start(next.notice);
        Some(next)
    }

    /// Everything waiting, front first.
    pub fn pending(&self) -> impl Iterator<Item = &Queued<M>> {
        self.queue.iter()
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Whether the queue is waiting for the user rather than for the turn.
    #[cfg(test)]
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// The id of the message the user queued last, for a "take back the
    /// last one" affordance: a notice (AGE-2363) is not theirs to take back.
    pub fn last_queued(&self) -> Option<QueuedId> {
        self.queue.iter().rev().find(|q| !q.notice).map(|q| q.id)
    }

    fn entry(&mut self, message: M, follow_up: bool) -> Queued<M> {
        let id = QueuedId(self.next_id);
        self.next_id += 1;
        Queued {
            id,
            message,
            follow_up,
            steer: false,
            notice: false,
        }
    }

    fn enqueue_back(&mut self, message: M, follow_up: bool) -> Decision<M> {
        if self.queue.len() >= self.cap {
            return Decision::Refused(Refusal::MailboxFull { cap: self.cap });
        }
        let entry = self.entry(message, follow_up);
        let id = entry.id;
        self.queue.push_back(entry);
        Decision::Queued {
            id,
            position: self.queue.len(),
        }
    }

    fn pop_front(&mut self) -> Decision<M> {
        match self.queue.pop_front() {
            Some(entry) => Decision::Dispatch(entry),
            None => Decision::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNNING: bool = true;
    const IDLE: bool = false;

    fn mailbox() -> Mailbox<&'static str> {
        Mailbox::new()
    }

    fn dispatched(decision: Decision<&'static str>) -> &'static str {
        match decision {
            Decision::Dispatch(q) => q.message,
            other => panic!("expected a dispatch, got {other:?}"),
        }
    }

    fn queued_id(decision: Decision<&'static str>) -> QueuedId {
        match decision {
            Decision::Queued { id, .. } => id,
            other => panic!("expected a queued message, got {other:?}"),
        }
    }

    fn pending(mailbox: &Mailbox<&'static str>) -> Vec<&'static str> {
        mailbox.pending().map(|q| q.message).collect()
    }

    // --- the arrival table, idle column ---

    #[test]
    fn a_message_while_idle_is_dispatched() {
        let mut m = mailbox();
        assert_eq!(dispatched(m.arrive(Arrival::Message("hi"), IDLE)), "hi");
        assert!(m.is_empty());
    }

    #[test]
    fn an_interrupt_while_idle_is_an_ordinary_dispatch() {
        let mut m = mailbox();
        assert_eq!(dispatched(m.arrive(Arrival::Interrupt("now"), IDLE)), "now");
    }

    #[test]
    fn a_follow_up_while_idle_is_dispatched_as_a_follow_up() {
        let mut m = mailbox();
        match m.arrive(Arrival::FollowUp("continue"), IDLE) {
            Decision::Dispatch(q) => assert!(q.follow_up),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_turn_kind_follows_the_entry_not_its_text() {
        let mut m = mailbox();
        let typed = match m.arrive(Arrival::Message("DEADLINE: Friday, fix the login"), IDLE) {
            Decision::Dispatch(q) => q,
            other => panic!("{other:?}"),
        };
        assert_eq!(typed.turn_kind(), TurnKind::Human);
        let mut m = mailbox();
        let follow_up = match m.arrive(Arrival::FollowUp("continue"), IDLE) {
            Decision::Dispatch(q) => q,
            other => panic!("{other:?}"),
        };
        assert_eq!(follow_up.turn_kind(), TurnKind::ProtocolFollowUp);
        let mut m = mailbox();
        let note = match notice(&mut m, "bg-1 ended", IDLE) {
            Decision::Dispatch(q) => q,
            other => panic!("{other:?}"),
        };
        assert_eq!(note.turn_kind(), TurnKind::Human);
    }

    #[test]
    fn stop_while_idle_does_nothing() {
        let mut m = mailbox();
        assert_eq!(m.arrive(Arrival::Stop, IDLE), Decision::Nothing);
        assert!(!m.is_held());
    }

    // --- the arrival table, running column ---

    #[test]
    fn a_message_while_running_is_queued_in_order() {
        let mut m = mailbox();
        assert_eq!(
            m.arrive(Arrival::Message("first"), RUNNING),
            Decision::Queued {
                id: QueuedId(0),
                position: 1
            }
        );
        assert_eq!(
            m.arrive(Arrival::Message("second"), RUNNING),
            Decision::Queued {
                id: QueuedId(1),
                position: 2
            }
        );
        assert_eq!(pending(&m), ["first", "second"]);
    }

    #[test]
    fn the_sixth_message_is_refused_and_the_queue_is_unchanged() {
        let mut m = mailbox();
        for i in 0..DEFAULT_MAILBOX_CAP {
            let _ = m.arrive(Arrival::Message(["a", "b", "c", "d", "e"][i]), RUNNING);
        }
        assert_eq!(
            m.arrive(Arrival::Message("f"), RUNNING),
            Decision::Refused(Refusal::MailboxFull {
                cap: DEFAULT_MAILBOX_CAP
            })
        );
        assert_eq!(m.len(), DEFAULT_MAILBOX_CAP);
    }

    #[test]
    fn an_interrupt_while_running_cancels_and_goes_first() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("later"), RUNNING);
        assert_eq!(
            m.arrive(Arrival::Interrupt("now"), RUNNING),
            Decision::Cancel
        );
        assert_eq!(pending(&m), ["now", "later"]);
        assert_eq!(m.turn_ended(TurnEnd::Cancelled).unwrap().message, "now");
        assert_eq!(pending(&m), ["later"]);
    }

    #[test]
    fn stop_while_running_cancels_and_holds_the_queue() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("later"), RUNNING);
        assert_eq!(m.arrive(Arrival::Stop, RUNNING), Decision::Cancel);
        assert!(m.is_held());
        assert!(m.turn_ended(TurnEnd::Cancelled).is_none());
        assert_eq!(pending(&m), ["later"], "the queue is kept, nothing fires");
    }

    #[test]
    fn a_follow_up_while_running_goes_to_the_front_and_has_one_slot() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("user"), RUNNING);
        assert_eq!(
            m.arrive(Arrival::FollowUp("loop"), RUNNING),
            Decision::Queued {
                id: QueuedId(1),
                position: 1
            }
        );
        assert_eq!(
            m.arrive(Arrival::FollowUp("loop again"), RUNNING),
            Decision::Refused(Refusal::FollowUpAlreadyQueued)
        );
        let next = m.turn_ended(TurnEnd::Completed).unwrap();
        assert_eq!((next.message, next.follow_up), ("loop", true));
        assert_eq!(pending(&m), ["user"]);
    }

    #[test]
    fn withdraw_removes_the_named_message_and_refuses_unknown_ids() {
        let mut m = mailbox();
        let first = queued_id(m.arrive(Arrival::Message("first"), RUNNING));
        let _ = m.arrive(Arrival::Message("second"), RUNNING);
        assert_eq!(
            m.arrive(Arrival::Withdraw(first), RUNNING),
            Decision::Withdrawn(first)
        );
        assert_eq!(pending(&m), ["second"]);
        assert_eq!(
            m.arrive(Arrival::Withdraw(first), RUNNING),
            Decision::Refused(Refusal::NothingToWithdraw)
        );
        assert_eq!(m.last_queued(), Some(QueuedId(1)));
    }

    // --- turn_ended ---

    #[test]
    fn a_completed_turn_drains_one_message_at_a_time() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("first"), RUNNING);
        let _ = m.arrive(Arrival::Message("second"), RUNNING);
        assert_eq!(m.turn_ended(TurnEnd::Completed).unwrap().message, "first");
        assert_eq!(m.turn_ended(TurnEnd::Completed).unwrap().message, "second");
        assert!(m.turn_ended(TurnEnd::Completed).is_none());
    }

    #[test]
    fn an_error_holds_the_queue() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("later"), RUNNING);
        assert!(m.turn_ended(TurnEnd::Error).is_none());
        assert!(m.is_held());
        assert_eq!(pending(&m), ["later"]);
    }

    #[test]
    fn a_cancel_nobody_asked_for_holds_the_queue() {
        // A hosted cancel, or the owner's own stop path: without an
        // Interrupt the cancelled end is a Stop.
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("later"), RUNNING);
        assert!(m.turn_ended(TurnEnd::Cancelled).is_none());
        assert_eq!(pending(&m), ["later"]);
    }

    #[test]
    fn sending_while_held_dispatches_the_front_and_appends_the_new_message() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("older"), RUNNING);
        let _ = m.arrive(Arrival::Stop, RUNNING);
        assert!(m.turn_ended(TurnEnd::Cancelled).is_none());

        assert_eq!(
            dispatched(m.arrive(Arrival::Message("newer"), IDLE)),
            "older"
        );
        assert!(!m.is_held());
        assert_eq!(pending(&m), ["newer"]);
    }

    #[test]
    fn an_interrupt_after_a_stop_wins() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Stop, RUNNING);
        assert_eq!(
            m.arrive(Arrival::Interrupt("now"), RUNNING),
            Decision::Cancel
        );
        assert_eq!(m.turn_ended(TurnEnd::Cancelled).unwrap().message, "now");
    }

    #[test]
    fn a_stop_after_an_interrupt_wins() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Interrupt("now"), RUNNING);
        let _ = m.arrive(Arrival::Stop, RUNNING);
        assert!(m.turn_ended(TurnEnd::Cancelled).is_none());
        assert_eq!(pending(&m), ["now"]);
    }

    // --- steer (AGE-2329) ---

    fn steer(m: &mut Mailbox<&'static str>, text: &'static str) -> QueuedId {
        queued_id(m.arrive(
            Arrival::Steer {
                message: text,
                text: text.to_string(),
            },
            RUNNING,
        ))
    }

    #[test]
    fn a_steer_while_idle_is_an_ordinary_dispatch() {
        let mut m = mailbox();
        let decision = m.arrive(
            Arrival::Steer {
                message: "hi",
                text: "hi".to_string(),
            },
            IDLE,
        );
        assert_eq!(dispatched(decision), "hi");
        assert!(!m.steer_inbox().has_pending());
    }

    #[test]
    fn a_steer_while_running_is_queued_and_offered_to_the_turn() {
        let mut m = mailbox();
        let id = steer(&mut m, "use port 8080");
        assert_eq!(pending(&m), ["use port 8080"]);
        assert!(m.is_steering(id));
        assert!(m.pending().next().unwrap().steer);
        assert_eq!(m.steer_inbox().claim(false), ["use port 8080"]);
        // Landed: out of the queue once the owner takes it, never twice.
        let landed = m.take_landed();
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].message, "use port 8080");
        assert!(m.is_empty());
        assert!(m.turn_ended(TurnEnd::Completed).is_none(), "it already ran");
    }

    #[test]
    fn steers_land_one_per_claim_in_order_or_all_at_once() {
        let mut m = mailbox();
        steer(&mut m, "first");
        steer(&mut m, "second");
        steer(&mut m, "third");
        let inbox = m.steer_inbox();
        assert_eq!(inbox.claim(false), ["first"]);
        assert_eq!(inbox.claim(true), ["second", "third"]);
        assert!(inbox.claim(true).is_empty());
    }

    #[test]
    fn a_steer_the_turn_never_took_runs_as_the_next_turn_exactly_once() {
        let mut m = mailbox();
        steer(&mut m, "later");
        let next = m.turn_ended(TurnEnd::Completed).unwrap();
        assert_eq!(next.message, "later");
        // The offer went with the turn: nothing can claim it twice.
        assert!(m.steer_inbox().claim(true).is_empty());
        assert!(m.is_empty());
    }

    #[test]
    fn the_turn_ending_and_a_claim_race_and_the_message_runs_once() {
        // The claim comes first: it lands in this turn, and the end of the
        // turn does not run it again.
        let mut m = mailbox();
        steer(&mut m, "race");
        let inbox = m.steer_inbox();
        assert_eq!(inbox.claim(false), ["race"]);
        assert_eq!(m.take_landed().len(), 1);
        assert!(m.turn_ended(TurnEnd::Completed).is_none());

        // The end comes first: it runs as the next turn, and a late claim
        // finds nothing.
        let mut m = mailbox();
        steer(&mut m, "race");
        let inbox = m.steer_inbox();
        assert_eq!(m.turn_ended(TurnEnd::Completed).unwrap().message, "race");
        assert!(inbox.claim(false).is_empty());
    }

    #[test]
    fn a_claim_the_turn_never_delivered_is_not_lost() {
        // Claimed, then the turn ended before it reported the delivery (a
        // cancel in between): it waits as an ordinary queued message.
        let mut m = mailbox();
        steer(&mut m, "kept");
        let _ = m.steer_inbox().claim(false);
        assert!(m.turn_ended(TurnEnd::Cancelled).is_none());
        assert_eq!(pending(&m), ["kept"]);
    }

    #[test]
    fn a_pending_steer_can_be_withdrawn_and_a_landed_one_cannot() {
        let mut m = mailbox();
        let early = steer(&mut m, "early");
        assert_eq!(
            m.arrive(Arrival::Withdraw(early), RUNNING),
            Decision::Withdrawn(early)
        );
        assert!(m.is_empty());
        assert!(m.steer_inbox().claim(true).is_empty(), "nothing lands");

        let late = steer(&mut m, "late");
        let _ = m.steer_inbox().claim(false);
        assert_eq!(
            m.arrive(Arrival::Withdraw(late), RUNNING),
            Decision::Refused(Refusal::AlreadyDelivered)
        );
        let _ = m.take_landed();
        assert_eq!(
            m.arrive(Arrival::Withdraw(late), RUNNING),
            Decision::Refused(Refusal::NothingToWithdraw)
        );
    }

    #[test]
    fn an_interrupt_or_a_stop_withdraws_the_offer() {
        let mut m = mailbox();
        let id = steer(&mut m, "pending");
        let _ = m.arrive(Arrival::Interrupt("now"), RUNNING);
        assert!(!m.is_steering(id));
        assert!(m.steer_inbox().claim(true).is_empty());
        assert_eq!(pending(&m), ["now", "pending"]);

        let mut m = mailbox();
        steer(&mut m, "pending");
        let _ = m.arrive(Arrival::Stop, RUNNING);
        assert!(m.steer_inbox().claim(true).is_empty());
        assert_eq!(pending(&m), ["pending"]);
    }

    #[test]
    fn an_offer_left_by_an_unreported_turn_end_is_not_claimed_by_the_next_turn() {
        let mut m = mailbox();
        steer(&mut m, "left over");
        // The owner never called `turn_ended`; the user sends again, idle.
        assert_eq!(
            dispatched(m.arrive(Arrival::Message("new"), IDLE)),
            "left over"
        );
        assert!(m.steer_inbox().claim(true).is_empty(), "it already ran");
        assert_eq!(pending(&m), ["new"]);
    }

    #[test]
    fn a_claim_delivered_after_a_cancel_runs_once() {
        // Claimed, then Esc / Stop / send-now before the owner saw the
        // delivery: the delivery still takes it out of the queue.
        for arrival in [Arrival::Flush, Arrival::Stop, Arrival::Interrupt("now")] {
            let mut m = mailbox();
            steer(&mut m, "race");
            assert_eq!(m.steer_inbox().claim(false), ["race"]);
            assert_eq!(m.arrive(arrival, RUNNING), Decision::Cancel);
            let landed = m.take_landed();
            assert_eq!(landed.len(), 1);
            let next = m.turn_ended(TurnEnd::Cancelled).map(|q| q.message);
            assert_ne!(next, Some("race"), "it already ran in the turn");
            assert!(!pending(&m).contains(&"race"));
        }
    }

    #[test]
    fn flush_cancels_and_the_queue_runs_from_its_front() {
        let mut m = mailbox();
        steer(&mut m, "first");
        steer(&mut m, "second");
        assert_eq!(m.arrive(Arrival::Flush, RUNNING), Decision::Cancel);
        assert!(m.steer_inbox().claim(true).is_empty());
        assert_eq!(m.turn_ended(TurnEnd::Cancelled).unwrap().message, "first");
        assert_eq!(m.turn_ended(TurnEnd::Completed).unwrap().message, "second");

        // Idle, with a held queue, it dispatches the front.
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("held"), RUNNING);
        let _ = m.arrive(Arrival::Stop, RUNNING);
        let _ = m.turn_ended(TurnEnd::Cancelled);
        assert_eq!(dispatched(m.arrive(Arrival::Flush, IDLE)), "held");
    }

    // --- notice (AGE-2363) ---

    fn notice(
        m: &mut Mailbox<&'static str>,
        text: &'static str,
        turn_active: bool,
    ) -> Decision<&'static str> {
        m.arrive(
            Arrival::Notice {
                message: text,
                text: text.to_string(),
            },
            turn_active,
        )
    }

    #[test]
    fn a_notice_while_idle_starts_a_turn_marked_as_a_notice() {
        let mut m = mailbox();
        match notice(&mut m, "bg-1 ended", IDLE) {
            Decision::Dispatch(q) => {
                assert_eq!(q.message, "bg-1 ended");
                assert!(q.notice && !q.follow_up);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_notice_while_running_lands_at_the_next_step_once() {
        let mut m = mailbox();
        let id = queued_id(notice(&mut m, "bg-1 ended", RUNNING));
        assert!(m.is_steering(id));
        assert_eq!(m.steer_inbox().claim(false), ["bg-1 ended"]);
        let landed = m.take_landed();
        assert_eq!(landed.len(), 1);
        assert!(landed[0].notice);
        assert!(m.turn_ended(TurnEnd::Completed).is_none(), "it already ran");
    }

    #[test]
    fn a_notice_the_turn_never_took_runs_as_the_next_turn() {
        let mut m = mailbox();
        let _ = notice(&mut m, "bg-1 ended", RUNNING);
        let next = m
            .turn_ended(TurnEnd::Completed)
            .expect("a continuation turn");
        assert!(next.notice);
        assert!(m.steer_inbox().claim(true).is_empty());
    }

    #[test]
    fn a_notice_is_never_refused_for_a_full_queue() {
        let mut m = mailbox();
        for text in ["a", "b", "c", "d", "e"] {
            let _ = m.arrive(Arrival::Message(text), RUNNING);
        }
        assert!(matches!(
            notice(&mut m, "bg-1 ended", RUNNING),
            Decision::Queued { position: 6, .. }
        ));
    }

    #[test]
    fn a_notice_waits_behind_a_held_queue_and_a_parked_one_runs_on_the_next_send() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Message("later"), RUNNING);
        let _ = m.arrive(Arrival::Stop, RUNNING);
        let _ = m.turn_ended(TurnEnd::Cancelled);
        assert!(matches!(
            notice(&mut m, "bg-1 ended", IDLE),
            Decision::Queued { .. }
        ));
        assert_eq!(pending(&m), ["later", "bg-1 ended"]);

        let mut m = mailbox();
        m.park("bg-2 ended");
        assert_eq!(
            dispatched(m.arrive(Arrival::Message("hi"), IDLE)),
            "bg-2 ended"
        );
        assert_eq!(pending(&m), ["hi"]);
    }

    #[test]
    fn notices_start_at_most_three_turns_in_a_row_then_wait_for_the_user() {
        let mut m = mailbox();
        // Idle notices: three turns start, the fourth waits.
        for n in 1..=MAX_NOTICE_TURNS {
            assert!(
                matches!(notice(&mut m, "bg ended", IDLE), Decision::Dispatch(_)),
                "notice turn {n}"
            );
            assert!(m.turn_ended(TurnEnd::Completed).is_none());
        }
        assert!(matches!(
            notice(&mut m, "bg-4 ended", IDLE),
            Decision::Queued { .. }
        ));
        assert!(m.notice_waits_for_user());
        // A notice the running turn did not take does not run at its end
        // either.
        let _ = notice(&mut m, "bg-5 ended", RUNNING);
        assert!(m.turn_ended(TurnEnd::Completed).is_none());
        assert_eq!(pending(&m), ["bg-4 ended", "bg-5 ended"]);

        // The user sends: the waiting notes run first, the count restarts.
        assert_eq!(
            dispatched(m.arrive(Arrival::Message("hi"), IDLE)),
            "bg-4 ended"
        );
        assert!(!m.notice_waits_for_user());
        assert_eq!(
            m.turn_ended(TurnEnd::Completed).unwrap().message,
            "bg-5 ended"
        );
        assert_eq!(m.turn_ended(TurnEnd::Completed).unwrap().message, "hi");
        assert!(matches!(
            notice(&mut m, "bg-6 ended", IDLE),
            Decision::Dispatch(_)
        ));
    }

    /// Notices queued in one turn, then the user's message: the cap never
    /// holds the user's message back; everything runs, in order.
    #[test]
    fn a_user_message_never_waits_behind_a_capped_notice() {
        let mut m = mailbox();
        for text in ["n1", "n2", "n3", "n4"] {
            let _ = notice(&mut m, text, RUNNING);
        }
        let _ = m.arrive(Arrival::Message("user"), RUNNING);
        let mut ran = Vec::new();
        while let Some(next) = m.turn_ended(TurnEnd::Completed) {
            ran.push(next.message);
        }
        assert_eq!(ran, ["n1", "n2", "n3", "n4", "user"]);
        assert!(m.is_empty());
        assert!(!m.notice_waits_for_user());
    }

    #[test]
    fn the_last_queued_message_is_never_a_notice() {
        let mut m = mailbox();
        let mine = queued_id(m.arrive(Arrival::Message("mine"), RUNNING));
        let _ = notice(&mut m, "bg-1 ended", RUNNING);
        assert_eq!(m.last_queued(), Some(mine));
        let _ = m.arrive(Arrival::Withdraw(mine), RUNNING);
        assert_eq!(m.last_queued(), None);
        assert_eq!(pending(&m), ["bg-1 ended"]);
    }

    #[test]
    fn the_drain_flag_does_not_outlive_the_turn_it_was_set_for() {
        let mut m = mailbox();
        let _ = m.arrive(Arrival::Interrupt("now"), RUNNING);
        let _ = m.turn_ended(TurnEnd::Cancelled);
        // The interrupting turn is running now; a plain cancel of it holds.
        let _ = m.arrive(Arrival::Message("later"), RUNNING);
        assert!(m.turn_ended(TurnEnd::Cancelled).is_none());
    }
}
