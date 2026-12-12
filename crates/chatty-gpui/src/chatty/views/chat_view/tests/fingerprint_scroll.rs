/// The fingerprint's whole job is to change when a turn's height can change.
/// These pin the cases that used to slip through and let a stale measurement
/// position the turns below (AGE-338).
#[cfg(test)]
mod fingerprint_tests {
    // Named imports, not a glob: `use gpui::*` in the parent shadows the built-in
    // `#[test]` with `gpui::test`, and the attribute then expands into itself.
    use crate::chatty::views::chat_view::{
        AgentTaskSnapshot, AgentTodoStatus, ApprovalState, Block, HashMap, Turn, TurnRole,
        turn_fingerprint,
    };
    use crate::chatty::views::transcript::{BlockId, SwarmNodeView, SwarmTree};
    use chatty_core::models::message_types::ApprovalBlock;
    use chatty_core::services::AgentTodo;
    use chatty_core::services::swarm_trace::NodeStatus;
    use std::sync::Arc;

    fn turn_with(blocks: Vec<Block>) -> Turn {
        Turn {
            id: 1,
            message_index: 0,
            role: TurnRole::Assistant,
            blocks,
            elapsed: None,
            collapsed: false,
            streaming: true,
        }
    }

    fn todo(title: &str, status: AgentTodoStatus) -> AgentTodo {
        AgentTodo {
            id: title.to_string(),
            title: title.to_string(),
            description: String::new(),
            status,
            blocked_reason: None,
            reflection: None,
        }
    }

    fn snapshot(todos: Vec<AgentTodo>) -> AgentTaskSnapshot {
        AgentTaskSnapshot {
            goal: None,
            todos,
            write_todos_called: true,
            verified: false,
            verification_reason: None,
            evidence: Vec::new(),
            verification_skipped: false,
        }
    }

    fn approval(command: &str) -> Block {
        Block::Approval {
            id: BlockId(2),
            approval: ApprovalBlock {
                id: "a1".into(),
                command: command.into(),
                is_sandboxed: false,
                state: ApprovalState::Pending,
                created_at: std::time::SystemTime::UNIX_EPOCH,
                asker: None,
            },
        }
    }

    fn fp(turn: &Turn, plan: Option<&AgentTaskSnapshot>) -> u64 {
        turn_fingerprint(turn, &HashMap::new(), plan)
    }

    #[test]
    fn unchanged_input_hashes_equal() {
        let turn = turn_with(vec![Block::Plan { id: BlockId(1) }]);
        let plan = snapshot(vec![todo(
            "Determine invoice vouching inputs",
            AgentTodoStatus::Pending,
        )]);
        assert_eq!(fp(&turn, Some(&plan)), fp(&turn, Some(&plan)));
    }

    #[test]
    fn the_todo_panel_appearing_changes_the_fingerprint() {
        // Renders as an empty div until the snapshot arrives, then as a panel.
        let turn = turn_with(vec![Block::Plan { id: BlockId(1) }]);
        let plan = snapshot(vec![todo(
            "Run vouching command safely",
            AgentTodoStatus::Pending,
        )]);
        assert_ne!(fp(&turn, None), fp(&turn, Some(&plan)));
    }

    #[test]
    fn write_todos_not_yet_called_differs_from_called() {
        let turn = turn_with(vec![Block::Plan { id: BlockId(1) }]);
        let mut plan = snapshot(vec![todo(
            "Verify vouching outcome",
            AgentTodoStatus::Pending,
        )]);
        let called = fp(&turn, Some(&plan));
        plan.write_todos_called = false;
        assert_ne!(called, fp(&turn, Some(&plan)));
    }

    #[test]
    fn adding_a_todo_changes_the_fingerprint() {
        let turn = turn_with(vec![Block::Plan { id: BlockId(1) }]);
        let one = snapshot(vec![todo("first", AgentTodoStatus::Pending)]);
        let two = snapshot(vec![
            todo("first", AgentTodoStatus::Pending),
            todo("second", AgentTodoStatus::Pending),
        ]);
        assert_ne!(fp(&turn, Some(&one)), fp(&turn, Some(&two)));
    }

    #[test]
    fn completing_a_todo_changes_the_fingerprint() {
        let turn = turn_with(vec![Block::Plan { id: BlockId(1) }]);
        let pending = snapshot(vec![todo("first", AgentTodoStatus::Pending)]);
        let done = snapshot(vec![todo("first", AgentTodoStatus::Done)]);
        assert_ne!(fp(&turn, Some(&pending)), fp(&turn, Some(&done)));
    }

    #[test]
    fn a_todo_that_wraps_to_another_line_changes_the_fingerprint() {
        let turn = turn_with(vec![Block::Plan { id: BlockId(1) }]);
        let short = snapshot(vec![todo("ship", AgentTodoStatus::Pending)]);
        let long = snapshot(vec![todo(&"ship ".repeat(40), AgentTodoStatus::Pending)]);
        assert_ne!(fp(&turn, Some(&short)), fp(&turn, Some(&long)));
    }

    #[test]
    fn a_blocked_reason_changes_the_fingerprint() {
        let turn = turn_with(vec![Block::Plan { id: BlockId(1) }]);
        let plain = snapshot(vec![todo("first", AgentTodoStatus::Blocked)]);
        let mut with_reason = snapshot(vec![todo("first", AgentTodoStatus::Blocked)]);
        with_reason.todos[0].blocked_reason = Some("needs a credential".into());
        assert_ne!(fp(&turn, Some(&plain)), fp(&turn, Some(&with_reason)));
    }

    fn swarm(statuses: &[NodeStatus], tokens: u64) -> Turn {
        let nodes = statuses
            .iter()
            .enumerate()
            .map(|(ix, status)| SwarmNodeView {
                name: format!("coder-{ix}"),
                spec: "coder".into(),
                model: Some("coder-model".into()),
                status: status.clone(),
                depth: usize::from(ix > 0),
                parent: (ix > 0).then_some(0),
                tokens,
                cost: None,
                usage: Vec::new(),
                turns: 1,
                text_bytes: 0,
                tool_calls: Vec::new(),
                conversation: None,
            })
            .collect();
        turn_with(vec![Block::SwarmTree {
            id: BlockId(3),
            tree: Arc::new(SwarmTree {
                nodes,
                ..SwarmTree::default()
            }),
        }])
    }

    #[test]
    fn swarm_tree_fingerprint_changes_with_status() {
        let running = swarm(&[NodeStatus::Running, NodeStatus::Running], 0);
        assert_eq!(fp(&running, None), fp(&running, None));
        // A node finishing, the tree growing, and spend arriving each re-measure.
        let done = swarm(&[NodeStatus::Running, NodeStatus::Completed], 0);
        assert_ne!(fp(&running, None), fp(&done, None));
        let grown = swarm(
            &[
                NodeStatus::Running,
                NodeStatus::Running,
                NodeStatus::Running,
            ],
            0,
        );
        assert_ne!(fp(&running, None), fp(&grown, None));
        let spent = swarm(&[NodeStatus::Running, NodeStatus::Running], 120);
        assert_ne!(fp(&running, None), fp(&spent, None));
        // Folding a subtree, or the whole card, changes its height too.
        let Block::SwarmTree { tree, .. } = &running.blocks[0] else {
            unreachable!()
        };
        let folded_node = turn_with(vec![Block::SwarmTree {
            id: BlockId(3),
            tree: Arc::new(tree.toggled("coder-0")),
        }]);
        assert_ne!(fp(&running, None), fp(&folded_node, None));
        let mut folded = HashMap::new();
        folded.insert(3, false);
        assert_ne!(
            turn_fingerprint(&running, &folded, None),
            fp(&running, None)
        );
    }

    #[test]
    fn a_longer_approval_command_changes_the_fingerprint() {
        // The alert grows with the command; a heredoc runs to many lines.
        let short = turn_with(vec![approval("ls")]);
        let long = turn_with(vec![approval(
            "python3 - <<'PY'\nimport os\nprint(os.getcwd())\nPY",
        )]);
        assert_ne!(fp(&short, None), fp(&long, None));
    }
}

#[cfg(test)]
mod sticky_scroll_tests {
    use core::prelude::rust_2021::test;

    /// The bottom is re-asserted once per drawn frame (`prepare_render`) and
    /// when sticky mode is (re)activated — never from a stream-event handler,
    /// which fires per 20ms text batch regardless of whether a frame is drawn
    /// (AGE-167). Pinned against the source because a `ListState` cannot be
    /// observed without a window.
    #[test]
    fn the_bottom_is_re_asserted_per_frame_not_per_text_chunk() {
        // Production code only: this module's own needle is not a call site.
        let this_file = include_str!("../mod.rs")
            .split("mod sticky_scroll_tests")
            .next()
            .unwrap();
        let sources = [
            this_file,
            include_str!("../handlers.rs"),
            include_str!("../delegation.rs"),
            include_str!("../history.rs"),
            include_str!("../parent_stream.rs"),
        ];
        let calls: usize = sources
            .iter()
            .map(|src| src.matches("self.scroll_transcript_to_bottom();").count())
            .sum();
        assert_eq!(
            calls, 2,
            "scroll_transcript_to_bottom must be called from activate_sticky_scroll and prepare_render only"
        );
        let append = include_str!("../mod.rs")
            .split("pub fn append_assistant_text")
            .nth(1)
            .and_then(|rest| rest.split("pub fn finalize_assistant_message").next())
            .expect("append_assistant_text precedes finalize_assistant_message");
        assert!(
            !append.contains("scroll_transcript_to_bottom") && !append.contains("scroll_to("),
            "append_assistant_text must not scroll; prepare_render does, once per frame"
        );
    }
}
