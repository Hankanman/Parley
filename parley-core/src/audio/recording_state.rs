use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;

use super::devices::AudioDevice;

/// Device type for audio chunks
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceType {
    Microphone,
    System,
}

/// Audio chunk with metadata for processing
#[derive(Debug, Clone)]
pub struct AudioChunk {
    pub data: Vec<f32>,
    pub sample_rate: u32,
    pub timestamp: f64,
    pub chunk_id: u64,
    pub device_type: DeviceType,
}

/// A snapshot of an in-progress (not-yet-finalized) utterance, sent from the
/// pipeline to the partial-decode task for streaming preview transcription.
/// Samples are 16 kHz mono. `utterance_id` is monotonic per source and lets
/// the decoder reset its stabilization state at utterance boundaries.
#[derive(Debug, Clone)]
pub struct PartialAudioChunk {
    pub samples: Vec<f32>,
    pub source: DeviceType,
    pub utterance_id: u64,
}

/// Processed audio chunk (post-VAD) for recording
#[derive(Debug, Clone)]
pub struct ProcessedAudioChunk {
    pub data: Vec<f32>,
    pub sample_rate: u32,
    pub timestamp: f64,
    pub device_type: DeviceType,
}

/// Comprehensive error types for audio system
#[derive(Debug, Clone)]
pub enum AudioError {
    DeviceDisconnected,
    StreamFailed,
    ProcessingFailed,
    TranscriptionFailed,
    ChannelClosed,
    InitializationFailed,
    ConfigurationError,
    PermissionDenied,
    BufferOverflow,
    SampleRateUnsupported,
    /// Every capture stream of the recording has stopped delivering.
    AllStreamsLost,
}

impl AudioError {
    /// Check if error is recoverable (can attempt reconnection)
    pub fn is_recoverable(&self) -> bool {
        match self {
            // Device disconnect is now recoverable - we can attempt reconnection
            AudioError::DeviceDisconnected => true,
            AudioError::StreamFailed => true,
            AudioError::ProcessingFailed => true,
            AudioError::TranscriptionFailed => true,
            AudioError::ChannelClosed => false,
            AudioError::InitializationFailed => false,
            AudioError::ConfigurationError => false,
            AudioError::PermissionDenied => false,
            AudioError::BufferOverflow => true,
            AudioError::SampleRateUnsupported => false,
            AudioError::AllStreamsLost => false,
        }
    }

    /// Get user-friendly error message
    pub fn user_message(&self) -> &'static str {
        match self {
            AudioError::DeviceDisconnected => "Audio device was disconnected",
            AudioError::StreamFailed => "Audio stream encountered an error",
            AudioError::ProcessingFailed => "Audio processing failed",
            AudioError::TranscriptionFailed => "Speech transcription failed",
            AudioError::ChannelClosed => "Audio channel was closed unexpectedly",
            AudioError::InitializationFailed => "Failed to initialize audio system",
            AudioError::ConfigurationError => "Audio configuration error",
            AudioError::PermissionDenied => "Microphone permission denied",
            AudioError::BufferOverflow => "Audio buffer overflow",
            AudioError::SampleRateUnsupported => "Audio sample rate not supported",
            AudioError::AllStreamsLost => {
                "Recording stopped: the microphone and system audio are no longer available"
            }
        }
    }
}

/// Which capture streams are still delivering. Shared with the pipeline, so
/// it stops waiting for a source that has gone.
#[derive(Default)]
pub struct ActiveSources {
    pub mic: AtomicBool,
    pub system: AtomicBool,
}

/// Unified state management for audio recording
pub struct RecordingState {
    // Core recording state
    is_recording: AtomicBool,
    is_paused: AtomicBool,

    // Audio devices
    microphone_device: Mutex<Option<Arc<AudioDevice>>>,
    system_device: Mutex<Option<Arc<AudioDevice>>>,

    // Audio pipeline
    audio_sender: Mutex<Option<mpsc::UnboundedSender<AudioChunk>>>,

    // Error handling
    error_count: AtomicU32,
    recoverable_error_count: AtomicU32,
    last_error: Mutex<Option<AudioError>>,
    error_callback: Mutex<Option<Box<dyn Fn(&AudioError) + Send + Sync>>>,
    /// Set by `report_error` on a fatal error (a non-recoverable error, or
    /// too many recoverable/total errors) instead of half-stopping the
    /// session itself (issue #24). The command layer's error callback is the
    /// thing that actually runs the full stop flow; this flag just records
    /// that the session ended in error rather than a clean user stop, and
    /// makes sure the callback fires exactly once.
    errored: AtomicBool,
    /// Called when one source is lost but the recording carries on.
    source_lost_callback: Mutex<Option<Box<dyn Fn(DeviceType) + Send + Sync>>>,
    active_sources: Arc<ActiveSources>,

    // Recording start time for accurate timestamps
    recording_start: Mutex<Option<Instant>>,
    // Pause time tracking
    pause_start: Mutex<Option<Instant>>,
    total_pause_duration: Mutex<std::time::Duration>,
}

impl RecordingState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            is_recording: AtomicBool::new(false),
            is_paused: AtomicBool::new(false),
            microphone_device: Mutex::new(None),
            system_device: Mutex::new(None),
            audio_sender: Mutex::new(None),
            error_count: AtomicU32::new(0),
            recoverable_error_count: AtomicU32::new(0),
            last_error: Mutex::new(None),
            error_callback: Mutex::new(None),
            errored: AtomicBool::new(false),
            source_lost_callback: Mutex::new(None),
            active_sources: Arc::default(),
            recording_start: Mutex::new(None),
            pause_start: Mutex::new(None),
            total_pause_duration: Mutex::new(std::time::Duration::ZERO),
        })
    }

    // Recording control
    pub fn start_recording(&self) -> Result<()> {
        self.is_recording.store(true, Ordering::SeqCst);
        *self.recording_start.lock().unwrap() = Some(Instant::now());
        self.error_count.store(0, Ordering::SeqCst);
        self.recoverable_error_count.store(0, Ordering::SeqCst);
        *self.last_error.lock().unwrap() = None;
        self.errored.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn stop_recording(&self) {
        self.is_recording.store(false, Ordering::SeqCst);
        self.is_paused.store(false, Ordering::SeqCst);
        // Clear pause tracking when stopping
        *self.pause_start.lock().unwrap() = None;
        // CRITICAL: Clear audio sender to close the pipeline channel
        // This ensures the pipeline loop exits properly after processing all chunks
        *self.audio_sender.lock().unwrap() = None;
        // CRITICAL: Clear device references to release microphone/speaker
        // Without this, Arc<AudioDevice> references persist and keep the mic active
        *self.microphone_device.lock().unwrap() = None;
        *self.system_device.lock().unwrap() = None;
        log::info!("Recording stopped, device references cleared");
    }

    pub fn pause_recording(&self) -> Result<()> {
        if !self.is_recording() {
            return Err(anyhow::anyhow!("Cannot pause when not recording"));
        }
        if self.is_paused() {
            return Err(anyhow::anyhow!("Recording is already paused"));
        }

        self.is_paused.store(true, Ordering::SeqCst);
        *self.pause_start.lock().unwrap() = Some(Instant::now());
        log::info!("Recording paused");
        Ok(())
    }

    pub fn resume_recording(&self) -> Result<()> {
        if !self.is_recording() {
            return Err(anyhow::anyhow!("Cannot resume when not recording"));
        }
        if !self.is_paused() {
            return Err(anyhow::anyhow!("Recording is not paused"));
        }

        // Calculate pause duration and add to total
        if let Some(pause_start) = self.pause_start.lock().unwrap().take() {
            let pause_duration = pause_start.elapsed();
            *self.total_pause_duration.lock().unwrap() += pause_duration;
            log::info!(
                "Recording resumed after pause of {:.2}s",
                pause_duration.as_secs_f64()
            );
        }

        self.is_paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub fn is_recording(&self) -> bool {
        self.is_recording.load(Ordering::SeqCst)
    }

    pub fn is_paused(&self) -> bool {
        self.is_paused.load(Ordering::SeqCst)
    }

    pub fn is_active(&self) -> bool {
        self.is_recording() && !self.is_paused()
    }

    // Device management
    pub fn set_microphone_device(&self, device: Arc<AudioDevice>) {
        *self.microphone_device.lock().unwrap() = Some(device);
    }

    pub fn set_system_device(&self, device: Arc<AudioDevice>) {
        *self.system_device.lock().unwrap() = Some(device);
    }

    pub fn get_microphone_device(&self) -> Option<Arc<AudioDevice>> {
        self.microphone_device.lock().unwrap().clone()
    }

    pub fn get_system_device(&self) -> Option<Arc<AudioDevice>> {
        self.system_device.lock().unwrap().clone()
    }

    // Audio pipeline management
    pub fn set_audio_sender(&self, sender: mpsc::UnboundedSender<AudioChunk>) {
        *self.audio_sender.lock().unwrap() = Some(sender);
    }

    /// Clone the current audio sender, if the pipeline has started.
    ///
    /// Intended for one-time use at PipeWire stream-creation time (see
    /// `pipeline::AudioCapture::new`), so the real-time capture callback can
    /// hold its own `UnboundedSender` and send chunks directly — never
    /// touching this mutex on the RT thread (issue #28).
    /// `AudioPipelineManager::start` installs the sender before
    /// `RecordingManager::start_recording` creates any streams, so this is
    /// normally `Some` by the time a stream is created.
    pub fn cloned_audio_sender(&self) -> Option<mpsc::UnboundedSender<AudioChunk>> {
        self.audio_sender.lock().unwrap().clone()
    }

    pub fn send_audio_chunk(&self, chunk: AudioChunk) -> Result<()> {
        // Don't send audio chunks when paused
        if self.is_paused() {
            return Ok(()); // Silently discard chunks while paused
        }

        if let Some(sender) = self.audio_sender.lock().unwrap().as_ref() {
            sender
                .send(chunk)
                .map_err(|_| anyhow::anyhow!("Failed to send audio chunk"))?;
            Ok(())
        } else {
            // Return an error when no sender is available (pipeline not ready)
            Err(anyhow::anyhow!(
                "Audio pipeline not ready - no sender available"
            ))
        }
    }

    // Error handling
    pub fn set_error_callback<F>(&self, callback: F)
    where
        F: Fn(&AudioError) + Send + Sync + 'static,
    {
        *self.error_callback.lock().unwrap() = Some(Box::new(callback));
    }

    pub fn set_source_lost_callback<F>(&self, callback: F)
    where
        F: Fn(DeviceType) + Send + Sync + 'static,
    {
        *self.source_lost_callback.lock().unwrap() = Some(Box::new(callback));
    }

    /// Declare which sources this recording captures, before opening them.
    pub fn set_active_sources(&self, microphone: bool, system: bool) {
        self.active_sources.mic.store(microphone, Ordering::SeqCst);
        self.active_sources.system.store(system, Ordering::SeqCst);
    }

    pub fn active_sources(&self) -> Arc<ActiveSources> {
        self.active_sources.clone()
    }

    /// A capture stream failed, or never opened. With another stream still
    /// running the recording continues and the user is told; with none left
    /// it's a fatal error, which stops and saves.
    pub fn report_source_lost(&self, source: DeviceType) {
        let (lost, other) = match source {
            DeviceType::Microphone => (&self.active_sources.mic, &self.active_sources.system),
            DeviceType::System => (&self.active_sources.system, &self.active_sources.mic),
        };
        // Already reported, or the streams are closing because of a stop.
        if !lost.swap(false, Ordering::SeqCst) || !self.is_recording() {
            return;
        }
        if !other.load(Ordering::SeqCst) {
            self.report_error(AudioError::AllStreamsLost);
        } else if let Some(callback) = self.source_lost_callback.lock().unwrap().as_ref() {
            callback(source);
        }
    }

    /// Record an audio error. This deliberately does **not** call
    /// `stop_recording()` itself any more (issue #24): that only cleared the
    /// atomic + sender + device refs, leaving capture streams, the pipeline
    /// task, the transcription worker, the global `RecordingManager` and the
    /// transcript-update listener all still alive — after which the user's
    /// Stop button saw `is_recording() == false` and silently no-op'd
    /// instead of running the real shutdown.
    ///
    /// Instead, a fatal error (non-recoverable, or too many
    /// recoverable/total errors) just flips `errored` and invokes the error
    /// callback *once*. The callback — installed by the command layer via
    /// `set_error_callback` — is what actually runs the same full
    /// `stop_recording` command flow the Stop button runs, so streams,
    /// pipeline, worker, save and the `recording-stopped` event all still
    /// happen.
    pub fn report_error(&self, error: AudioError) {
        let count = self.error_count.fetch_add(1, Ordering::SeqCst) + 1;
        let mut fatal = false;

        // Track recoverable vs non-recoverable errors separately
        if error.is_recoverable() {
            let recoverable_count = self.recoverable_error_count.fetch_add(1, Ordering::SeqCst) + 1;
            log::warn!(
                "Recoverable audio error ({}): {:?}",
                recoverable_count,
                error
            );

            // Allow more recoverable errors before treating the session as errored
            if recoverable_count >= 10 {
                log::error!(
                    "Too many recoverable errors ({}), marking recording as errored",
                    recoverable_count
                );
                fatal = true;
            }
        } else {
            log::error!("Non-recoverable audio error: {:?}", error);
            fatal = true;
        }

        // Fallback: mark errored after too many total errors
        if count >= 15 {
            log::error!(
                "Too many total audio errors ({}), marking recording as errored",
                count
            );
            fatal = true;
        }

        *self.last_error.lock().unwrap() = Some(error.clone());

        if fatal {
            // `swap` so the callback (which triggers a full stop) fires
            // exactly once even if further errors are reported while the
            // stop it kicks off is still draining.
            let was_already_errored = self.errored.swap(true, Ordering::SeqCst);
            if !was_already_errored {
                if let Some(callback) = self.error_callback.lock().unwrap().as_ref() {
                    callback(&error);
                }
            }
        }
    }

    /// True once a fatal error has been reported for this session (see
    /// `report_error`). Reset by `cleanup()` when a new recording starts.
    pub fn is_errored(&self) -> bool {
        self.errored.load(Ordering::SeqCst)
    }

    pub fn get_error_count(&self) -> u32 {
        self.error_count.load(Ordering::SeqCst)
    }

    pub fn get_recoverable_error_count(&self) -> u32 {
        self.recoverable_error_count.load(Ordering::SeqCst)
    }

    pub fn get_last_error(&self) -> Option<AudioError> {
        self.last_error.lock().unwrap().clone()
    }

    pub fn has_fatal_error(&self) -> bool {
        if let Some(error) = &*self.last_error.lock().unwrap() {
            !error.is_recoverable() && self.error_count.load(Ordering::SeqCst) > 0
        } else {
            false
        }
    }

    pub fn get_recording_duration(&self) -> Option<f64> {
        self.recording_start
            .lock()
            .unwrap()
            .map(|start| start.elapsed().as_secs_f64())
    }

    pub fn get_active_recording_duration(&self) -> Option<f64> {
        self.recording_start.lock().unwrap().map(|start| {
            let total_duration = start.elapsed().as_secs_f64();
            let pause_duration = self.get_total_pause_duration();
            let current_pause = if self.is_paused() {
                self.pause_start
                    .lock()
                    .unwrap()
                    .map(|p| p.elapsed().as_secs_f64())
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            total_duration - pause_duration - current_pause
        })
    }

    pub fn get_total_pause_duration(&self) -> f64 {
        self.total_pause_duration.lock().unwrap().as_secs_f64()
    }

    pub fn get_current_pause_duration(&self) -> Option<f64> {
        if self.is_paused() {
            self.pause_start
                .lock()
                .unwrap()
                .map(|start| start.elapsed().as_secs_f64())
        } else {
            None
        }
    }

    // Cleanup
    pub fn cleanup(&self) {
        self.stop_recording();
        *self.microphone_device.lock().unwrap() = None;
        *self.system_device.lock().unwrap() = None;
        *self.audio_sender.lock().unwrap() = None;
        *self.last_error.lock().unwrap() = None;
        *self.error_callback.lock().unwrap() = None;
        *self.source_lost_callback.lock().unwrap() = None;
        *self.recording_start.lock().unwrap() = None;
        *self.pause_start.lock().unwrap() = None;
        *self.total_pause_duration.lock().unwrap() = std::time::Duration::ZERO;
        self.error_count.store(0, Ordering::SeqCst);
        self.recoverable_error_count.store(0, Ordering::SeqCst);
        self.errored.store(false, Ordering::SeqCst);
    }
}

impl Default for RecordingState {
    fn default() -> Self {
        Self {
            is_recording: AtomicBool::new(false),
            is_paused: AtomicBool::new(false),
            microphone_device: Mutex::new(None),
            system_device: Mutex::new(None),
            audio_sender: Mutex::new(None),
            error_count: AtomicU32::new(0),
            recoverable_error_count: AtomicU32::new(0),
            last_error: Mutex::new(None),
            error_callback: Mutex::new(None),
            errored: AtomicBool::new(false),
            source_lost_callback: Mutex::new(None),
            active_sources: Arc::default(),
            recording_start: Mutex::new(None),
            pause_start: Mutex::new(None),
            total_pause_duration: Mutex::new(std::time::Duration::ZERO),
        }
    }
}

#[cfg(test)]
mod source_lost_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn recording() -> (Arc<RecordingState>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let state = RecordingState::new();
        state.start_recording().unwrap();
        state.set_active_sources(true, true);
        let (warned, stopped) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (w, s) = (warned.clone(), stopped.clone());
        state.set_source_lost_callback(move |_| {
            w.fetch_add(1, Ordering::SeqCst);
        });
        state.set_error_callback(move |_| {
            s.fetch_add(1, Ordering::SeqCst);
        });
        (state, warned, stopped)
    }

    #[test]
    fn losing_one_source_warns_once_and_losing_both_stops() {
        let (state, warned, stopped) = recording();
        state.report_source_lost(DeviceType::Microphone);
        state.report_source_lost(DeviceType::Microphone);
        assert_eq!(warned.load(Ordering::SeqCst), 1);
        assert_eq!(stopped.load(Ordering::SeqCst), 0);
        state.report_source_lost(DeviceType::System);
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn streams_closing_during_a_stop_are_not_reported() {
        let (state, warned, stopped) = recording();
        state.stop_recording();
        state.report_source_lost(DeviceType::Microphone);
        state.report_source_lost(DeviceType::System);
        assert_eq!(warned.load(Ordering::SeqCst) + stopped.load(Ordering::SeqCst), 0);
    }
}
