use rig_agent::tool::{Tool, ToolContext, ToolExecutionError};
use serde::{Deserialize, Serialize};

use crate::services::{AgentTaskController, AgentTaskResponse, AgentTodoStatus, TodoEntry};
use crate::tools::ToolError;

fn pending() -> AgentTodoStatus {
    AgentTodoStatus::Pending
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TodoInput {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "pending")]
    pub status: AgentTodoStatus,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub blocked_on: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct WriteTodosArgs {
    #[serde(default)]
    pub goal: Option<String>,
    pub todos: Vec<TodoInput>,
}

/// The agent's todo list: one tool that writes it and updates it, the whole
/// list on every call (AGE-2189, after Claude Code's TodoWrite and Codex's
/// `update_plan`). It replaced `write_todos` + `update_todo`, where a
/// 2-todo plan cost five calls.
#[derive(Clone, Debug)]
pub struct WriteTodosTool {
    controller: AgentTaskController,
}

impl WriteTodosTool {
    pub fn new(controller: AgentTaskController) -> Self {
        Self { controller }
    }
}

impl Tool for WriteTodosTool {
    const NAME: &'static str = "write_todos";
    type Error = ToolError;
    type Args = WriteTodosArgs;
    type Output = AgentTaskResponse;

    fn description(&self) -> String {
        "Keep a todo list the user can follow, for a task with several distinct steps you could lose track of, or when the user asks for a list or plan. \
         Skip it for a question, a single edit or rename, or any task you can finish in a couple of tool calls. \
         No list: 'what does parse_config do?', 'fix the typo in the README', 'rename foo to bar in two files'. List: 'fix the 9 failing tests' (one todo per failure), 'add a setting, wire it into the page and run the tests'. \
         Every call sends the whole list with each todo's current status and replaces the previous one. Call it when statuses change, not after every tool call; you may start a list partway through a task. \
         Up to 12 todos. A blocked todo needs a blocked_reason. If only the user can unblock it, also set blocked_on to \"user\", put the question in blocked_reason, and end the turn with that one question."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "goal": {
                    "type": "string",
                    "description": "Optional: one sentence describing the desired end state."
                },
                "todos": {
                    "type": "array",
                    "description": "The whole ordered list as it stands now, every todo with its current status.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {
                                "type": "string",
                                "description": "Stable short id such as t1, kept the same across calls."
                            },
                            "title": {
                                "type": "string",
                                "description": "Short action-oriented title."
                            },
                            "description": {
                                "type": "string",
                                "description": "Optional: the concrete output that makes this todo done."
                            },
                            "status": {
                                "type": "string",
                                "enum": ["pending", "in_progress", "done", "blocked"],
                                "description": "Current status; pending when left out."
                            },
                            "blocked_reason": {
                                "type": "string",
                                "description": "Required when status is blocked: what stopped it and what you will try next, or the question for the user."
                            },
                            "blocked_on": {
                                "type": "string",
                                "enum": ["user"],
                                "description": "Set to user when only the user can unblock this todo."
                            }
                        },
                        "required": ["id", "title"]
                    }
                }
            },
            "required": ["todos"]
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
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        let todos = args
            .todos
            .into_iter()
            .map(|todo| TodoEntry {
                id: todo.id,
                title: todo.title,
                description: todo.description,
                status: todo.status,
                blocked_reason: todo.blocked_reason,
                blocked_on_user: todo.blocked_on.as_deref().map(str::trim) == Some("user"),
            })
            .collect();
        self.controller
            .write_todos(args.goal, todos)
            .map_err(|error| ToolError::OperationFailed(error.to_string()))
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub struct VerifyCompletionArgs {
    pub goal_achieved: bool,
    pub reason: String,
    pub evidence: Vec<String>,
    #[serde(default)]
    pub reflection: Option<String>,
}

#[derive(Clone, Debug)]
pub struct VerifyCompletionTool {
    controller: AgentTaskController,
}

impl VerifyCompletionTool {
    pub fn new(controller: AgentTaskController) -> Self {
        Self { controller }
    }
}

impl Tool for VerifyCompletionTool {
    const NAME: &'static str = "verify_completion";
    type Error = ToolError;
    type Args = VerifyCompletionArgs;
    type Output = AgentTaskResponse;

    fn description(&self) -> String {
        "Check a plan written by write_todos against evidence before writing the final reply: one concrete evidence line per todo. \
         Every count or state in the evidence names where it was read: the commit SHA, artifact path or run ID, with the open and pending counts together. \
         If goal_achieved is false, done todos stay done: fix what was found and send the list again with write_todos. Only for a plan of 3 or more todos; skip it otherwise."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "goal_achieved": {
                    "type": "boolean",
                    "description": "True only when the requested end state is achieved."
                },
                "reason": {
                    "type": "string",
                    "description": "One sentence explaining the verification result."
                },
                "evidence": {
                    "type": "array",
                    "description": "One concrete evidence line per todo, e.g. 't1: file exists and test passed'.",
                    "items": { "type": "string" }
                },
                "reflection": {
                    "type": "string",
                    "description": "Required when goal_achieved is false; explain what verification revealed."
                }
            },
            "required": ["goal_achieved", "reason", "evidence"]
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
        args: Self::Args,
    ) -> Result<Self::Output, Self::Error> {
        self.controller
            .verify_completion(
                args.goal_achieved,
                args.reason,
                args.evidence,
                args.reflection,
            )
            .map_err(|error| ToolError::OperationFailed(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AGE-479 / AGE-2324: the description is the gate. It names the cases
    /// that get no list, and states no numeric threshold: "3 or more" made
    /// models write lists of exactly 3 for every request.
    #[test]
    fn write_todos_description_names_the_negative_cases() {
        let description = WriteTodosTool::new(AgentTaskController::new()).description();
        assert!(description.contains("Skip it for a question, a single edit or rename"));
        assert!(description.contains("a couple of tool calls"));
        assert!(!description.contains("3 or more"), "{description}");
        assert!(!description.contains("fewer than 3"), "{description}");
    }

    /// AGE-2188: worked examples on both sides of the line, and a list may
    /// start partway through a task.
    #[test]
    fn write_todos_description_gives_examples_and_allows_a_late_plan() {
        let description = WriteTodosTool::new(AgentTaskController::new()).description();
        assert!(description.contains("No list: 'what does parse_config do?'"));
        assert!(description.contains("'fix the typo in the README'"));
        assert!(description.contains("List: 'fix the 9 failing tests'"));
        assert!(description.contains("start a list partway through a task"));
        assert!(!description.contains("before starting the work"));
    }

    /// AGE-2189: one tool for the whole list; nothing points at the removed
    /// `update_todo`.
    #[test]
    fn write_todos_description_says_the_whole_list_comes_every_call() {
        let description = WriteTodosTool::new(AgentTaskController::new()).description();
        assert!(description.contains("Every call sends the whole list"));
        assert!(!description.contains("update_todo"));
    }

    /// AGE-2324: a todo only the user can unblock is marked, and the
    /// description says to end the turn with the question.
    #[test]
    fn write_todos_description_explains_blocked_on_the_user() {
        let tool = WriteTodosTool::new(AgentTaskController::new());
        assert!(tool.description().contains("blocked_on to \"user\""));
        assert!(
            tool.description()
                .contains("end the turn with that one question")
        );
        assert!(
            tool.parameters()["properties"]["todos"]["items"]["properties"]["blocked_on"]
                .is_object()
        );
        let args: WriteTodosArgs = serde_json::from_value(serde_json::json!({
            "todos": [{"id": "t1", "title": "Pick", "status": "blocked",
                       "blocked_reason": "Which release?", "blocked_on": "user"}]
        }))
        .unwrap();
        assert_eq!(args.todos[0].blocked_on.as_deref(), Some("user"));
    }

    /// The arguments a model sends: status and description may be left out.
    #[test]
    fn a_first_list_needs_only_ids_and_titles() {
        let args: WriteTodosArgs = serde_json::from_value(serde_json::json!({
            "goal": "Ship",
            "todos": [{"id": "t1", "title": "Read"}, {"id": "t2", "title": "Edit", "status": "in_progress"}]
        }))
        .unwrap();
        assert_eq!(args.todos[0].status, AgentTodoStatus::Pending);
        assert_eq!(args.todos[1].status, AgentTodoStatus::InProgress);
        assert!(args.todos[0].description.is_empty());

        let update: WriteTodosArgs = serde_json::from_value(serde_json::json!({
            "todos": [{"id": "t1", "title": "Read", "status": "done"}]
        }))
        .unwrap();
        assert!(update.goal.is_none());
    }

    #[test]
    fn verify_completion_is_for_plans_of_three_or_more() {
        let verify = VerifyCompletionTool::new(AgentTaskController::new()).description();
        assert!(verify.contains("before writing the final reply"));
        assert!(verify.contains("Only for a plan of 3 or more todos; skip it otherwise"));
        assert!(verify.contains("send the list again"));
        assert!(verify.contains("done todos stay done"));
        assert!(verify.contains("commit SHA, artifact path or run ID"));
    }
}
