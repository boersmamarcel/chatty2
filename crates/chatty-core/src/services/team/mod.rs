//! The team directory: one place for a roster, the leader's role, the
//! verification command, the skill the leader follows and the turn budget
//! (ADR-0011 C13 / AGE-407).
//!
//! `team.json` is a thin file of agent spec names (AGE-614): the leader's
//! spec, the roster's, and what belongs to the team rather than to any one
//! agent — verification, skill, the leader's turn budget. The specs are
//! looked up as [`load_agent_spec`](crate::agent_spec::load_agent_spec)
//! looks them up, so a workspace spec shadows a preset one.
//!
//! A working team used to be spread over `module_settings.json` (the
//! roster), `execution_settings.json` (`max_agent_turns`), a skill under the
//! data directory and a shell script's flags. `teams/<id>/team.json`, with
//! `SKILL.md` beside it, is that in one directory a Harbor arm can upload
//! and a run can reproduce. `chatty-tui --team <id>` loads it; nothing here
//! is persisted, the team applies to that run only.
//!
//! Search order: `<workspace>/.chatty/teams/<id>/`, then
//! `<data_dir>/chatty/teams/<id>/`, then the presets compiled into the
//! binary ([`PRESETS`]). The first directory with a `team.json` wins; a
//! malformed file there is an error, not a fall-through, so a typo never
//! silently runs the preset instead.
//!
//! `handoffs` (TD-2, AGE-693) names a JSON Schema per role, relative to the
//! team directory. Each is read and compiled when the team loads: a missing
//! file, a file that is not JSON, a schema that does not compile, or a role
//! that is not on the roster fails the load, never the run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::agent_spec::{AgentSpec, load_agent_spec_from};
use crate::factories::tool_profile;
use crate::services::handoff::{self, HandoffContract};
use crate::settings::models::execution_settings::canonical_tool_group;
use crate::settings::models::models_store::{ModelConfig, resolve_model_query};
use crate::settings::models::providers_store::{ProviderConfig, ProviderType};
use crate::settings::models::{ExecutionSettingsModel, ModuleSettingsModel, ProviderModel};

mod file;
mod handoffs;
mod load;
mod presets;
mod providers;
mod run;
mod tokens;

#[cfg(test)]
mod tests;

use file::default_verdicts;
use handoffs::load_handoffs;
use presets::preset_list;
#[cfg(test)]
use providers::is_openrouter_id;
#[cfg(test)]
use tokens::FILM_ENGINE;

pub use file::{
    DEFAULT_VERDICTS, Team, TeamFile, TeamSkill, TeamSource, TeamVerifier, WORKSPACE_TEAMS_DIR,
};
pub use load::{isolate_for_member, load_team, verification_for_member};
pub use presets::{EXPERIMENTAL_NOTES, PRESETS, TeamPreset, listed_presets};
pub use providers::check_model_providers;
pub use tokens::{
    FILM_ENGINE_TOKEN, TODAY_TOKEN, fill_film_engine, fill_today, film_engine_command,
    install_film_engine, with_tokens_filled,
};
