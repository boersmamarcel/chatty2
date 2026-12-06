//! The plan a task controller reports: todos and their snapshot. Plain data,
//! shared by the services that fill it and the conversations that store it.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentTodoStatus {
    Pending,
    InProgress,
    Done,
    Blocked,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTodo {
    pub id: String,
    pub title: String,
    pub description: String,
    pub status: AgentTodoStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reflection: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentTaskSnapshot {
    pub goal: Option<String>,
    pub todos: Vec<AgentTodo>,
    pub write_todos_called: bool,
    pub verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_reason: Option<String>,
    pub evidence: Vec<String>,
    /// True once the follow-up budget ran out with verification still pending,
    /// so the UI can show that verification was skipped rather than silently
    /// leaving the plan unfinished.
    #[serde(default)]
    pub verification_skipped: bool,
}

impl AgentTaskSnapshot {
    /// `(done, total, blocked, current step)`: the one reading of a plan's
    /// progress both frontends show. `total` is at least 1; the current step
    /// is the first in-progress todo, else the first pending one, else
    /// `"{done}/{total} complete"`.
    pub fn counts(&self) -> (usize, usize, usize, String) {
        let count = |status: AgentTodoStatus| {
            self.todos
                .iter()
                .filter(|todo| todo.status == status)
                .count()
        };
        let first = |status: AgentTodoStatus| {
            self.todos
                .iter()
                .find(|todo| todo.status == status)
                .map(|todo| todo.title.clone())
        };
        let done = count(AgentTodoStatus::Done);
        let blocked = count(AgentTodoStatus::Blocked);
        let total = self.todos.len().max(1);
        let current = first(AgentTodoStatus::InProgress)
            .or_else(|| first(AgentTodoStatus::Pending))
            .unwrap_or_else(|| format!("{done}/{total} complete"));
        (done, total, blocked, current)
    }
}
