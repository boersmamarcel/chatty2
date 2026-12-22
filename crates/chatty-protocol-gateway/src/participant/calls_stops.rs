use super::*;

/// The running calls [`BrokerCalls::cancel`] can stop.
pub(super) type Stops = Arc<Mutex<Vec<Stoppable>>>;

/// One running call: the node its callee runs as, the task it runs, the
/// name its caller addressed, and the line that stops it.
pub(super) struct Stoppable {
    id: u64,
    node: String,
    task_id: String,
    agent: String,
    by_root: bool,
    stop: oneshot::Sender<Stop>,
}

/// A stop sent to a running call. `reaped`, when set, hears once the
/// call's worker and everything under it are gone (ADR-0092): a cancel
/// above it waits for that before it stops the next level up.
#[derive(Default)]
pub(super) struct Stop {
    pub(super) reaped: Option<oneshot::Sender<()>>,
    /// The caller's own task is being cancelled, so this call's result
    /// reaches no run of the caller: the caller's messages stay waiting
    /// rather than ride on it (AGE-2227). They go on the caller's next
    /// `invoke_agent` result, or are dropped with a row when the caller
    /// ends.
    pub(super) caller_cancelled: bool,
}

/// Take the entries running any of `task_ids` off `stops`.
pub(super) fn take_stops(stops: &Stops, task_ids: &[String]) -> Vec<Stoppable> {
    let mut stops = locked(stops);
    let (taken, running): (Vec<_>, Vec<_>) = stops
        .drain(..)
        .partition(|entry| task_ids.contains(&entry.task_id));
    *stops = running;
    taken
}

/// Stop every run under the task `task_id` that `node` serves, bottom-up
/// (ADR-0092): mark the subtree so none of it starts anything more, then
/// stop its deepest level, wait until each of those calls has reaped its
/// worker, and go on to the level above, all by `until`. Called before the
/// task's own call reports its end, so a cancelled or timed-out task ends
/// with nothing left running under it. A level that is not gone by
/// `until` is left to go with its caller's connection.
pub(super) async fn stop_subtree(
    stops: &Stops,
    registry: &ParticipantRegistry,
    node: &str,
    task_id: &str,
    until: tokio::time::Instant,
) {
    let levels = registry.begin_cancel(node, task_id);
    for level in levels {
        let reaped: Vec<_> = take_stops(stops, &level)
            .into_iter()
            .map(|entry| {
                let (tx, rx) = oneshot::channel();
                debug!(node = %entry.node, under = %node, "Stopping a run under a cancelled one");
                let _ = entry.stop.send(Stop {
                    reaped: Some(tx),
                    caller_cancelled: true,
                });
                rx
            })
            .collect();
        if tokio::time::timeout_at(until, futures::future::join_all(reaped))
            .await
            .is_err()
        {
            warn!(node = %node, "The runs under a cancelled task were not all gone in time");
            return;
        }
    }
}

/// A running call's entry in [`Stops`]; leaves it when the call ends.
pub(super) struct StopGuard {
    stops: Stops,
    id: u64,
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        locked(&self.stops).retain(|entry| entry.id != self.id);
    }
}

/// Numbers [`Stoppable`] entries, unique in this process.
pub(super) static NEXT_STOPPABLE: AtomicU64 = AtomicU64::new(0);

/// Put the call running `node` for `caller`, addressed as `agent`, on
/// `stops`: the receiver fires when the user stops it, and the guard takes
/// it off again.
pub(super) fn stoppable(
    stops: &Stops,
    caller: &Peer,
    agent: &str,
    node: &str,
    task_id: &str,
) -> (oneshot::Receiver<Stop>, StopGuard) {
    let id = NEXT_STOPPABLE.fetch_add(1, Ordering::Relaxed);
    let (stop, stopped) = oneshot::channel();
    locked(stops).push(Stoppable {
        id,
        node: node.to_string(),
        task_id: task_id.to_string(),
        agent: agent.to_string(),
        by_root: *caller == Peer::Root,
        stop,
    });
    (
        stopped,
        StopGuard {
            stops: stops.clone(),
            id,
        },
    )
}

impl BrokerCalls {
    /// Stop `node` and everything under it (TB-7, AGE-749): the call that
    /// runs it ends with a [`CANCELLED_BY_USER`] result, and its caller
    /// carries on. `node` is the name the broker admitted it under, or the
    /// spec the root addressed one of its own callees by — the name its
    /// caller's tree knows it by until the call ends. Every root callee of
    /// that spec is stopped then. `Err` when nothing running goes by `node`.
    pub fn cancel(&self, node: &str) -> Result<(), CallError> {
        let mut stops = locked(&self.stops);
        let by_node = stops.iter().any(|entry| entry.node == node);
        let (stopped, running): (Vec<_>, Vec<_>) = stops.drain(..).partition(|entry| {
            if by_node {
                entry.node == node
            } else {
                entry.by_root && entry.agent == node
            }
        });
        *stops = running;
        drop(stops);
        if stopped.is_empty() {
            return Err(CallError::Failed(format!(
                "nothing running is named '{node}'"
            )));
        }
        for entry in stopped {
            info!(node = %entry.node, "The user stopped a run");
            let _ = entry.stop.send(Stop::default());
        }
        Ok(())
    }

    /// Stop the calls running the tasks `levels` names, one level after
    /// another, without waiting for any of them (ADR-0092): what a caller
    /// that hung up does to the runs under the task it dropped.
    pub(crate) fn stop_now(&self, levels: &[Vec<String>]) {
        for level in levels {
            for entry in take_stops(&self.stops, level) {
                debug!(node = %entry.node, "Stopping a run whose caller's task was cancelled");
                let _ = entry.stop.send(Stop {
                    reaped: None,
                    caller_cancelled: true,
                });
            }
        }
    }
}
