//! yt-dlp helpers shared by the downloader skill:
//! link parsing (service registry), command building, tool check/auto-install
//! (yt-dlp, ffmpeg, mutagen) and automatic yt-dlp updates.

use crate::prelude::*;

use std::{
    sync::atomic::{AtomicU8, AtomicU64, Ordering as AtomicOrdering},
    time::{SystemTime, UNIX_EPOCH},
};

/// Minimal timeout of ONE yt-dlp command; also used when the duration is unknown.
/// The real timeout is computed from the duration of the media, see `chunk_timeout`.
pub const CHUNK_TIMEOUT: Duration = Duration::from_secs(60 * 15);
/// Upper bound of the timeout (very long recordings / streams).
const CHUNK_TIMEOUT_MAX: Duration = Duration::from_secs(60 * 60 * 12);
/// timeout = base + duration * factor. Audio: download + extraction/tags;
/// video: download of two streams + merge. Tune to your connection.
const AUDIO_BASE_SECS: f64 = 60.0 * 5.0;
const AUDIO_FACTOR: f64 = 0.5;
const VIDEO_BASE_SECS: f64 = 60.0 * 10.0;
const VIDEO_FACTOR: f64 = 1.0;
/// Timeout of the quick playlist listing command.
const LIST_TIMEOUT: Duration = Duration::from_secs(60 * 3);
/// Tracks per yt-dlp command. 1 = every track is its own command: finest progress and retries.
/// Raise it (e.g. 3-5) if every command needs a manual confirmation and that gets tedious.
pub const CHUNK_SIZE: usize = 1;
/// Attempts per command before giving up on a chunk (timeouts and transient errors only).
pub const MAX_ATTEMPTS: u32 = 3;
/// A saved manifest older than this is ignored and the playlist is listed again.
const MANIFEST_MAX_AGE_SECS: u64 = 60 * 60 * 24 * 7;
const UPDATE_TIMEOUT: Duration = Duration::from_secs(60 * 5);
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(60 * 10);

/// Minimal pause between automatic update attempts, so a persistently failing link
/// does not trigger an update prompt on every try.
const UPDATE_COOLDOWN_SECS: u64 = 60 * 60;

/// `best` = original stream without re-encoding (no extra quality loss).
/// `flac`/`wav`/`alac` re-pack the same lossy source into a lossless container:
/// the quality does not improve, but the file is several times larger.
pub const AUDIO_FORMATS: &[&str] = &[
    "best", "flac", "wav", "alac", "opus", "m4a", "aac", "vorbis", "mp3",
];

/// Timeout of one command for the given total duration in seconds (0 = unknown).
/// Never below `CHUNK_TIMEOUT` and never above `CHUNK_TIMEOUT_MAX`.
pub fn chunk_timeout(duration_secs: u64, audio: bool) -> Duration {
    if duration_secs == 0 {
        return CHUNK_TIMEOUT;
    }
    let (base, factor) = if audio {
        (AUDIO_BASE_SECS, AUDIO_FACTOR)
    } else {
        (VIDEO_BASE_SECS, VIDEO_FACTOR)
    };
    Duration::from_secs((base + duration_secs as f64 * factor) as u64)
        .clamp(CHUNK_TIMEOUT, CHUNK_TIMEOUT_MAX)
}

/// `"123.0"` -> 123; `"NA"`, `"0"`, empty -> None.
fn parse_duration(s: &str) -> Option<u64> {
    s.trim()
        .parse::<f64>()
        .ok()
        .filter(|d| d.is_finite() && *d > 0.0)
        .map(|d| d.ceil() as u64)
}

// ---------------------------------------------------------------------------
// Services
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parser {
    /// Links are validated and rebuilt from IDs (video / playlist / album detection).
    YouTube,
    /// Link is only validated and passed to yt-dlp as is.
    Generic,
}

struct ServiceDef {
    /// Name of the top-level folder (`~/Music/<name>/...`).
    name: &'static str,
    /// Hosts of the service; subdomains match as well.
    hosts: &'static [&'static str],
    /// Download as audio by default (music services) or as video.
    audio: bool,
    parser: Parser,
}

/// Known services. To add one, append an entry here: nothing else has to change.
/// Any other site that yt-dlp supports works too (generic fallback, see `parse_link`).
const SERVICES: &[ServiceDef] = &[
    ServiceDef {
        name: "YouTube",
        hosts: &["youtube.com", "youtu.be"],
        audio: false, // music.youtube.com is switched to audio in `parse_youtube`
        parser: Parser::YouTube,
    },
    ServiceDef {
        name: "SoundCloud",
        hosts: &["soundcloud.com"],
        audio: true,
        parser: Parser::Generic,
    },
    ServiceDef {
        name: "Bandcamp",
        hosts: &["bandcamp.com"],
        audio: true,
        parser: Parser::Generic,
    },
    ServiceDef {
        name: "Mixcloud",
        hosts: &["mixcloud.com"],
        audio: true,
        parser: Parser::Generic,
    },
    ServiceDef {
        name: "Vimeo",
        hosts: &["vimeo.com"],
        audio: false,
        parser: Parser::Generic,
    },
    ServiceDef {
        name: "Twitch",
        hosts: &["twitch.tv"],
        audio: false,
        parser: Parser::Generic,
    },
    ServiceDef {
        name: "Rutube",
        hosts: &["rutube.ru"],
        audio: false,
        parser: Parser::Generic,
    },
    ServiceDef {
        name: "VK",
        hosts: &["vk.com", "vk.ru", "vkvideo.ru"],
        audio: false,
        parser: Parser::Generic,
    },
    ServiceDef {
        name: "Dailymotion",
        hosts: &["dailymotion.com", "dai.ly"],
        audio: false,
        parser: Parser::Generic,
    },
];

pub struct Link {
    /// URL passed to yt-dlp: rebuilt from validated IDs for YouTube, otherwise validated as is.
    pub url: String,
    /// Top-level folder: a service name or a yt-dlp template expression for unknown sites.
    pub folder: String,
    /// Audio-only by default (music services).
    pub audio: bool,
    /// `Some(true)` playlist / album, `Some(false)` single item, `None` unknown
    /// (yt-dlp decides, templates adapt at runtime).
    pub playlist: Option<bool>,
}

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn host_matches(host: &str, service_host: &str) -> bool {
    host == service_host || host.ends_with(&format!(".{service_host}"))
}

/// The URL ends up inside a quoted shell argument, so only plain printable ASCII without
/// shell-special characters is accepted (`%` additionally on Windows, where `cmd` expands it).
fn is_safe_url(url: &str) -> bool {
    url.len() <= 2048
        && url.chars().all(|c| {
            c.is_ascii_graphic()
                && !matches!(
                    c,
                    '"' | '\'' | '`' | '\\' | '<' | '>' | '|' | '^' | ';' | '{' | '}' | '$' | '!'
                )
                && !(cfg!(windows) && c == '%')
        })
}

/// Parses a YouTube / YouTube Music link and rebuilds a canonical URL from validated IDs.
///
/// * `watch?v=ID` (even with `&list=...`) is a single video/track.
/// * `playlist?list=ID` and music `browse/ID` (albums) are playlists.
fn parse_youtube(host: &str, path: &str, query: &str) -> Option<Link> {
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    let list = query_param(query, "list").filter(|v| valid_id(v));
    let music = host == "music.youtube.com";

    // (id kind, id): 0 = video, 1 = playlist, 2 = music browse (album)
    let target: Option<(u8, String)> = if host == "youtu.be" {
        segs.next()
            .filter(|v| valid_id(v))
            .map(|v| (0, v.to_string()))
    } else {
        match segs.next() {
            Some("watch") => match query_param(query, "v").filter(|v| valid_id(v)) {
                Some(v) => Some((0, v.to_string())),
                None => list.map(|l| (1, l.to_string())),
            },
            Some("playlist") => list.map(|l| (1, l.to_string())),
            Some("shorts" | "live" | "embed") => segs
                .next()
                .filter(|v| valid_id(v))
                .map(|v| (0, v.to_string())),
            Some("browse") if music => segs
                .next()
                .filter(|v| valid_id(v))
                .map(|v| (2, v.to_string())),
            _ => None,
        }
    };

    let (kind, id) = target?;
    let base = if music {
        "https://music.youtube.com"
    } else {
        "https://www.youtube.com"
    };

    let (url, playlist) = match kind {
        0 => (format!("{base}/watch?v={id}"), false),
        1 => (format!("{base}/playlist?list={id}"), true),
        _ => (format!("{base}/browse/{id}"), true),
    };

    Some(Link {
        url,
        folder: "YouTube".to_string(),
        audio: music,
        playlist: Some(playlist),
    })
}

/// Parses a link to any service supported by yt-dlp.
///
/// Known services (see `SERVICES`) get a nice folder name and audio/video default.
/// Unknown sites are passed to yt-dlp as is (after validation) and stored under
/// their domain name; yt-dlp itself decides whether it supports them.
pub fn parse_link(raw: &str) -> std::result::Result<Link, String> {
    let raw = raw.trim();
    let invalid = || format!("Unsupported or invalid link: {raw}");

    let full = if raw.starts_with("https://") || raw.starts_with("http://") {
        raw.to_string()
    } else if raw.contains("://") {
        return Err(invalid());
    } else {
        format!("https://{raw}")
    };

    if !is_safe_url(&full) {
        return Err(invalid());
    }

    let rest = full
        .strip_prefix("https://")
        .or_else(|| full.strip_prefix("http://"))
        .unwrap_or(&full);
    let rest = rest.split('#').next().unwrap_or_default();
    let (loc, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = loc.split_once('/').unwrap_or((loc, ""));
    let host = host.to_ascii_lowercase();
    let host = host.trim_start_matches("www.");

    if !host.contains('.')
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
    {
        return Err(invalid());
    }

    let service = SERVICES
        .iter()
        .find(|s| s.hosts.iter().any(|h| host_matches(host, h)));

    if let Some(def) = service {
        if def.parser == Parser::YouTube {
            return parse_youtube(host, path, query).ok_or_else(invalid);
        }
    }

    Ok(Link {
        url: full.split('#').next().unwrap_or(full.as_str()).to_string(),
        folder: service
            .map(|s| s.name.to_string())
            .unwrap_or_else(|| "%(webpage_url_domain)s".to_string()),
        audio: service.map(|s| s.audio).unwrap_or(false),
        playlist: None,
    })
}

// ---------------------------------------------------------------------------
// Command building
// ---------------------------------------------------------------------------

/// Quotes a single shell argument (POSIX shells on Unix, double quotes on Windows).
fn quote(s: &str) -> String {
    if cfg!(windows) {
        format!("\"{}\"", s.replace('"', "\\\""))
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Normalizes an optional intermediate folder placed between `{service}` and `artist/album/...`.
pub fn sanitize_folder(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let parts: Vec<String> = raw
        .split(['/', '\\'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .map(|s| s.replace('%', "%%"))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Output template relative to `-P`; `/` is handled by yt-dlp on every platform.
/// Layout: `{service}/{folder}/artist/album/songs...` (when `folder` is provided)
/// or `{service}/artist/album/songs...`.
fn output_template(link: &Link, audio: bool, folder: Option<&str>) -> String {
    let service_dir = match folder.map(str::trim).filter(|s| !s.is_empty()) {
        Some(f) => format!("{}/{}", link.folder, f.trim_matches(['/', '\\'])),
        None => link.folder.clone(),
    };

    let body = match (audio, link.playlist) {
        // Artist/Track.ext
        (true, Some(false)) => "%(artists.0,artist,uploader)s/%(title)s.%(ext)s",
        // Artist/Album/01 - Track.ext
        (true, Some(true)) => {
            "%(album_artist,artists.0,artist,uploader)s/%(album,playlist_title)s/%(playlist_index)02d - %(title)s.%(ext)s"
        }
        (true, None) => {
            "%(album_artist,artists.0,artist,uploader)s/%(playlist_title&{}/|)s%(playlist_index&{:02d} - |)s%(title)s.%(ext)s"
        }
        // Channel/Title [id].ext
        (false, Some(false)) => "%(uploader,channel)s/%(title)s [%(id)s].%(ext)s",
        // Channel/Playlist/01 - Title.ext
        (false, Some(true)) => {
            "%(playlist_uploader,uploader)s/%(playlist_title)s/%(playlist_index)02d - %(title)s.%(ext)s"
        }
        (false, None) => {
            "%(uploader,channel,webpage_url_domain)s/%(playlist_title&{}/|)s%(playlist_index&{:02d} - |)s%(title)s [%(id)s].%(ext)s"
        }
    };

    format!("{service_dir}/{body}")
}

/// `items` limits a playlist download to the given items (`--playlist-items`, e.g. `"3"` or
/// `"3,5,6"`); the playlist context (folder, track number) stays intact because yt-dlp still
/// sees the whole playlist.
pub fn build_download_cmd(
    link: &Link,
    audio: bool,
    format: &str,
    dir: &PathBuf,
    folder: Option<&str>,
    embed_thumbnail: bool,
    items: Option<&str>,
) -> String {
    let mut args: Vec<String> = vec![
        "yt-dlp".into(),
        "--no-progress".into(),
        "--ignore-errors".into(),
        "-P".into(),
        quote(&dir.display().to_string()),
        "-o".into(),
        quote(&output_template(link, audio, folder)),
        // Print `<playlist index>\t<final file path>` so results can be mapped back to
        // manifest entries (index is 0 outside of playlists). See `parse_saved`.
        "--print".into(),
        quote("after_move:%(playlist_index|0)s\t%(filepath)s"),
    ];

    if cfg!(windows) {
        args.push("--windows-filenames".into());
    }

    match link.playlist {
        Some(true) => args.push("--yes-playlist".into()),
        Some(false) => args.push("--no-playlist".into()),
        None => {}
    }

    if let Some(spec) = items {
        args.extend(["--playlist-items".into(), quote(spec)]);
    }

    if audio {
        args.extend(["-f".into(), quote("bestaudio/best"), "-x".into()]);
        args.extend(["--audio-format".into(), format.to_string()]);
        // WAV cannot hold tags or cover art.
        if format != "wav" {
            args.push("--embed-metadata".into());
            if embed_thumbnail {
                args.push("--embed-thumbnail".into());
            }
        }
    } else {
        // Default selection is already "best video + best audio";
        // MKV can hold any codec combination (VP9/AV1 + Opus) without re-encoding.
        args.extend(["--merge-output-format".into(), "mkv".into()]);
        args.push("--embed-metadata".into());
        args.push("--embed-chapters".into());
    }

    args.push(quote(&link.url));
    args.join(" ")
}

/// Quick command that only lists the items of a link (no download): one
/// `<id>\t<duration>\t<title>` line per entry, in playlist order. The duration goes before
/// the title because a title may contain anything. Unknown duration is printed as `0`.
pub fn build_list_cmd(link: &Link) -> String {
    let mut args: Vec<String> = vec![
        "yt-dlp".into(),
        "--flat-playlist".into(),
        "--no-warnings".into(),
        "--ignore-errors".into(),
        "--print".into(),
        quote("%(id)s\t%(duration|0)s\t%(title)s"),
    ];

    match link.playlist {
        Some(true) => args.push("--yes-playlist".into()),
        Some(false) => args.push("--no-playlist".into()),
        None => {}
    }

    args.push(quote(&link.url));
    args.join(" ")
}

/// Quick command that prints only the duration (seconds) of every item of a link,
/// nothing is downloaded: one line per item, `0` if unknown.
pub fn build_probe_cmd(link: &Link) -> String {
    let mut args: Vec<String> = vec![
        "yt-dlp".into(),
        "--skip-download".into(),
        "--no-warnings".into(),
        "--ignore-errors".into(),
        "--print".into(),
        quote("%(duration|0)s"),
    ];

    match link.playlist {
        Some(true) => args.push("--yes-playlist".into()),
        Some(false) => args.push("--no-playlist".into()),
        None => {}
    }

    args.push(quote(&link.url));
    args.join(" ")
}

/// Total duration in seconds of everything the link points to (one item for a single
/// video/track). 0 = unknown or the probe failed: the caller then uses the default timeout.
pub async fn probe_duration(tx: &Sender<Bytes>, link: &Link) -> Result<u64> {
    let cmd = build_probe_cmd(link);
    info!("Probing duration: {cmd}");
    let outcome = event!(
        Dialog::silent_script(Shell, cmd),
        LIST_TIMEOUT,
        CommandResult
    )
    .inspect_err(|e| error!("Failed to run the duration probe: {e:?}"))?;

    let secs: u64 = outcome
        .map(|r| r.stdout.lines().filter_map(parse_duration).sum())
        .unwrap_or(0);
    info!("Duration: {secs}s");
    Ok(secs)
}

/// Parses the lines printed by `build_download_cmd`: `(playlist index or 0, file path)`.
pub fn parse_saved(stdout: &str) -> Vec<(usize, String)> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| match l.split_once('\t') {
            Some((index, path)) => (index.trim().parse().unwrap_or(0), path.trim().to_string()),
            None => (0, l.to_string()),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Output helpers
// ---------------------------------------------------------------------------

/// Last `n` non-empty lines; consecutive identical lines are collapsed into `line (xN)`.
pub fn tail(text: &str, n: usize) -> String {
    let mut lines: Vec<(String, usize)> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match lines.last_mut() {
            Some((prev, count)) if prev.as_str() == line => *count += 1,
            _ => lines.push((line.to_string(), 1)),
        }
    }

    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|(line, count)| {
            if *count > 1 {
                format!("{line} (x{count})")
            } else {
                line.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub const MUTAGEN_HINT: &str = "\nCover art embedding needs the Python module `mutagen`. Install: Arch \
    `sudo pacman -S python-mutagen`, Debian/Ubuntu `sudo apt install python3-mutagen`, \
    otherwise `python3 -m pip install --user mutagen`; \
    if yt-dlp was installed with pipx: `pipx inject yt-dlp mutagen`.";

pub fn tool_hint(exit_code: i16, stderr: &str) -> &'static str {
    let err = stderr.to_lowercase();
    let command_missing = exit_code == 127
        || exit_code == 9009
        || err.contains("not recognized")
        || (err.contains("yt-dlp") && err.contains("not found"));

    if command_missing {
        warn!("yt-dlp seems to be missing (exit code {exit_code})");
        "\nyt-dlp is not installed or not in PATH. Install: Arch `sudo pacman -S yt-dlp ffmpeg`, \
         macOS `brew install yt-dlp ffmpeg`, Windows `winget install yt-dlp.yt-dlp Gyan.FFmpeg`."
    } else if err.contains("mutagen") {
        warn!("python module `mutagen` is missing (needed for cover art in opus/ogg/flac)");
        MUTAGEN_HINT
    } else if err.contains("ffmpeg") || err.contains("ffprobe") {
        warn!("ffmpeg/ffprobe problem detected in yt-dlp output (exit code {exit_code})");
        "\nffmpeg/ffprobe is required for audio extraction and merging. \
         Install: Arch `sudo pacman -S ffmpeg`, macOS `brew install ffmpeg`, \
         Windows `winget install Gyan.FFmpeg`."
    } else {
        ""
    }
}

/// Does the failure look like something a newer yt-dlp may fix (broken extractor,
/// changed signatures, outdated client)? Network errors, private or removed videos
/// and similar are deliberately not matched.
pub fn looks_broken(stderr: &str) -> bool {
    let err = stderr.to_lowercase();
    [
        "unable to extract",
        "please report this issue",
        "using the latest version",
        "nsig",
        "signature extraction",
        "http error 403",
        "requested format is not available",
    ]
    .iter()
    .any(|pattern| err.contains(pattern))
}

/// Does the failure look temporary (network hiccup, rate limit, server error) so that
/// retrying the same command makes sense? An empty stderr counts as temporary, too.
/// Permanent problems (private or removed video, unsupported link) are not retried.
pub fn looks_transient(stderr: &str) -> bool {
    let err = stderr.to_lowercase();
    err.trim().is_empty()
        || [
            "timed out",
            "timeout",
            "connection",
            "temporar",
            "reset by peer",
            "network",
            "http error 5",
            "http error 429",
            "too many requests",
            "unable to download",
            "incompleteread",
            "ssl",
            "eof occurred",
        ]
        .iter()
        .any(|pattern| err.contains(pattern))
}

// ---------------------------------------------------------------------------
// Tools: check and auto-install (yt-dlp, ffmpeg, mutagen)
// ---------------------------------------------------------------------------

/// External tools the skill depends on (bit flags).
pub const TOOL_YTDLP: u8 = 1;
/// ffmpeg + ffprobe: audio extraction, merging video and audio, metadata.
pub const TOOL_FFMPEG: u8 = 2;
/// Python module `mutagen`: cover art in opus/ogg/flac.
pub const TOOL_MUTAGEN: u8 = 4;

/// Tools known to be present (cached per process, so the check prompt appears rarely).
static TOOLS_OK: AtomicU8 = AtomicU8::new(0);
/// Tools whose automatic installation already failed or was declined in this session.
static TOOLS_FAILED: AtomicU8 = AtomicU8::new(0);

/// Formats whose cover art goes through `mutagen` (opus/ogg/flac).
/// `best` is included because streaming services usually serve Opus.
pub fn needs_mutagen(format: &str) -> bool {
    matches!(format, "best" | "opus" | "vorbis" | "flac")
}

pub fn tool_names(bits: u8) -> String {
    let mut names: Vec<&str> = Vec::new();
    if bits & TOOL_YTDLP != 0 {
        names.push("yt-dlp");
    }
    if bits & TOOL_FFMPEG != 0 {
        names.push("ffmpeg");
    }
    if bits & TOOL_MUTAGEN != 0 {
        names.push("mutagen");
    }
    names.join(", ")
}

enum Probe {
    /// yt-dlp runs; the value is the set of tools it can see.
    Present(u8),
    /// yt-dlp itself is not installed / not in PATH.
    Missing,
    /// Output could not be interpreted.
    Unknown,
}

/// Interprets the output of `yt-dlp -v`, which lists the libraries and executables
/// yt-dlp can actually use, however it was installed (pacman, pip, pipx, brew, binary).
fn parse_probe(report: &str, exit_code: i16) -> Probe {
    if report.contains("Optional libraries") || report.contains("yt-dlp version") {
        let mut bits = TOOL_YTDLP;
        if report.contains("mutagen-") {
            bits |= TOOL_MUTAGEN;
        }
        let exe = report
            .lines()
            .find(|l| l.contains("exe versions:"))
            .unwrap_or("");
        if exe.contains("ffmpeg") && exe.contains("ffprobe") {
            bits |= TOOL_FFMPEG;
        }
        return Probe::Present(bits);
    }

    let lower = report.to_lowercase();
    if exit_code == 127
        || exit_code == 9009
        || lower.contains("not recognized")
        || lower.contains("not found")
        || lower.contains("no such file")
    {
        Probe::Missing
    } else {
        Probe::Unknown
    }
}

/// Install commands for the missing tools on the current platform, each with the tools
/// it provides. Every command goes through `Dialog::silent_script`, so the user sees it.
///
/// * Windows: winget (yt-dlp, ffmpeg) and `pip --user` (mutagen).
/// * macOS: Homebrew (yt-dlp, ffmpeg) and `pip --user` (mutagen).
/// * Linux: one script that picks the distro package manager: pacman (Arch),
///   apt (Debian/Ubuntu) or dnf (Fedora), via `sudo`. If only mutagen is missing and
///   yt-dlp lives in a pipx venv, `pipx inject` is tried first (a system package would
///   not help it).
fn install_steps(missing: u8) -> Vec<(u8, String)> {
    let mut steps: Vec<(u8, String)> = Vec::new();

    if cfg!(windows) {
        let winget = |id: &str| {
            format!(
                "winget install --id {id} -e --silent --accept-source-agreements --accept-package-agreements"
            )
        };
        if missing & TOOL_YTDLP != 0 {
            steps.push((TOOL_YTDLP, winget("yt-dlp.yt-dlp")));
        }
        if missing & TOOL_FFMPEG != 0 {
            steps.push((TOOL_FFMPEG, winget("Gyan.FFmpeg")));
        }
        if missing & TOOL_MUTAGEN != 0 {
            steps.push((
                TOOL_MUTAGEN,
                "python -m pip install --user mutagen".to_string(),
            ));
        }
    } else if cfg!(target_os = "macos") {
        let mut pkgs: Vec<&str> = Vec::new();
        if missing & TOOL_YTDLP != 0 {
            pkgs.push("yt-dlp");
        }
        if missing & TOOL_FFMPEG != 0 {
            pkgs.push("ffmpeg");
        }
        if !pkgs.is_empty() {
            steps.push((
                missing & (TOOL_YTDLP | TOOL_FFMPEG),
                format!("brew install {}", pkgs.join(" ")),
            ));
        }
        if missing & TOOL_MUTAGEN != 0 {
            steps.push((
                TOOL_MUTAGEN,
                "python3 -m pip install --user --break-system-packages mutagen".to_string(),
            ));
        }
    } else {
        let pick = |ytdlp: &str, ffmpeg: &str, mutagen: &str| -> String {
            let mut pkgs: Vec<&str> = Vec::new();
            if missing & TOOL_YTDLP != 0 {
                pkgs.push(ytdlp);
            }
            if missing & TOOL_FFMPEG != 0 {
                pkgs.push(ffmpeg);
            }
            if missing & TOOL_MUTAGEN != 0 {
                pkgs.push(mutagen);
            }
            pkgs.join(" ")
        };

        let pacman = pick("yt-dlp", "ffmpeg", "python-mutagen");
        let apt = pick("yt-dlp", "ffmpeg", "python3-mutagen");
        let dnf = pick("yt-dlp", "ffmpeg-free", "python3-mutagen");

        let no_manager = if missing == TOOL_MUTAGEN {
            // `--break-system-packages` only lifts the PEP 668 guard for the *user* site.
            "python3 -m pip install --user --break-system-packages mutagen".to_string()
        } else {
            "echo 'No supported package manager found (pacman, apt-get, dnf)' >&2; false"
                .to_string()
        };

        let distro = format!(
            "if command -v pacman >/dev/null 2>&1; then sudo pacman -S --needed --noconfirm {pacman}; \
             elif command -v apt-get >/dev/null 2>&1; then sudo apt-get install -y {apt}; \
             elif command -v dnf >/dev/null 2>&1; then sudo dnf install -y {dnf}; \
             else {no_manager}; fi"
        );

        let script = if missing == TOOL_MUTAGEN {
            format!(
                "if command -v pipx >/dev/null 2>&1 && pipx inject yt-dlp mutagen; then :; else {distro}; fi"
            )
        } else {
            distro
        };

        steps.push((missing, script));
    }

    steps
}

pub struct Tools {
    /// Tools that are usable now (cached knowledge + this check + fresh installs).
    pub available: u8,
    /// Tools installed automatically during this call.
    pub installed: u8,
}

/// Makes sure the tools in `want` are usable, installing missing ones automatically.
/// Never retries an installation that already failed (or was declined) in this session.
pub async fn ensure_tools(tx: &Sender<Bytes>, want: u8) -> Result<Tools> {
    let known = TOOLS_OK.load(AtomicOrdering::Relaxed);
    if known & want == want {
        return Ok(Tools {
            available: known,
            installed: 0,
        });
    }

    info!("Checking tools (`yt-dlp -v`), need: {}", tool_names(want));
    let outcome = event!(
        Dialog::silent_script(Shell, "yt-dlp -v".to_string()),
        CHECK_TIMEOUT,
        CommandResult
    )
    .inspect_err(|e| error!("Failed to run tools check: {e:?}"))?;

    let Some(check) = outcome else {
        warn!("Tools check was not confirmed or timed out, assuming everything is present");
        return Ok(Tools {
            available: known | want,
            installed: 0,
        });
    };

    let report = format!("{}\n{}", check.stdout, check.stderr);
    let present = match parse_probe(&report, check.exit_code) {
        Probe::Present(bits) => {
            info!("Tools found: {}", tool_names(bits));
            bits
        }
        Probe::Missing => {
            warn!("yt-dlp was not found (exit code {})", check.exit_code);
            0
        }
        Probe::Unknown => {
            warn!(
                "Cannot interpret `yt-dlp -v` output (exit code {}), skipping check:\n{}",
                check.exit_code,
                tail(&report, 3)
            );
            return Ok(Tools {
                available: known | want,
                installed: 0,
            });
        }
    };

    TOOLS_OK.fetch_or(present, AtomicOrdering::Relaxed);
    let mut available = known | present;

    let failed = TOOLS_FAILED.load(AtomicOrdering::Relaxed);
    let missing = want & !available & !failed;
    if missing == 0 {
        if want & !available != 0 {
            warn!(
                "Still missing (earlier install failed): {}",
                tool_names(want & !available)
            );
        }
        return Ok(Tools {
            available,
            installed: 0,
        });
    }

    warn!("Missing tools: {}", tool_names(missing));

    let mut installed = 0u8;
    for (bits, cmd) in install_steps(missing) {
        info!("Installing {}: {cmd}", tool_names(bits));
        let outcome = event!(
            Dialog::silent_script(Shell, cmd),
            INSTALL_TIMEOUT,
            CommandResult
        )
        .inspect_err(|e| error!("Failed to run installer for {}: {e:?}", tool_names(bits)))?;

        match outcome {
            Some(result) if result.success => {
                info!(
                    "Installed {}: {}",
                    tool_names(bits),
                    tail(&result.stdout, 2)
                );
                installed |= bits;
                available |= bits;
                TOOLS_OK.fetch_or(bits, AtomicOrdering::Relaxed);
            }
            Some(result) => {
                error!(
                    "Installing {} failed (exit code {}):\n{}",
                    tool_names(bits),
                    result.exit_code,
                    tail(&result.stderr, 5)
                );
                TOOLS_FAILED.fetch_or(bits, AtomicOrdering::Relaxed);
            }
            None => {
                warn!(
                    "Installing {} was not confirmed or timed out",
                    tool_names(bits)
                );
                TOOLS_FAILED.fetch_or(bits, AtomicOrdering::Relaxed);
            }
        }
    }

    Ok(Tools {
        available,
        installed,
    })
}

// ---------------------------------------------------------------------------
// Automatic yt-dlp update
// ---------------------------------------------------------------------------

pub enum UpdateOutcome {
    /// A newer version was installed: retrying the download makes sense.
    Updated,
    /// Already on the latest version: an update will not help.
    AlreadyLatest,
    /// An update was attempted recently, not repeating it yet.
    Skipped,
    /// The update did not work (reason inside).
    Failed(String),
}

static LAST_UPDATE_ATTEMPT: AtomicU64 = AtomicU64::new(0);

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn looks_up_to_date(lower: &str) -> bool {
    [
        "up to date",
        "up-to-date",
        "nothing to do",
        "already at latest",
        "already installed",
        "0 upgraded",
        "no available upgrade",
        "no newer package",
        "no applicable upgrade",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
}

/// Judges the output of an update command; the exit code is not reliable here
/// (`yt-dlp -U` may print an error and still exit with 0).
fn classify_update(out: &str) -> Option<UpdateOutcome> {
    let lower = out.to_lowercase();
    if lower.contains("updated yt-dlp") {
        Some(UpdateOutcome::Updated)
    } else if looks_up_to_date(&lower) {
        Some(UpdateOutcome::AlreadyLatest)
    } else {
        None
    }
}

/// Update command for installs that cannot update themselves (package manager / pipx).
///
/// Arch uses `pacman -Sy <pkg>`: it refreshes the package database and upgrades only
/// yt-dlp. Arch discourages partial upgrades in general; replace it with `-Syu` if you
/// prefer a full system upgrade here.
fn fallback_update_cmd() -> &'static str {
    if cfg!(windows) {
        "winget upgrade --id yt-dlp.yt-dlp -e --silent --accept-source-agreements --accept-package-agreements"
    } else if cfg!(target_os = "macos") {
        "brew upgrade yt-dlp"
    } else {
        "if command -v pipx >/dev/null 2>&1 && pipx list --short 2>/dev/null | grep -q '^yt-dlp '; then pipx upgrade yt-dlp; \
         elif command -v pacman >/dev/null 2>&1; then sudo pacman -Sy --needed --noconfirm yt-dlp; \
         elif command -v apt-get >/dev/null 2>&1; then sudo apt-get update && sudo apt-get install -y --only-upgrade yt-dlp; \
         elif command -v dnf >/dev/null 2>&1; then sudo dnf upgrade -y yt-dlp; \
         else echo 'No supported package manager found (pipx, pacman, apt-get, dnf)' >&2; false; fi"
    }
}

/// Updates yt-dlp: first its built-in updater (standalone binary), then the platform
/// fallback (pipx / package manager). Attempts are rate-limited by a cooldown.
pub async fn update_ytdlp(tx: &Sender<Bytes>) -> Result<UpdateOutcome> {
    let now = now_secs();
    let last = LAST_UPDATE_ATTEMPT.load(AtomicOrdering::Relaxed);
    if last != 0 && now.saturating_sub(last) < UPDATE_COOLDOWN_SECS {
        info!("Update was attempted recently, skipping");
        return Ok(UpdateOutcome::Skipped);
    }
    LAST_UPDATE_ATTEMPT.store(now, AtomicOrdering::Relaxed);

    // 1. Built-in self-update (works for the standalone binary).
    let cmd = "yt-dlp --update-to stable".to_string();
    info!("Updating yt-dlp, step 1 (self-update): {cmd}");
    let outcome = event!(
        Dialog::silent_script(Shell, cmd),
        UPDATE_TIMEOUT,
        CommandResult
    )
    .inspect_err(|e| error!("Failed to run self-update: {e:?}"))?;

    let Some(first) = outcome else {
        warn!("Self-update was not confirmed or timed out");
        return Ok(UpdateOutcome::Failed(
            "the update command was not confirmed or timed out".to_string(),
        ));
    };

    let out = format!("{}\n{}", first.stdout, first.stderr);
    if let Some(result) = classify_update(&out) {
        info!("Self-update finished: {}", tail(&first.stdout, 2));
        return Ok(result);
    }

    warn!(
        "Self-update is not possible (exit code {}), trying the package manager. Output:\n{}",
        first.exit_code,
        tail(&out, 3)
    );

    // 2. Fallback for managed installs (pipx / package manager).
    let fallback = fallback_update_cmd();
    info!("Updating yt-dlp, step 2 (fallback): {fallback}");
    let outcome = event!(
        Dialog::silent_script(Shell, fallback.to_string()),
        UPDATE_TIMEOUT,
        CommandResult
    )
    .inspect_err(|e| error!("Failed to run update fallback: {e:?}"))?;

    let Some(second) = outcome else {
        warn!("Update fallback was not confirmed or timed out");
        return Ok(UpdateOutcome::Failed(
            "the update command was not confirmed or timed out".to_string(),
        ));
    };

    let out = format!("{}\n{}", second.stdout, second.stderr);
    if second.success {
        info!("Update fallback finished: {}", tail(&second.stdout, 2));
        return Ok(classify_update(&out).unwrap_or(UpdateOutcome::Updated));
    }

    error!(
        "Update failed. self-update: {} | fallback (exit {}): {}",
        tail(&first.stderr, 2),
        second.exit_code,
        tail(&second.stderr, 3)
    );
    Ok(UpdateOutcome::Failed(format!(
        "{} | {}",
        tail(&first.stderr, 1),
        tail(&second.stderr, 2)
    )))
}

// ---------------------------------------------------------------------------
// Download manifest (resumable playlists)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Todo,
    Done,
    Failed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Todo => "todo",
            Status::Done => "done",
            Status::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Status {
        match s {
            "done" => Status::Done,
            "failed" => Status::Failed,
            _ => Status::Todo,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// 1-based position in the playlist (matches `--playlist-items`).
    pub index: usize,
    pub id: String,
    pub title: String,
    pub status: Status,
    /// Saved file (empty if yt-dlp found it already downloaded).
    pub file: String,
    /// Duration in seconds, 0 = unknown.
    pub duration: u64,
}

/// Plain-text list of everything a playlist download consists of and what is already done.
/// Stored in the cache folder: a `#v2` marker line, a `#url` line, then one line per item:
/// `status \t index \t duration \t id \t file \t title`.
/// It is rewritten after every finished item, so a restart or a repeated request
/// continues exactly where the previous run stopped.
pub struct Manifest {
    path: PathBuf,
    pub url: String,
    pub entries: Vec<Entry>,
}

fn fnv1a(s: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in s.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Tabs and line breaks would break the line format.
fn one_line(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

fn file_age_secs(path: &PathBuf) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .map(|d| d.as_secs())
        .unwrap_or(u64::MAX)
}

impl Manifest {
    fn path_for(link: &Link, audio: bool, format: &str) -> PathBuf {
        let key = format!(
            "{:016x}",
            fnv1a(&format!("{}|{}|{}", link.url, audio, format))
        );
        path!("$cache$/downloads/{}.tsv", key).into()
    }

    fn load(path: PathBuf) -> Option<Manifest> {
        let text = std::fs::read_to_string(&path).ok()?;
        // The old format (without durations) is not read: the playlist is listed again.
        if !text.starts_with("#v2") {
            return None;
        }

        let mut url = None;
        let mut entries = Vec::new();

        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("#url\t") {
                url = Some(rest.to_string());
                continue;
            }
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }

            let mut parts = line.splitn(6, '\t');
            let status = Status::parse(parts.next()?);
            let index: usize = parts.next()?.parse().ok()?;
            let duration: u64 = parts.next()?.parse().ok()?;
            let id = parts.next()?.to_string();
            let file = parts.next()?.to_string();
            let title = parts.next().unwrap_or("").to_string();
            entries.push(Entry {
                index,
                id,
                title,
                status,
                file,
                duration,
            });
        }

        Some(Manifest {
            path,
            url: url?,
            entries,
        })
    }

    /// Builds a manifest from the output of `build_list_cmd`
    /// (`<id>\t<duration>\t<title>` per line).
    fn from_listing(path: PathBuf, url: &str, stdout: &str) -> Manifest {
        let entries = stdout
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
            .enumerate()
            .map(|(i, line)| {
                let mut parts = line.splitn(3, '\t');
                let id = parts.next().unwrap_or("");
                let duration = parts.next().and_then(parse_duration).unwrap_or(0);
                let title = parts.next().unwrap_or("");
                Entry {
                    index: i + 1,
                    id: id.trim().to_string(),
                    title: title.trim().to_string(),
                    status: Status::Todo,
                    file: String::new(),
                    duration,
                }
            })
            .collect();

        Manifest {
            path,
            url: url.to_string(),
            entries,
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let mut out = format!("#v2\n#url\t{}\n", one_line(&self.url));
        for e in &self.entries {
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\n",
                e.status.as_str(),
                e.index,
                e.duration,
                one_line(&e.id),
                one_line(&e.file),
                one_line(&e.title)
            ));
        }

        // Write to a temporary file first, so a crash never leaves a half-written manifest.
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, out)?;
        std::fs::rename(&tmp, &self.path)
    }

    /// Saves the manifest; a failure only costs resumability, so it is just logged.
    pub fn persist(&self) {
        if let Err(e) = self.save() {
            warn!("Failed to save the download manifest {:?}: {e}", self.path);
        }
    }

    /// Items that still have to be downloaded (not done yet, including earlier failures).
    pub fn pending(&self) -> Vec<usize> {
        self.entries
            .iter()
            .filter(|e| e.status != Status::Done)
            .map(|e| e.index)
            .collect()
    }

    /// `(done, total)`.
    pub fn counts(&self) -> (usize, usize) {
        let done = self
            .entries
            .iter()
            .filter(|e| e.status == Status::Done)
            .count();
        (done, self.entries.len())
    }

    pub fn title(&self, index: usize) -> &str {
        self.entries
            .iter()
            .find(|e| e.index == index)
            .map(|e| e.title.as_str())
            .unwrap_or("")
    }

    /// Total duration in seconds of the given items (0 = unknown).
    pub fn duration_of(&self, indices: &[usize]) -> u64 {
        self.entries
            .iter()
            .filter(|e| indices.contains(&e.index))
            .map(|e| e.duration)
            .sum()
    }

    pub fn mark_done(&mut self, index: usize, file: &str) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.index == index) {
            e.status = Status::Done;
            e.file = file.to_string();
        }
    }

    pub fn mark_failed(&mut self, index: usize) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.index == index) {
            e.status = Status::Failed;
        }
    }

    /// Deletes the manifest (everything is downloaded).
    pub fn remove(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct Prepared {
    pub manifest: Manifest,
    /// Continues an earlier run instead of listing the playlist again.
    pub resumed: bool,
}

/// Resumes a saved manifest for this request, or lists the link and creates a new one.
///
/// Returns `None` when the link is a single item (or listing failed): the caller then
/// downloads it with one plain command.
pub async fn prepare_manifest(
    tx: &Sender<Bytes>,
    link: &Link,
    audio: bool,
    format: &str,
) -> Result<Option<Prepared>> {
    let path = Manifest::path_for(link, audio, format);

    // 1. Resume an unfinished run.
    if let Some(manifest) = Manifest::load(path.clone()) {
        let fresh = file_age_secs(&path) < MANIFEST_MAX_AGE_SECS;
        if fresh && manifest.url == link.url && !manifest.pending().is_empty() {
            let (done, total) = manifest.counts();
            info!("Resuming an unfinished download: {done}/{total} done, manifest {path:?}");
            return Ok(Some(Prepared {
                manifest,
                resumed: true,
            }));
        }
    }

    // 2. List the items (fast, nothing is downloaded).
    let cmd = build_list_cmd(link);
    info!("Listing items: {cmd}");
    let outcome = event!(
        Dialog::silent_script(Shell, cmd),
        LIST_TIMEOUT,
        CommandResult
    )
    .inspect_err(|e| error!("Failed to run the listing command: {e:?}"))?;

    let Some(result) = outcome else {
        warn!("Listing was not confirmed or timed out, downloading without a manifest");
        return Ok(None);
    };

    let manifest = Manifest::from_listing(path, &link.url, &result.stdout);
    info!(
        "Listing finished: success={}, exit_code={}, items={}",
        result.success,
        result.exit_code,
        manifest.entries.len()
    );

    if manifest.entries.is_empty() {
        warn!(
            "Listing returned no items, downloading without a manifest. stderr:\n{}",
            tail(&result.stderr, 3)
        );
        return Ok(None);
    }
    if manifest.entries.len() == 1 && link.playlist != Some(true) {
        info!("Single item, no manifest needed");
        return Ok(None);
    }

    manifest.persist();
    Ok(Some(Prepared {
        manifest,
        resumed: false,
    }))
}
