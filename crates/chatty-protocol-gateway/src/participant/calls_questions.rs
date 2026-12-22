use super::*;

/// The caller of each node a call is running, by the node's name.
pub(super) type Routes = Arc<Mutex<HashMap<String, Route>>>;

/// One running call, as its callee's questions see it.
#[derive(Clone)]
pub(super) struct Route {
    /// Which call: the entry is its own to take off again.
    pub(super) call: u64,
    pub(super) caller: Peer,
    /// The chain the broker stamped on the call: its root call's id, and
    /// the specs from the root to the callee.
    pub(super) chain: CallChain,
}

/// A running call's entry in [`Routes`]. When the call ends — its callee
/// finished, failed or was stopped — it leaves, and every question its
/// callee asked is withdrawn from wherever it waits (EN-2b).
pub(super) struct RouteGuard {
    pub(super) routes: Routes,
    pub(super) questions: Questions,
    pub(super) registry: ParticipantRegistry,
    pub(super) node: String,
    pub(super) call: u64,
}

impl Drop for RouteGuard {
    fn drop(&mut self) {
        {
            let mut routes = locked(&self.routes);
            if !routes
                .get(&self.node)
                .is_some_and(|route| route.call == self.call)
            {
                return;
            }
            routes.remove(&self.node);
        }
        let asked: Vec<(String, PendingQuestion)> = {
            let mut questions = locked(&self.questions);
            let ids: Vec<String> = questions
                .iter()
                .filter(|(_, pending)| pending.asker == self.node)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| questions.remove(&id).map(|pending| (id, pending)))
                .collect()
        };
        // Dropping each reply leaves the asker's wait unanswered.
        for (id, pending) in asked {
            debug!(question = %id, node = %self.node, "The asker's call ended; withdrawing its question");
            withdraw(&self.registry, &id, pending.at);
        }
    }
}

/// Take question `id` off wherever it waits: the root's popover, or the
/// node it was relayed to.
pub(super) fn withdraw(registry: &ParticipantRegistry, id: &str, at: Hop) {
    match at {
        Hop::Root(root) => {
            let _ = root.send(ToRoot::Withdrawn { id: id.to_string() });
        }
        Hop::Node(caller) => registry.withdraw_question(&caller, id),
    }
}

/// Questions waiting on a caller, by broker id.
pub(super) type Questions = Arc<Mutex<HashMap<String, PendingQuestion>>>;

/// One question a caller has been asked and has not answered.
pub(super) struct PendingQuestion {
    /// Where it waits now.
    pub(super) at: Hop,
    /// The node that asked it.
    asker: String,
    /// The root call the hop it waits at is nested under: when that call
    /// ends, the question goes unanswered.
    pub(super) root_task_id: String,
    /// Where this hop's reply goes: the question's wait.
    reply: oneshot::Sender<AskReply>,
}

/// Where a question waits.
#[derive(Clone)]
pub(super) enum Hop {
    /// On a root call's stream, as [`CallEvent::Ask`].
    Root(mpsc::UnboundedSender<ToRoot>),
    /// On a calling node's connection, as a broker→worker `human.ask`.
    Node(String),
}

/// A node's question, as [`BrokerCalls::raise_question`] raised it: wait on
/// [`answers`](Self::answers), which climbs the caller chain. Dropping it
/// before it was answered — the worker withdrew the request, or its
/// connection closed — withdraws it from wherever it waits.
pub(crate) struct RaisedQuestion {
    id: String,
    /// The node that asked.
    asker: String,
    /// The node whose caller is asked next: the asker, then each node that
    /// escalated.
    from: String,
    request: AskRequest,
    registry: ParticipantRegistry,
    routes: Routes,
    swarm: Swarm,
    questions: Questions,
}

impl RaisedQuestion {
    /// The answers, from the first caller up the chain that gave any.
    /// `Err` when nobody is left to ask. Never, once the call it waited on
    /// or the asker's own call has ended: the asker is reaped with that
    /// call's subtree, and must not act before it is.
    pub(crate) async fn answers(&mut self) -> Result<Vec<Answer>, CallError> {
        let unanswered = || CallError::Failed("the question went unanswered".to_string());
        loop {
            let (reply, replied) = oneshot::channel();
            let Some(route) = locked(&self.routes).get(&self.from).cloned() else {
                warn!(participant = %self.from, question = %self.id, "A question with nobody to ask");
                return Err(nobody_above());
            };
            // The root call this hop's call is nested under.
            let root_task_id = route.chain.root_task_id;
            let hop = match route.caller {
                Peer::Root => {
                    let Some(root) = locked(&self.swarm).get(&root_task_id).cloned() else {
                        warn!(question = %self.id, "A question with no root call to ask");
                        return Err(unanswered());
                    };
                    Hop::Root(root)
                }
                Peer::Node(caller) => Hop::Node(caller),
            };
            // In the table before it is sent, so an answer — or a root call
            // that ends — in between finds it.
            locked(&self.questions).insert(
                self.id.clone(),
                PendingQuestion {
                    at: hop.clone(),
                    asker: self.asker.clone(),
                    root_task_id,
                    reply,
                },
            );
            let sent = match &hop {
                Hop::Root(root) => {
                    info!(question = %self.id, "A question reached the root");
                    root.send(ToRoot::Ask {
                        id: self.id.clone(),
                        request: self.request.clone(),
                    })
                    .is_ok()
                }
                Hop::Node(caller) => {
                    debug!(question = %self.id, caller = %caller, "Relaying a question to its asker's caller");
                    self.registry
                        .relay_question(caller, &self.id, self.request.clone())
                        .await
                }
            };
            if !sent {
                locked(&self.questions).remove(&self.id);
                return Err(unanswered());
            }
            match replied.await {
                Ok(AskReply::Answers(answers)) => return Ok(answers),
                Ok(AskReply::Escalate) => match hop {
                    Hop::Node(caller) => {
                        debug!(question = %self.id, caller = %caller, "A caller escalated a question");
                        self.from = caller;
                    }
                    // The root has nobody to escalate to.
                    Hop::Root(_) => return Err(unanswered()),
                },
                // The call the question waited on ended, or the asker's
                // own did: like an approval (EN-2a), it is never answered
                // then, and the asker is reaped with the call's subtree
                // before it can act on a reply.
                Err(_) => std::future::pending::<()>().await,
            }
        }
    }
}

impl Drop for RaisedQuestion {
    fn drop(&mut self) {
        // Answered questions are already out of the table.
        let Some(pending) = locked(&self.questions).remove(&self.id) else {
            return;
        };
        debug!(question = %self.id, "A question was withdrawn before it was answered");
        withdraw(&self.registry, &self.id, pending.at);
    }
}

/// Why a question has nowhere to go: no call is running its asker, or none
/// is running the node it was escalated to.
pub(super) fn nobody_above() -> CallError {
    CallError::Failed("nobody above this agent can answer its question".to_string())
}

impl BrokerCalls {
    /// Raise `node`'s `human.ask` (EN-2b): stamp it with the name `node` was
    /// admitted under and the chain of the run it serves — whatever asker
    /// the worker put there is overwritten, and nothing above changes it —
    /// and give it a new id. [`RaisedQuestion::answers`] then relays it up
    /// the caller chain. `Err` for a node no broker call is running: nobody
    /// above it can answer.
    ///
    /// This and [`answer_question`](Self::answer_question) are the only ways
    /// a question enters and leaves the broker: the seam ADR-0023's gate
    /// (GT-0) puts its `human.ask` arms on — a `Node` raising one only for a
    /// call that is running it, the local `Root` answering only its own.
    pub(crate) fn raise_question(
        &self,
        node: &str,
        mut request: AskRequest,
    ) -> Result<RaisedQuestion, CallError> {
        // The gate first (ADR-0023 § 3): a node asks only from the task it
        // serves, whose run's chain stamps the asker.
        let peer = Peer::Node(node.to_string());
        let caller = self.resolve(&peer);
        let chain = match self.gate(&peer, &caller, &Request::Ask(&request)).outcome {
            Ok(Grant::Ask { chain }) => chain,
            Ok(other) => unreachable!("human.ask granted as {other:?}"),
            Err(refused) => return Err(refused.to_call_error()),
        };
        request.asker = Some(Asker {
            agent: node.to_string(),
            chain: chain.chain.clone(),
        });
        let id = format!(
            "question-{}",
            self.next_question.fetch_add(1, Ordering::Relaxed) + 1
        );
        info!(participant = %node, question = %id, "A node asked a question");
        Ok(RaisedQuestion {
            id,
            asker: node.to_string(),
            from: node.to_string(),
            request,
            registry: self.registry.clone(),
            routes: self.routes.clone(),
            swarm: self.swarm.clone(),
            questions: self.questions.clone(),
        })
    }

    /// The root's answers to question `id` (EN-2b), delivered to the
    /// request that asked. `Err` when no question waits on the root under
    /// `id`: it was answered, withdrawn, never raised, or waits on a node.
    pub fn answer_question(&self, id: &str, answers: Vec<Answer>) -> Result<(), CallError> {
        let mut questions = locked(&self.questions);
        if !questions
            .get(id)
            .is_some_and(|pending| matches!(pending.at, Hop::Root(_)))
        {
            return Err(CallError::Failed(format!(
                "no question '{id}' is waiting on the root"
            )));
        }
        let pending = questions.remove(id).expect("checked above");
        drop(questions);
        let _ = pending.reply.send(AskReply::Answers(answers));
        Ok(())
    }

    /// `node`'s reply to the question the broker relayed to it as `id`
    /// (EN-2b): its answers, or `escalate`. A reply for a question that
    /// does not wait on `node` — answered, withdrawn, relayed elsewhere — is
    /// dropped with a log line: the connection names who may answer what.
    pub(crate) fn question_reply(&self, node: &str, id: &str, reply: AskReply) {
        let mut questions = locked(&self.questions);
        if !questions
            .get(id)
            .is_some_and(|pending| matches!(&pending.at, Hop::Node(at) if at == node))
        {
            warn!(participant = %node, question = %id, "Dropping a reply to a question not relayed to this node");
            return;
        }
        let pending = questions.remove(id).expect("checked above");
        drop(questions);
        let _ = pending.reply.send(reply);
    }
}
