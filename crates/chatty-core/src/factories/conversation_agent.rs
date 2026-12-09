//! The typed half of [`Conversation`]'s agent handling.
//!
//! `models` may not name factory, service or tool types (ADR-0122), so
//! `Conversation` stores the agent, the shell session and the invoke_agent
//! progress slot type-erased. These inherent impls build and downcast them,
//! keeping the public signatures other crates call.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use chatty_tool_api::PendingArtifacts;
use tracing::trace;

use super::AgentClient;
use super::agent_factory::{AgentBuildContext, BuiltAgent};
use crate::models::Conversation;
use crate::models::conversation::{ErasedAgent, ErasedArc};
use crate::repositories::ConversationData;
use crate::services::shell_service::ShellSession;
use crate::settings::models::models_store::ModelConfig;
use crate::settings::models::providers_store::ProviderConfig;
use crate::tools::invoke_agent_tool::InvokeAgentProgressSlot;

fn downcast<T: std::any::Any + Send + Sync>(value: ErasedArc) -> Arc<T> {
    value.downcast::<T>().unwrap_or_else(|_| {
        panic!(
            "Conversation holds a {} of another type",
            std::any::type_name::<T>()
        )
    })
}

/// Build the agent for a conversation: the pending-artifacts handle, the
/// workspace dir it was built with, and the erased products.
async fn build(
    model_config: &ModelConfig,
    provider_config: &ProviderConfig,
    ctx: AgentBuildContext,
) -> Result<(PendingArtifacts, Option<PathBuf>, ErasedAgent)> {
    let pending_artifacts: PendingArtifacts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let agent_workspace_dir = ctx
        .exec_settings
        .as_ref()
        .and_then(|settings| settings.workspace_dir.as_ref())
        .map(PathBuf::from);

    // Shell session is created inside the factory when execution is enabled.
    // The factory returns it so we can store it on the Conversation for reuse
    // across agent rebuilds (MCP changes, model switches).
    let ctx = AgentBuildContext {
        pending_artifacts: Some(pending_artifacts.clone()),
        shell_session: None, // Factory creates session on-demand when execution is enabled
        ..ctx
    };
    let built: BuiltAgent =
        AgentClient::from_model_config_with_tools(model_config, provider_config, ctx)
            .await
            .context("Failed to create agent from config")?;
    let agent: ErasedArc = Arc::new(built.client);
    let shell_session = built.shell_session.map(|s| s as ErasedArc);
    let invoke_agent_progress_slot: ErasedArc = built.invoke_agent_progress_slot;
    Ok((
        pending_artifacts,
        agent_workspace_dir,
        ErasedAgent {
            agent,
            shell_session,
            invoke_agent_progress_slot,
        },
    ))
}

fn log_url(provider_config: &ProviderConfig) -> String {
    provider_config
        .base_url
        .as_ref()
        .map(|url| format!(" with URL: {}", url))
        .unwrap_or_else(|| " (using default URL)".to_string())
}

impl Conversation {
    /// Create a new conversation from model and provider config
    pub async fn new(
        id: String,
        title: String,
        model_config: &ModelConfig,
        provider_config: &ProviderConfig,
        ctx: AgentBuildContext,
    ) -> Result<Self> {
        trace!(
            "Initializing conversation with provider: {:?}{}, model: {}",
            provider_config.provider_type,
            log_url(provider_config),
            model_config.model_identifier
        );
        let (pending_artifacts, agent_workspace_dir, built) =
            build(model_config, provider_config, ctx).await?;
        Ok(Self::new_with_agent(
            id,
            title,
            model_config,
            pending_artifacts,
            agent_workspace_dir,
            built,
        ))
    }

    /// Restore a conversation from persisted data
    pub async fn from_data(
        data: ConversationData,
        model_config: &ModelConfig,
        provider_config: &ProviderConfig,
        ctx: AgentBuildContext,
    ) -> Result<Self> {
        trace!(
            "Restoring conversation {} with provider: {:?}{}, model: {}",
            data.id,
            provider_config.provider_type,
            log_url(provider_config),
            model_config.model_identifier
        );
        let (pending_artifacts, agent_workspace_dir, built) =
            build(model_config, provider_config, ctx).await?;
        Self::from_data_with_agent(
            data,
            model_config,
            pending_artifacts,
            agent_workspace_dir,
            built,
        )
    }

    /// Get the agent. Returns a cheap `Arc` clone rather than a deep copy of
    /// rig's `AgentConfig` (finding B1, AGE-219).
    pub fn agent(&self) -> Arc<AgentClient> {
        downcast(self.erased_agent())
    }

    /// Set the agent and model synchronously (for model switching without
    /// blocking). The model's prices come with it, so the next turn is
    /// costed at the new model's rates.
    pub fn set_agent(
        &mut self,
        agent: Arc<AgentClient>,
        model_config: &ModelConfig,
        agent_workspace_dir: Option<PathBuf>,
    ) {
        self.replace_agent(agent, model_config, agent_workspace_dir);
    }

    /// Get the shell session for this conversation (if enabled)
    pub fn shell_session(&self) -> Option<Arc<ShellSession>> {
        self.erased_shell_session().map(downcast)
    }

    /// Set or replace the shell session for this conversation
    pub fn set_shell_session(&mut self, session: Option<Arc<ShellSession>>) {
        self.replace_shell_session(session.map(|s| s as ErasedArc));
    }

    /// Get the invoke_agent progress slot for this conversation's agent
    pub fn invoke_agent_progress_slot(&self) -> InvokeAgentProgressSlot {
        downcast(self.erased_progress_slot())
    }

    /// Set the invoke_agent progress slot (after agent rebuild)
    pub fn set_invoke_agent_progress_slot(&mut self, slot: InvokeAgentProgressSlot) {
        self.replace_progress_slot(slot);
    }
}
