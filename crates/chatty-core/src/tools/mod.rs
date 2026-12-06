pub use chatty_tool_api::tool_error::{ToolError, map_tool_error};

#[cfg(test)]
mod map_tool_error_tests {
    use super::*;

    /// The regression this exists for: rig redacted every typed tool error to
    /// "the tool failed" before it reached the model or the transcript.
    #[test]
    fn message_survives_into_model_feedback() {
        let err = ToolError::OperationFailed(
            "navigation failed: ERR_NETWORK_CHANGED (A network change was detected)".into(),
        );
        let mapped = map_tool_error("browser_navigate", err);

        let feedback = mapped.model_feedback().unwrap_or_default();
        assert!(
            feedback.contains("ERR_NETWORK_CHANGED"),
            "the model must see the real error, got {feedback:?}"
        );
        assert!(
            feedback.contains("browser_navigate"),
            "the model must see which tool failed, got {feedback:?}"
        );
        assert_ne!(feedback, "the tool failed");
    }

    /// The prefix and the sniffer in `llm_service` are one contract: this text
    /// is the only signal that the call failed. They broke apart silently once.
    #[test]
    fn failures_are_recognisable_as_errors_downstream() {
        let mapped = map_tool_error(
            "compile_typst",
            ToolError::OperationFailed("Typst compilation failed:\nunknown variable".into()),
        );
        let feedback = mapped.model_feedback().unwrap_or_default();
        assert!(
            crate::services::llm_service::tool_result_looks_like_error(feedback),
            "a failure the transport reads as success becomes a phantom result, got {feedback:?}"
        );
    }

    #[test]
    fn transport_failures_classify_as_network() {
        let mapped = map_tool_error(
            "browser_navigate",
            ToolError::OperationFailed("ERR_NETWORK_CHANGED".into()),
        );
        assert_eq!(mapped.kind(), rig_agent::tool::ToolErrorKind::Network);
    }

    #[test]
    fn workspace_refusals_classify_as_permission_denied() {
        let mapped = map_tool_error(
            "write_file",
            ToolError::OperationFailed("path is outside the workspace".into()),
        );
        assert_eq!(
            mapped.kind(),
            rig_agent::tool::ToolErrorKind::PermissionDenied
        );
    }

    #[test]
    fn unclassifiable_failures_still_carry_their_message() {
        let mapped = map_tool_error(
            "some_tool",
            ToolError::OperationFailed("something specific went wrong".into()),
        );
        assert_eq!(mapped.kind(), rig_agent::tool::ToolErrorKind::Other);
        assert!(
            mapped
                .model_feedback()
                .unwrap_or_default()
                .contains("something specific went wrong")
        );
    }
}

pub mod add_attachment_tool;
pub mod agent_todo_tool;
#[cfg(feature = "archive")]
pub use chatty_tools_docs::archive_tool;
#[cfg(all(test, feature = "archive", feature = "pdf", feature = "docx"))]
mod archive_read_tests;
pub mod ask_user_tool;
pub mod best_of_tool;
#[cfg(feature = "browser")]
pub use chatty_browser::browser_tools;
pub use chatty_browser::browser_use_tool;
pub mod calculate_tool;
pub mod chart_tool;
#[cfg(feature = "duckdb")]
pub use chatty_tools_docs::data_query_tool;
pub mod daytona_tool;
pub mod doc_retriever_tool;
#[cfg(feature = "docx")]
pub use chatty_tools_docs::docx_tool;
#[cfg(feature = "excel")]
pub use chatty_tools_docs::excel_tool;
pub mod execute_code_tool;
pub mod fetch_tool;
#[cfg(feature = "duckdb")]
pub mod file_structure_tool;
pub mod filesystem_tool;
pub mod filesystem_write_tool;
pub mod git_tool;
mod html_entities;
pub mod invoke_agent_tool;
pub mod list_agents_tool;
pub mod list_mcp_tool;
pub mod list_tools_tool;
#[cfg(feature = "mcp")]
pub mod mcp_tool_adapter;
pub mod passages;
mod path_utils;
#[cfg(feature = "pdf")]
pub use chatty_tools_docs::{pdf_extract_text_tool, pdf_info_tool, pdf_to_image_tool};
pub mod plugin_tool;
#[cfg(feature = "pptx")]
pub use chatty_tools_docs::pptx_tool;
pub mod publish_module_tool;
pub mod read_skill_tool;
pub mod remember_tool;
pub mod save_skill_tool;
pub mod search_memory_tool;
pub mod search_tool;
pub mod search_web_tool;
pub mod send_message_tool;
pub mod shell_tool;
pub mod terminal_read_tool;
pub mod terminal_run_tool;
#[cfg(test)]
pub mod test_helpers;
#[cfg(feature = "math-render")]
pub use chatty_tools_docs::typst_tool;
pub mod view_image_tool;
pub mod worker_progress;

pub use add_attachment_tool::{AddAttachmentTool, PendingArtifacts};
pub use agent_todo_tool::{VerifyCompletionTool, WriteTodosTool};
#[cfg(feature = "archive")]
pub use archive_tool::{ExtractArchiveTool, ListArchiveTool};
pub use ask_user_tool::AskUserTool;
pub use browser_use_tool::BrowserUseTool;
pub use calculate_tool::CalculateTool;
pub use chart_tool::CreateChartTool;
#[cfg(feature = "duckdb")]
pub use data_query_tool::{DescribeDataTool, HttpReads, ProfileDataTool, QueryDataTool};
pub use daytona_tool::DaytonaTool;
pub use doc_retriever_tool::DocRetrieverTool;
#[cfg(feature = "docx")]
pub use docx_tool::{ReadDocxTool, WriteDocxTool};
#[cfg(feature = "excel")]
pub use excel_tool::{EditExcelTool, ReadExcelTool, WriteExcelTool};
pub use execute_code_tool::ExecuteCodeTool;
pub use fetch_tool::FetchTool;
#[cfg(feature = "duckdb")]
pub use file_structure_tool::FileStructureTool;
pub use filesystem_tool::{GlobSearchTool, ListDirectoryTool, ReadBinaryTool, ReadFileTool};
pub use filesystem_write_tool::{
    ApplyDiffTool, CreateDirectoryTool, DeleteFileTool, FinalAnswerTool, MoveFileTool,
    WriteFileTool,
};
pub use git_tool::{
    GitAddTool, GitCommitTool, GitCreateBranchTool, GitDiffTool, GitLogTool, GitMergeTool,
    GitStatusTool, GitSwitchBranchTool,
};
pub use invoke_agent_tool::{InvokeAgentTool, LOCAL_AGENT_NAME};
pub use list_agents_tool::ListAgentsTool;
pub use list_mcp_tool::ListMcpTool;
pub use list_tools_tool::ListToolsTool;
#[cfg(feature = "pdf")]
pub use pdf_extract_text_tool::PdfExtractTextTool;
#[cfg(feature = "pdf")]
pub use pdf_info_tool::PdfInfoTool;
#[cfg(feature = "pdf")]
pub use pdf_to_image_tool::PdfToImageTool;
#[cfg(feature = "pptx")]
pub use pptx_tool::{ReadPptxTool, WritePptxTool};
pub use publish_module_tool::PublishModuleTool;
pub use read_skill_tool::ReadSkillTool;
pub use remember_tool::RememberTool;
pub use save_skill_tool::{SKILL_TITLE_PREFIX, SaveSkillTool};
pub use search_memory_tool::{
    SearchMemoryTool, build_memory_context_block, merge_search_results, select_context_hits,
};
pub use search_tool::{FindDefinitionTool, FindFilesTool, SearchCodeTool};
pub use search_web_tool::SearchWebTool;
pub use send_message_tool::SendMessageTool;
pub use shell_tool::{
    BackgroundTaskTool, ShellCdTool, ShellExecuteTool, ShellSetEnvTool, ShellStatusTool,
};
pub use terminal_read_tool::TerminalReadTool;
pub use terminal_run_tool::TerminalRunTool;
#[cfg(feature = "math-render")]
pub use typst_tool::CompileTypstTool;
pub use view_image_tool::ViewImageTool;
pub use worker_progress::{progress_text_for_event, worker_executable};

/// Guard tests: no node of a built-in tool's parameter schema leaves Gemini
/// without a type.
///
/// Gemini rejects requests containing `type: ""`, which rig 0.42's `infer_type`
/// produced for a schema object with no `type`, no `properties` and no
/// composition keyword. rig 0.46 keeps its Gemini schema types private
/// (AGE-1151), so the guard reads the JSON schema for the same condition.
#[cfg(test)]
pub(crate) mod gemini_compat_tests {
    use rig_core::completion::ToolDefinition;
    use serde_json::Value;

    /// Recursively assert that every schema node states or implies a type.
    pub(crate) fn assert_no_empty_types(schema: &Value, path: &str) {
        let Some(node) = schema.as_object() else {
            return;
        };
        let typed = node.get("type").is_some_and(|t| match t {
            Value::String(t) => !t.is_empty(),
            Value::Array(types) => !types.is_empty(),
            _ => false,
        });
        let implied = ["properties", "anyOf", "oneOf", "allOf", "enum", "$ref"]
            .iter()
            .any(|key| node.contains_key(*key));
        assert!(
            typed || implied,
            "Gemini schema 'type' is empty at path '{path}'"
        );
        if let Some(items) = node.get("items") {
            assert_no_empty_types(items, &format!("{path}.items"));
        }
        if let Some(Value::Object(props)) = node.get("properties") {
            for (key, val) in props {
                assert_no_empty_types(val, &format!("{path}.{key}"));
            }
        }
        for key in ["anyOf", "oneOf", "allOf"] {
            if let Some(Value::Array(variants)) = node.get(key) {
                for (i, variant) in variants.iter().enumerate() {
                    assert_no_empty_types(variant, &format!("{path}.{key}[{i}]"));
                }
            }
        }
    }

    /// Assert a [`ToolDefinition`]'s parameters leave no node untyped.
    fn check_gemini_compat(def: ToolDefinition) {
        assert_no_empty_types(&def.parameters, def.name.as_str());
    }

    #[tokio::test]
    async fn fetch_tool_gemini_compat() {
        use crate::tools::fetch_tool::FetchTool;
        let tool = FetchTool::new(None);
        check_gemini_compat(rig_agent::tool::tool_definition(&tool));
    }

    #[tokio::test]
    async fn chart_tool_gemini_compat() {
        use crate::tools::chart_tool::CreateChartTool;
        let tool = CreateChartTool::new(None);
        check_gemini_compat(rig_agent::tool::tool_definition(&tool));
    }

    #[tokio::test]
    async fn daytona_tool_gemini_compat() {
        use crate::tools::daytona_tool::DaytonaTool;
        let tool = DaytonaTool::new("dummy".to_string(), None);
        check_gemini_compat(rig_agent::tool::tool_definition(&tool));
    }

    #[tokio::test]
    async fn terminal_read_tool_gemini_compat() {
        use crate::services::terminal::TmuxSource;
        use crate::tools::terminal_read_tool::TerminalReadTool;
        let tool = TerminalReadTool::new(std::sync::Arc::new(TmuxSource::new()), 1024);
        check_gemini_compat(rig_agent::tool::tool_definition(&tool));
    }

    #[tokio::test]
    async fn search_web_tool_gemini_compat() {
        use crate::tools::search_web_tool::SearchWebTool;
        let tool = SearchWebTool::new_fallback(10);
        check_gemini_compat(rig_agent::tool::tool_definition(&tool));
    }
}
