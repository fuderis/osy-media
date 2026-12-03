pub mod music;

use crate::prelude::*;

use anylm::Tool;
use osy_skill::Skill;

/// System agent skills.
///
/// * The doc comment of a variant is the skill description that the orchestrator sees.
/// * `#[skill(prompt = "...")]` adds instructions for the skill's own LLM (its domain rules).
///   `#[skill(facts = true)]` would also give it the long-term memory tools.
/// * `#[tool(name = "x", ...)]` needs the module `test` (the snake_case variant name) with
///   `XAction` (a `Deserialize + Schema` struct) and `handle_x(tx, ToolQuery<XAction>)`.
#[derive(Skill, Clone, Copy, Debug, Display, Serialize, Deserialize, Eq, PartialEq, Hash)]
#[serde(rename_all = "snake_case")]
#[display(rename_all = "snake_case")]
pub enum SkillKind {
    /// Local music library management (search/play).
    #[tool(
        name = "search",
        description = "Searches the local music library without starting playback. (If you need to play the music immediately, it’s better to use the `play` tool)."
    )]
    #[tool(
        name = "play",
        description = "Searches the local music library and immediately starts playback.",
        action = "music::SearchAction"
    )]
    Music,
}
