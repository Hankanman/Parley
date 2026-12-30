//! Tauri-free core of the speaker diarization layer: model download,
//! diarizer construction/lifecycle, and post-recording refinement. See
//! `commands.rs` for the thin `#[tauri::command]` wrappers around these.

use crate::database::models::VoiceProfile;
use crate::database::repositories::transcript::TranscriptsRepository;
use crate::database::repositories::voice_profile::{bytes_to_floats, VoiceProfilesRepository};
use crate::events::{EventSinkExt, SharedEventSink};
use crate::speaker_diarization::embedding_math::{average_and_normalize, merge_centroids};
use crate::speaker_diarization::model::{
    pyannote_segmentation_download_url, pyannote_segmentation_path,
};
use crate::speaker_diarization::{
    current_diarizer, default_model_path, model::model_is_ready, model_download_url,
    diarizer_for_meeting, set_current_diarizer, Diarizer, SpeakerEmbedder, SpeakerProfileMatcher,
    DEFAULT_CLUSTER_THRESHOLD, PROFILE_MATCH_THRESHOLD,
};
use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use sqlx::SqlitePool;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

/// Tauri-free core of the `speaker_model_download` command.
pub async fn download_speaker_model(sink: SharedEventSink) -> Result<(), String> {
    let path = default_model_path()
        .ok_or_else(|| "Speaker models directory not initialized".to_string())?;

    if model_is_ready(&path) {
        let _ = sink.emit_event(
            "speaker-model-download-complete",
            &serde_json::json!({ "alreadyPresent": true }),
        );
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Err(format!("Failed to create speaker models dir: {}", e));
        }
    }

    let url = model_download_url();
    log::info!(
        "Downloading speaker model from {} -> {}",
        url,
        path.display()
    );

    if let Err(e) = stream_download(&sink, &url, &path).await {
        let _ = std::fs::remove_file(&path); // partial-file cleanup
        let msg = e.to_string();
        let _ = sink.emit_event(
            "speaker-model-download-error",
            &serde_json::json!({ "error": &msg }),
        );
        return Err(msg);
    }

    let _ = sink.emit_event(
        "speaker-model-download-complete",
        &serde_json::json!({ "alreadyPresent": false }),
    );
    Ok(())
}

/// Tauri-free core of the `ensure_pyannote_segmentation_model` command.
pub async fn ensure_pyannote_segmentation_model() -> Result<String, String> {
    let path = pyannote_segmentation_path()
        .ok_or_else(|| "Speaker models directory not initialized".to_string())?;

    if model_is_ready(&path) {
        return Ok(path.to_string_lossy().into_owned());
    }

    let url = pyannote_segmentation_download_url();
    log::info!(
        "Pyannote segmentation model missing — fetching {} -> {}",
        url,
        path.display()
    );
    crate::utils::download_file_to(url, &path)
        .await
        .map_err(|e| e.to_string())?;

    Ok(path.to_string_lossy().into_owned())
}

/// Build a [`Diarizer`] from the on-disk model + stored voice profiles.
/// Returns `None` if the speaker model isn't downloaded — callers should
/// degrade gracefully (no `speaker` label rather than failing).
///
/// Used by both the live recording path (via [`try_init_for_recording`])
/// and batch jobs (import / retranscription) that want their own
/// short-lived diarizer instance with fresh cluster IDs.
pub async fn build_diarizer(pool: Option<&SqlitePool>) -> Result<Option<Arc<Diarizer>>> {
    let Some(path) = default_model_path() else {
        log::warn!("Speaker models dir not configured; skipping diarizer build");
        return Ok(None);
    };
    if !model_is_ready(&path) {
        log::info!(
            "Speaker model not present at {}; speaker labels will be empty",
            path.display()
        );
        return Ok(None);
    }

    let embedder = SpeakerEmbedder::from_path(&path, 1)?;
    let dim = embedder.dim();

    // Load all stored voice profiles whose embedding dim matches the model.
    // A mismatched-dim profile (e.g., from an older model) is skipped by the
    // matcher rather than failing the build.
    let matcher = match build_profile_matcher(pool, dim).await {
        Ok(m) => m,
        Err(e) => {
            log::warn!("Failed to load voice profiles: {} (continuing without)", e);
            None
        }
    };

    let diarizer = Diarizer::new(Arc::new(embedder), DEFAULT_CLUSTER_THRESHOLD, matcher);
    Ok(Some(Arc::new(diarizer)))
}

/// Build a diarizer and install it into the process-wide slot for the live
/// recording path. Silent no-op (returns `Ok(false)`) if the model isn't on
/// disk — recording proceeds with the "Speaker" placeholder.
pub async fn try_init_for_recording(pool: Option<&SqlitePool>) -> Result<bool> {
    match build_diarizer(pool).await? {
        Some(diarizer) => {
            set_current_diarizer(Some(diarizer));
            log::info!("Speaker diarizer initialized for recording session");
            Ok(true)
        }
        None => {
            set_current_diarizer(None);
            Ok(false)
        }
    }
}

/// At recording stop we *don't* clear the diarizer — its embedding history
/// is still needed for `promote_speaker_to_profile` and 2-pass refinement.
/// The next `try_init_for_recording` call replaces it with a fresh instance.
pub fn shutdown_for_recording() {
    log::info!("Speaker diarizer retained post-stop for promote / refine actions");
}

async fn build_profile_matcher(
    pool: Option<&SqlitePool>,
    dim: usize,
) -> Result<Option<Arc<SpeakerProfileMatcher>>> {
    let pool = pool.ok_or_else(|| anyhow!("DB pool unavailable; cannot load voice profiles"))?;

    let profiles = VoiceProfilesRepository::list_all(pool)
        .await
        .map_err(|e| anyhow!("DB error listing voice profiles: {}", e))?;

    if profiles.is_empty() {
        return Ok(None);
    }

    let self_profile_id = profiles.iter().find(|p| p.is_self).map(|p| p.id.clone());
    let entries = profiles
        .into_iter()
        .filter_map(|p| bytes_to_floats(&p.embedding).map(|emb| (p.id, p.name, emb)));

    let matcher = SpeakerProfileMatcher::new(dim, entries, PROFILE_MATCH_THRESHOLD)?
        .with_self_profile(self_profile_id);
    if matcher.num_profiles() == 0 {
        Ok(None)
    } else {
        Ok(Some(Arc::new(matcher)))
    }
}

async fn stream_download(sink: &SharedEventSink, url: &str, dest: &std::path::Path) -> Result<()> {
    let response = reqwest::get(url)
        .await
        .map_err(|e| anyhow!("HTTP error: {}", e))?;
    if !response.status().is_success() {
        return Err(anyhow!("HTTP {} fetching {}", response.status(), url));
    }

    let total = response.content_length().unwrap_or(0);
    let mut downloaded: u64 = 0;
    let mut last_pct: u8 = 0;

    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| anyhow!("Cannot create {}: {}", dest.display(), e))?;

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow!("Download stream error: {}", e))?;
        file.write_all(&chunk)
            .await
            .map_err(|e| anyhow!("Write error: {}", e))?;
        downloaded += chunk.len() as u64;

        if total > 0 {
            let pct = ((downloaded as u128 * 100) / total as u128) as u8;
            // Emit only on 1% steps to avoid event flood for a 28MB download.
            if pct != last_pct {
                last_pct = pct;
                let _ = sink.emit_event(
                    "speaker-model-download-progress",
                    &serde_json::json!({ "progress": pct }),
                );
            }
        }
    }

    file.flush()
        .await
        .map_err(|e| anyhow!("Flush error: {}", e))?;
    Ok(())
}

/// How many people the meeting's linked calendar event says were invited —
/// organizer plus attendees, de-duplicated, minus anyone who declined — for
/// use as a soft cap on speaker refinement. `None` when there's no linked
/// event or it lists fewer than two people (a one-person event is just a
/// calendar block, not a head count).
pub async fn expected_speaker_count(pool: &SqlitePool, meeting_id: &str) -> Option<usize> {
    match crate::calendar::repository::CalendarRepository::get_event_for_meeting(pool, meeting_id)
        .await
    {
        Ok(Some(event)) => head_count(&event),
        Ok(None) => None,
        Err(e) => {
            log::warn!(
                "Failed to load calendar event for meeting {}: {}",
                meeting_id,
                e
            );
            None
        }
    }
}

/// The voice profiles a meeting's linked calendar event invited, matched
/// by email, else by name (trimmed, case-insensitive), minus anyone who
/// declined. `None` when there's no usable event — no linked event, or one
/// that isn't a real head count ([`head_count`]) — so matching stays
/// unrestricted. Uninvited profiles then need a stronger voice match (see
/// [`crate::speaker_diarization::SpeakerProfileMatcher::set_expected_profiles`]).
pub async fn expected_profile_ids(
    pool: &SqlitePool,
    meeting_id: &str,
) -> Option<std::collections::HashSet<String>> {
    let event =
        crate::calendar::repository::CalendarRepository::get_event_for_meeting(pool, meeting_id)
            .await
            .ok()
            .flatten()?;
    head_count(&event)?;
    let profiles = VoiceProfilesRepository::list_all(pool).await.ok()?;
    Some(invited_profile_ids(&event, &profiles))
}

fn invited_profile_ids(
    event: &crate::calendar::models::CalendarEvent,
    profiles: &[VoiceProfile],
) -> std::collections::HashSet<String> {
    let norm = |s: Option<&str>| s.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());
    let mut people: Vec<(Option<String>, Option<String>)> = vec![(
        norm(event.organizer_email.as_deref()),
        norm(event.organizer_name.as_deref()),
    )];
    for a in &event.attendees {
        let declined = a
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("DECLINED"));
        if !declined {
            people.push((norm(a.email.as_deref()), norm(a.name.as_deref())));
        }
    }
    profiles
        .iter()
        .filter(|p| {
            let email = norm(p.email.as_deref());
            let name = norm(Some(&p.name));
            people
                .iter()
                .any(|(e, n)| (email.is_some() && *e == email) || (name.is_some() && *n == name))
        })
        .map(|p| p.id.clone())
        .collect()
}

/// Tell `diarizer` who `meeting_id`'s calendar event invited.
pub async fn apply_meeting_attendees(pool: &SqlitePool, diarizer: &Diarizer, meeting_id: &str) {
    let expected = expected_profile_ids(pool, meeting_id).await;
    log::info!(
        "Speaker matching for meeting {}: {}",
        meeting_id,
        match &expected {
            Some(ids) => format!("{} invited voice profile(s) preferred", ids.len()),
            None => "no linked event, all voice profiles equal".to_string(),
        }
    );
    diarizer.set_expected_profiles(expected);
}

/// A meeting was linked to (or unlinked from) a calendar event. When it is
/// the one being recorded, update the live diarizer so voices from here on
/// favour the invitees.
pub async fn on_meeting_linked(pool: &SqlitePool, meeting_id: &str) {
    if crate::audio::recording_service::current_meeting_id().as_deref() != Some(meeting_id) {
        return;
    }
    if let Some(diarizer) = current_diarizer() {
        apply_meeting_attendees(pool, &diarizer, meeting_id).await;
    }
}

fn head_count(event: &crate::calendar::models::CalendarEvent) -> Option<usize> {
    let key = |name: Option<&str>, email: Option<&str>| {
        email
            .or(name)
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
    };
    let mut people: Vec<String> = Vec::new();
    let mut add = |k: Option<String>| {
        if let Some(k) = k {
            if !people.contains(&k) {
                people.push(k);
            }
        }
    };
    // Shared calendars publish events with the calendar itself as organizer
    // (`…@group.calendar.google.com`); that's not a person in the room.
    let organizer = key(
        event.organizer_name.as_deref(),
        event.organizer_email.as_deref(),
    )
    .filter(|k| !k.ends_with("calendar.google.com"));
    add(organizer);
    for a in &event.attendees {
        let declined = a
            .status
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("DECLINED"));
        if !declined {
            add(key(a.name.as_deref(), a.email.as_deref()));
        }
    }
    (people.len() >= 2).then_some(people.len())
}

/// Re-cluster the just-finished recording offline and write the improved
/// speaker labels into `meeting_id`'s saved transcripts.
///
/// Called right after the meeting is saved (see
/// `audio::recording_commands::trigger_post_meeting_refine`). Emits
/// `speakers-refined` (`{ meeting_id, changed_count }`) on success so the
/// meeting-details view can reload the transcript.
///
/// Every skip path is a no-op rather than an error to the user: this runs
/// unattended and the live labels are already saved and usable, so the worst
/// realistic outcome is "labels stay as they were".
///
/// ## Diarizer lifetime
///
/// This depends on [`current_diarizer`] still holding the diarizer that
/// produced the meeting. That holds at the call site:
/// `stop_recording` deliberately does *not* clear the slot (see
/// [`shutdown_for_recording`]) precisely so promote/refine can still reach
/// the history, and only the next `try_init_for_recording` replaces it. If
/// the slot is empty anyway (speaker model never downloaded, so no diarizer
/// was ever built) we log and skip.
pub async fn refine_and_persist(
    sink: &SharedEventSink,
    pool: &SqlitePool,
    meeting_id: &str,
) -> Result<usize> {
    let Some(diarizer) = diarizer_for_meeting(meeting_id) else {
        log::info!(
            "No diarizer available for meeting {} — skipping speaker refinement",
            meeting_id
        );
        return Ok(0);
    };

    // Clustering is pure CPU work over the whole session's embeddings; keep
    // it off the async runtime so it can't stall other tasks (same reasoning
    // as whisper/embedding inference elsewhere).
    apply_meeting_attendees(pool, &diarizer, meeting_id).await;
    let options = crate::speaker_diarization::RefineOptions::default()
        .with_max_speakers(expected_speaker_count(pool, meeting_id).await);
    let refined = {
        let diarizer = diarizer.clone();
        tokio::task::spawn_blocking(move || diarizer.refine_with(&options))
            .await
            .map_err(|e| anyhow!("Speaker refinement task panicked: {}", e))?
    };
    if refined.is_empty() {
        log::info!(
            "Diarizer history empty for meeting {} — nothing to refine",
            meeting_id
        );
        return Ok(0);
    }

    let updates: Vec<crate::database::repositories::transcript::RefinementUpdate> = refined
        .iter()
        .filter(|r| r.changed)
        .map(|r| {
            (
                r.sequence_id,
                r.previous_speaker.clone(),
                r.previous_voice_profile_id.clone(),
                r.speaker.clone(),
                r.voice_profile_id.clone(),
            )
        })
        .collect();

    if updates.is_empty() {
        log::info!(
            "Speaker refinement for meeting {}: {} segments, live labels already optimal",
            meeting_id,
            refined.len()
        );
        return Ok(0);
    }

    let changed_count =
        TranscriptsRepository::update_speakers_by_sequence(pool, meeting_id, &updates)
            .await
            .map_err(|e| anyhow!("DB error applying speaker refinement: {}", e))?;

    // Keep the in-memory history's labels in sync with what the DB (and so
    // the UI) now shows, so a later promote/merge — which looks embeddings up
    // *by label* — resolves the refined labels the user actually sees.
    diarizer.apply_refinement(&refined);

    log::info!(
        "Speaker refinement for meeting {}: {} segments re-clustered, {} rows relabeled",
        meeting_id,
        refined.len(),
        changed_count
    );

    let _ = sink.emit_event(
        "speakers-refined",
        &serde_json::json!({
            "meeting_id": meeting_id,
            "changed_count": changed_count,
        }),
    );

    Ok(changed_count as usize)
}

/// Assign a single segment to someone, without touching the rest of its
/// cluster — the fix when the diarizer folded two voices into one
/// "Speaker N". `profile_id` picks an existing voice profile; otherwise
/// `name` is used, linked to the profile already called that (if any) so
/// the segment counts as that person everywhere. No embedding is enrolled:
/// one short segment would only blur the profile's voice. Returns the label
/// written.
pub async fn assign_segment_speaker_core(
    pool: &SqlitePool,
    meeting_id: &str,
    segment_id: &str,
    name: &str,
    profile_id: Option<&str>,
) -> Result<String, String> {
    let profile = match profile_id {
        Some(id) => Some(
            VoiceProfilesRepository::get_by_id(pool, id)
                .await
                .map_err(|e| format!("Failed to look up voice profile: {}", e))?
                .ok_or_else(|| "That voice profile no longer exists.".to_string())?,
        ),
        None => VoiceProfilesRepository::find_by_name(pool, name, None)
            .await
            .map_err(|e| format!("Failed to look up voice profiles: {}", e))?,
    };
    let label = match &profile {
        Some(p) => p.name.clone(),
        None => name.trim().to_string(),
    };
    if label.is_empty() {
        return Err("Enter a name for this segment.".to_string());
    }
    let updated = TranscriptsRepository::set_segment_speaker(
        pool,
        meeting_id,
        segment_id,
        &label,
        profile.as_ref().map(|p| p.id.as_str()),
    )
    .await
    .map_err(|e| format!("Failed to update segment: {}", e))?;
    if updated == 0 {
        return Err("That segment no longer exists.".to_string());
    }
    Ok(label)
}

/// Undo a wrong attribution: give `label`'s lines in `meeting_id` (or
/// only `segment_id`, when given) a fresh "Speaker N" no line in the
/// meeting uses yet, unlinked from any voice profile, so they can be
/// named again. Returns the new label and the voice profile the lines were
/// linked to, if any — its voice may hold theirs, so the caller relearns it
/// ([`relearn_profile_voice_core`]).
pub async fn unassign_speaker_core(
    pool: &SqlitePool,
    meeting_id: &str,
    label: &str,
    segment_id: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let profile_id: Option<String> = match segment_id {
        Some(id) => {
            sqlx::query_scalar(
                "SELECT voice_profile_id FROM transcripts WHERE meeting_id = ? AND id = ?",
            )
            .bind(meeting_id)
            .bind(id)
            .fetch_optional(pool)
            .await
        }
        None => {
            sqlx::query_scalar(
                "SELECT voice_profile_id FROM transcripts
             WHERE meeting_id = ? AND speaker = ? AND voice_profile_id IS NOT NULL LIMIT 1",
            )
            .bind(meeting_id)
            .bind(label)
            .fetch_optional(pool)
            .await
        }
    }
    .map_err(|e| format!("Failed to read this meeting's speakers: {}", e))?
    .flatten();
    let labels: Vec<Option<String>> =
        sqlx::query_scalar("SELECT DISTINCT speaker FROM transcripts WHERE meeting_id = ?")
            .bind(meeting_id)
            .fetch_all(pool)
            .await
            .map_err(|e| format!("Failed to read this meeting's speakers: {}", e))?;
    let next = labels
        .iter()
        .flatten()
        .filter_map(|l| {
            l.trim()
                .strip_prefix("Speaker ")?
                .trim()
                .parse::<u32>()
                .ok()
        })
        .max()
        .unwrap_or(0)
        + 1;
    let fresh = format!("Speaker {}", next);

    let updated = match segment_id {
        Some(id) => {
            TranscriptsRepository::set_segment_speaker(pool, meeting_id, id, &fresh, None).await
        }
        None => {
            TranscriptsRepository::rename_speaker_in_meeting(pool, meeting_id, label, &fresh, None)
                .await
        }
    }
    .map_err(|e| format!("Failed to unassign speaker: {}", e))?;
    if updated == 0 {
        return Err("Those lines no longer exist.".to_string());
    }
    log::info!(
        "Unassigned {} line(s) of '{}' in meeting {} -> {}",
        updated,
        label,
        meeting_id,
        fresh
    );
    Ok((fresh, profile_id))
}

/// Lines shorter than this give an unreliable voice embedding.
const RELEARN_MIN_LINE_SECS: f64 = 1.5;
/// The longest lines are plenty to pin a voice down; more only costs time.
const RELEARN_MAX_LINES: i64 = 40;
/// Fewer usable lines than this and the old voice is kept.
const RELEARN_MIN_SAMPLES: usize = 3;

/// What [`relearn_profile_voice_core`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct RelearnOutcome {
    pub name: String,
    /// Lines whose audio went into the new voice.
    pub samples: usize,
}

/// Rebuild a voice profile's saved voice from the recorded audio of the
/// lines currently attributed to it, across all meetings. Naming a cluster
/// folds its voice into the profile and averaging can't take it back out,
/// so after a wrong attribution is undone this is how the profile stops
/// matching the wrong person. Uses the longest lines; keeps the old voice
/// (and errors) when too few have audio. The self profile is skipped: it
/// is a deliberate enrolment.
pub async fn relearn_profile_voice_core(
    pool: &SqlitePool,
    profile_id: &str,
) -> Result<RelearnOutcome, String> {
    let (profile, lines) = relearn_lines(pool, profile_id).await?;
    let model = default_model_path()
        .filter(|p| model_is_ready(p))
        .ok_or_else(|| "The speaker model isn't downloaded.".to_string())?;
    let embedder = SpeakerEmbedder::from_path(&model, 1)
        .map_err(|e| format!("Failed to load the speaker model: {}", e))?;
    let mut embeddings = Vec::new();
    for line in &lines {
        let Ok(wav) = crate::audio::clip::extract_clip_wav(
            pool,
            &line.meeting_id,
            line.start,
            line.end,
            line.source.as_deref(),
        )
        .await
        else {
            continue;
        };
        let Ok((pcm, 16_000, 1)) = crate::audio::clip::parse_wav_pcm16(&wav) else {
            continue;
        };
        let samples: Vec<f32> = pcm.iter().map(|&s| s as f32 / 32_768.0).collect();
        if let Ok(e) = embedder.embed(&samples) {
            embeddings.push(e);
        }
    }
    save_relearned_voice(pool, &profile, embeddings).await
}

/// One attributed line [`relearn_profile_voice_core`] takes audio from.
#[derive(Debug, Clone, PartialEq)]
struct RelearnLine {
    meeting_id: String,
    start: f64,
    end: f64,
    source: Option<String>,
}

/// The profile and its longest attributed lines with audio timing.
async fn relearn_lines(
    pool: &SqlitePool,
    profile_id: &str,
) -> Result<(VoiceProfile, Vec<RelearnLine>), String> {
    let profile = VoiceProfilesRepository::get_by_id(pool, profile_id)
        .await
        .map_err(|e| format!("Failed to load voice profile: {}", e))?
        .ok_or_else(|| "That voice profile no longer exists.".to_string())?;
    if profile.is_self {
        return Err("Your own voice is re-recorded in Speakers, not relearned.".to_string());
    }
    let rows: Vec<(String, f64, f64, Option<String>)> = sqlx::query_as(
        "SELECT meeting_id, audio_start_time, audio_end_time, source FROM transcripts
         WHERE voice_profile_id = ?
           AND audio_start_time IS NOT NULL AND audio_end_time IS NOT NULL
           AND audio_end_time - audio_start_time >= ?
         ORDER BY audio_end_time - audio_start_time DESC
         LIMIT ?",
    )
    .bind(profile_id)
    .bind(RELEARN_MIN_LINE_SECS)
    .bind(RELEARN_MAX_LINES)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to read {}'s lines: {}", profile.name, e))?;
    let lines = rows
        .into_iter()
        .map(|(meeting_id, start, end, source)| RelearnLine {
            meeting_id,
            start,
            end,
            source,
        })
        .collect();
    Ok((profile, lines))
}

/// Replace `profile`'s voice with the mean of `embeddings`, unless there
/// are too few to trust.
async fn save_relearned_voice(
    pool: &SqlitePool,
    profile: &VoiceProfile,
    mut embeddings: Vec<Vec<f32>>,
) -> Result<RelearnOutcome, String> {
    let dim = embeddings.first().map(Vec::len);
    embeddings.retain(|e| Some(e.len()) == dim);
    if embeddings.len() < RELEARN_MIN_SAMPLES {
        return Err(format!(
            "Only {} of {}'s lines have usable audio, so their voice was left as it was.",
            embeddings.len(),
            profile.name
        ));
    }
    let centroid = average_and_normalize(&embeddings);
    VoiceProfilesRepository::update_centroid(pool, &profile.id, &centroid, embeddings.len() as i64)
        .await
        .map_err(|e| format!("Failed to save {}'s voice: {}", profile.name, e))?;
    log::info!(
        "Relearned voice profile '{}' ({}) from {} line(s)",
        profile.name,
        profile.id,
        embeddings.len()
    );
    Ok(RelearnOutcome {
        name: profile.name.clone(),
        samples: embeddings.len(),
    })
}

/// Shared core of the `promote_speaker_to_profile` command: pull the
/// diarizer's embeddings for `old_label`, average+save as a voice profile,
/// and rewrite the label across `meeting_id`'s transcripts. Returns
/// `(profile_id, renamed_count)`.
pub async fn promote_speaker_to_profile_core(
    pool: &SqlitePool,
    old_label: &str,
    trimmed_name: &str,
    normalised_email: Option<&str>,
    meeting_id: &str,
) -> Result<(Option<String>, u64), String> {
    // Naming a chip after someone who already has a profile must not mint a
    // second profile with the same name (that's how the user ended up with
    // two "Seb Burrell"s, #102): fold the cluster into the existing one.
    if let Some(existing) = VoiceProfilesRepository::find_by_name(pool, trimmed_name, None)
        .await
        .map_err(|e| format!("Failed to look up voice profiles: {}", e))?
    {
        log::info!(
            "'{}' already has a voice profile ({}) — merging {} into it instead of creating another",
            trimmed_name,
            existing.id,
            old_label,
        );
        if existing.email.is_none() && normalised_email.is_some() {
            VoiceProfilesRepository::update_profile(
                pool,
                &existing.id,
                &existing.name,
                normalised_email,
            )
            .await
            .map_err(|e| format!("Failed to update voice profile: {}", e))?;
        }
        let (renamed, _) =
            merge_cluster_into_profile_core(pool, meeting_id, old_label, &existing.id).await?;
        return Ok((Some(existing.id), renamed));
    }

    // The embeddings are reachable only while the diarizer in memory is the
    // one that produced this meeting. Any other meeting degrades to
    // rename-only: its "Speaker 1" is somebody else.
    let embeddings = diarizer_for_meeting(meeting_id)
        .map(|d| d.embeddings_for_label(old_label))
        .unwrap_or_default();

    let profile_id = if embeddings.is_empty() {
        log::warn!(
            "No embeddings reachable for {} in meeting {} — renaming transcripts but skipping voice-profile creation",
            old_label,
            meeting_id,
        );
        None
    } else {
        let centroid = average_and_normalize(&embeddings);
        let id = VoiceProfilesRepository::create(
            pool,
            trimmed_name,
            normalised_email,
            &centroid,
            embeddings.len() as i64,
        )
        .await
        .map_err(|e| format!("Failed to create voice profile: {}", e))?;
        log::info!(
            "Promoted {} to profile '{}' (email={:?}, id={}, samples={})",
            old_label,
            trimmed_name,
            normalised_email,
            id,
            embeddings.len()
        );
        Some(id)
    };

    // Rewrite the displayed speaker label in this meeting's transcripts so
    // every row that previously showed "Speaker N" now shows the new name.
    // This runs in both the success and the rename-only fallback case.
    let renamed_count = TranscriptsRepository::rename_speaker_in_meeting(
        pool,
        meeting_id,
        old_label,
        trimmed_name,
        profile_id.as_deref(),
    )
    .await
    .map_err(|e| format!("Failed to rename transcripts: {}", e))?;

    log::info!(
        "Renamed {} -> '{}' across {} transcript rows in meeting {}",
        old_label,
        trimmed_name,
        renamed_count,
        meeting_id,
    );

    Ok((profile_id, renamed_count))
}

/// Shared core of the `merge_voice_profiles` command: fold `loser_id` into
/// `winner_id` — sample-count-weighted centroid, transcripts relinked,
/// `is_self` kept — and delete the loser, atomically (see
/// [`VoiceProfilesRepository::merge_into`]). Returns
/// `(relinked_count, centroid_updated)`.
pub async fn merge_voice_profiles_core(
    pool: &SqlitePool,
    winner_id: &str,
    loser_id: &str,
) -> Result<(u64, bool), String> {
    let outcome = VoiceProfilesRepository::merge_into(pool, winner_id, loser_id)
        .await
        .map_err(|e| format!("Failed to merge voice profiles: {}", e))?;
    if !outcome.centroid_updated {
        log::warn!(
            "Embedding-dim mismatch merging {} into {} — relinked transcripts only",
            loser_id,
            winner_id,
        );
    }
    log::info!(
        "Merged profile {} into {}: {} transcripts relinked, centroid_updated={}, samples={}, is_self={}",
        loser_id,
        winner_id,
        outcome.relinked_transcripts,
        outcome.centroid_updated,
        outcome.sample_count,
        outcome.is_self,
    );
    Ok((outcome.relinked_transcripts, outcome.centroid_updated))
}

/// Shared core of the `merge_cluster_into_profile` command: fold the
/// diarizer's embeddings for `old_label` (if reachable) into `profile_id`'s
/// centroid, then rewrite the label across `meeting_id`'s transcripts.
/// Returns `(renamed_count, centroid_updated)`.
pub async fn merge_cluster_into_profile_core(
    pool: &SqlitePool,
    meeting_id: &str,
    old_label: &str,
    profile_id: &str,
) -> Result<(u64, bool), String> {
    let profile = VoiceProfilesRepository::get_by_id(pool, profile_id)
        .await
        .map_err(|e| format!("Failed to load profile: {}", e))?
        .ok_or_else(|| format!("Profile not found: {}", profile_id))?;

    // Pull this label's embeddings if the diarizer is still reachable.
    let cluster_embeddings = diarizer_for_meeting(meeting_id)
        .map(|d| d.embeddings_for_label(old_label))
        .unwrap_or_default();

    let centroid_updated = if !cluster_embeddings.is_empty()
        && cluster_embeddings[0].len() as i64 == profile.embedding_dim
    {
        let cluster_centroid = average_and_normalize(&cluster_embeddings);
        let profile_centroid = bytes_to_floats(&profile.embedding)
            .ok_or_else(|| "Profile has corrupt embedding".to_string())?;
        let merged = merge_centroids(
            &profile_centroid,
            profile.sample_count.max(0) as usize,
            &cluster_centroid,
            cluster_embeddings.len(),
        );
        let new_count = profile.sample_count + cluster_embeddings.len() as i64;
        VoiceProfilesRepository::update_centroid(pool, &profile.id, &merged, new_count)
            .await
            .map_err(|e| format!("Failed to update profile centroid: {}", e))?;
        true
    } else {
        if !cluster_embeddings.is_empty() {
            log::warn!(
                "Embedding-dim mismatch for {} ({} vs profile {}) — skipping centroid update",
                old_label,
                cluster_embeddings[0].len(),
                profile.embedding_dim,
            );
        } else {
            log::info!(
                "No embeddings reachable for {} in meeting {} — relabel only",
                old_label,
                meeting_id,
            );
        }
        false
    };

    let renamed_count = TranscriptsRepository::rename_speaker_in_meeting(
        pool,
        meeting_id,
        old_label,
        &profile.name,
        Some(&profile.id),
    )
    .await
    .map_err(|e| format!("Failed to rename transcripts: {}", e))?;

    log::info!(
        "Merged {} (meeting {}) into profile '{}' ({}): {} transcripts relabeled, centroid_updated={}",
        old_label,
        meeting_id,
        profile.name,
        profile.id,
        renamed_count,
        centroid_updated
    );

    Ok((renamed_count, centroid_updated))
}

#[cfg(test)]
mod head_count_tests {
    use super::head_count;
    use crate::calendar::models::{Attendee, CalendarEvent};

    fn event(organizer: Option<&str>, attendees: &[(&str, Option<&str>)]) -> CalendarEvent {
        CalendarEvent {
            id: "e".into(),
            source_id: "s".into(),
            ics_uid: "u".into(),
            recurrence_id: None,
            summary: None,
            description: None,
            location: None,
            organizer_name: None,
            organizer_email: organizer.map(str::to_string),
            start_at: chrono::Utc::now(),
            end_at: chrono::Utc::now(),
            is_all_day: false,
            attendees: attendees
                .iter()
                .map(|(email, status)| Attendee {
                    email: Some(email.to_string()),
                    status: status.map(str::to_string),
                    ..Default::default()
                })
                .collect(),
        }
    }

    fn profile(id: &str, name: &str, email: Option<&str>) -> crate::database::models::VoiceProfile {
        crate::database::models::VoiceProfile {
            id: id.into(),
            name: name.into(),
            email: email.map(str::to_string),
            embedding: Vec::new(),
            embedding_dim: 0,
            sample_count: 1,
            is_self: false,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn invitees_are_matched_to_profiles_by_email_or_name() {
        let mut e = event(
            Some("Garry@IBM.com"),
            &[("zoe@x.com", Some("DECLINED")), ("cat@x.com", None)],
        );
        e.attendees.push(Attendee {
            name: Some(" Matthew Ball ".into()),
            ..Default::default()
        });
        let profiles = [
            profile("p-garry", "Garry Biddle", Some("garry@ibm.com")),
            profile("p-zoe", "Zoe Carberry", Some("zoe@x.com")),
            profile("p-matt", "matthew ball", None),
            profile("p-other", "Someone Else", Some("else@x.com")),
        ];
        let ids = super::invited_profile_ids(&e, &profiles);
        let mut ids: Vec<_> = ids.into_iter().collect();
        ids.sort();
        assert_eq!(ids, vec!["p-garry".to_string(), "p-matt".to_string()]);
    }

    #[test]
    fn counts_organizer_and_attendees_once_each() {
        let e = event(
            Some("Ann@x.com"),
            &[
                ("ann@x.com", None),
                ("bob@x.com", None),
                ("cat@x.com", None),
            ],
        );
        assert_eq!(head_count(&e), Some(3));
    }

    #[test]
    fn skips_declines_and_calendar_organizers() {
        let e = event(
            Some("team@group.calendar.google.com"),
            &[
                ("ann@x.com", None),
                ("bob@x.com", Some("DECLINED")),
                ("cat@x.com", Some("ACCEPTED")),
            ],
        );
        assert_eq!(head_count(&e), Some(2));
    }

    #[test]
    fn a_one_person_event_is_no_head_count() {
        assert_eq!(head_count(&event(Some("ann@x.com"), &[])), None);
    }
}

#[cfg(test)]
mod duplicate_profile_tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;

    async fn pool_with_meeting() -> SqlitePool {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .unwrap()
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO meetings (id, title, created_at, updated_at)
             VALUES ('m1', 'Meeting', '2026-10-01T00:00:00Z', '2026-10-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        for (id, speaker) in [
            ("t1", "Speaker 3"),
            ("t2", "Speaker 3"),
            ("t3", "Speaker 4"),
        ] {
            sqlx::query(
                "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, speaker)
                 VALUES (?, 'm1', 'hi', '2026-10-01T00:00:00Z', ?)",
            )
            .bind(id)
            .bind(speaker)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool
    }

    /// Naming a chip after an existing profile folds it into that profile
    /// instead of minting a second one with the same name.
    #[tokio::test]
    async fn promoting_to_an_existing_name_reuses_that_profile() {
        let pool = pool_with_meeting().await;
        let me = VoiceProfilesRepository::upsert_self(&pool, "Seb Burrell", &[1.0, 0.0], 4)
            .await
            .unwrap();

        let (profile_id, renamed) = promote_speaker_to_profile_core(
            &pool,
            "Speaker 3",
            "seb burrell",
            Some("seb@example.com"),
            "m1",
        )
        .await
        .unwrap();
        assert_eq!(profile_id.as_deref(), Some(me.as_str()));
        assert_eq!(renamed, 2);

        let profiles = VoiceProfilesRepository::list_all(&pool).await.unwrap();
        assert_eq!(profiles.len(), 1, "no duplicate profile was created");
        assert!(profiles[0].is_self);
        assert_eq!(profiles[0].email.as_deref(), Some("seb@example.com"));

        let rows: Vec<(String, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT id, speaker, voice_profile_id FROM transcripts ORDER BY id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            rows[0],
            ("t1".into(), Some("Seb Burrell".into()), Some(me.clone()))
        );
        assert_eq!(
            rows[1],
            ("t2".into(), Some("Seb Burrell".into()), Some(me.clone()))
        );
        assert_eq!(rows[2], ("t3".into(), Some("Speaker 4".into()), None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn pool_with_two_speaker_3_segments() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite pool");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("run migrations");
        sqlx::query(
            "INSERT INTO meetings (id, title, created_at, updated_at)
             VALUES ('m1', 'Meeting', '2026-10-01T00:00:00Z', '2026-10-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO transcripts (id, meeting_id, transcript, timestamp, speaker)
             VALUES ('t1', 'm1', 'first voice', '00:01', 'Speaker 3'),
                    ('t2', 'm1', 'second voice', '00:02', 'Speaker 3')",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    async fn speaker_of(pool: &SqlitePool, id: &str) -> (Option<String>, Option<String>) {
        sqlx::query_as("SELECT speaker, voice_profile_id FROM transcripts WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn assigning_one_segment_leaves_the_rest_of_its_cluster() {
        let pool = pool_with_two_speaker_3_segments().await;

        let label = assign_segment_speaker_core(&pool, "m1", "t2", "  Tom Hennell ", None)
            .await
            .unwrap();

        assert_eq!(label, "Tom Hennell");
        assert_eq!(
            speaker_of(&pool, "t2").await,
            (Some("Tom Hennell".into()), None)
        );
        assert_eq!(
            speaker_of(&pool, "t1").await,
            (Some("Speaker 3".into()), None)
        );
    }

    #[tokio::test]
    async fn assigning_by_name_links_the_existing_profile() {
        let pool = pool_with_two_speaker_3_segments().await;
        let id = VoiceProfilesRepository::create(&pool, "Tom Hennell", None, &[1.0, 0.0], 5)
            .await
            .unwrap();

        let label = assign_segment_speaker_core(&pool, "m1", "t1", "tom hennell", None)
            .await
            .unwrap();
        assert_eq!(label, "Tom Hennell");
        assert_eq!(
            speaker_of(&pool, "t1").await,
            (Some("Tom Hennell".into()), Some(id.clone()))
        );

        // Picking the profile directly works the same way.
        assign_segment_speaker_core(&pool, "m1", "t2", "", Some(&id))
            .await
            .unwrap();
        assert_eq!(
            speaker_of(&pool, "t2").await,
            (Some("Tom Hennell".into()), Some(id))
        );
    }

    #[tokio::test]
    async fn assigning_rejects_blank_names_and_missing_segments() {
        let pool = pool_with_two_speaker_3_segments().await;
        assert!(assign_segment_speaker_core(&pool, "m1", "t1", "  ", None)
            .await
            .is_err());
        assert!(
            assign_segment_speaker_core(&pool, "m1", "nope", "Tom", None)
                .await
                .is_err()
        );
        assert_eq!(
            speaker_of(&pool, "t1").await,
            (Some("Speaker 3".into()), None)
        );
    }

    #[tokio::test]
    async fn unassigning_returns_lines_to_a_fresh_unlinked_speaker() {
        let pool = pool_with_two_speaker_3_segments().await;
        let id = VoiceProfilesRepository::create(&pool, "Garry", None, &[1.0, 0.0], 5)
            .await
            .unwrap();
        assign_segment_speaker_core(&pool, "m1", "t1", "", Some(&id))
            .await
            .unwrap();
        assign_segment_speaker_core(&pool, "m1", "t2", "", Some(&id))
            .await
            .unwrap();

        // One line: the other keeps its name.
        let one = unassign_speaker_core(&pool, "m1", "Garry", Some("t1"))
            .await
            .unwrap();
        assert_eq!(one, ("Speaker 1".to_string(), Some(id.clone())));
        assert_eq!(
            speaker_of(&pool, "t1").await,
            (Some("Speaker 1".into()), None)
        );
        assert_eq!(
            speaker_of(&pool, "t2").await,
            (Some("Garry".into()), Some(id.clone()))
        );

        // All lines: a label nothing else in the meeting uses.
        let all = unassign_speaker_core(&pool, "m1", "Garry", None)
            .await
            .unwrap();
        assert_eq!(all, ("Speaker 2".to_string(), Some(id.clone())));
        assert_eq!(
            speaker_of(&pool, "t2").await,
            (Some("Speaker 2".into()), None)
        );

        // The profile survives; nothing is left to unassign.
        assert!(VoiceProfilesRepository::get_by_id(&pool, &id)
            .await
            .unwrap()
            .is_some());
        assert!(unassign_speaker_core(&pool, "m1", "Garry", None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn relearning_rebuilds_the_voice_from_attributed_lines_only() {
        let pool = pool_with_two_speaker_3_segments().await;
        let id = VoiceProfilesRepository::create(&pool, "Garry", None, &[0.0, 1.0], 9)
            .await
            .unwrap();
        // Three of Garry's lines, one too short, and a stranger's line.
        sqlx::query(
            "INSERT INTO transcripts
               (id, meeting_id, transcript, timestamp, speaker, voice_profile_id,
                audio_start_time, audio_end_time)
             VALUES ('g1', 'm1', 'a', '00:10', 'Garry', ?1, 10.0, 14.0),
                    ('g2', 'm1', 'b', '00:20', 'Garry', ?1, 20.0, 23.0),
                    ('g3', 'm1', 'c', '00:30', 'Garry', ?1, 30.0, 32.0),
                    ('g4', 'm1', 'd', '00:40', 'Garry', ?1, 40.0, 40.5),
                    ('x1', 'm1', 'e', '00:50', 'Speaker 2', NULL, 50.0, 60.0)",
        )
        .bind(&id)
        .execute(&pool)
        .await
        .unwrap();

        let (profile, lines) = relearn_lines(&pool, &id).await.unwrap();
        let starts: Vec<f64> = lines.iter().map(|l| l.start).collect();
        assert_eq!(
            starts,
            vec![10.0, 20.0, 30.0],
            "longest first, short and foreign lines skipped"
        );

        let outcome = save_relearned_voice(&pool, &profile, vec![vec![1.0, 0.0]; 3])
            .await
            .unwrap();
        assert_eq!(outcome.samples, 3);
        let p = VoiceProfilesRepository::get_by_id(&pool, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes_to_floats(&p.embedding).unwrap(), vec![1.0, 0.0]);
        assert_eq!(p.sample_count, 3);
    }

    #[tokio::test]
    async fn relearning_keeps_the_old_voice_without_enough_audio() {
        let pool = pool_with_two_speaker_3_segments().await;
        let id = VoiceProfilesRepository::create(&pool, "Garry", None, &[0.0, 1.0], 9)
            .await
            .unwrap();
        let profile = VoiceProfilesRepository::get_by_id(&pool, &id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            save_relearned_voice(&pool, &profile, vec![vec![1.0, 0.0]; 2])
                .await
                .is_err()
        );
        let p = VoiceProfilesRepository::get_by_id(&pool, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes_to_floats(&p.embedding).unwrap(), vec![0.0, 1.0]);
        assert_eq!(p.sample_count, 9);
    }

    #[tokio::test]
    async fn refinement_rewrites_a_live_match_but_never_a_users_link() {
        let pool = pool_with_two_speaker_3_segments().await;
        sqlx::query(
            "INSERT INTO transcripts
               (id, meeting_id, transcript, timestamp, speaker, voice_profile_id, sequence_id)
             VALUES ('l1', 'm1', 'a', '00:10', 'Zoe', 'p-zoe', 1),
                    ('l2', 'm1', 'b', '00:20', 'Zoe', 'p-garry', 2)",
        )
        .execute(&pool)
        .await
        .unwrap();
        // Both were "Zoe"/p-zoe live; the user has since re-pointed l2.
        let updates = vec![
            (
                1,
                "Zoe".to_string(),
                Some("p-zoe".to_string()),
                "Speaker 4".to_string(),
                None,
            ),
            (
                2,
                "Zoe".to_string(),
                Some("p-zoe".to_string()),
                "Speaker 4".to_string(),
                None,
            ),
        ];
        let changed = TranscriptsRepository::update_speakers_by_sequence(&pool, "m1", &updates)
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(
            speaker_of(&pool, "l1").await,
            (Some("Speaker 4".into()), None)
        );
        assert_eq!(
            speaker_of(&pool, "l2").await,
            (Some("Zoe".into()), Some("p-garry".into()))
        );
    }
}
