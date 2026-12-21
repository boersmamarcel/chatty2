//! The swarm kit's in-process root (`KitRoot`, `StartedBroker`, `ROOT_MODEL`),
//! moved out of `swarm_kit.rs` (AGE-1321).

use chatty_core::settings::models::execution_settings::ExecutionSettingsModel;
use chatty_core::settings::models::models_store::ModelConfig;
use chatty_core::settings::models::providers_store::{ProviderConfig, ProviderType};
use chatty_tool_api::execution_types::ApprovalMode;

use super::swarm_kit::*;

pub(crate) const ROOT_MODEL: &str = "kit/root";

/// The kit's running broker as the in-process root sees it: its direct
/// handle, already started.
pub(crate) struct StartedBroker(pub(crate) std::sync::Arc<dyn chatty_fabric::Transport>);

#[async_trait::async_trait]
impl chatty_core::services::lazy_broker::LazyBroker for StartedBroker {
    async fn transport(
        &self,
    ) -> anyhow::Result<Option<std::sync::Arc<dyn chatty_fabric::Transport>>> {
        Ok(Some(self.0.clone()))
    }

    fn bound_sockets(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }

    fn take_run_messages(&self) -> Vec<String> {
        self.0.take_run_messages()
    }

    async fn post_message(
        &self,
        to: &str,
        text: String,
    ) -> anyhow::Result<chatty_fabric::MessageStatus> {
        chatty_core::services::lazy_broker::post_as_root(self.0.as_ref(), to, text)
            .await
            .map_err(anyhow::Error::from)
    }
}

/// The root as a real agent, in this process: its model is `ROOT_MODEL` on
/// the kit's SSE endpoint, it delegates through the kit's broker, and its
/// shell asks a human before every command. The receiver gets each
/// approval its tools raise; `approvals` answers them.
pub(crate) struct KitRoot {
    agent: std::sync::Arc<chatty_core::factories::AgentClient>,
    pub approvals: chatty_tool_api::execution_approval_store::ExecutionApprovalStore,
    pub(crate) raised: tokio::sync::mpsc::UnboundedReceiver<
        chatty_tool_api::execution_approval_store::ApprovalNotification,
    >,
    /// Each approval that left the store: answered, or withdrawn.
    pub resolved: tokio::sync::mpsc::UnboundedReceiver<
        chatty_tool_api::execution_approval_store::ApprovalResolution,
    >,
    /// Where its `invoke_agent` sends delegation progress; empty until
    /// [`watch_progress`](Self::watch_progress).
    progress_slot: chatty_core::tools::invoke_agent_tool::InvokeAgentProgressSlot,
}

impl KitRoot {
    pub(crate) async fn build(kit: &SwarmKit) -> Self {
        Self::build_with_mode(kit, ApprovalMode::AlwaysAsk).await
    }

    /// As [`build`](Self::build), with the root's own tools under
    /// `approval_mode`.
    pub(crate) async fn build_with_mode(kit: &SwarmKit, approval_mode: ApprovalMode) -> Self {
        use chatty_core::factories::{AgentBuildContext, AgentClient, AgentServices};
        use chatty_core::models::clarification_store::ClarificationStore;
        use chatty_tool_api::execution_approval_store::ExecutionApprovalStore;
        use chatty_tool_api::write_approval_store::WriteApprovalStore;

        let _ = chatty_core::init_repositories();
        let mut approvals = ExecutionApprovalStore::new();
        let (raised_tx, raised) = tokio::sync::mpsc::unbounded_channel();
        let (resolved_tx, resolved) = tokio::sync::mpsc::unbounded_channel();
        approvals.set_notifiers(raised_tx, resolved_tx);
        let settings = ExecutionSettingsModel {
            enabled: true,
            workspace_dir: Some(kit.workspace().to_string_lossy().into_owned()),
            fetch_enabled: false,
            memory_enabled: false,
            approval_mode,
            ..ExecutionSettingsModel::default()
        };
        let ctx = AgentBuildContext {
            pending_approvals: Some(approvals.get_pending_approvals()),
            pending_clarifications: Some(ClarificationStore::new().get_pending_clarifications()),
            pending_write_approvals: Some(WriteApprovalStore::new().get_pending_approvals()),
            ..AgentBuildContext::from_services(AgentServices {
                exec_settings: Some(settings),
                lazy_broker: Some(std::sync::Arc::new(StartedBroker(kit.broker().transport()))),
                local_agents: kit.roster.clone(),
                ..AgentServices::default()
            })
        };
        let provider = ProviderConfig::new("Fake SSE".to_string(), ProviderType::OpenRouter)
            .with_api_key("swarm-kit-key".to_string())
            .with_base_url(kit.sse.base_url());
        let model = ModelConfig::new(
            ROOT_MODEL.to_string(),
            ROOT_MODEL.to_string(),
            ProviderType::OpenRouter,
            ROOT_MODEL.to_string(),
        );
        let built = AgentClient::from_model_config_with_tools(&model, &provider, ctx)
            .await
            .expect("the root agent builds");
        Self {
            agent: std::sync::Arc::new(built.client),
            approvals,
            raised,
            resolved,
            progress_slot: built.invoke_agent_progress_slot,
        }
    }

    /// Every delegation progress event the root's `invoke_agent` sends
    /// from now on, as the session would hear it.
    pub(crate) fn watch_progress(
        &self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<
        chatty_core::tools::invoke_agent_tool::InvokeAgentProgress,
    > {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *self.progress_slot.lock() = Some(tx);
        rx
    }

    /// Run one prompt to its end through the production stream path, on a
    /// task of its own; its answer text.
    pub(crate) fn run(&self, prompt: &str) -> tokio::task::JoinHandle<String> {
        use chatty_core::services::StreamChunk;
        use futures::StreamExt;
        let agent = self.agent.clone();
        let contents = vec![rig_core::message::UserContent::text(prompt)];
        tokio::spawn(async move {
            let mut stream = chatty_core::services::stream_prompt(
                &agent,
                Vec::new(),
                contents,
                None,
                None,
                None,
                chatty_core::services::turn_budget::TurnBudget::new(10),
            )
            .await
            .expect("the root's stream opens");
            let mut answer = String::new();
            while let Some(chunk) = stream.next().await {
                match chunk.expect("the root's stream does not fail") {
                    StreamChunk::Text(text) => answer.push_str(&text),
                    StreamChunk::Error(error) => panic!("the root's run failed: {error}"),
                    _ => {}
                }
            }
            answer
        })
    }

    /// The next approval the root's tools raise.
    pub(crate) async fn next_approval(
        &mut self,
    ) -> chatty_tool_api::execution_approval_store::ApprovalNotification {
        tokio::time::timeout(DEADLINE, self.raised.recv())
            .await
            .expect("an approval is raised before the deadline")
            .expect("the approval channel is open")
    }

    pub(crate) fn deny(&self, id: &str) {
        use chatty_tool_api::execution_approval_store::ApprovalDecision;
        assert!(self.approvals.resolve(id, ApprovalDecision::Denied));
    }

    pub(crate) fn approve(&self, id: &str) {
        use chatty_tool_api::execution_approval_store::ApprovalDecision;
        assert!(self.approvals.resolve(id, ApprovalDecision::Approved));
    }
}
