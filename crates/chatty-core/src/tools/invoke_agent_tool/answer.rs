use super::*;

impl InvokeAgentTool {
    /// The delegated task asked a question: get it answered and send the
    /// answer back down on the same task.
    ///
    /// `Err` is the reason the delegation cannot continue, worded for the
    /// model.
    pub(super) async fn answer_input_required(
        &self,
        config: &A2aAgentConfig,
        task_id: &str,
        request: A2aClarificationRequest,
    ) -> Result<(), String> {
        let request_id = request.id.clone();
        let answers = match self.relay_up(config, &request).await {
            Some(answers) => answers?,
            None => self.ask(&config.name, task_id, request.questions).await?,
        };
        self.client
            .send_task_input(config, task_id, &request_id, &answers)
            .await
            .map_err(|e| undeliverable(&config.name, e))
    }

    /// A question the broker delivered to this root call under `id`
    /// (EN-2b): ask the human, showing who asked and what it relays
    /// literally ([`ClarifyingQuestion::forwarded`]), and send the answers
    /// back to the broker for the worker that asked.
    async fn answer_question(
        &self,
        transport: &dyn Transport,
        agent: &str,
        id: &str,
        request: AskRequest,
    ) -> Result<(), String> {
        if self.clarifications.is_none() {
            let first = request.questions.first().map(|q| q.question.as_str());
            return Err(nobody_can_answer(agent, first));
        }
        let answers = self
            .ask(agent, id, ClarifyingQuestion::forwarded(request))
            .await?;
        let answers = answers
            .into_iter()
            .map(|a| Answer {
                id: a.id,
                answer: a.answer,
                custom: a.custom,
            })
            .collect();
        transport
            .answer(id, answers)
            .await
            .map_err(|e| undeliverable(agent, e))
    }

    /// Answer what a call over the fabric is waiting on: a forwarded
    /// question or approval, asked of the human. `Err`
    /// is why the delegation cannot go on. Dropping this withdraws the copy
    /// raised here (TB-7).
    pub(super) async fn answer_parked(
        &self,
        transport: &dyn Transport,
        agent: &str,
        parked: Parked,
    ) -> Result<(), String> {
        match parked {
            Parked::Question { id, request } => {
                self.answer_question(transport, agent, &id, request).await
            }
            Parked::Approval { id, request } => {
                self.answer_approval(transport, agent, &id, request).await;
                Ok(())
            }
        }
    }

    /// A third-party peer's question, asked of the human through this
    /// worker's broker connection (EN-2b): a `human.ask` whose origin this
    /// code sets to the peer — never anything the peer or the model wrote —
    /// so whoever answers sees the peer behind this worker. `None` when the
    /// transport carries no questions up (the root, or no fabric), and this
    /// agent's own human is asked instead.
    async fn relay_up(
        &self,
        config: &A2aAgentConfig,
        request: &A2aClarificationRequest,
    ) -> Option<Result<Vec<ClarificationAnswer>, String>> {
        let transport = self.transport.as_ref()?;
        let ask = AskRequest {
            questions: request
                .questions
                .iter()
                .map(|q| Question {
                    id: q.id.clone(),
                    question: q.question.clone(),
                    options: q.options.clone(),
                })
                .collect(),
            asker: None,
            origin: Some(QuestionOrigin {
                agent: config.name.clone(),
                origin: AgentOrigin::RemoteConfigured,
            }),
        };
        info!(agent = %config.name, request = %request.id, "A third-party agent asked a question; relaying it up");
        let answers = transport.ask(ask).await?;
        Some(
            answers
                .map(|answers| {
                    answers
                        .into_iter()
                        .map(|a| ClarificationAnswer {
                            id: a.id,
                            answer: a.answer,
                            custom: a.custom,
                        })
                        .collect()
                })
                .map_err(|e| {
                    format!(
                        "Agent '{}' asked a question that went unanswered: {e}",
                        config.name
                    )
                }),
        )
    }

    /// Ask `questions` on this agent's own store — at the root, the human's
    /// popover — and wait for the answers. `asked_as` names the request in
    /// the log.
    async fn ask(
        &self,
        agent: &str,
        asked_as: &str,
        questions: Vec<ClarifyingQuestion>,
    ) -> Result<Vec<ClarificationAnswer>, String> {
        let Some(pending) = self.clarifications.as_ref() else {
            let first = questions.first().map(|q| q.question.as_str());
            return Err(nobody_can_answer(agent, first));
        };

        info!(
            agent = %agent,
            request = %asked_as,
            questions = questions.len(),
            "A delegated agent asked a question; asking the human"
        );
        request_clarification(pending, questions)
            .await
            .map_err(|e| format!("Agent '{agent}' asked a question that went unanswered: {e}"))
    }
}

impl InvokeAgentTool {
    /// A node under this root call is waiting on an execution or write
    /// approval, which the broker forwarded here under `id` (EN-2a): ask the
    /// human, always — this root's approval mode and a callee's sandbox
    /// never decide it — with the request shown literally, and send the
    /// verdict back to the broker. Deny and timeout both go back as a
    /// denial; dropping this future (a cancelled turn, a withdrawn request)
    /// withdraws the card.
    async fn answer_approval(
        &self,
        transport: &dyn Transport,
        agent: &str,
        id: &str,
        request: ApprovalRequest,
    ) {
        let detail = ApprovalDetail::forwarded(request);
        let approved = match self.approvals.as_ref() {
            None => {
                warn!(agent = %agent, approval = %id, "A forwarded approval nobody here can give; denying");
                false
            }
            Some(stores) => {
                info!(
                    agent = %agent,
                    approval = %id,
                    kind = ?detail.kind,
                    "The broker forwarded an approval to the root; asking the human"
                );
                let decided = match detail.kind {
                    ApprovalKind::Exec => {
                        request_relayed_execution_approval(&stores.execution, detail).await
                    }
                    ApprovalKind::Write => {
                        request_relayed_write_approval(&stores.write, detail).await
                    }
                };
                decided.unwrap_or_else(|e| {
                    warn!(agent = %agent, error = %e, "A forwarded approval went unanswered; denying");
                    false
                })
            }
        };
        let verdict = if approved {
            ApprovalVerdict::Approved
        } else {
            ApprovalVerdict::Denied
        };
        // A lost verdict ends nothing here: the worker's own store settles
        // it (its timeout is a denial), and a worker that went away ends
        // the call on its own.
        if let Err(e) = transport.approve(id, verdict).await {
            warn!(agent = %agent, approval = %id, error = %e, "A forwarded approval's verdict could not be delivered");
        }
    }
}

/// Why a delegation ends on a question: nobody here can answer it. Names
/// the question as its asker wrote it.
fn nobody_can_answer(agent: &str, question: Option<&str>) -> String {
    format!(
        "Agent '{agent}' asked a question and nobody here can answer it: {}",
        question.unwrap_or("(no question text)")
    )
}

/// Why an answer never reached the agent that asked for it.
fn undeliverable(agent: &str, error: impl std::fmt::Display) -> String {
    format!("Agent '{agent}' asked a question, but the answer could not be delivered: {error:#}")
}
