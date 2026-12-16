//! Media content grabber from YouTube, YouTube Music, SoundCloud, Bandcamp, Vimeo, Twitch, VK video and other sites supported by yt-dlp.

use crate::{
    prelude::*,
    utils::ytdlp::{self, UpdateOutcome},
};

use anylm::Schema;
use std::path::PathBuf;

/// Stop a playlist after this many items in a row failed completely
/// (most likely the network is down). Run the same request again to resume.
const MAX_CONSECUTIVE_FAILURES: usize = 4;
const STAGE_DELAY: Duration = Duration::from_millis(200);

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
    /// Intermediate folder placed between the service folder and artist/album/track:
    /// `$music/{service}/{folder}/artist/album/songs...`.
    pub folder: Option<String>,
}

struct ChunkOutcome {
    /// `(playlist index or 0, file path)` printed by yt-dlp.
    saved: Vec<(usize, String)>,
    /// yt-dlp exited with code 0 (every requested item is fine).
    success: bool,
    exit_code: i16,
    stderr: String,
    /// The last attempt got no result (not confirmed or timed out).
    timed_out: bool,
    /// Notes for the final message (each starts with a blank line).
    notes: Vec<String>,
}

#[log(url = %query.payload.url, folder = %query.payload.folder.clone().unwrap_or_default())]
pub async fn handle_download(tx: Sender<Bytes>, query: ToolQuery<DownloadAction>) -> Result<()> {
    let ToolQuery { payload, .. } = query;

    info!(
        "Requested: url={:?}, audio_only={:?}, audio_format={:?}, folder={:?}",
        payload.url, payload.audio_only, payload.audio_format, payload.folder
    );

    let link = match ytdlp::parse_link(&payload.url) {
        Ok(link) => link,
        Err(msg) => {
            warn!("Rejected link: {msg}");
            info!("{msg}");
            event!(Answer(msg))?;
            return Ok(());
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
        let msg = format!(
            "Unsupported audio format `{format}`. Available: {}.",
            ytdlp::AUDIO_FORMATS.join(", ")
        );
        info!("{msg}");
        event!(Answer(msg))?;
        return Ok(());
    }

    let audio = payload.audio_only.unwrap_or(link.audio);
    let dir: PathBuf = if audio {
        path!("$music/").into()
    } else {
        path!("$videos/").into()
    };
    let sub_folder = ytdlp::sanitize_folder(payload.folder.as_deref());
    info!(
        "mode={}, audio_format={format}, target_dir={}, sub_folder={:?}",
        if audio { "audio" } else { "video" },
        dir.display(),
        sub_folder
    );

    let mut want = ytdlp::TOOL_YTDLP | ytdlp::TOOL_FFMPEG;
    if audio && format != "wav" && ytdlp::needs_mutagen(&format) {
        want |= ytdlp::TOOL_MUTAGEN;
    }
    let tools = ytdlp::ensure_tools(&tx, want).await?;

    if tools.available & ytdlp::TOOL_YTDLP == 0 {
        error!("yt-dlp is not available and could not be installed automatically");
        let msg = format!(
            "yt-dlp is not installed and could not be installed automatically.{}",
            ytdlp::tool_hint(127, "yt-dlp: command not found")
        );
        return Err(Error::Custom(msg).into());
    }

    let mut notes: Vec<String> = Vec::new();
    if tools.installed != 0 {
        let mut note = format!(
            "\n\nInstalled automatically: {}.",
            ytdlp::tool_names(tools.installed)
        );
        if cfg!(windows) {
            note.push_str(
                " If a command is still not found, restart the app so it picks up the new PATH.",
            );
        }
        notes.push(note);
    }

    let embed_thumbnail =
        want & ytdlp::TOOL_MUTAGEN == 0 || tools.available & ytdlp::TOOL_MUTAGEN != 0;
    if !embed_thumbnail {
        notes.push(format!(
            "\n\nCover art was not embedded: `mutagen` is missing and could not be installed automatically.{}",
            ytdlp::MUTAGEN_HINT
        ));
        warn!("Continuing without --embed-thumbnail");
    }

    let prepared = if link.playlist == Some(false) {
        None
    } else {
        ytdlp::prepare_manifest(&tx, &link, audio, &format).await?
    };

    let mut files: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut total: Option<usize> = None;
    let mut resumable = false;
    let mut last_stderr = String::new();
    let mut last_exit: i16 = 0;
    let mut single_ok = true;
    let mut timed_out = false;

    match prepared {
        // --- One plain command -------------------------------------------------------
        None => {
            // The timeout depends on the duration, so it has to be known before the download.
            let duration = ytdlp::probe_duration(&tx, &link).await?;
            let timeout = ytdlp::chunk_timeout(duration, audio);

            let cmd = ytdlp::build_download_cmd(
                &link,
                audio,
                &format,
                &dir,
                sub_folder.as_deref(),
                embed_thumbnail,
                None,
            );
            let out = run_chunk(&tx, &cmd, timeout).await?;

            files.extend(out.saved.iter().map(|(_, path)| path.clone()));
            single_ok = out.success;
            timed_out = out.timed_out;
            last_stderr = out.stderr;
            last_exit = out.exit_code;
            notes.extend(out.notes);
        }

        // --- Playlist / album: item by item ------------------------------------------
        Some(prepared) => {
            let mut manifest = prepared.manifest;
            let (done_before, count) = manifest.counts();
            total = Some(count);

            let intro = if prepared.resumed {
                format!(
                    "Resuming: {done_before}/{count} already done, {} left.",
                    count - done_before
                )
            } else {
                format!("Found {count} item(s), downloading one by one.")
            };
            event!(Thinking(intro))?;
            tokio::time::sleep(STAGE_DELAY).await;

            let mut consecutive_failures = 0usize;
            let pending = manifest.pending();

            for chunk in pending.chunks(ytdlp::CHUNK_SIZE) {
                let mut remaining: Vec<usize> = chunk.to_vec();

                while !remaining.is_empty() {
                    let spec = remaining
                        .iter()
                        .map(|i| i.to_string())
                        .collect::<Vec<_>>()
                        .join(",");
                    let cmd = ytdlp::build_download_cmd(
                        &link,
                        audio,
                        &format,
                        &dir,
                        sub_folder.as_deref(),
                        embed_thumbnail,
                        Some(&spec),
                    );
                    // Recomputed on every pass: `remaining` shrinks as items get saved.
                    let timeout = ytdlp::chunk_timeout(manifest.duration_of(&remaining), audio);
                    let out = run_chunk(&tx, &cmd, timeout).await?;
                    for note in out.notes {
                        add_note(&mut notes, note);
                    }

                    let mut progressed = false;
                    for (index, path) in &out.saved {
                        let index = if *index == 0 && remaining.len() == 1 {
                            remaining[0]
                        } else {
                            *index
                        };
                        if !remaining.contains(&index) {
                            continue;
                        }

                        manifest.mark_done(index, path);
                        remaining.retain(|i| *i != index);
                        files.push(path.clone());
                        progressed = true;

                        let (done, count) = manifest.counts();
                        let stage = format!("[{done}/{count}] {}", manifest.title(index));
                        info!("{stage}");
                        event!(Thinking(stage))?;
                        tokio::time::sleep(STAGE_DELAY).await;
                    }

                    if out.success {
                        for index in std::mem::take(&mut remaining) {
                            info!(
                                "Item {index} reported no file (already downloaded?), marking done"
                            );
                            manifest.mark_done(index, "");
                        }
                        progressed = true;
                    }

                    manifest.persist();

                    if !progressed {
                        last_stderr = out.stderr;
                        last_exit = out.exit_code;
                        timed_out = out.timed_out;
                        break;
                    }
                }

                if remaining.is_empty() {
                    consecutive_failures = 0;
                    continue;
                }

                for index in &remaining {
                    manifest.mark_failed(*index);
                    failed.push(format!("#{index} {}", manifest.title(*index)));
                }
                manifest.persist();

                consecutive_failures += 1;
                if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                    warn!("{consecutive_failures} items in a row failed, stopping");
                    break;
                }
            }

            let (done, count) = manifest.counts();
            if done == count {
                manifest.remove();
            } else {
                resumable = true;
                info!("{done}/{count} done, manifest kept for resuming");
            }
        }
    }

    // --- Summary statistics only in Answer ---------------------------------------
    info!(
        "Finished: files={}, failed={}, total={:?}, single_ok={single_ok}, timed_out={timed_out}",
        files.len(),
        failed.len(),
        total
    );

    let resume_hint = if resumable {
        "\n\nThe progress is saved: repeat the same request to continue from where it stopped."
    } else {
        ""
    };

    if files.is_empty() && (!failed.is_empty() || (total.is_none() && !single_ok)) {
        let reason = if timed_out {
            "the download timed out".to_string()
        } else {
            format!("exit code {last_exit}")
        };
        let msg = format!(
            "Download failed ({reason}), nothing was saved.\n{}{}{}{}",
            ytdlp::tail(&last_stderr, 5),
            ytdlp::tool_hint(last_exit, &last_stderr),
            notes.concat(),
            resume_hint,
        );
        error!("{msg}");
        return Err(Error::Custom(msg).into());
    }

    let kind = if audio { "audio" } else { "video" };
    let mut msg = match total {
        Some(total) => format!(
            "Completed: {} of {total} {kind} item(s) saved to `{}`.",
            files.len(),
            dir.display()
        ),
        None => format!(
            "Completed: {} {kind} file(s) saved to `{}`.",
            files.len(),
            dir.display()
        ),
    };

    if !failed.is_empty() {
        msg.push_str(&format!(" Failed: {}.", failed.len()));
    }

    if !single_ok && !files.is_empty() {
        warn!(
            "Partial success, {} file(s) saved despite errors",
            files.len()
        );
        msg.push_str(&format!(
            "\n\nyt-dlp reported errors (exit code {last_exit}):\n{}{}",
            ytdlp::tail(&last_stderr, 5),
            ytdlp::tool_hint(last_exit, &last_stderr),
        ));
    }

    msg.push_str(&notes.concat());
    msg.push_str(resume_hint);

    info!("{msg}");
    event!(Answer(msg))?;
    Ok(())
}

/// Runs one yt-dlp command with the given timeout (see `ytdlp::chunk_timeout`).
/// Timeouts and temporary errors are retried (up to `MAX_ATTEMPTS`); if the error looks
/// like a broken/outdated yt-dlp, it is updated once and the command is repeated.
/// Returns as soon as something was saved, so the caller can record the progress.
async fn run_chunk(tx: &Sender<Bytes>, cmd: &str, timeout: Duration) -> Result<ChunkOutcome> {
    let mut notes: Vec<String> = Vec::new();
    let mut tried_update = false;
    let mut attempt = 0u32;

    loop {
        attempt += 1;
        info!(
            "Running (attempt {attempt}/{}, timeout {timeout:?}): {cmd}",
            ytdlp::MAX_ATTEMPTS
        );

        let outcome = event!(
            Dialog::silent_script(Shell, cmd.to_string()),
            timeout,
            CommandResult
        )
        .inspect_err(|e| error!("Failed to run script: {e}"))?;

        let Some(result) = outcome else {
            warn!("No result (command was not confirmed or timed out)");
            if attempt >= ytdlp::MAX_ATTEMPTS {
                return Ok(ChunkOutcome {
                    saved: Vec::new(),
                    success: false,
                    exit_code: -1,
                    stderr: String::new(),
                    timed_out: true,
                    notes,
                });
            }
            backoff(attempt).await;
            continue;
        };

        let saved = ytdlp::parse_saved(&result.stdout);
        info!(
            "yt-dlp finished: success={}, exit_code={}, files={}, stderr_bytes={}",
            result.success,
            result.exit_code,
            saved.len(),
            result.stderr.len()
        );

        if result.success || !saved.is_empty() {
            return Ok(ChunkOutcome {
                saved,
                success: result.success,
                exit_code: result.exit_code,
                stderr: result.stderr,
                timed_out: false,
                notes,
            });
        }

        // Failed and nothing saved.
        error!(
            "yt-dlp failed (exit code {}), nothing saved. stderr tail:\n{}",
            result.exit_code,
            ytdlp::tail(&result.stderr, 10)
        );

        if !tried_update && ytdlp::looks_broken(&result.stderr) {
            tried_update = true;
            match ytdlp::update_ytdlp(tx).await? {
                UpdateOutcome::Updated => {
                    info!("yt-dlp updated, repeating the command");
                    add_note(
                        &mut notes,
                        "\n\nyt-dlp was updated automatically after a failed attempt and the download was retried.".to_string(),
                    );
                    continue;
                }
                UpdateOutcome::AlreadyLatest => add_note(
                    &mut notes,
                    "\n\nyt-dlp is already up to date, so the failure is likely caused by the site itself or by access restrictions.".to_string(),
                ),
                UpdateOutcome::Skipped => add_note(
                    &mut notes,
                    "\n\nyt-dlp was already updated recently, not updating again.".to_string(),
                ),
                UpdateOutcome::Failed(reason) => add_note(
                    &mut notes,
                    format!("\n\nAutomatic yt-dlp update failed: {reason}"),
                ),
            }
        }

        // Permanent problems (private/removed video, unsupported link) are not retried.
        if !ytdlp::looks_transient(&result.stderr) || attempt >= ytdlp::MAX_ATTEMPTS {
            return Ok(ChunkOutcome {
                saved,
                success: false,
                exit_code: result.exit_code,
                stderr: result.stderr,
                timed_out: false,
                notes,
            });
        }

        warn!("Temporary failure, retrying after a pause");
        backoff(attempt).await;
    }
}

fn add_note(notes: &mut Vec<String>, note: String) {
    if !notes.contains(&note) {
        notes.push(note);
    }
}

async fn backoff(attempt: u32) {
    tokio::time::sleep(Duration::from_secs(5 * attempt as u64)).await;
}
