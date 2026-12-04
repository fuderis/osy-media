use crate::{
    prelude::*,
    utils::ytdlp::{self, UpdateOutcome},
};

use anylm::Schema;
use std::path::PathBuf;

const PREVIEW_LIMIT: usize = 30;

#[derive(Debug, Deserialize, Schema)]
pub struct DownloadAction {
    /// Link to a video, track, playlist or album on any site supported by yt-dlp:
    /// YouTube, YouTube Music (also `youtu.be` and shorts), SoundCloud, Bandcamp,
    /// Mixcloud, Vimeo, Twitch, Rutube, VK video, Dailymotion and many more.
    pub url: String,
    /// Force audio-only (true) or video (false). By default music services
    /// (YouTube Music, SoundCloud, Bandcamp, Mixcloud) are downloaded as audio
    /// and everything else as video.
    pub audio_only: Option<bool>,
    /// Audio format: `best` (default, original stream without re-encoding).
    #[schema(variants("best", "flac", "wav", "alac", "opus", "m4a", "aac", "vorbis", "mp3"))]
    pub audio_format: Option<String>,
}

#[log()]
pub async fn handle_download(tx: Sender<Bytes>, query: ToolQuery<DownloadAction>) -> Result<()> {
    let ToolQuery { payload, .. } = query;

    info!(
        "Requested: url={:?}, audio_only={:?}, audio_format={:?}",
        payload.url, payload.audio_only, payload.audio_format
    );

    let link = match ytdlp::parse_link(&payload.url) {
        Ok(link) => link,
        Err(msg) => {
            warn!("Rejected link: {msg}");
            return reply(&tx, msg).await;
        }
    };
    info!(
        "Link parsed: url={}, folder={}, audio_default={}, playlist={:?}",
        link.url, link.folder, link.audio, link.playlist
    );

    let format = payload
        .audio_format
        .as_deref()
        .unwrap_or("best")
        .to_ascii_lowercase();
    if !ytdlp::AUDIO_FORMATS.contains(&format.as_str()) {
        warn!("Unsupported audio format `{format}`");
        return reply(
            &tx,
            format!(
                "Unsupported audio format `{format}`. Available: {}.",
                ytdlp::AUDIO_FORMATS.join(", ")
            ),
        )
        .await;
    }

    let audio = payload.audio_only.unwrap_or(link.audio);
    let dir: PathBuf = if audio {
        path!("$music/").into()
    } else {
        path!("$videos/").into()
    };
    info!(
        "mode={}, audio_format={format}, target_dir={}",
        if audio { "audio" } else { "video" },
        dir.display()
    );

    // Make sure yt-dlp, ffmpeg (and mutagen for cover art in opus/ogg/flac) are present,
    // installing whatever is missing.
    let mut want = ytdlp::TOOL_YTDLP | ytdlp::TOOL_FFMPEG;
    if audio && format != "wav" && ytdlp::needs_mutagen(&format) {
        want |= ytdlp::TOOL_MUTAGEN;
    }
    let tools = ytdlp::ensure_tools(&tx, want).await?;

    if tools.available & ytdlp::TOOL_YTDLP == 0 {
        error!("yt-dlp is not available and could not be installed");
        let msg = format!(
            "yt-dlp is not installed and could not be installed automatically.{}",
            ytdlp::tool_hint(127, "yt-dlp: command not found")
        );
        return Err(Error::Custom(msg).into());
    }

    let mut install_note = String::new();
    if tools.installed != 0 {
        install_note = format!(
            "\n\nInstalled automatically: {}.",
            ytdlp::tool_names(tools.installed)
        );
        if cfg!(windows) {
            install_note.push_str(
                " If a command is still not found, restart the app so it picks up the new PATH.",
            );
        }
    }

    // Without mutagen still download, just without cover art.
    let embed_thumbnail =
        want & ytdlp::TOOL_MUTAGEN == 0 || tools.available & ytdlp::TOOL_MUTAGEN != 0;
    let mut cover_note = String::new();
    if !embed_thumbnail {
        cover_note = format!(
            "\n\nCover art was not embedded: `mutagen` is missing and could not be installed automatically.{}",
            ytdlp::MUTAGEN_HINT
        );
        warn!("Continuing without --embed-thumbnail");
    }

    let cmd = ytdlp::build_download_cmd(&link, audio, &format, &dir, embed_thumbnail);

    // Download. If nothing was saved and the error looks like a broken/outdated yt-dlp,
    // update it automatically and retry once.
    let mut update_note = String::new();
    let mut attempt = 0;
    let result = loop {
        attempt += 1;
        info!(
            "Running (attempt {attempt}, timeout {:?}): {cmd}",
            ytdlp::DOWNLOAD_TIMEOUT
        );

        let outcome = Dialog::confirmed_script(&tx, cmd.clone(), ytdlp::DOWNLOAD_TIMEOUT)
            .await
            .inspect_err(|e| error!("Failed to run script: {e:?}"))?;

        let Some(result) = outcome else {
            error!("No result (command was not confirmed or timed out)");
            return Err(Error::OperationTimeout.into());
        };

        let nothing_saved = saved_files(&result.stdout).is_empty();
        if attempt == 1 && !result.success && nothing_saved && ytdlp::looks_broken(&result.stderr) {
            warn!(
                "Download failed in a way an update may fix (exit code {}):\n{}",
                result.exit_code,
                ytdlp::tail(&result.stderr, 5)
            );

            match ytdlp::update_ytdlp(&tx).await? {
                UpdateOutcome::Updated => {
                    info!("yt-dlp updated, retrying the download");
                    update_note = "\n\nyt-dlp was updated automatically after a failed attempt and the download was retried.".to_string();
                    continue;
                }
                UpdateOutcome::AlreadyLatest => {
                    update_note = "\n\nyt-dlp is already up to date, so the failure is likely caused by the site itself or by access restrictions.".to_string();
                }
                UpdateOutcome::Skipped => {
                    update_note =
                        "\n\nyt-dlp was already updated recently, not updating again.".to_string();
                }
                UpdateOutcome::Failed(reason) => {
                    update_note = format!("\n\nAutomatic yt-dlp update failed: {reason}");
                }
            }
        }

        break result;
    };

    let files = saved_files(&result.stdout);

    info!(
        "yt-dlp finished: success={}, exit_code={}, files={}, stdout_bytes={}, stderr_bytes={}",
        result.success,
        result.exit_code,
        files.len(),
        result.stdout.len(),
        result.stderr.len()
    );

    if !result.success {
        error!(
            "yt-dlp failed (exit code {}), {} file(s) saved. stderr tail:\n{}",
            result.exit_code,
            files.len(),
            ytdlp::tail(&result.stderr, 10)
        );
        if files.is_empty() {
            let msg = format!(
                "Download failed (exit code {}), nothing was saved.\n{}{}{}{}",
                result.exit_code,
                ytdlp::tail(&result.stderr, 5),
                ytdlp::tool_hint(result.exit_code, &result.stderr),
                install_note,
                update_note,
            );
            return Err(Error::Custom(msg).into());
        }

        // Files exist: typically a post-processing problem (cover art, metadata)
        // or a few unavailable items in a playlist. Report it, but don't fail.
        warn!(
            "Partial success, {} file(s) saved despite errors",
            files.len()
        );
    } else if !result.stderr.trim().is_empty() {
        // yt-dlp prints non-fatal warnings to stderr even on success.
        warn!("yt-dlp warnings:\n{}", ytdlp::tail(&result.stderr, 10));
    }

    for file in files.iter().take(PREVIEW_LIMIT) {
        info!("Saved {file}");
    }
    if files.is_empty() {
        warn!("Succeeded but yt-dlp reported no file paths");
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
            ytdlp::tail(&result.stderr, 5),
            ytdlp::tool_hint(result.exit_code, &result.stderr),
        )
    };

    let msg = format!("{msg}{install_note}{update_note}{cover_note}");

    reply(&tx, msg).await
}

async fn reply(tx: &Sender<Bytes>, msg: String) -> Result<()> {
    info!("{msg}");
    tx.send(Event::Answer(msg).into()).await?;
    Ok(())
}

/// File paths printed by `--print after_move:filepath`.
fn saved_files(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect()
}
