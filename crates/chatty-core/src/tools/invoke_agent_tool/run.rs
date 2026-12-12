use super::*;

impl InvokeAgentTool {
    pub(super) async fn run(
        &self,
        args: InvokeAgentArgs,
    ) -> Result<InvokeAgentOutput, InvokeAgentError> {
        let agent_name = args.agent.trim().to_string();
        let mut prompt = args.prompt.trim().to_string();
        // An empty handle is no handle: a plain call.
        let handle = args
            .handle
            .as_deref()
            .map(str::trim)
            .filter(|handle| !handle.is_empty())
            .map(str::to_string);

        if agent_name.is_empty() {
            return Err(InvokeAgentError::NotFound(
                "Agent name cannot be empty".to_string(),
            ));
        }
        if prompt.is_empty() {
            return Err(InvokeAgentError::InvocationFailed(
                "Prompt cannot be empty".to_string(),
            ));
        }
        // The model the caller chose (ADR-0123), checked before anything starts.
        let model = match args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            Some(model) => {
                Some(requested_model(model).map_err(InvokeAgentError::InvocationFailed)?)
            }
            None => None,
        };
        // A lead that keeps its notes in the workspace offers every note
        // file to its other callees (AGE-1295).
        if let Some(store) = self.note_store.as_ref() {
            prompt = store.offer(&agent_name, prompt);
        }

        // The run already stopped on a spent budget (AGE-903): nothing new
        // starts.
        let stopped = self.budget_stop.borrow().clone();
        if let Some(headline) = stopped {
            info!(agent = %agent_name, "Refusing to delegate: this run's budget is spent");
            return Err(InvokeAgentError::BudgetExhausted {
                agent: agent_name,
                headline,
                partial: String::new(),
                messages: Vec::new(),
            });
        }

        // 0. The tenant's cap (AGE-416), ahead of resolving the agent: a
        //    leader over its cap starts nothing, so nothing below — the
        //    `Started` progress event, the `message/stream` call that makes
        //    the broker spawn a worker — happens. Without a gate this is a
        //    no-op and the call is exactly what it was.
        if let Some(gate) = self.spend_gate.as_ref()
            && let Err(refused) = gate.check().await
        {
            warn!(
                agent = %agent_name,
                month_to_date_usd = refused.month_to_date_usd,
                cap_usd = refused.cap_usd,
                "Refusing to delegate: the spend cap is exceeded"
            );
            // A spent cap stops the run like a refused model call (AGE-903).
            if let Some(headline) = find_budget_exhausted(&refused.to_string()) {
                self.stop_on_budget(&headline);
            }
            return Err(InvokeAgentError::CapExceeded(refused));
        }

        // 1. A local spec (PL-D4: outranks a remote).: a spec, run as a chatty child in its
        //    own process. Reached only over the fabric connection (ADR-0020,
        //    BI-7): there is no loopback-HTTP fallback any more, because
        //    that route now refuses every role (`loopback_refuses_roles`).
        if let Some(local) = self
            .local_agents
            .iter()
            .map(String::as_str)
            .find(|local| *local == agent_name)
        {
            let transport = self.fabric_transport(local).await?;
            // The broker checks what is left against the chain and
            // refuses a spent budget itself, with an edge-log row.
            info!(agent = %local, "Delegating to a local worker over the fabric");
            self.note_delegation();
            self.send_progress(InvokeAgentProgress::Started {
                agent_name: local.to_string(),
                prompt: prompt.clone(),
                source: ToolSource::Local,
            });
            return self
                .call_over_fabric(
                    transport.as_ref(),
                    local,
                    &prompt,
                    args.include_trace,
                    handle,
                    args.files,
                    model,
                )
                .await;
        }

        // 2. A configured remote A2A agent.
        if let Some(config) = self.remote_agents.iter().find(|a| a.name == agent_name) {
            // The broker keeps handles (RC-3); a remote has its own state.
            if let Some(handle) = handle {
                return Err(InvokeAgentError::InvocationFailed(format!(
                    "'{agent_name}' is a remote agent; handle '{handle}' can only keep a \
                     local agent's conversation. Call it without `handle`."
                )));
            }
            // A remote agent runs on its own model (ADR-0123).
            if args.model.is_some() {
                return Err(InvokeAgentError::InvocationFailed(format!(
                    "'{agent_name}' is a remote agent; `model` can only choose a local \
                     agent's model. Call it without `model`."
                )));
            }
            // A remote agent reads none of the caller's input files.
            if args.files.is_some() {
                return Err(InvokeAgentError::InvocationFailed(format!(
                    "'{agent_name}' is a remote agent; `files` can only narrow a local \
                     agent's input files. Call it without `files`."
                )));
            }
            if !config.enabled {
                return Err(InvokeAgentError::Disabled(format!(
                    "Remote agent '{}' is disabled. Enable it in Settings → A2A Agents.",
                    agent_name
                )));
            }

            self.check_budget(&agent_name)?;
            info!(agent = %agent_name, url = %config.url, "Invoking remote A2A agent");
            self.warn_if_outside_the_fleet(&agent_name, AgentOrigin::RemoteConfigured, &config.url);
            self.note_delegation();
            self.send_progress(InvokeAgentProgress::Started {
                agent_name: agent_name.clone(),
                prompt: prompt.clone(),
                source: ToolSource::ExternalService {
                    name: agent_name.clone(),
                },
            });
            return self
                .call_streaming(config, &prompt, args.include_trace)
                .await;
        }

        // 3. Not found
        let available: Vec<String> = self
            .remote_agents
            .iter()
            .map(|a| a.name.clone())
            .chain(self.local_agents.iter().cloned())
            .collect();

        // `list_agents` also lists running nodes (`<spec>-<n>`). Routing to
        // one specific node needs broker work that does not exist yet, so say
        // so instead of a bare "No agent named".
        let node_hint = agent_name
            .rsplit_once('-')
            .filter(|(spec, n)| {
                !n.is_empty()
                    && n.chars().all(|c| c.is_ascii_digit())
                    && self.local_agents.iter().any(|local| local == spec)
            })
            .map(|(spec, _)| {
                format!(
                    " '{agent_name}' looks like a running node of '{spec}'; invoke_agent \
                     cannot address one node, call '{spec}' instead."
                )
            })
            .unwrap_or_default();

        Err(InvokeAgentError::NotFound(format!(
            "No agent named '{}'.{} Available agents: {}",
            agent_name,
            node_hint,
            if available.is_empty() {
                "none".to_string()
            } else {
                available.join(", ")
            }
        )))
    }
}
