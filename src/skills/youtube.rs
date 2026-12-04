use crate::prelude::*;

use anylm::Schema;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering as AtomicOrdering};
use std::time::Duration;

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60 * 60 * 24);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(180);
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
const INSTALL_TIMEOUT: Duration = Duration::from_secs(60 * 10);
const PREVIEW_LIMIT: usize = 30;

/// External tools the skill depends on (bit flags).
const TOOL_YTDLP: u8 = 1;
/// ffmpeg + ffprobe: audio extraction, merging video and audio, metadata.
const TOOL_FFMPEG: u8 = 2;
/// Python module `mutagen`: cover art in opus/ogg/flac.
const TOOL_MUTAGEN: u8 = 4;

/// Tools known to be present (cached per process, so the check prompt appears rarely).
static TOOLS_OK: AtomicU8 = AtomicU8::new(0);
/// Tools whose automatic installation already failed or was declined in this session.
static TOOLS_FAILED: AtomicU8 = AtomicU8::new(0);

const MUTAGEN_HINT: &str = "\nCover art embedding needs the Python module `mutagen`. Install: Arch \
    `sudo pacman -S python-mutagen`, Debian/Ubuntu `sudo apt install python3-mutagen`, \
    otherwise `python3 -m pip install --user mutagen`; \
    if yt-dlp was installed with pipx: `pipx inject yt-dlp mutagen`.";

/// `best` = original stream without re-encoding (no extra quality loss).
/// `flac`/`wav`/`alac` re-pack the same lossy source into a lossless container:
/// the quality does not improve, but the file is several times larger.
const AUDIO_FORMATS: &[&str] = &[
    "best", "flac", "wav", "alac", "opus", "m4a", "aac", "vorbis", "mp3",
];

#[derive(Debug, Deserialize, Schema)]
pub struct DownloadAction {
    /// YouTube or YouTube Music link: video, short `youtu.be` link, shorts, playlist or album.
    pub url: String,
    /// Force audio-only (true) or video (false). By default `music.youtube.com`
    /// links are downloaded as audio and all other links as video.
    pub audio_only: Option<bool>,
    /// Audio format: `best` (default, original stream without re-encoding).
    #[schema(variants("best", "flac", "wav", "alac", "opus", "m4a", "aac", "vorbis", "mp3"))]
    pub audio_format: Option<String>,
}

#[derive(Debug, Deserialize, Schema)]
pub struct UpdateAction {
    /// yt-dlp release channel: `stable` (default), `nightly` or `master`.
    pub channel: Option<String>,
}

// ---------------------------------------------------------------------------
// URL handling
// ---------------------------------------------------------------------------

enum Target {
    Video(String),
    Playlist(String),
    Browse(String),
}

struct Link {
    /// Canonical URL rebuilt from validated IDs (contains only safe characters).
    url: String,
    /// The link points to music.youtube.com.
    music: bool,
    /// The link is a playlist / album.
    playlist: bool,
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

/// Parses any supported YouTube / YouTube Music link and rebuilds a canonical URL.
///
/// * `watch?v=ID` (even with `&list=...`) is treated as a single video/track.
/// * `playlist?list=ID` and music `browse/ID` (albums) are treated as playlists.
fn parse_link(raw: &str) -> std::result::Result<Link, String> {
    let raw = raw.trim();
    let rest = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    let rest = rest.split('#').next().unwrap_or_default();
    let (loc, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, path) = loc.split_once('/').unwrap_or((loc, ""));
    let host = host.to_ascii_lowercase();
    let host = host.trim_start_matches("www.");

    let mut segs = path.split('/').filter(|s| !s.is_empty());
    let list = query_param(query, "list").filter(|v| valid_id(v));

    let target = match host {
        "youtu.be" => segs
            .next()
            .filter(|v| valid_id(v))
            .map(|v| Target::Video(v.to_string())),
        "youtube.com" | "m.youtube.com" | "music.youtube.com" => match segs.next() {
            Some("watch") => match query_param(query, "v").filter(|v| valid_id(v)) {
                Some(v) => Some(Target::Video(v.to_string())),
                None => list.map(|l| Target::Playlist(l.to_string())),
            },
            Some("playlist") => list.map(|l| Target::Playlist(l.to_string())),
            Some("shorts" | "live" | "embed") => segs
                .next()
                .filter(|v| valid_id(v))
                .map(|v| Target::Video(v.to_string())),
            Some("browse") if host == "music.youtube.com" => segs
                .next()
                .filter(|v| valid_id(v))
                .map(|v| Target::Browse(v.to_string())),
            _ => None,
        },
        _ => None,
    };

    let target = target.ok_or_else(|| format!("Unsupported or invalid YouTube link: {raw}"))?;

    let music = host == "music.youtube.com";
    let base = if music {
        "https://music.youtube.com"
    } else {
        "https://www.youtube.com"
    };

    let (url, playlist) = match target {
        Target::Video(id) => (format!("{base}/watch?v={id}"), false),
        Target::Playlist(id) => (format!("{base}/playlist?list={id}"), true),
        Target::Browse(id) => (format!("{base}/browse/{id}"), true),
    };

    Ok(Link {
        url,
        music,
        playlist,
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

fn output_template(audio: bool, playlist: bool) -> &'static str {
    // Relative to `-P`; `/` is handled by yt-dlp on every platform.
    match (audio, playlist) {
        // ~/Music/YouTube/Artist/Track.ext
        (true, false) => "YouTube/%(artists.0,artist,uploader)s/%(title)s.%(ext)s",
        // ~/Music/YouTube/Artist/Album/01 - Track.ext
        (true, true) => {
            "YouTube/%(album_artist,artists.0,artist,uploader)s/%(album,playlist_title)s/%(playlist_index)02d - %(title)s.%(ext)s"
        }
        // ~/Videos/YouTube/Channel/Title [id].ext
        (false, false) => "YouTube/%(uploader,channel)s/%(title)s [%(id)s].%(ext)s",
        // ~/Videos/YouTube/Channel/Playlist/01 - Title.ext
        (false, true) => {
            "YouTube/%(playlist_uploader,uploader)s/%(playlist_title)s/%(playlist_index)02d - %(title)s.%(ext)s"
        }
    }
}

fn build_download_cmd(
    link: &Link,
    audio: bool,
    format: &str,
    dir: &PathBuf,
    embed_thumbnail: bool,
) -> String {
    let mut args: Vec<String> = vec![
        "yt-dlp".into(),
        "--no-progress".into(),
        "--ignore-errors".into(),
        "-P".into(),
        quote(&dir.display().to_string()),
        "-o".into(),
        quote(output_template(audio, link.playlist)),
        // Print the final file paths so they can be reported back.
        "--print".into(),
        quote("after_move:filepath"),
    ];

    if cfg!(windows) {
        args.push("--windows-filenames".into());
    }

    args.push(if link.playlist {
        "--yes-playlist".into()
    } else {
        "--no-playlist".into()
    });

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

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

async fn reply(tx: &Sender<Bytes>, msg: String) -> Result<()> {
    info!("{msg}");
    tx.send(Event::Answer(msg).into()).await?;
    Ok(())
}

/// Last `n` non-empty lines; consecutive identical lines are collapsed into `line (xN)`.
fn tail(text: &str, n: usize) -> String {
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

fn tool_hint(exit_code: i16, stderr: &str) -> &'static str {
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
        warn!("python module `mutagen` is missing (needed to embed cover art into opus/ogg/flac)");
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

// ---------------------------------------------------------------------------
// Tools: check and auto-install (yt-dlp, ffmpeg, mutagen)
// ---------------------------------------------------------------------------

/// Formats whose cover art goes through `mutagen` (opus/ogg/flac).
/// `best` is included because YouTube Music usually serves Opus.
fn needs_mutagen(format: &str) -> bool {
    matches!(format, "best" | "opus" | "vorbis" | "flac")
}

fn tool_names(bits: u8) -> String {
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
/// it provides. Every command goes through `Dialog::confirmed_script`, so the user sees it.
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

struct Tools {
    /// Tools that are usable now (cached knowledge + this check + fresh installs).
    available: u8,
    /// Tools installed automatically during this call.
    installed: u8,
}

/// Makes sure the tools in `want` are usable, installing missing ones automatically.
/// Never retries an installation that already failed (or was declined) in this session.
async fn ensure_tools(tx: &Sender<Bytes>, want: u8) -> Result<Tools> {
    let known = TOOLS_OK.load(AtomicOrdering::Relaxed);
    if known & want == want {
        return Ok(Tools {
            available: known,
            installed: 0,
        });
    }

    info!(
        "[YouTube] Checking tools (`yt-dlp -v`), need: {}",
        tool_names(want)
    );
    let outcome = Dialog::confirmed_script(tx, "yt-dlp -v".to_string(), CHECK_TIMEOUT)
        .await
        .inspect_err(|e| error!("[YouTube] Failed to run tools check: {e:?}"))?;

    let Some(check) = outcome else {
        warn!(
            "[YouTube] Tools check was not confirmed or timed out, assuming everything is present"
        );
        return Ok(Tools {
            available: known | want,
            installed: 0,
        });
    };

    let report = format!("{}\n{}", check.stdout, check.stderr);
    let present = match parse_probe(&report, check.exit_code) {
        Probe::Present(bits) => {
            info!("[YouTube] Tools found: {}", tool_names(bits));
            bits
        }
        Probe::Missing => {
            warn!(
                "[YouTube] yt-dlp was not found (exit code {})",
                check.exit_code
            );
            0
        }
        Probe::Unknown => {
            warn!(
                "[YouTube] Cannot interpret `yt-dlp -v` output (exit code {}), skipping check:\n{}",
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
                "[YouTube] Still missing (earlier install failed): {}",
                tool_names(want & !available)
            );
        }
        return Ok(Tools {
            available,
            installed: 0,
        });
    }

    warn!("[YouTube] Missing tools: {}", tool_names(missing));

    let mut installed = 0u8;
    for (bits, cmd) in install_steps(missing) {
        info!("[YouTube] Installing {}: {cmd}", tool_names(bits));
        let outcome = Dialog::confirmed_script(tx, cmd, INSTALL_TIMEOUT)
            .await
            .inspect_err(|e| {
                error!(
                    "[YouTube] Failed to run installer for {}: {e:?}",
                    tool_names(bits)
                )
            })?;

        match outcome {
            Some(result) if result.success => {
                info!(
                    "[YouTube] Installed {}: {}",
                    tool_names(bits),
                    tail(&result.stdout, 2)
                );
                installed |= bits;
                available |= bits;
                TOOLS_OK.fetch_or(bits, AtomicOrdering::Relaxed);
            }
            Some(result) => {
                error!(
                    "[YouTube] Installing {} failed (exit code {}):\n{}",
                    tool_names(bits),
                    result.exit_code,
                    tail(&result.stderr, 5)
                );
                TOOLS_FAILED.fetch_or(bits, AtomicOrdering::Relaxed);
            }
            None => {
                warn!(
                    "[YouTube] Installing {} was not confirmed or timed out",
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
// Handlers
// ---------------------------------------------------------------------------

#[log()]
pub async fn handle_download(tx: Sender<Bytes>, query: ToolQuery<DownloadAction>) -> Result<()> {
    let ToolQuery { payload, .. } = query;

    info!(
        "[YouTube] Requested: url={:?}, audio_only={:?}, audio_format={:?}",
        payload.url, payload.audio_only, payload.audio_format
    );

    let link = match parse_link(&payload.url) {
        Ok(link) => link,
        Err(msg) => {
            warn!("[YouTube] Rejected link: {msg}");
            return reply(&tx, msg).await;
        }
    };
    info!(
        "[YouTube] Link parsed: canonical_url={}, music={}, playlist={}",
        link.url, link.music, link.playlist
    );

    let format = payload
        .audio_format
        .as_deref()
        .unwrap_or("best")
        .to_ascii_lowercase();
    if !AUDIO_FORMATS.contains(&format.as_str()) {
        warn!("[YouTube] Unsupported audio format `{format}`");
        return reply(
            &tx,
            format!(
                "Unsupported audio format `{format}`. Available: {}.",
                AUDIO_FORMATS.join(", ")
            ),
        )
        .await;
    }

    let audio = payload.audio_only.unwrap_or(link.music);
    let dir: PathBuf = if audio {
        path!("$music/").into()
    } else {
        path!("$videos/").into()
    };
    info!(
        "[YouTube] mode={}, audio_format={format}, target_dir={}",
        if audio { "audio" } else { "video" },
        dir.display()
    );

    // Make sure yt-dlp, ffmpeg (and mutagen for cover art in opus/ogg/flac) are present,
    // installing whatever is missing.
    let mut want = TOOL_YTDLP | TOOL_FFMPEG;
    if audio && format != "wav" && needs_mutagen(&format) {
        want |= TOOL_MUTAGEN;
    }
    let tools = ensure_tools(&tx, want).await?;

    if tools.available & TOOL_YTDLP == 0 {
        error!("[YouTube] yt-dlp is not available and could not be installed");
        let msg = format!(
            "yt-dlp is not installed and could not be installed automatically.{}",
            tool_hint(127, "yt-dlp: command not found")
        );
        return Err(Error::Custom(msg).into());
    }

    let mut install_note = String::new();
    if tools.installed != 0 {
        install_note = format!(
            "\n\nInstalled automatically: {}.",
            tool_names(tools.installed)
        );
        if cfg!(windows) {
            install_note.push_str(
                " If a command is still not found, restart the app so it picks up the new PATH.",
            );
        }
    }

    // Without mutagen still download, just without cover art.
    let embed_thumbnail = want & TOOL_MUTAGEN == 0 || tools.available & TOOL_MUTAGEN != 0;
    let mut cover_note = String::new();
    if !embed_thumbnail {
        cover_note = format!(
            "\n\nCover art was not embedded: `mutagen` is missing and could not be installed automatically.{MUTAGEN_HINT}"
        );
        warn!("[YouTube] Continuing without --embed-thumbnail");
    }

    let cmd = build_download_cmd(&link, audio, &format, &dir, embed_thumbnail);
    info!("[YouTube] Running (timeout {:?}): {cmd}", DOWNLOAD_TIMEOUT);

    let outcome = Dialog::confirmed_script(&tx, cmd, DOWNLOAD_TIMEOUT)
        .await
        .inspect_err(|e| error!("[YouTube] Failed to run script: {e:?}"))?;

    let Some(result) = outcome else {
        error!("[YouTube] No result (command was not confirmed or timed out)");
        return Err(Error::OperationTimeout.into());
    };

    let files: Vec<&str> = result
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    info!(
        "[YouTube] yt-dlp finished: success={}, exit_code={}, files={}, stdout_bytes={}, stderr_bytes={}",
        result.success,
        result.exit_code,
        files.len(),
        result.stdout.len(),
        result.stderr.len()
    );

    if !result.success {
        error!(
            "[YouTube] yt-dlp failed (exit code {}), {} file(s) saved. stderr tail:\n{}",
            result.exit_code,
            files.len(),
            tail(&result.stderr, 10)
        );
        if files.is_empty() {
            let msg = format!(
                "Download failed (exit code {}), nothing was saved.\n{}{}{}",
                result.exit_code,
                tail(&result.stderr, 5),
                tool_hint(result.exit_code, &result.stderr),
                install_note,
            );
            return Err(Error::Custom(msg).into());
        }

        // Files exist: typically a post-processing problem (cover art, metadata)
        // or a few unavailable items in a playlist. Report it, but don't fail.
        warn!(
            "[YouTube] Partial success, {} file(s) saved despite errors",
            files.len()
        );
    } else if !result.stderr.trim().is_empty() {
        // yt-dlp prints non-fatal warnings to stderr even on success.
        warn!("[YouTube] yt-dlp warnings:\n{}", tail(&result.stderr, 10));
    }

    for file in files.iter().take(PREVIEW_LIMIT) {
        info!("[YouTube] Saved {file}");
    }
    if files.is_empty() {
        warn!("[YouTube] Succeeded but yt-dlp reported no file paths");
    }

    let kind = if audio { "audio" } else { "video" };
    let msg = if files.is_empty() {
        format!("Done ({kind}). Files are in `{}`.", dir.display())
    } else {
        let preview: Vec<_> = files
            .iter()
            .take(PREVIEW_LIMIT)
            .map(|f| format!("- {f}"))
            .collect();
        let extra = files.len().saturating_sub(PREVIEW_LIMIT);
        let extra_msg = if extra > 0 {
            format!("\n...and {extra} more files.")
        } else {
            String::new()
        };
        format!(
            "Downloaded {} {kind} file(s) to `{}`:\n{}{}",
            files.len(),
            dir.display(),
            preview.join("\n"),
            extra_msg
        )
    };

    let msg = if result.success {
        msg
    } else {
        format!(
            "{msg}\n\nyt-dlp reported errors (exit code {}):\n{}{}",
            result.exit_code,
            tail(&result.stderr, 5),
            tool_hint(result.exit_code, &result.stderr),
        )
    };

    let msg = format!("{msg}{install_note}{cover_note}");

    reply(&tx, msg).await
}

/// Command used when `yt-dlp -U` cannot update itself (installed via a package manager / pip).
/// System package managers (pacman, apt, ...) are only suggested here, never run for updates.
fn fallback_update_cmd() -> &'static str {
    if cfg!(target_os = "macos") {
        "brew upgrade yt-dlp"
    } else if cfg!(windows) {
        "winget upgrade --id yt-dlp.yt-dlp"
    } else {
        "pipx upgrade yt-dlp"
    }
}

#[log()]
pub async fn handle_update(tx: Sender<Bytes>, query: ToolQuery<UpdateAction>) -> Result<()> {
    let ToolQuery { payload, .. } = query;

    info!("[YouTube] Requested: channel={:?}", payload.channel);

    let channel = payload
        .channel
        .as_deref()
        .unwrap_or("stable")
        .to_ascii_lowercase();
    if !matches!(channel.as_str(), "stable" | "nightly" | "master") {
        warn!("[YouTube] Unknown channel `{channel}`");
        return reply(
            &tx,
            format!("Unknown channel `{channel}`. Use `stable`, `nightly` or `master`."),
        )
        .await;
    }

    // 0. yt-dlp may not be installed at all: install it instead of updating.
    let tools = ensure_tools(&tx, TOOL_YTDLP).await?;
    if tools.available & TOOL_YTDLP == 0 {
        error!("[YouTube] yt-dlp is not available and could not be installed");
        let msg = format!(
            "yt-dlp is not installed and could not be installed automatically.{}",
            tool_hint(127, "yt-dlp: command not found")
        );
        return Err(Error::Custom(msg).into());
    }
    if tools.installed & TOOL_YTDLP != 0 {
        return reply(
            &tx,
            "yt-dlp was not installed, so it has just been installed (latest version from the package manager)."
                .to_string(),
        )
        .await;
    }

    // 1. Built-in self-update (works for the standalone binary).
    let cmd = format!("yt-dlp --update-to {channel}");
    info!("[YouTube] Step 1 (self-update): {cmd}");
    let outcome = Dialog::confirmed_script(&tx, cmd, UPDATE_TIMEOUT)
        .await
        .inspect_err(|e| error!("[YouTube] Failed to run self-update: {e:?}"))?;

    let Some(result) = outcome else {
        error!("[YouTube] Self-update got no result (not confirmed or timed out)");
        return Err(Error::OperationTimeout.into());
    };

    if result.success {
        let out = tail(&result.stdout, 3);
        info!("[YouTube] Self-update succeeded ({channel}): {out}");
        return reply(&tx, format!("yt-dlp update ({channel}):\n{out}")).await;
    }

    warn!(
        "[YouTube] Self-update failed (exit code {}), trying fallback. stderr tail:\n{}",
        result.exit_code,
        tail(&result.stderr, 5)
    );

    // 2. Fallback for managed installs.
    let fallback = fallback_update_cmd();
    info!("[YouTube] Step 2 (fallback): {fallback}");
    let outcome = Dialog::confirmed_script(&tx, fallback.to_string(), UPDATE_TIMEOUT)
        .await
        .inspect_err(|e| error!("[YouTube] Failed to run fallback `{fallback}`: {e:?}"))?;

    let Some(retry) = outcome else {
        error!("[YouTube] Fallback `{fallback}` got no result (not confirmed or timed out)");
        return Err(Error::OperationTimeout.into());
    };

    if retry.success {
        let out = tail(&retry.stdout, 3);
        info!("[YouTube] Fallback `{fallback}` succeeded: {out}");
        return reply(&tx, format!("yt-dlp updated via `{fallback}`:\n{out}")).await;
    }

    error!(
        "[YouTube] Both update methods failed. self-update (exit {}): {} | fallback `{fallback}` (exit {}): {}",
        result.exit_code,
        tail(&result.stderr, 3),
        retry.exit_code,
        tail(&retry.stderr, 3)
    );

    let msg = format!(
        "Failed to update yt-dlp.\n`yt-dlp --update-to {channel}`: {}\n`{fallback}`: {}\n\
         If yt-dlp was installed by a system package manager, update it there \
         (Arch `sudo pacman -Syu`, Debian/Ubuntu `sudo apt install --only-upgrade yt-dlp`, \
         Fedora `sudo dnf upgrade yt-dlp`).{}",
        tail(&result.stderr, 2),
        tail(&retry.stderr, 2),
        tool_hint(result.exit_code, &result.stderr),
    );
    Err(Error::Custom(msg).into())
}
