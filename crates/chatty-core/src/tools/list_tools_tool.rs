use crate::factories::agent_factory::ToolAvailability;
use crate::tools::ToolError;
use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};

/// Arguments for the list_tools tool (no arguments needed)
#[derive(Deserialize, Serialize)]
pub struct ListToolsArgs {}

/// Output from the list_tools tool
#[derive(Debug, Serialize)]
pub struct ListToolsOutput {
    pub tools: Vec<ToolInfo>,
    pub note: String,
}

/// Information about a single tool
#[derive(Debug, Clone, Serialize)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub source: String, // "native" or "mcp:{server_name}"
}

/// Tool that lists all available tools (both native and MCP)
#[derive(Clone)]
pub struct ListToolsTool {
    native_tools: Vec<ToolInfo>,
    mcp_tools: Vec<ToolInfo>,
}

impl ListToolsTool {
    /// Create a new ListToolsTool with the specified tool availability and optional MCP tools.
    ///
    /// `mcp_tool_info` is a list of (server_name, tool_name, tool_description) tuples
    /// extracted from the MCP service so the model can discover them via `list_tools`.
    pub fn new_with_config(
        tools: &ToolAvailability,
        mcp_tool_info: Vec<(String, String, String)>,
    ) -> Self {
        let mut native_tools = vec![ToolInfo {
            name: "list_tools".to_string(),
            description: "List all available tools (both native and MCP)".to_string(),
            source: "native".to_string(),
        }];
        if tools.plan {
            native_tools.extend(vec![
            ToolInfo {
                name: "write_todos".to_string(),
                description: "Keep a todo list the user can follow, for a task with several distinct steps; skip it for a question or a task of a couple of tool calls.".to_string(),
                source: "native".to_string(),
            },
            ToolInfo {
                name: "verify_completion".to_string(),
                description: "Check a plan of 3 or more todos against concrete evidence before the final reply; finished todos stay done if it fails.".to_string(),
                source: "native".to_string(),
            },
            ]);
        }

        if tools.list_mcp {
            native_tools.push(ToolInfo {
                name: "list_mcp_services".to_string(),
                description: "List all configured MCP servers (names, enabled state). Use to see which MCP integrations are available.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.fetch {
            native_tools.push(ToolInfo {
                name: "fetch".to_string(),
                description: "Fetch a URL and return its content as readable text. HTML pages are converted to plain text. Use for documentation lookups, web pages, or API responses.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.fs_read {
            if tools.doc_retriever {
                native_tools.push(ToolInfo {
                    name: "doc_retriever".to_string(),
                    description: "Search local Markdown/text documentation with BM25 and return top matching chunks with file paths, section titles, line spans, scores, and compact text. Use only when you need exact rules, definitions, or formulas. Do not use for merchant-specific facts or table values; use profile_data/query_data for those.".to_string(),
                    source: "native".to_string(),
                });
            }
            native_tools.extend(vec![
                ToolInfo {
                    name: "read_file".to_string(),
                    description: "Read the contents of a text file within the workspace. Supports optional start_line and end_line for range-based reads; large reads are auto-chunked and return next_start_line so you can continue incrementally."
                        .to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "read_binary".to_string(),
                    description: "Read a binary file and return base64-encoded data".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "list_directory".to_string(),
                    description: "List the contents of a directory within the workspace"
                        .to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "glob_search".to_string(),
                    description: "Search for files matching a glob pattern within the workspace"
                        .to_string(),
                    source: "native".to_string(),
                },
            ]);
        }

        if tools.fs_write {
            native_tools.extend(vec![
                ToolInfo {
                    name: "final_answer".to_string(),
                    description: "Normalize and write a final answer to a workspace file. Use this instead of write_file for benchmark or factoid tasks once you have the answer candidate; defaults to answer.txt and supports optional formatting guidance.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "write_file".to_string(),
                    description: "Create or overwrite a file within the workspace, or append to it (\"append\": true). Best for new files or small rewrites; write a large new file in parts with append, and for large existing files prefer apply_diff or an in-place shell edit to avoid very large tool payloads.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "create_directory".to_string(),
                    description: "Create a new directory within the workspace".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "delete_file".to_string(),
                    description: "Delete a file within the workspace".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "move_file".to_string(),
                    description: "Move or rename a file within the workspace".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "apply_diff".to_string(),
                    description: "Apply a targeted edit to a file by replacing specific content. Prefer this over write_file when changing only part of a larger file."
                        .to_string(),
                    source: "native".to_string(),
                },
            ]);
        }

        if tools.shell {
            native_tools.extend(vec![
                ToolInfo {
                    name: "shell_execute".to_string(),
                    description: "Execute a command in a persistent shell session that preserves state (env vars, working directory) across calls".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "shell_set_env".to_string(),
                    description: "Set an environment variable in the persistent shell session".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "shell_cd".to_string(),
                    description: "Change the working directory in the persistent shell session".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "shell_status".to_string(),
                    description: "Get the current status of the persistent shell session (cwd, env vars, pid, uptime)".to_string(),
                    source: "native".to_string(),
                },
            ]);
        }

        if tools.git {
            native_tools.extend(vec![
                ToolInfo {
                    name: "git_status".to_string(),
                    description: "Check the current status of the git repository (branch, staged, modified, untracked files)".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "git_diff".to_string(),
                    description: "View changes in the git repository (staged or unstaged)".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "git_log".to_string(),
                    description: "View recent commit history".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "git_add".to_string(),
                    description: "Stage files for the next commit (requires user confirmation)".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "git_create_branch".to_string(),
                    description: "Create a new git branch from current HEAD".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "git_switch_branch".to_string(),
                    description: "Switch to an existing git branch".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "git_commit".to_string(),
                    description: "Commit staged changes with a message (requires user confirmation)".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "git_merge".to_string(),
                    description: "Merge a branch into the current branch (requires user confirmation)".to_string(),
                    source: "native".to_string(),
                },
            ]);
        }

        if tools.search {
            native_tools.extend(vec![
                ToolInfo {
                    name: "search_code".to_string(),
                    description: "Search for a text pattern or regex in the workspace using ripgrep. Returns matching lines with file paths and line numbers. Requires 'rg' (ripgrep) to be installed.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "find_files".to_string(),
                    description: "Find files matching a glob pattern within the workspace. Returns matching file paths relative to the workspace root.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "find_definition".to_string(),
                    description: "Find definitions of a symbol (function, class, struct, etc.) in the workspace. Searches Rust, JavaScript/TypeScript, and Python files.".to_string(),
                    source: "native".to_string(),
                },
            ]);
        }

        if tools.add_attachment {
            native_tools.push(ToolInfo {
                name: "add_attachment".to_string(),
                description: "Display an image or PDF file inline in the chat response. Use this to show generated plots, charts, screenshots, or documents. Supported formats: PNG, JPG, JPEG, GIF, WebP, SVG, BMP (images), PDF (documents). Maximum file size: 5MB.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.view_image {
            native_tools.push(ToolInfo {
                name: "view_image".to_string(),
                description: "Look at an image file in the workspace yourself: the image is shown to you in the result. Use it on screenshots, charts and diagrams you or a tool produced, and say what you saw. PNG, JPEG, GIF, WebP; maximum 3 MB.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.excel_read {
            native_tools.push(ToolInfo {
                name: "read_excel".to_string(),
                description: "Read an Excel spreadsheet and return structured data as JSON with a markdown table preview. Supports .xlsx, .xls, .xlsm, .xlsb, .ods formats.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.excel_write {
            native_tools.extend(vec![
                ToolInfo {
                    name: "write_excel".to_string(),
                    description: "Create a new Excel (.xlsx) file with data, formatting, formulas, merged cells, and auto-filters.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "edit_excel".to_string(),
                    description: "Edit an existing Excel file by applying targeted modifications (set cells, add sheets, delete rows, formulas, formatting). Warning: rewrites the file, which may lose original formatting/macros.".to_string(),
                    source: "native".to_string(),
                },
            ]);
        }

        if tools.pptx_read {
            native_tools.push(ToolInfo {
                name: "read_pptx".to_string(),
                description: "Read a PowerPoint presentation and return slide titles, text, tables, and optional speaker notes.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.pptx_write {
            native_tools.push(ToolInfo {
                name: "write_pptx".to_string(),
                description: "Create a new PowerPoint (.pptx) file from structured JSON slides containing titles, text boxes, bullet lists, and tables.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.pdf_to_image {
            native_tools.push(ToolInfo {
                name: "pdf_to_image".to_string(),
                description: "Convert PDF pages to PNG images and display them inline in chat. Use when you need to visually inspect PDF content or the model lacks native PDF support. Maximum 20 pages per call, configurable DPI (72-300).".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.pdf_info {
            native_tools.push(ToolInfo {
                name: "pdf_info".to_string(),
                description: "Get metadata and structural information about a PDF file: page count, page dimensions, title, author, creation date, etc.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.pdf_extract_text {
            native_tools.push(ToolInfo {
                name: "pdf_extract_text".to_string(),
                description: "Extract text content from PDF pages. Returns raw text from specified pages or all pages. Maximum 50 pages per call.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.archive_list {
            native_tools.push(ToolInfo {
                name: "list_archive".to_string(),
                description: "List the members of a zip archive (.zip) without extracting it: names, sizes, compressed sizes, directories.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.archive_extract {
            native_tools.push(ToolInfo {
                name: "extract_archive".to_string(),
                description: "Extract a zip archive (.zip) into a new folder at the workspace root (not the output folder) and list the extracted files, to read with the other readers. Overwrites nothing; refuses zip bombs, '..' or absolute member paths and symlinks.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.data_query {
            native_tools.extend(vec![
                ToolInfo {
                    name: "file_structure_detector".to_string(),
                    description: "Inspect a workspace or subdirectory and return a compact map of files, data schemas, tiny previews, JSON shapes, and Markdown heading outlines. Use first for data-analysis tasks.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "query_data".to_string(),
                    description: "Run SQL queries against local Parquet, CSV, or JSON files using DuckDB. Supports aggregations, joins, window functions, and all standard SQL.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "describe_data".to_string(),
                    description: "Inspect the schema and statistics of a local data file (Parquet, CSV, JSON). Returns column names, types, row count, and file size.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "profile_data".to_string(),
                    description: "Profile a local data file generically. Returns schema, row count, compact sample rows, numeric stats, categorical top values, null counts, likely important low-cardinality columns, and notes. Use early for data-analysis tasks before writing custom code or many SQL queries.".to_string(),
                    source: "native".to_string(),
                },
            ]);
        }

        if tools.compile_typst {
            native_tools.push(ToolInfo {
                name: "compile_typst".to_string(),
                description: "Compile Typst markup into a PDF file and save it to disk. Supports headings, paragraphs, tables, math expressions, code blocks, lists, and multi-page documents.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.execute_code {
            native_tools.push(ToolInfo {
                name: "execute_code".to_string(),
                description: "Execute code in an isolated sandbox. Python may use the built-in Monty interpreter for simple snippets and fall back to Docker automatically; javascript, typescript, rust, and bash use Docker. State persists throughout the conversation. No network access.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.memory {
            native_tools.extend(vec![
                ToolInfo {
                    name: "remember".to_string(),
                    description: "Store important information in persistent memory for future conversations. Use for key facts, decisions, user preferences, or project context.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "save_skill".to_string(),
                    description: "Save a reusable multi-step procedure to persistent memory for automatic recall in future conversations. Use after successfully solving a new type of multi-step task.".to_string(),
                    source: "native".to_string(),
                },
                ToolInfo {
                    name: "search_memory".to_string(),
                    description: "Search persistent memory for previously stored information. Use to recall facts, decisions, or context from past conversations.".to_string(),
                    source: "native".to_string(),
                },
            ]);
        }

        if tools.search_web {
            native_tools.push(ToolInfo {
                name: "search_web".to_string(),
                description: "Search the web for up-to-date information. Use this first when you need current information, recent events, or anything not in your training data.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.browser {
            for (name, description) in [
                (
                    "browser_navigate",
                    "Open a URL in the built-in browser. Localhost and workspace-local file:// URLs only — this is for reviewing pages you built, not for browsing the web.",
                ),
                (
                    "browser_snapshot",
                    "Read the current page as an accessibility tree with stable [eN] element refs.",
                ),
                (
                    "browser_screenshot",
                    "Capture the page as a PNG; it is shown in chat and attached to your next turn.",
                ),
                (
                    "browser_console",
                    "Drain console output and uncaught exceptions since the last call.",
                ),
                (
                    "browser_network",
                    "Drain network activity since the last call, highlighting failures and 4xx/5xx.",
                ),
                (
                    "browser_resize",
                    "Resize the viewport to check responsive behaviour.",
                ),
                (
                    "browser_click",
                    "Left-click an element by its snapshot ref; asks the user first off localhost.",
                ),
                (
                    "browser_type",
                    "Replace a text field's contents by its snapshot ref; asks the user first off localhost.",
                ),
                (
                    "browser_select",
                    "Choose an option in a dropdown (<select>) by its snapshot ref and the option's label or value; asks the user first off localhost.",
                ),
            ] {
                native_tools.push(ToolInfo {
                    name: name.to_string(),
                    description: description.to_string(),
                    source: "native".to_string(),
                });
            }
        }

        if tools.browser_use {
            native_tools.push(ToolInfo {
                name: "browser_use".to_string(),
                description: "Automate browser tasks using the browser-use cloud service. Describe what you want the browser agent to do in natural language. The agent controls a real browser and returns the result.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.daytona {
            native_tools.push(ToolInfo {
                name: "daytona_run".to_string(),
                description: "Execute code in an isolated Daytona cloud sandbox. Creates a secure, ephemeral environment, runs your code, returns the output, and cleans up automatically.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.terminal {
            native_tools.push(ToolInfo {
                name: "terminal_read".to_string(),
                description:
                    "Read the user's own terminal (a tab they shared, or their tmux panes) as plain text. Read-only."
                        .to_string(),
                source: "native".to_string(),
            });
        }

        if tools.terminal_run {
            native_tools.push(ToolInfo {
                name: "terminal_run".to_string(),
                description: "Run one command in a terminal tab the user shared as Read + run: their own shell, not the sandbox. Every command needs their approval, even under auto-approve.".to_string(),
                source: "native".to_string(),
            });
        }

        if tools.send_message {
            native_tools.push(ToolInfo {
                name: "send_message".to_string(),
                description: "Send a short message to the agent that gave you your current task, without waiting for a reply.".to_string(),
                source: "native".to_string(),
            });
        }

        // read_skill is always available — it's the on-demand companion to the slim
        // skill descriptions shown in the automatic context block.
        native_tools.push(ToolInfo {
            name: "read_skill".to_string(),
            description: "Load the full step-by-step instructions for a skill by name. \
                          Skills are listed with a one-line description in automatic context — \
                          call this before executing any skill to get the complete procedure."
                .to_string(),
            source: "native".to_string(),
        });

        // So is calculate, in every build (AGE-942).
        native_tools.push(ToolInfo {
            name: "calculate".to_string(),
            description: "Evaluate an arithmetic expression exactly, in decimal, with \
                          percent, change, round and statistics (mean, median, stdev, …)."
                .to_string(),
            source: "native".to_string(),
        });

        let mcp_tools = mcp_tool_info
            .into_iter()
            .map(|(server_name, tool_name, tool_description)| ToolInfo {
                name: tool_name,
                description: tool_description,
                source: format!("mcp:{}", server_name),
            })
            .collect();

        Self {
            native_tools,
            mcp_tools,
        }
    }
}

impl Tool for ListToolsTool {
    const NAME: &'static str = "list_tools";
    type Error = ToolError;
    type Args = ListToolsArgs;
    type Output = ListToolsOutput;

    fn description(&self) -> String {
        "List all available tools including:\n\
                         - fetch: Fetch web URLs and return readable text content\n\
                         - shell_execute: Execute shell/terminal commands in a persistent session\n\
                         - Agent todo tools: write_todos, verify_completion for multi-step task tracking\n\
                         - Filesystem tools: read_file, final_answer, write_file, list_directory, optional doc_retriever, etc.\n\
                         - Git tools: git_status, git_diff, git_log, git_add, git_create_branch, git_switch_branch, git_commit, git_merge\n\
                         - add_attachment: Display images or PDFs inline in chat responses\n\
                         - view_image: Look at an image file yourself (screenshots, charts, diagrams)\n\
                         - PDF tools: pdf_info, pdf_extract_text, pdf_to_image\n\
                         - Data query tools: file_structure_detector, profile_data, query_data, describe_data (workspace/data map and SQL/profile CSV/JSON/Parquet via DuckDB)\n\
                         - MCP tools: External tools from connected servers\n\
                         \n\
                         Use this to discover what capabilities you have for task execution. \
                         The returned list reflects ONLY the tools currently available in this session."
                .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "required": []
        })
    }

    /// Keep the real failure text in front of the user and the model:
    /// rig's default `map_error` redacts it to "the tool failed" (AGE-187).
    fn map_error(&self, error: Self::Error) -> ToolExecutionError {
        crate::tools::map_tool_error(Self::NAME, error)
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        _args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        // Return all tools: native + MCP
        let mut all_tools = self.native_tools.clone();
        all_tools.extend(self.mcp_tools.clone());

        let has_shell = self.native_tools.iter().any(|t| t.name == "shell_execute");
        let has_mcp = !self.mcp_tools.is_empty();

        tracing::info!(
            native_tool_count = self.native_tools.len(),
            mcp_tool_count = self.mcp_tools.len(),
            total_tool_count = all_tools.len(),
            "list_tools called - returning tool inventory"
        );

        // Log each MCP tool for debugging
        for tool in &self.mcp_tools {
            tracing::debug!(
                tool_name = %tool.name,
                source = %tool.source,
                "MCP tool in list_tools output"
            );
        }

        let note = match (has_shell, has_mcp) {
            (true, true) => "IMPORTANT: The 'shell_execute' tool listed above can execute ANY shell/terminal command (ls, pwd, cd, grep, find, cat, curl, git, npm, cargo, etc.) in a persistent session. Use it for all command-line operations. For multi-line Python or shell logic, prefer writing a script via here-doc or a temp file and then running it, instead of large `python -c '...'` one-liners. For verbose commands, prefer quiet flags and targeted slices (for example `curl -fsSL`, `head`, or `sed -n`) so you do not flood the context window. MCP tools from connected servers are also listed above — use them by name.".to_string(),
            (true, false) => "IMPORTANT: The 'shell_execute' tool listed above can execute ANY shell/terminal command (ls, pwd, cd, grep, find, cat, curl, git, npm, cargo, etc.) in a persistent session. Use it for all command-line operations. For multi-line Python or shell logic, prefer writing a script via here-doc or a temp file and then running it, instead of large `python -c '...'` one-liners. For verbose commands, prefer quiet flags and targeted slices (for example `curl -fsSL`, `head`, or `sed -n`) so you do not flood the context window.".to_string(),
            (false, true) => "These are the available tools. MCP tools from connected servers are also listed — use them by name.".to_string(),
            (false, false) => "These are the native tools available.".to_string(),
        };

        Ok(ListToolsOutput {
            tools: all_tools,
            note,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rig_agent::tool::{Tool, ToolContext};

    fn no_tools() -> ToolAvailability {
        ToolAvailability {
            plan: false,
            fs_read: false,
            doc_retriever: false,
            fs_write: false,
            list_mcp: false,
            fetch: false,
            shell: false,
            git: false,
            search: false,
            add_attachment: false,
            view_image: false,
            excel_read: false,
            excel_write: false,
            docx_read: false,
            docx_write: false,
            pptx_read: false,
            pptx_write: false,
            pdf_to_image: false,
            pdf_info: false,
            pdf_extract_text: false,
            archive_list: false,
            archive_extract: false,
            data_query: false,
            compile_typst: false,
            execute_code: false,
            memory: false,
            search_web: false,
            browser: false,
            browser_use: false,
            daytona: false,
            publish_module: false,
            ask_user: false,
            terminal: false,
            terminal_run: false,
            agents: false,
            send_message: false,
        }
    }

    fn all_tools() -> ToolAvailability {
        ToolAvailability {
            plan: true,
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
            send_message: true,
        }
    }

    fn tool_names(output: &ListToolsOutput) -> Vec<String> {
        output.tools.iter().map(|t| t.name.clone()).collect()
    }

    #[tokio::test]
    async fn test_default_has_list_tools_and_read_skill() {
        let tool = ListToolsTool::new_with_config(&ToolAvailability::default(), Vec::new());
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        let names = tool_names(&output);
        assert!(names.contains(&"list_tools".to_string()));
        assert!(names.contains(&"read_skill".to_string()));
        assert!(!names.contains(&"write_todos".to_string()));
        assert!(!names.contains(&"verify_completion".to_string()));
    }

    /// AGE-2324: the todo tools are listed only when they are offered.
    #[tokio::test]
    async fn plan_tools_are_listed_only_when_offered() {
        let tool = ListToolsTool::new_with_config(
            &ToolAvailability {
                plan: true,
                ..ToolAvailability::default()
            },
            Vec::new(),
        );
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        let names = tool_names(&output);
        assert!(names.contains(&"write_todos".to_string()));
        assert!(names.contains(&"verify_completion".to_string()));
    }

    #[tokio::test]
    async fn test_no_tools_returns_minimal_set() {
        let tool = ListToolsTool::new_with_config(&no_tools(), Vec::new());
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        let names = tool_names(&output);
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"list_tools".to_string()));
        assert!(names.contains(&"read_skill".to_string()));
        assert!(names.contains(&"calculate".to_string()));
        assert_eq!(output.note, "These are the native tools available.");
    }

    #[tokio::test]
    async fn test_fs_read_adds_four_tools() {
        let mut avail = no_tools();
        avail.fs_read = true;
        let tool = ListToolsTool::new_with_config(&avail, Vec::new());
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        let names = tool_names(&output);
        for expected in &["read_file", "read_binary", "list_directory", "glob_search"] {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }
        assert!(!names.contains(&"doc_retriever".to_string()));
        // 5 always-present + 4 fs_read
        assert_eq!(names.len(), 7);
    }

    #[tokio::test]
    async fn test_doc_retriever_is_separate_from_fs_read() {
        let mut avail = no_tools();
        avail.fs_read = true;
        avail.doc_retriever = true;
        let tool = ListToolsTool::new_with_config(&avail, Vec::new());
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        let names = tool_names(&output);
        assert!(names.contains(&"doc_retriever".to_string()));
    }

    #[tokio::test]
    async fn test_shell_adds_four_tools() {
        let mut avail = no_tools();
        avail.shell = true;
        let tool = ListToolsTool::new_with_config(&avail, Vec::new());
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        let names = tool_names(&output);
        for expected in &["shell_execute", "shell_set_env", "shell_cd", "shell_status"] {
            assert!(names.contains(&expected.to_string()), "missing {expected}");
        }
        // 5 always-present + 4 shell
        assert_eq!(names.len(), 7);
    }

    #[tokio::test]
    async fn test_all_tools_includes_everything() {
        let tool = ListToolsTool::new_with_config(&all_tools(), Vec::new());
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        let names = tool_names(&output);
        let expected = vec![
            "list_tools",
            "write_todos",
            "verify_completion",
            "read_skill",
            "calculate",
            "list_mcp_services",
            "fetch",
            "doc_retriever",
            "read_file",
            "read_binary",
            "list_directory",
            "glob_search",
            "final_answer",
            "write_file",
            "create_directory",
            "delete_file",
            "move_file",
            "apply_diff",
            "shell_execute",
            "shell_set_env",
            "shell_cd",
            "shell_status",
            "git_status",
            "git_diff",
            "git_log",
            "git_add",
            "git_create_branch",
            "git_switch_branch",
            "git_commit",
            "git_merge",
            "search_code",
            "find_files",
            "find_definition",
            "add_attachment",
            "view_image",
            "read_excel",
            "write_excel",
            "edit_excel",
            "read_pptx",
            "write_pptx",
            "pdf_to_image",
            "pdf_info",
            "pdf_extract_text",
            "list_archive",
            "extract_archive",
            "file_structure_detector",
            "query_data",
            "describe_data",
            "profile_data",
            "compile_typst",
            "execute_code",
            "remember",
            "save_skill",
            "search_memory",
            "search_web",
            "browser_use",
            "daytona_run",
            "terminal_read",
            "terminal_run",
            "send_message",
        ];
        for name in &expected {
            assert!(names.contains(&name.to_string()), "missing {name}");
        }
    }

    #[tokio::test]
    async fn test_mcp_tools_have_correct_source() {
        let mcp = vec![(
            "my-server".to_string(),
            "my_tool".to_string(),
            "desc".to_string(),
        )];
        let tool = ListToolsTool::new_with_config(&no_tools(), mcp);
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        let mcp_tool = output.tools.iter().find(|t| t.name == "my_tool").unwrap();
        assert_eq!(mcp_tool.source, "mcp:my-server");
    }

    #[tokio::test]
    async fn test_note_with_shell_and_mcp() {
        let mut avail = no_tools();
        avail.shell = true;
        let mcp = vec![("srv".into(), "t".into(), "d".into())];
        let tool = ListToolsTool::new_with_config(&avail, mcp);
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        assert!(output.note.contains("shell_execute"));
        assert!(output.note.contains("MCP"));
    }

    #[tokio::test]
    async fn test_note_without_shell_or_mcp() {
        let tool = ListToolsTool::new_with_config(&no_tools(), Vec::new());
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        assert_eq!(output.note, "These are the native tools available.");
    }

    #[tokio::test]
    async fn test_all_native_tools_have_native_source() {
        let tool = ListToolsTool::new_with_config(&all_tools(), Vec::new());
        let output = tool
            .call(&mut ToolContext::new(), ListToolsArgs {})
            .await
            .unwrap();
        for t in &output.tools {
            assert_eq!(t.source, "native", "{} has source {}", t.name, t.source);
        }
    }
}
