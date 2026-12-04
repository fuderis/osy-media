pub mod grabber;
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

    /// Downloads video and audio from online services (YouTube, SoundCloud, Bandcamp, Vimeo, Twitch, VK video, etc.): single videos/tracks, playlists and albums.
    #[skill(
        prompt = "Audio is saved into the music folder, video into the videos folder. \
        By default music services (YouTube Music, SoundCloud, Bandcamp, Mixcloud) are downloaded as audio and everything else as video. \
        Use `audio_only` only when the user explicitly asks for audio from a video link (or video from a music link). \
        Streaming services provide no true lossless audio: keep `audio_format` as `best` (original stream, no re-encoding) unless the user asks for a specific format such as flac or mp3. \
        yt-dlp, ffmpeg and yt-dlp updates are handled automatically, never ask the user to install or update anything. \
        DRM-protected services (Spotify, Apple Music, Yandex Music, ...) are not supported."
    )]
    #[tool(
        name = "download",
        description = "Downloads a video, track, playlist or album from a link (YouTube, YouTube Music, SoundCloud, Bandcamp, Vimeo, Twitch, VK video and other sites supported by yt-dlp). Accepts full and short links."
    )]
    Grabber,
}
