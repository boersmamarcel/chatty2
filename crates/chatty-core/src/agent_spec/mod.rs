//! `AgentSpec`: the one declarative definition of an agent (PL-D2, AGE-614).
//!
//! An agent used to be defined three ways — a `VirtualAgentConfig` in module
//! settings, a `team.json` leader/roster entry, and whatever a host built from
//! its own settings. A spec is that definition once, read the same way by
//! every host:
//!
//! ```toml
//! [agent]
//! name = "local-reviewer"
//! description = "Reviews a worker's branch"
//! model = "qwen3:4b"            # resolved like --model
//! preamble = "Verify, do not trust."
//! example_prompt = "Review the branch fix/login"  # shown in the marketplace
//! changelog = "Checks the merge base first"       # this version's changes
//!
//! [tools]
//! profile = "reviewer"          # a tool_profile name
//! disable = ["fs-write"]        # tool groups, narrows only
//! skills = ["coder-reviewer"]   # read_skill names
//!
//! [[plugins]]                   # its tools become the agent's (PL-U2)
//! module = "benford"
//! version = "^0.2"
//! grants = ["llm"]              # a subset of what it requests (PL-U4)
//!
//! [swarm]
//! delegates_to = ["local-coder"]
//! exposed = true
//!
//! [budget]
//! max_agent_turns = 0           # 0 = uncapped, the deadline applies
//! max_duration = "30m"
//! cap_usd = 2.0                 # per task, feeds the spend gate
//! max_spawns = 8                # agents one task may start; only lowers the host's limit
//! ```
//!
//! TOML on disk, the same shape as JSON on the wire. Unknown fields are an
//! error naming the field — `extra_args` in particular is gone, not ignored.
//!
//! Specs live in `<workspace>/.chatty/agents/<name>.toml`, then
//! `<data_dir>/chatty/agents/<name>.toml`, then the presets compiled into
//! this crate (`crates/chatty-core/agents/`). The first match wins; a
//! malformed file there is an error, not a fall-through.
//! [`AgentBuildContext::from_spec`](crate::factories::AgentBuildContext::from_spec)
//! turns one into what an agent is built with.

pub const WORKSPACE_AGENTS_DIR: &str = ".chatty/agents";

/// The specs compiled into the binary: `(name, spec.toml)`. Every exposed
/// one is on the default roster; the members internal to a team (those that
/// name their `callers`) are served for their lead but never offered to the
/// root.
pub const PRESETS: &[(&str, &str)] = &[
    (
        "analyst-swarm-coordinator",
        include_str!("../../agents/analyst-swarm-coordinator.toml"),
    ),
    (
        "analyst-swarm-data-coder",
        include_str!("../../agents/analyst-swarm-data-coder.toml"),
    ),
    (
        "analyst-swarm-benford-analyst",
        include_str!("../../agents/analyst-swarm-benford-analyst.toml"),
    ),
    (
        "analyst-swarm-reviewer",
        include_str!("../../agents/analyst-swarm-reviewer.toml"),
    ),
    (
        "crosscheck-data-direct",
        include_str!("../../agents/crosscheck-data-direct.toml"),
    ),
    (
        "crosscheck-data-lead",
        include_str!("../../agents/crosscheck-data-lead.toml"),
    ),
    (
        "crosscheck-data-plan",
        include_str!("../../agents/crosscheck-data-plan.toml"),
    ),
    (
        "crosscheck-data-verify",
        include_str!("../../agents/crosscheck-data-verify.toml"),
    ),
    (
        "crosscheck-judge",
        include_str!("../../agents/crosscheck-judge.toml"),
    ),
    (
        "crosscheck-lead",
        include_str!("../../agents/crosscheck-lead.toml"),
    ),
    (
        "crosscheck-solver-direct",
        include_str!("../../agents/crosscheck-solver-direct.toml"),
    ),
    (
        "crosscheck-solver-plan",
        include_str!("../../agents/crosscheck-solver-plan.toml"),
    ),
    (
        "crosscheck-solver-verify",
        include_str!("../../agents/crosscheck-solver-verify.toml"),
    ),
    (
        "crosscheck-writer",
        include_str!("../../agents/crosscheck-writer.toml"),
    ),
    (
        "deep-research-lead",
        include_str!("../../agents/deep-research-lead.toml"),
    ),
    (
        "deep-research-web-researcher",
        include_str!("../../agents/deep-research-web-researcher.toml"),
    ),
    (
        "deep-research-writer",
        include_str!("../../agents/deep-research-writer.toml"),
    ),
    (
        "deep-research-checker",
        include_str!("../../agents/deep-research-checker.toml"),
    ),
    ("video-lead", include_str!("../../agents/video-lead.toml")),
    (
        "video-recorder",
        include_str!("../../agents/video-recorder.toml"),
    ),
    (
        "motion-designer",
        include_str!("../../agents/motion-designer.toml"),
    ),
    (
        "video-editor",
        include_str!("../../agents/video-editor.toml"),
    ),
    (
        "video-checker",
        include_str!("../../agents/video-checker.toml"),
    ),
    ("deck-lead", include_str!("../../agents/deck-lead.toml")),
    ("deck-writer", include_str!("../../agents/deck-writer.toml")),
    (
        "deck-checker",
        include_str!("../../agents/deck-checker.toml"),
    ),
    ("runway-lead", include_str!("../../agents/runway-lead.toml")),
    (
        "runway-modeler",
        include_str!("../../agents/runway-modeler.toml"),
    ),
    (
        "runway-checker",
        include_str!("../../agents/runway-checker.toml"),
    ),
    (
        "code-reviewer",
        include_str!("../../agents/code-reviewer.toml"),
    ),
    ("coder", include_str!("../../agents/coder.toml")),
    ("coding-lead", include_str!("../../agents/coding-lead.toml")),
    (
        "curator-lead",
        include_str!("../../agents/curator-lead.toml"),
    ),
    (
        "data-analyst",
        include_str!("../../agents/data-analyst.toml"),
    ),
    (
        "example-checker",
        include_str!("../../agents/example-checker.toml"),
    ),
    ("researcher", include_str!("../../agents/researcher.toml")),
    ("reviewer", include_str!("../../agents/reviewer.toml")),
    ("scout", include_str!("../../agents/scout.toml")),
    ("spec-writer", include_str!("../../agents/spec-writer.toml")),
    ("tester", include_str!("../../agents/tester.toml")),
    ("typesetter", include_str!("../../agents/typesetter.toml")),
    ("writer", include_str!("../../agents/writer.toml")),
];

mod errors;
mod listing;
mod loading;
mod types;
mod validate;

pub use errors::*;
pub use listing::*;
pub use loading::*;
pub use types::*;
pub use validate::*;

#[cfg(test)]
mod tests;
