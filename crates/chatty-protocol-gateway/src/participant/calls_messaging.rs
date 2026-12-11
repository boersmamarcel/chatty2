use super::*;

impl BrokerCalls {
    /// Queue `params` for its recipient as `caller`, or refuse it, and log
    /// one message row either way.
    pub(super) fn send_message(
        &self,
        peer: &Peer,
        caller: &Caller,
        params: SendMessageParams,
    ) -> MessageStatus {
        let bytes = params.text.len() as u64;
        let to = params.to.clone();
        let sibling_names = self.siblings_named(peer, &to, &params.text);
        let status = self.accept_message(peer, caller, params);
        let outcome = match &status {
            MessageStatus::Pending { .. } => "pending".to_string(),
            MessageStatus::Refused { reason } => format!("refused: {reason}"),
        };
        debug!(from = %peer.name(), %to, %outcome, "send_message");
        EdgeGuard {
            log: self.edges.clone(),
            from: peer.name().to_string(),
            to,
            chain: vec![peer.name().to_string()],
            bytes,
            outcome: None,
            usd: None,
            root_task_id: match caller {
                Caller::Node(node) => node.runs.first().map(|run| run.chain.root_task_id.clone()),
                _ => None,
            },
            sibling_names: Some(sibling_names),
        }
        .write(EdgeKind::Message, outcome);
        status
    }

    /// The siblings of `peer` that its message `text` to `to` names, if `to`
    /// is `peer`'s owner (TM-3): a relay request. Empty for any other
    /// recipient, for the root, and for a name no node was admitted under.
    pub(super) fn siblings_named(&self, peer: &Peer, to: &str, text: &str) -> Vec<String> {
        let Peer::Node(name) = peer else {
            return Vec::new();
        };
        self.registry.relay_siblings_named(name, to, text)
    }

    /// The gate's recipient check, then the pending list's bounds, which
    /// are the effect's quota: taken with the push, or refused. The sender
    /// is who its connection says, and its owner is who the directory says:
    /// the message names only the recipient, and a name that is not the
    /// sender's owner — a sibling, the sender itself, a name nobody has, a
    /// node of another conversation — is not on the tree.
    pub(super) fn accept_message(
        &self,
        peer: &Peer,
        caller: &Caller,
        params: SendMessageParams,
    ) -> MessageStatus {
        let refused = |reason| MessageStatus::Refused { reason };
        let granted = match self.gate(peer, caller, &Request::Post(&params)).outcome {
            Ok(granted) => granted,
            Err(Refused::Message(reason)) => return refused(reason),
            // Nothing else refuses a post; were it to, it is not on the
            // tree.
            Err(_) => return refused(RefusalReason::NotOnTree),
        };
        let recipient = match granted {
            Grant::Post {
                to: PostTo::Root, ..
            } => Some(Recipient::Root),
            Grant::Post {
                to: PostTo::Node(id),
                at: Delivery::Run,
            } => Some(Recipient::Node(id)),
            Grant::Post {
                to: PostTo::Node(id),
                at: Delivery::ToolRound,
            } => Some(Recipient::MidRun(id)),
            // The sender's idle handle (TM-4), named by the sender and
            // the message.
            Grant::Post {
                to: PostTo::Handle, ..
            } => None,
            other => unreachable!("mailbox.post granted as {other:?}"),
        };
        let from = match peer {
            Peer::Root => Sender::Root,
            Peer::Node(name) => match self.registry.node_and_owner(name) {
                Some((sender, _)) => Sender::Node(sender.id()),
                None => return refused(RefusalReason::NotOnTree),
            },
        };

        let id = format!(
            "msg-{}",
            self.next_message.fetch_add(1, Ordering::Relaxed) + 1
        );
        let message = Message {
            id: id.clone(),
            from,
            from_name: peer.name().to_string(),
            text: params.text,
        };
        let pushed = match recipient {
            Some(recipient) => locked(&self.pending)
                .entry(recipient)
                .or_default()
                .push(message),
            None => {
                // The check and the push are one step under the pending
                // lock, so a clear (which needs it) cannot land between
                // them and leave the message on a freed key. Lock order:
                // `handle_pending`, then the handle store's and the
                // registry's locks (taken by `idle_handle_of`); nothing
                // takes them the other way round, and nothing awaits here.
                let mut pending = locked(&self.handle_pending);
                match self.idle_handle_of(peer, &params.to, params.run.as_deref()) {
                    Some(key) => {
                        #[cfg(test)]
                        if let Some(hook) = locked(&self.before_handle_push).as_ref() {
                            hook();
                        }
                        pending.entry(key).or_default().push(message)
                    }
                    None => Err(RefusalReason::NotOnTree),
                }
            }
        };
        match pushed {
            Ok(()) => MessageStatus::Pending { id },
            Err(reason) => refused(reason),
        }
    }

    /// Whose pending list `caller` reads: the root's, or its node's. `None`
    /// for a name no node was admitted under, which has nothing waiting.
    pub(super) fn inbox(&self, caller: &Peer) -> Option<Recipient> {
        match caller {
            Peer::Root => Some(Recipient::Root),
            Peer::Node(name) => self
                .registry
                .node_and_owner(name)
                .map(|(node, _)| Recipient::Node(node.id())),
        }
    }

    /// `caller` is starting a new run — the root's next user turn, a node's
    /// next task: take what is waiting for it, wrapped and oldest first,
    /// and give each sender its allowance back (delivery point b).
    ///
    /// A node's run also opens with what its mid-run list still holds: the
    /// human's or its owner's messages that no tool round of its last run
    /// took (TM-5).
    pub fn start_run(&self, caller: &Peer) -> Vec<String> {
        let Some(inbox) = self.inbox(caller) else {
            return Vec::new();
        };
        let mid_run = match inbox {
            Recipient::Node(id) => Some(Recipient::MidRun(id)),
            Recipient::Root | Recipient::MidRun(_) => None,
        };
        let mut pending = locked(&self.pending);
        [Some(inbox), mid_run]
            .into_iter()
            .flatten()
            .flat_map(|inbox| {
                pending
                    .get_mut(&inbox)
                    .map(|list| {
                        list.start_run();
                        deliver(list)
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    /// The node `caller` is between two tool rounds (TM-5): take its
    /// mid-run list, wrapped and oldest first, one `delivered_mid_run`
    /// message row per message. The senders' allowances for this run stay
    /// spent.
    pub(super) fn take_mid_run(&self, caller: &Peer) -> Vec<String> {
        let Some(Recipient::Node(id)) = self.inbox(caller) else {
            return Vec::new();
        };
        let taken = locked(&self.pending)
            .get_mut(&Recipient::MidRun(id))
            .map(PendingList::take_all)
            .unwrap_or_default();
        for message in &taken {
            debug!(from = %message.from_name, to = %caller.name(), id = %message.id, "Delivered a message mid-run");
            EdgeGuard {
                log: self.edges.clone(),
                from: message.from_name.clone(),
                to: caller.name().to_string(),
                chain: vec![message.from_name.clone()],
                bytes: message.bytes() as u64,
                outcome: None,
                usd: None,
                root_task_id: None,
                sibling_names: None,
            }
            .write(EdgeKind::Message, "delivered_mid_run".to_string());
        }
        taken.iter().map(Message::wrapped).collect()
    }

    /// The node `id`, admitted as `name`, has ended: what was waiting for it
    /// is dropped, one `message` row per message with outcome `dropped`.
    /// Later messages to it are `recipient_ended`.
    pub(crate) fn recipient_ended(&self, id: NodeId, name: &str) {
        let dropped: Vec<Message> = {
            let mut pending = locked(&self.pending);
            [Recipient::Node(id), Recipient::MidRun(id)]
                .iter()
                .filter_map(|inbox| pending.remove(inbox))
                .flat_map(|mut list| list.take_all())
                .collect()
        };
        write_dropped(&self.edges, &dropped, name);
    }
}
