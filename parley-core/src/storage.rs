//! Disk usage of Parley's recordings and models, and the jobs behind
//! Settings → Storage:
//!
//! - [`consolidate`]: move recordings kept elsewhere into the recordings
//!   folder.
//! - [`clean_raw_audio`]: drop raw 30-second pieces (`.checkpoints/`) left
//!   behind when a recording couldn't be encoded, encoding them first if
//!   that never happened.
//! - [`compress_lossless`]: replace imported WAV/FLAC copies with AAC.
//!
//! The rule throughout: nothing is removed until its replacement is on disk
//! and has been checked. Only finished meetings are touched. Raw pieces of an
//! interrupted meeting belong to the recovery dialog, and folders that no
//! meeting refers to are measured but never changed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::audio::common::{write_metadata, MeetingMetadata};
use crate::audio::encode::{encode_file_to_aac, encode_pcm_files_to_aac};
use crate::audio::import::validate_audio_file;
use crate::audio::incremental_saver::RawAudio;
use crate::audio::recording_preferences::recordings_folder;
use crate::audio::retranscription::find_audio_file;
use crate::events::{EventSinkExt, SharedEventSink};

/// Progress of a running job, as [`StorageProgress`].
pub const PROGRESS_EVENT: &str = "storage-progress";

/// How far a compressed file's length may be from its source's.
const DURATION_TOLERANCE_SECS: f64 = 1.0;

/// Not an audio extension, so a leftover from a crash is never mistaken for
/// the recording.
const PARTIAL_AUDIO: &str = "audio.mp4.part";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageProgress {
    pub done: usize,
    pub total: usize,
}

/// A number of recordings and their size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub count: usize,
    pub bytes: u64,
}

impl Usage {
    fn add(&mut self, bytes: u64) {
        self.count += 1;
        self.bytes += bytes;
    }
}

#[derive(Debug, Clone, Default)]
pub struct StorageReport {
    pub folder: PathBuf,
    /// Every meeting's folder, wherever it is.
    pub recordings: Usage,
    /// Raw pieces of finished meetings.
    pub raw: Usage,
    /// Meetings whose audio is WAV or FLAC.
    pub lossless: Usage,
    /// Meetings stored outside the recordings folder.
    pub outside: Usage,
    /// Folders in the recordings folder that no meeting refers to (deleted
    /// meetings leave their audio behind).
    pub unlinked: Usage,
    /// Meetings whose folder no longer exists.
    pub missing: usize,
    pub models_bytes: u64,
    pub database_bytes: u64,
}

/// What a job did.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub changed: usize,
    pub freed_bytes: u64,
    /// (meeting title, reason) for each one left as it was.
    pub skipped: Vec<(String, String)>,
}

/// A recording folder and the meetings stored in it.
#[derive(Debug, Clone)]
struct Recording {
    /// Canonical path.
    folder: PathBuf,
    /// (id, folder_path, audio_path) as stored.
    meetings: Vec<(String, String, Option<String>)>,
    title: String,
    finished: bool,
}

// ── Measuring ──────────────────────────────────────────────────────────────

pub async fn report(pool: &SqlitePool) -> Result<StorageReport> {
    let data_dir = crate::paths::app_data_dir().map_err(|e| anyhow!(e))?;
    report_in(pool, recordings_folder(), data_dir).await
}

async fn report_in(pool: &SqlitePool, base: PathBuf, data_dir: PathBuf) -> Result<StorageReport> {
    let (recordings, missing) = load_recordings(pool).await?;
    let report = tokio::task::spawn_blocking(move || {
        let mut report = StorageReport {
            folder: base.clone(),
            missing,
            models_bytes: dir_size(&data_dir.join("models")) + dir_size(&data_dir.join("speaker_models")),
            database_bytes: ["", "-wal", "-shm"]
                .iter()
                .map(|s| file_size(&data_dir.join(format!("meeting_minutes.sqlite{s}"))))
                .sum(),
            ..Default::default()
        };
        let base = base.canonicalize().unwrap_or(base);
        let mut linked = HashSet::new();
        for recording in &recordings {
            let size = dir_size(&recording.folder);
            report.recordings.add(size);
            linked.insert(recording.folder.clone());
            if !recording.finished {
                continue;
            }
            if can_move(recording, &base).is_ok() {
                report.outside.add(size);
            }
            if let Some(raw) = RawAudio::find(&recording.folder) {
                report.raw.add(dir_size(&raw.dir));
            }
            if let Some(audio) = lossless_audio(&recording.folder) {
                report.lossless.add(file_size(&audio));
            }
        }
        for entry in std::fs::read_dir(&base).into_iter().flatten().flatten() {
            // `file_type` doesn't follow symlinks.
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            // Not a parent of a recording either (one nested deeper).
            if is_dir && !linked.iter().any(|l| l.starts_with(entry.path())) {
                report.unlinked.add(dir_size(&entry.path()));
            }
        }
        report
    })
    .await?;
    Ok(report)
}

/// Every recording whose folder exists, plus how many don't.
async fn load_recordings(pool: &SqlitePool) -> Result<(Vec<Recording>, usize)> {
    let rows: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, title, folder_path, audio_path, status FROM meetings \
         WHERE folder_path IS NOT NULL AND folder_path != '' ORDER BY created_at",
    )
    .fetch_all(pool)
    .await?;

    let mut recordings: Vec<Recording> = Vec::new();
    let mut by_folder: HashMap<PathBuf, usize> = HashMap::new();
    let mut missing = 0;
    for (id, title, folder_path, audio_path, status) in rows {
        // Canonical, so a folder reached through the pre-rename symlink
        // counts as being where it really is.
        let Ok(folder) = Path::new(&folder_path).canonicalize() else {
            missing += 1;
            continue;
        };
        let finished = status == "completed";
        let index = *by_folder.entry(folder.clone()).or_insert_with(|| {
            recordings.push(Recording { folder, meetings: Vec::new(), title, finished: true });
            recordings.len() - 1
        });
        recordings[index].finished &= finished;
        recordings[index].meetings.push((id, folder_path, audio_path));
    }
    Ok((recordings, missing))
}

fn file_size(path: &Path) -> u64 {
    std::fs::symlink_metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Total size of the files under `dir`, not following symlinks.
fn dir_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(t) if t.is_dir() => dir_size(&entry.path()),
            Ok(t) if t.is_file() => file_size(&entry.path()),
            _ => 0,
        })
        .sum()
}

fn lossless_audio(folder: &Path) -> Option<PathBuf> {
    let audio = find_audio_file(folder).ok()?;
    let extension = audio.extension()?.to_str()?.to_lowercase();
    matches!(extension.as_str(), "wav" | "flac").then_some(audio)
}

// ── Running jobs ───────────────────────────────────────────────────────────

static JOB_RUNNING: AtomicBool = AtomicBool::new(false);

struct JobGuard;

impl JobGuard {
    fn acquire() -> Result<Self> {
        if JOB_RUNNING.swap(true, Ordering::SeqCst) {
            bail!("Another storage job is still running");
        }
        Ok(Self)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        JOB_RUNNING.store(false, Ordering::SeqCst);
    }
}

/// Refuse work on a meeting's audio while a storage job may be moving or
/// replacing it. Call after raising your own "in progress" flag: the job
/// checks those before each recording, so one of the two always sees the other.
pub fn ensure_no_job() -> Result<()> {
    if !cfg!(test) && JOB_RUNNING.load(Ordering::SeqCst) {
        bail!("Parley is reorganising recordings. Try again when the job in Settings → Storage has finished.");
    }
    Ok(())
}

/// Anything that may be reading or writing recordings right now.
async fn ensure_idle() -> Result<()> {
    if cfg!(test) {
        // Process-wide flags that other tests flip while these run.
        return Ok(());
    }
    if crate::audio::recording_service::is_busy().await {
        bail!("A recording is in progress");
    }
    if crate::audio::import::is_import_in_progress()
        || crate::audio::retranscription::is_retranscription_in_progress()
        || crate::speaker_diarization::rediarize::is_running()
    {
        bail!("Parley is still processing a meeting");
    }
    Ok(())
}

fn emit_progress(sink: &SharedEventSink, done: usize, total: usize) {
    let _ = sink.emit_event(PROGRESS_EVENT, &StorageProgress { done, total });
}

/// Run `work` on each recording, stopping if Parley gets busy. A failure
/// only skips that recording.
async fn for_each<F, Fut>(
    sink: &SharedEventSink,
    recordings: Vec<Recording>,
    mut work: F,
) -> Result<Outcome>
where
    F: FnMut(Recording) -> Fut,
    Fut: std::future::Future<Output = Result<u64>>,
{
    let mut outcome = Outcome::default();
    let total = recordings.len();
    for (done, recording) in recordings.into_iter().enumerate() {
        emit_progress(sink, done, total);
        if let Err(e) = ensure_idle().await {
            if done == 0 {
                return Err(e);
            }
            outcome.skipped.push((format!("{} remaining", total - done), e.to_string()));
            break;
        }
        let title = recording.title.clone();
        match work(recording).await {
            Ok(freed) => {
                outcome.changed += 1;
                outcome.freed_bytes += freed;
            }
            Err(e) => {
                log::warn!("storage: left \"{title}\" as it was: {e:#}");
                outcome.skipped.push((title, format!("{e:#}")));
            }
        }
    }
    emit_progress(sink, total, total);
    Ok(outcome)
}

// ── Consolidate ────────────────────────────────────────────────────────────

/// Move every finished meeting's folder that's outside the recordings
/// folder into it, and update the stored paths.
pub async fn consolidate(pool: &SqlitePool, sink: &SharedEventSink) -> Result<Outcome> {
    let _guard = JobGuard::acquire()?;
    consolidate_into(pool, sink, recordings_folder()).await
}

async fn consolidate_into(
    pool: &SqlitePool,
    sink: &SharedEventSink,
    base: PathBuf,
) -> Result<Outcome> {
    std::fs::create_dir_all(&base)?;
    let base = base.canonicalize()?;
    let (mut recordings, _) = load_recordings(pool).await?;
    recordings.retain(|r| r.finished && can_move(r, &base).is_ok());
    for_each(sink, recordings, |recording| {
        let (pool, base) = (pool.clone(), base.clone());
        async move { move_recording(&pool, recording, &base).await.map(|_| 0) }
    })
    .await
}

/// Whether `recording` is outside `base` and really is a folder Parley made
/// for a meeting, rather than, say, a stored path to the home directory.
fn can_move(recording: &Recording, base: &Path) -> Result<()> {
    let folder = &recording.folder;
    if folder.starts_with(base) {
        bail!("already in the recordings folder");
    }
    let ours = folder.join("metadata.json").is_file()
        || folder.join("transcripts.json").is_file()
        || folder.join(".checkpoints").is_dir();
    if base.starts_with(folder) || !ours || dirs::home_dir().as_deref() == Some(folder.as_path()) {
        bail!("{} isn't a meeting folder", folder.display());
    }
    Ok(())
}

async fn move_recording(pool: &SqlitePool, recording: Recording, base: &Path) -> Result<PathBuf> {
    let source = recording.folder.clone();
    let name = source.file_name().context("folder has no name")?.to_string_lossy().to_string();
    let mut target = base.join(&name);
    let mut suffix = 1;
    while target.exists() {
        target = base.join(format!("{name}_{suffix}"));
        suffix += 1;
    }

    let (from, to) = (source.clone(), target.clone());
    let copied = tokio::task::spawn_blocking(move || move_dir(&from, &to)).await??;

    if let Err(e) = update_paths(pool, &recording, &target).await {
        // Put things back so the stored paths stay right.
        if copied {
            std::fs::remove_dir_all(&target)?;
        } else {
            std::fs::rename(&target, &source)?;
        }
        return Err(e);
    }
    if copied {
        std::fs::remove_dir_all(&source).with_context(|| {
            format!("copied, but couldn't remove the original at {}", source.display())
        })?;
    }
    Ok(target)
}

/// Rename `from` to `to`, or copy it if they're on different filesystems.
/// Returns whether it was copied, in which case `from` is still there.
fn move_dir(from: &Path, to: &Path) -> Result<bool> {
    match std::fs::rename(from, to) {
        Ok(()) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
        Err(e) => return Err(e.into()),
    }
    copy_dir_checked(from, to).map(|()| true)
}

/// Copy `from` to `to`, which only appears once the whole copy is complete.
fn copy_dir_checked(from: &Path, to: &Path) -> Result<()> {
    let parent = to.parent().context("target has no parent")?;
    let staging = tempfile::Builder::new().prefix(".parley-move-").tempdir_in(parent)?;
    let staged = staging.path().join("recording");
    copy_dir(from, &staged)?;
    std::fs::rename(&staged, to)?;
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir(&source, &target)?;
        } else if kind.is_file() {
            let copied = std::fs::copy(&source, &target)
                .with_context(|| format!("copying {}", source.display()))?;
            std::fs::File::open(&target)?.sync_all()?;
            if copied != entry.metadata()?.len() {
                bail!("{} changed while it was being copied", source.display());
            }
        } else {
            bail!("{} isn't a regular file", source.display());
        }
    }
    Ok(())
}

async fn update_paths(pool: &SqlitePool, recording: &Recording, target: &Path) -> Result<()> {
    let target_str = target.to_str().context("the new path isn't valid UTF-8")?;
    let mut tx = pool.begin().await?;
    for (id, folder_path, audio_path) in &recording.meetings {
        let audio_path = audio_path.as_ref().map(|audio| {
            let relative = Path::new(audio)
                .strip_prefix(folder_path)
                .or_else(|_| Path::new(audio).strip_prefix(&recording.folder));
            match relative {
                Ok(relative) => target.join(relative).to_string_lossy().to_string(),
                Err(_) => audio.clone(),
            }
        });
        sqlx::query("UPDATE meetings SET folder_path = ?, audio_path = ? WHERE id = ?")
            .bind(target_str)
            .bind(audio_path)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

// ── Free up space ──────────────────────────────────────────────────────────

/// Delete the raw pieces of finished meetings, first making sure the
/// compressed recording exists and is at least as long.
pub async fn clean_raw_audio(pool: &SqlitePool, sink: &SharedEventSink) -> Result<Outcome> {
    let _guard = JobGuard::acquire()?;
    let (mut recordings, _) = load_recordings(pool).await?;
    recordings.retain(|r| r.finished && RawAudio::find(&r.folder).is_some());
    for_each(sink, recordings, |recording| {
        let pool = pool.clone();
        async move {
            let folder = recording.folder.clone();
            let (freed, encoded) =
                tokio::task::spawn_blocking(move || clean_raw_in(&folder)).await??;
            if let Some((audio, duration)) = encoded {
                set_audio(&pool, &recording, &audio, Some(duration)).await?;
            }
            Ok(freed)
        }
    })
    .await
}

/// Returns the bytes freed and, if the recording had to be encoded, the new
/// file and its length.
fn clean_raw_in(folder: &Path) -> Result<(u64, Option<(PathBuf, f64)>)> {
    let raw = RawAudio::find(folder).context("no raw audio left")?;
    let expected = if raw.pcm.is_empty() {
        let mut total = 0.0;
        for piece in &raw.legacy {
            total += validate_audio_file(piece)?.duration_seconds;
        }
        total
    } else {
        raw.pcm_duration_secs()
    };
    let before = dir_size(folder);

    // An unreadable or short file is an encode that was cut off.
    let complete = find_audio_file(folder)
        .ok()
        .and_then(|audio| validate_audio_file(&audio).ok())
        .is_some_and(|info| info.duration_seconds + DURATION_TOLERANCE_SECS >= expected);

    let mut encoded = None;
    if !complete {
        if raw.pcm.is_empty() {
            bail!("the compressed recording is missing or incomplete");
        }
        let audio = replace_audio(folder, expected, |partial| {
            encode_pcm_files_to_aac(&raw.pcm, raw.sample_rate, raw.channels, partial)
        })?;
        encoded = Some((audio, expected));
    }
    std::fs::remove_dir_all(&raw.dir)?;
    Ok((before.saturating_sub(dir_size(folder)), encoded))
}

/// Replace WAV and FLAC audio of finished meetings with AAC.
pub async fn compress_lossless(pool: &SqlitePool, sink: &SharedEventSink) -> Result<Outcome> {
    let _guard = JobGuard::acquire()?;
    let (mut recordings, _) = load_recordings(pool).await?;
    recordings.retain(|r| r.finished && lossless_audio(&r.folder).is_some());
    for_each(sink, recordings, |recording| {
        let pool = pool.clone();
        async move {
            let folder = recording.folder.clone();
            let (original, audio) =
                tokio::task::spawn_blocking(move || compress_in(&folder)).await??;
            set_audio(&pool, &recording, &audio, None).await?;
            let metadata = MeetingMetadata {
                audio_file: Some("audio.mp4".to_string()),
                ..Default::default()
            };
            if recording.folder.join("metadata.json").exists() {
                write_metadata(&recording.folder, &metadata, || metadata.clone())?;
            }
            let freed = file_size(&original).saturating_sub(file_size(&audio));
            std::fs::remove_file(&original)?;
            Ok(freed)
        }
    })
    .await
}

/// Returns the original file (still there) and the compressed one.
fn compress_in(folder: &Path) -> Result<(PathBuf, PathBuf)> {
    let original = lossless_audio(folder).context("no uncompressed audio left")?;
    let expected = validate_audio_file(&original)?.duration_seconds;
    let size = file_size(&original);
    let audio = replace_audio(folder, expected, |partial| {
        encode_file_to_aac(&original, partial)?;
        if file_size(partial) >= size {
            bail!("already smaller than the compressed version would be");
        }
        Ok(())
    })?;
    Ok((original, audio))
}

/// Write `folder/audio.mp4` with `encode`, via a temporary file that only
/// takes its place once its length matches `expected` seconds.
fn replace_audio(
    folder: &Path,
    expected: f64,
    encode: impl FnOnce(&Path) -> Result<()>,
) -> Result<PathBuf> {
    let partial = folder.join(PARTIAL_AUDIO);
    let audio = folder.join("audio.mp4");
    let result = encode(&partial).and_then(|()| {
        std::fs::File::open(&partial)?.sync_all()?;
        let actual = mp4_duration_secs(&partial)?;
        if (actual - expected).abs() > DURATION_TOLERANCE_SECS {
            bail!("the compressed file is {actual:.1} s long, expected {expected:.1} s");
        }
        std::fs::rename(&partial, &audio)?;
        Ok(audio)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

/// `validate_audio_file` goes by extension, which a partial file doesn't have.
fn mp4_duration_secs(path: &Path) -> Result<f64> {
    let dir = tempfile::tempdir()?;
    let link = dir.path().join("audio.mp4");
    std::os::unix::fs::symlink(path, &link)?;
    Ok(validate_audio_file(&link)?.duration_seconds)
}

async fn set_audio(
    pool: &SqlitePool,
    recording: &Recording,
    audio: &Path,
    duration: Option<f64>,
) -> Result<()> {
    for (id, _, _) in &recording.meetings {
        sqlx::query(
            "UPDATE meetings SET audio_path = ?, \
             duration_seconds = COALESCE(duration_seconds, ?) WHERE id = ?",
        )
        .bind(audio.to_string_lossy().to_string())
        .bind(duration)
        .bind(id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::ffmpeg::find_ffmpeg_path;
    use crate::events::RecordingSink;
    use std::sync::Arc;

    struct Fixture {
        dir: tempfile::TempDir,
        pool: SqlitePool,
        sink: SharedEventSink,
    }

    impl Fixture {
        async fn new() -> Self {
            let pool = sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap();
            sqlx::migrate!("./migrations").run(&pool).await.unwrap();
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("recordings")).unwrap();
            Self { dir, pool, sink: Arc::new(RecordingSink::new()) }
        }

        fn base(&self) -> PathBuf {
            self.dir.path().canonicalize().unwrap().join("recordings")
        }

        /// A meeting folder at `path` (relative) with a database row.
        async fn meeting(&self, id: &str, path: &str, status: &str) -> PathBuf {
            let folder = self.dir.path().canonicalize().unwrap().join(path);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("metadata.json"), b"{\"meeting_name\":\"x\"}").unwrap();
            sqlx::query(
                "INSERT INTO meetings (id, title, created_at, updated_at, folder_path, audio_path, status) \
                 VALUES (?, ?, 'x', 'x', ?, ?, ?)",
            )
            .bind(id)
            .bind(id)
            .bind(folder.to_str().unwrap())
            .bind(folder.join("audio.mp4").to_str().unwrap())
            .bind(status)
            .execute(&self.pool)
            .await
            .unwrap();
            folder
        }

        async fn paths(&self, id: &str) -> (PathBuf, PathBuf) {
            let (folder, audio): (String, String) =
                sqlx::query_as("SELECT folder_path, audio_path FROM meetings WHERE id = ?")
                    .bind(id)
                    .fetch_one(&self.pool)
                    .await
                    .unwrap();
            (folder.into(), audio.into())
        }

        async fn report(&self) -> StorageReport {
            report_in(&self.pool, self.base(), self.dir.path().join("data")).await.unwrap()
        }
    }

    /// `secs` of mono 48 kHz raw audio, as the recorder leaves it.
    fn write_raw(folder: &Path, secs: usize) {
        let dir = folder.join(".checkpoints");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("format.json"),
            b"{\"sample_rate\":48000,\"channels\":1,\"encoding\":\"f32le\"}",
        )
        .unwrap();
        for piece in 0..secs {
            let samples: Vec<f32> =
                (0..48_000).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
            std::fs::write(
                dir.join(format!("audio_chunk_{piece:03}.f32")),
                bytemuck::cast_slice::<f32, u8>(&samples),
            )
            .unwrap();
        }
    }

    fn write_wav(path: &Path, secs: u32) {
        let data_len = secs * 48_000 * 4;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for i in 0..secs * 48_000 {
            let sample = ((i as f32 * 0.05).sin() * 8000.0) as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(path, wav).unwrap();
    }

    fn no_ffmpeg() -> bool {
        let missing = find_ffmpeg_path().is_none();
        if missing {
            eprintln!("skipping: ffmpeg not available");
        }
        missing
    }

    #[tokio::test]
    async fn consolidating_moves_scattered_recordings_and_their_paths() {
        let f = Fixture::new().await;
        let inside = f.meeting("inside", "recordings/Standup", "completed").await;
        let outside = f.meeting("outside", "elsewhere/Standup", "completed").await;
        std::fs::write(outside.join("audio.mp4"), b"audio").unwrap();
        let interrupted = f.meeting("interrupted", "elsewhere/Crash", "interrupted").await;
        assert_eq!(f.report().await.outside.count, 1);

        let outcome = consolidate_into(&f.pool, &f.sink, f.base()).await.unwrap();
        assert_eq!((outcome.changed, outcome.skipped.len()), (1, 0));

        // The name was taken, so it got a suffix instead of overwriting.
        let moved = f.base().join("Standup_1");
        assert_eq!(f.paths("outside").await, (moved.clone(), moved.join("audio.mp4")));
        assert_eq!(std::fs::read(moved.join("audio.mp4")).unwrap(), b"audio");
        assert!(!outside.exists());
        assert_eq!(f.paths("inside").await.0, inside);
        assert!(interrupted.exists());
        assert_eq!(f.report().await.outside.count, 0);
    }

    #[tokio::test]
    async fn consolidating_never_moves_a_folder_that_is_not_a_meeting() {
        let f = Fixture::new().await;
        let folder = f.meeting("odd", "elsewhere/Photos", "completed").await;
        std::fs::remove_file(folder.join("metadata.json")).unwrap();
        // The parent of the recordings folder itself.
        f.meeting("parent", "", "completed").await;
        let outcome = consolidate_into(&f.pool, &f.sink, f.base()).await.unwrap();
        assert_eq!(outcome.changed, 0);
        assert!(folder.exists() && f.base().exists());
    }

    #[tokio::test]
    async fn a_failed_database_update_moves_the_folder_back() {
        let f = Fixture::new().await;
        let folder = f.meeting("m", "elsewhere/Standup", "completed").await;
        let (recordings, _) = load_recordings(&f.pool).await.unwrap();
        f.pool.close().await;
        assert!(move_recording(&f.pool, recordings[0].clone(), &f.base()).await.is_err());
        assert!(folder.join("metadata.json").exists());
        assert!(!f.base().join("Standup").exists());
    }

    #[test]
    fn copying_across_filesystems_is_all_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        std::fs::create_dir_all(from.join("nested")).unwrap();
        std::fs::write(from.join("nested/a"), b"abc").unwrap();
        copy_dir_checked(&from, &dir.path().join("to")).unwrap();
        assert_eq!(std::fs::read(dir.path().join("to/nested/a")).unwrap(), b"abc");
        assert!(from.exists());

        std::os::unix::fs::symlink("/nowhere", from.join("link")).unwrap();
        assert!(copy_dir_checked(&from, &dir.path().join("to2")).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2, "staging left behind");
    }

    #[tokio::test]
    async fn raw_audio_is_encoded_before_it_is_removed() {
        if no_ffmpeg() {
            return;
        }
        let f = Fixture::new().await;
        let folder = f.meeting("m", "recordings/A", "completed").await;
        write_raw(&folder, 3);
        // An encode that was cut off.
        std::fs::write(folder.join("audio.mp4"), b"truncated").unwrap();
        assert_eq!(f.report().await.raw.count, 1);

        let (freed, encoded) = clean_raw_in(&folder).unwrap();
        assert!(freed > 0);
        assert!((encoded.unwrap().1 - 3.0).abs() < 0.01);
        assert!(!folder.join(".checkpoints").exists());
        let info = validate_audio_file(&folder.join("audio.mp4")).unwrap();
        assert!((info.duration_seconds - 3.0).abs() < 0.2);
        assert_eq!(f.report().await.raw.count, 0);
    }

    #[tokio::test]
    async fn raw_audio_is_kept_when_it_cannot_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let checkpoints = dir.path().join(".checkpoints");
        std::fs::create_dir(&checkpoints).unwrap();
        // Older format, unreadable, and no compressed recording.
        std::fs::write(checkpoints.join("audio_chunk_000.mp4"), b"broken").unwrap();
        assert!(clean_raw_in(dir.path()).is_err());
        assert!(checkpoints.join("audio_chunk_000.mp4").exists());

        let result = replace_audio(dir.path(), 10.0, |p| Ok(std::fs::write(p, b"junk")?));
        assert!(result.is_err());
        assert!(!dir.path().join("audio.mp4").exists());
        assert!(!dir.path().join(PARTIAL_AUDIO).exists());
    }

    #[tokio::test]
    async fn interrupted_meetings_keep_their_raw_audio_for_recovery() {
        let f = Fixture::new().await;
        let folder = f.meeting("m", "recordings/A", "interrupted").await;
        write_raw(&folder, 1);
        assert_eq!(f.report().await.raw, Usage::default());
    }

    #[tokio::test]
    async fn lossless_audio_is_compressed_without_changing_its_length() {
        if no_ffmpeg() {
            return;
        }
        let f = Fixture::new().await;
        let folder = f.meeting("m", "recordings/A", "completed").await;
        write_wav(&folder.join("audio.wav"), 4);
        assert_eq!(f.report().await.lossless.count, 1);

        let (original, audio) = compress_in(&folder).unwrap();
        assert!(original.exists(), "the caller removes it after updating the database");
        assert!(file_size(&audio) < file_size(&original));
        let info = validate_audio_file(&audio).unwrap();
        assert!((info.duration_seconds - 4.0).abs() < 0.2);
    }

    #[tokio::test]
    async fn folders_of_deleted_meetings_are_counted_not_touched() {
        let f = Fixture::new().await;
        f.meeting("m", "recordings/A", "completed").await;
        let orphan = f.base().join("Deleted");
        std::fs::create_dir(&orphan).unwrap();
        std::fs::write(orphan.join("audio.mp4"), b"12345").unwrap();
        f.meeting("gone", "recordings/B", "completed").await;
        std::fs::remove_dir_all(f.base().join("B")).unwrap();

        let report = f.report().await;
        assert_eq!(report.unlinked, Usage { count: 1, bytes: 5 });
        assert_eq!((report.recordings.count, report.missing), (1, 1));
        assert!(orphan.exists());
    }

    /// The whole of both space-saving jobs, database included. One test:
    /// jobs share a process-wide lock.
    #[tokio::test]
    async fn jobs_update_the_database_and_report_progress() {
        if no_ffmpeg() {
            return;
        }
        let f = Fixture::new().await;
        let raw = f.meeting("raw", "recordings/A", "completed").await;
        write_raw(&raw, 2);
        let wav = f.meeting("wav", "recordings/B", "completed").await;
        write_wav(&wav.join("audio.wav"), 2);

        let cleaned = clean_raw_audio(&f.pool, &f.sink).await.unwrap();
        assert_eq!(cleaned.changed, 1, "{:?}", cleaned.skipped);
        assert_eq!(f.paths("raw").await.1, raw.join("audio.mp4"));

        let compressed = compress_lossless(&f.pool, &f.sink).await.unwrap();
        assert_eq!(compressed.changed, 1, "{:?}", compressed.skipped);
        assert!(compressed.freed_bytes > 0);
        assert!(!wav.join("audio.wav").exists());
        let metadata = std::fs::read_to_string(wav.join("metadata.json")).unwrap();
        assert!(metadata.contains("audio.mp4") && metadata.contains("meeting_name"));
    }
}
