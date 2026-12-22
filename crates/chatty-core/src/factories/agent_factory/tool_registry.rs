use std::collections::HashSet;

/// Boolean flags indicating which native tools are available.
///
/// Used to register tool names, generate the tool listing for the LLM,
/// and build the system prompt tool summary.
#[derive(Clone, Debug, Default)]
pub struct ToolAvailability {
    pub fs_read: bool,
    pub doc_retriever: bool,
    pub fs_write: bool,
    pub list_mcp: bool,
    pub fetch: bool,
    pub shell: bool,
    pub git: bool,
    pub search: bool,
    pub add_attachment: bool,
    /// `view_image`: the agent looks at an image itself (needs a model that takes images).
    pub view_image: bool,
    pub excel_read: bool,
    pub excel_write: bool,
    pub docx_read: bool,
    pub docx_write: bool,
    pub pptx_read: bool,
    pub pptx_write: bool,
    pub pdf_to_image: bool,
    pub pdf_info: bool,
    pub pdf_extract_text: bool,
    /// `list_archive` (AGE-1785): needs filesystem reads.
    pub archive_list: bool,
    /// `extract_archive` (AGE-1785): needs filesystem writes.
    pub archive_extract: bool,
    pub data_query: bool,
    pub compile_typst: bool,
    pub execute_code: bool,
    pub memory: bool,
    pub search_web: bool,
    pub browser: bool,
    pub browser_use: bool,
    pub daytona: bool,
    pub publish_module: bool,
    pub ask_user: bool,
    pub terminal: bool,
    pub terminal_run: bool,
    /// `list_agents` and `invoke_agent`: the agent may delegate (PL-S2 DP-1).
    pub agents: bool,
    /// `send_message`: offered to every worker with a broker-made
    /// connection, whatever its delegation rights (tree messages, TM-1).
    pub send_message: bool,
    /// `write_todos` and `verify_completion` (AGE-2324): off for the main
    /// agent unless the `plan` tool group is on; a leader's profile turns
    /// it on.
    pub plan: bool,
}

/// Native tool names an MCP tool may never take, whatever this agent's
/// availability: a later registration of the same name would replace the
/// native tool (AGE-3620). Some of these are registered only under
/// conditions decided after the MCP filter runs; reserving them always
/// keeps an MCP server from answering in their place.
pub(super) fn always_reserved_native_names() -> HashSet<String> {
    use crate::tools::{
        AskUserTool, CreateChartTool, PublishModuleTool, VerifyCompletionTool, WriteTodosTool,
        best_of_tool::BestOfTool,
    };
    use rig_agent::tool::Tool;

    [
        AskUserTool::NAME,
        WriteTodosTool::NAME,
        VerifyCompletionTool::NAME,
        CreateChartTool::NAME,
        // `LoadToolsTool`'s name constant is private to `tool_loading`.
        "load_tools",
        BestOfTool::NAME,
        PublishModuleTool::NAME,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

pub(super) fn active_native_tool_names(tools: &ToolAvailability) -> HashSet<String> {
    let mut names = HashSet::from([
        String::from("list_tools"),
        String::from("read_skill"),
        // Pure arithmetic, in every build and every availability (AGE-942).
        String::from("calculate"),
    ]);

    if tools.plan {
        names.insert(String::from("write_todos"));
        names.insert(String::from("verify_completion"));
    }

    if tools.agents {
        names.insert(String::from("list_agents"));
        names.insert(String::from("invoke_agent"));
    }

    if tools.ask_user {
        names.insert(String::from("ask_user"));
    }
    if tools.list_mcp {
        names.insert(String::from("list_mcp_services"));
    }
    if tools.fetch {
        names.insert(String::from("fetch"));
    }
    if tools.fs_read {
        names.extend(
            ["read_file", "read_binary", "list_directory", "glob_search"]
                .into_iter()
                .map(String::from),
        );
    }
    if tools.doc_retriever {
        names.insert(String::from("doc_retriever"));
    }
    if tools.fs_write {
        names.extend(
            [
                "write_file",
                "final_answer",
                "create_directory",
                "delete_file",
                "move_file",
                "apply_diff",
            ]
            .into_iter()
            .map(String::from),
        );
    }
    if tools.shell {
        names.extend(
            [
                "shell_execute",
                "shell_set_env",
                "shell_cd",
                "shell_status",
                "background_task",
            ]
            .into_iter()
            .map(String::from),
        );
    }
    if tools.git {
        names.extend(
            [
                "git_status",
                "git_diff",
                "git_log",
                "git_add",
                "git_create_branch",
                "git_switch_branch",
                "git_commit",
                "git_merge",
            ]
            .into_iter()
            .map(String::from),
        );
    }
    if tools.search {
        names.extend(
            ["search_code", "find_files", "find_definition"]
                .into_iter()
                .map(String::from),
        );
    }
    if tools.add_attachment {
        names.insert(String::from("add_attachment"));
    }
    if tools.view_image {
        names.insert(String::from("view_image"));
    }
    if tools.excel_read {
        names.insert(String::from("read_excel"));
    }
    if tools.excel_write {
        names.extend(["write_excel", "edit_excel"].into_iter().map(String::from));
    }
    if tools.docx_read {
        names.insert(String::from("read_docx"));
    }
    if tools.docx_write {
        names.insert(String::from("write_docx"));
    }
    if tools.pptx_read {
        names.insert(String::from("read_pptx"));
    }
    if tools.pptx_write {
        names.insert(String::from("write_pptx"));
    }
    if tools.pdf_to_image {
        names.insert(String::from("pdf_to_image"));
    }
    if tools.pdf_info {
        names.insert(String::from("pdf_info"));
    }
    if tools.pdf_extract_text {
        names.insert(String::from("pdf_extract_text"));
    }
    if tools.archive_list {
        names.insert(String::from("list_archive"));
    }
    if tools.archive_extract {
        names.insert(String::from("extract_archive"));
    }
    if tools.data_query {
        names.extend(
            [
                "query_data",
                "describe_data",
                "profile_data",
                "file_structure_detector",
            ]
            .into_iter()
            .map(String::from),
        );
    }
    if tools.compile_typst {
        names.insert(String::from("compile_typst"));
    }
    if tools.execute_code {
        names.insert(String::from("execute_code"));
    }
    if tools.memory {
        names.extend(
            ["remember", "save_skill", "search_memory"]
                .into_iter()
                .map(String::from),
        );
    }
    if tools.search_web {
        names.insert(String::from("search_web"));
    }
    if tools.browser {
        names.extend(
            [
                "browser_navigate",
                "browser_snapshot",
                "browser_screenshot",
                "browser_console",
                "browser_network",
                "browser_resize",
                "browser_click",
                "browser_type",
                "browser_select",
            ]
            .into_iter()
            .map(String::from),
        );
    }
    if tools.browser_use {
        names.insert(String::from("browser_use"));
    }
    if tools.daytona {
        names.insert(String::from("daytona_run"));
    }
    if tools.publish_module {
        names.insert(String::from("publish_wasm_module"));
    }
    if tools.terminal {
        names.insert(String::from("terminal_read"));
    }
    if tools.terminal_run {
        names.insert(String::from("terminal_run"));
    }
    if tools.send_message {
        names.insert(String::from("send_message"));
    }

    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_includes_baseline_tools() {
        let names = active_native_tool_names(&ToolAvailability::default());
        for tool in ["read_skill", "list_tools", "calculate"] {
            assert!(names.contains(tool), "{tool} must always be present");
        }
        // Baseline count: 3 always-on tools. The todo tools are not among
        // them (AGE-2324): they follow `ToolAvailability::plan`.
        assert_eq!(names.len(), 3);
        assert!(!names.contains("write_todos"));
        assert!(
            active_native_tool_names(&ToolAvailability {
                plan: true,
                ..Default::default()
            })
            .contains("write_todos")
        );
    }

    #[test]
    fn includes_fs_read_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            fs_read: true,
            ..Default::default()
        });
        for tool in ["read_file", "read_binary", "list_directory", "glob_search"] {
            assert!(names.contains(tool), "{tool} missing for fs_read");
        }
        assert!(!names.contains("doc_retriever"));
    }

    #[test]
    fn includes_doc_retriever_when_enabled() {
        let names = active_native_tool_names(&ToolAvailability {
            doc_retriever: true,
            ..Default::default()
        });
        assert!(names.contains("doc_retriever"));
    }

    #[test]
    fn includes_fs_write_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            fs_write: true,
            ..Default::default()
        });
        for tool in [
            "write_file",
            "final_answer",
            "create_directory",
            "delete_file",
            "move_file",
            "apply_diff",
        ] {
            assert!(names.contains(tool), "{tool} missing for fs_write");
        }
    }

    #[test]
    fn includes_shell_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            shell: true,
            ..Default::default()
        });
        for tool in ["shell_execute", "shell_set_env", "shell_cd", "shell_status"] {
            assert!(names.contains(tool), "{tool} missing for shell");
        }
    }

    #[test]
    fn includes_git_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            git: true,
            ..Default::default()
        });
        for tool in [
            "git_status",
            "git_diff",
            "git_log",
            "git_add",
            "git_create_branch",
            "git_switch_branch",
            "git_commit",
            "git_merge",
        ] {
            assert!(names.contains(tool), "{tool} missing for git");
        }
    }

    #[test]
    fn includes_search_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            search: true,
            ..Default::default()
        });
        for tool in ["search_code", "find_files", "find_definition"] {
            assert!(names.contains(tool), "{tool} missing for search");
        }
    }

    #[test]
    fn includes_list_mcp_tool() {
        let names = active_native_tool_names(&ToolAvailability {
            list_mcp: true,
            ..Default::default()
        });
        assert!(
            names.contains("list_mcp_services"),
            "list_mcp_services missing for list_mcp"
        );
        // Mutation tools should NOT be present
        assert!(!names.contains("add_mcp_service"));
        assert!(!names.contains("delete_mcp_service"));
        assert!(!names.contains("edit_mcp_service"));
    }

    #[test]
    fn includes_excel_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            excel_read: true,
            excel_write: true,
            ..Default::default()
        });
        for tool in ["read_excel", "write_excel", "edit_excel"] {
            assert!(names.contains(tool), "{tool} missing for excel");
        }
    }

    #[test]
    fn includes_docx_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            docx_read: true,
            docx_write: true,
            ..Default::default()
        });
        for tool in ["read_docx", "write_docx"] {
            assert!(names.contains(tool), "{tool} missing for docx");
        }
    }

    #[test]
    fn includes_archive_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            archive_list: true,
            archive_extract: true,
            ..Default::default()
        });
        for tool in ["list_archive", "extract_archive"] {
            assert!(names.contains(tool), "{tool} missing for archive");
        }
    }

    #[test]
    fn includes_pptx_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            pptx_read: true,
            pptx_write: true,
            ..Default::default()
        });
        assert!(names.contains("read_pptx"), "read_pptx missing for pptx");
        assert!(names.contains("write_pptx"), "write_pptx missing for pptx");
    }

    #[test]
    fn includes_pdf_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            pdf_to_image: true,
            pdf_info: true,
            pdf_extract_text: true,
            ..Default::default()
        });
        for tool in ["pdf_to_image", "pdf_info", "pdf_extract_text"] {
            assert!(names.contains(tool), "{tool} missing for pdf");
        }
    }

    #[test]
    fn includes_data_query_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            data_query: true,
            ..Default::default()
        });
        for tool in [
            "query_data",
            "describe_data",
            "profile_data",
            "file_structure_detector",
        ] {
            assert!(names.contains(tool), "{tool} missing for data_query");
        }
    }

    #[test]
    fn includes_memory_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            memory: true,
            ..Default::default()
        });
        for tool in ["remember", "save_skill", "search_memory"] {
            assert!(names.contains(tool), "{tool} missing for memory");
        }
    }

    #[test]
    fn includes_single_flag_tools() {
        // Tools that are a single flag → single tool name
        let cases = [
            ("fetch", "fetch"),
            ("add_attachment", "add_attachment"),
            ("view_image", "view_image"),
            ("compile_typst", "compile_typst"),
            ("execute_code", "execute_code"),
            ("search_web", "search_web"),
            ("browser_use", "browser_use"),
            ("daytona", "daytona_run"),
            ("publish_module", "publish_wasm_module"),
            ("terminal", "terminal_read"),
            ("terminal_run", "terminal_run"),
            ("agents", "invoke_agent"),
            ("agents", "list_agents"),
        ];

        for (flag, expected_tool) in cases {
            let mut tools = ToolAvailability::default();
            match flag {
                "fetch" => tools.fetch = true,
                "add_attachment" => tools.add_attachment = true,
                "view_image" => tools.view_image = true,
                "compile_typst" => tools.compile_typst = true,
                "execute_code" => tools.execute_code = true,
                "search_web" => tools.search_web = true,
                "browser_use" => tools.browser_use = true,
                "daytona" => tools.daytona = true,
                "publish_module" => tools.publish_module = true,
                "terminal" => tools.terminal = true,
                "terminal_run" => tools.terminal_run = true,
                "agents" => tools.agents = true,
                _ => unreachable!(),
            }
            let names = active_native_tool_names(&tools);
            assert!(
                names.contains(expected_tool),
                "flag {flag} should register tool {expected_tool}"
            );
        }
    }

    #[test]
    fn includes_browser_tools() {
        let names = active_native_tool_names(&ToolAvailability {
            browser: true,
            ..Default::default()
        });
        for tool in [
            "browser_navigate",
            "browser_snapshot",
            "browser_screenshot",
            "browser_console",
            "browser_network",
            "browser_resize",
            "browser_click",
            "browser_type",
            "browser_select",
        ] {
            assert!(names.contains(tool), "{tool} missing for browser");
        }
        // The cloud tool is a separate flag and must not ride along.
        assert!(!names.contains("browser_use"));
    }

    #[test]
    fn all_flags_enabled_produces_superset() {
        let all = ToolAvailability {
            fs_read: true,
            doc_retriever: true,
            fs_write: true,
            list_mcp: true,
            fetch: true,
            shell: true,
            git: true,
            search: true,
            add_attachment: true,
            view_image: true,
            excel_read: true,
            excel_write: true,
            docx_read: true,
            docx_write: true,
            pptx_read: true,
            pptx_write: true,
            pdf_to_image: true,
            pdf_info: true,
            pdf_extract_text: true,
            archive_list: true,
            archive_extract: true,
            data_query: true,
            compile_typst: true,
            execute_code: true,
            memory: true,
            search_web: true,
            browser: true,
            browser_use: true,
            daytona: true,
            publish_module: true,
            ask_user: true,
            terminal: true,
            terminal_run: true,
            agents: true,
            plan: true,
            send_message: true,
        };
        let names = active_native_tool_names(&all);
        // Every individual flag's tools should be present
        let none_names = active_native_tool_names(&ToolAvailability::default());
        assert!(names.len() > none_names.len());
        // All baseline tools still present
        for tool in &none_names {
            assert!(names.contains(tool));
        }
    }

    #[test]
    fn disabled_flags_do_not_leak_tools() {
        let names = active_native_tool_names(&ToolAvailability::default());
        // These should NOT be present when all flags are false
        for tool in [
            "read_file",
            "doc_retriever",
            "write_file",
            "final_answer",
            "shell_execute",
            "git_status",
            "search_code",
            "read_excel",
            "pdf_info",
            "fetch",
            "search_web",
            "remember",
            "browser_navigate",
            "browser_screenshot",
            "browser_use",
            "daytona_run",
            "execute_code",
            "compile_typst",
            "terminal_read",
            "terminal_run",
            "list_agents",
            "invoke_agent",
        ] {
            assert!(
                !names.contains(tool),
                "{tool} should NOT be present when all flags are false"
            );
        }
    }
}
