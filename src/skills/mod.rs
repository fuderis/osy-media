pub mod music;
pub mod youtube;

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

    /// Downloads media from YouTube and YouTube Music (videos, tracks, playlists, albums) and keeps yt-dlp up to date.
    #[skill(
        prompt = "music.youtube.com links are downloaded as audio into the music folder, www.youtube.com / youtu.be links as video into the videos folder. \
        Use `audio_only` only when the user explicitly asks for audio from a regular YouTube link (or video from a music link). \
        YouTube provides no true lossless audio: keep `audio_format` as `best` (original stream, no re-encoding) unless the user asks for a specific format such as flac or mp3. \
        Use `update` when downloads fail unexpectedly or the user asks to update yt-dlp."
    )]
    #[tool(
        name = "download",
        description = "Downloads a YouTube / YouTube Music video, track, playlist or album. Accepts full and short (youtu.be) links."
    )]
    #[tool(
        name = "update",
        description = "Updates the yt-dlp downloader to the latest version (stable by default, optionally nightly/master)."
    )]
    Youtube,
}
