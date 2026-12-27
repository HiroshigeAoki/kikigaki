use std::collections::VecDeque;
use std::sync::mpsc::Receiver;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{ensure, Context};
use kikigaki_core::config::{AsrConfig, AsrModel, VadConfig};
use kikigaki_core::engine::{
    self, join_workers, run_worker, AudioSink, Engine, EngineCmd, EngineMsg, EventSender, Waker,
};
use kikigaki_core::models::VAD_MODEL_ID;

use crate::framer::Framer;
use crate::hotwords::HotwordSetup;
use crate::sherpa::{build_recognizer_auto, build_vad, model_spec};

const SAMPLE_RATE: usize = 16_000;
const PREROLL_MS: usize = 1_000;
const PREROLL_SAMPLES: usize = SAMPLE_RATE * PREROLL_MS / 1_000;
/// `max_speech_s` only makes the detector stricter; it closes a segment at the next pause, however
/// late. One minute (under 4 MB) keeps the onset of any segment that can realistically occur.
const HISTORY_MARGIN_SAMPLES: usize = 60 * SAMPLE_RATE;

/// One complete VAD speech segment and its start in the detector's sample stream.
pub struct VadSegment {
    /// Zero-based sample offset since the detector's last reset.
    pub start: usize,
    /// The speech samples emitted by the detector.
    pub samples: Vec<f32>,
}

struct AudioHistory {
    samples: VecDeque<f32>,
    base: usize,
    max_samples: usize,
}

impl AudioHistory {
    fn new(max_speech_s: f32) -> Self {
        let max_speech_samples = (max_speech_s * SAMPLE_RATE as f32).ceil() as usize;
        Self {
            samples: VecDeque::new(),
            base: 0,
            max_samples: max_speech_samples + PREROLL_SAMPLES + HISTORY_MARGIN_SAMPLES,
        }
    }

    fn push(&mut self, samples: &[f32]) {
        self.samples.extend(samples);
        let overflow = self.samples.len().saturating_sub(self.max_samples);
        self.samples.drain(..overflow);
        self.base += overflow;
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.base = 0;
    }

    fn base(&self) -> usize {
        self.base
    }

    fn append_range(&self, start: usize, end: usize, output: &mut Vec<f32>) -> anyhow::Result<()> {
        let available_end = self.base + self.samples.len();
        if start < self.base || end > available_end || start > end {
            anyhow::bail!(
                "audio history range {start}..{end} outside {}..{available_end}",
                self.base
            );
        }
        output.extend(
            self.samples
                .range(start - self.base..end - self.base)
                .copied(),
        );
        Ok(())
    }
}

/// What the microphone delivered for one utterance, logged with the End final so an empty
/// result can be told apart: no audio arrived, it arrived late, it was silent, or the VAD
/// rejected audible input.
struct CaptureStats {
    begun_at: Instant,
    first_audio_at: Option<Instant>,
    /// Samples received since Begin; unlike `AudioHistory`, this includes the framer's carry.
    samples: usize,
    /// Largest absolute sample value received (full scale is 1.0).
    peak: f32,
}

impl CaptureStats {
    fn begin(now: Instant) -> Self {
        Self {
            begun_at: now,
            first_audio_at: None,
            samples: 0,
            peak: 0.0,
        }
    }

    fn record(&mut self, samples: &[f32], now: Instant) {
        if samples.is_empty() {
            return;
        }
        self.first_audio_at.get_or_insert(now);
        self.samples = self.samples.saturating_add(samples.len());
        // `f32::max` drops a NaN operand, so a corrupt sample cannot poison the peak.
        self.peak = samples
            .iter()
            .fold(self.peak, |peak, sample| peak.max(sample.abs()));
    }

    /// Milliseconds from Begin to the first non-empty audio chunk, if any arrived. Measured
    /// when this worker dequeues the chunk, so it covers opening the microphone stream and the
    /// device's start-up latency plus any queueing, not the device timestamp.
    fn first_audio_ms(&self) -> Option<u128> {
        self.first_audio_at
            .map(|at| at.duration_since(self.begun_at).as_millis())
    }
}

fn accept_frame(history: &mut AudioHistory, vad: &mut dyn Vad, frame: &[f32]) {
    history.push(frame);
    vad.accept(frame);
}

/// Voice activity detector operations required by the local worker.
pub trait Vad {
    /// Feeds one exact 512-sample frame into the detector.
    fn accept(&mut self, frame: &[f32]);
    /// Closes buffered trailing speech.
    fn flush(&mut self);
    /// Clears detector state at an utterance boundary.
    fn reset(&mut self) -> anyhow::Result<()>;
    /// Takes all complete speech segments currently queued by the detector.
    fn drain(&mut self) -> anyhow::Result<Vec<VadSegment>>;
}

/// Offline recognition operation required by the local worker.
pub trait Recognizer {
    /// Decode-time silence floor for protecting speech onsets.
    fn onset_pad_samples(&self) -> usize {
        model_spec(AsrModel::ReazonSpeech).onset_pad_samples
    }

    /// Transcribes one 16 kHz mono speech segment.
    fn transcribe(&mut self, samples: &[f32]) -> Option<String>;
}

/// In-process Silero VAD and ReazonSpeech transcription engine.
pub struct LocalEngine {
    sink: AudioSink,
    events_rx: Receiver<EngineMsg>,
    events_tx: EventSender,
    done_rx: Receiver<()>,
    worker: Option<JoinHandle<()>>,
}

impl LocalEngine {
    /// Starts a worker thread that loads models and emits `Ready` when initialization finishes.
    pub fn start(
        models_dir: std::path::PathBuf,
        asr: AsrConfig,
        vad: VadConfig,
        hotwords_score: Option<f32>,
    ) -> anyhow::Result<Self> {
        let (sink, cmds) = engine::channel();
        let (events_tx, events_rx) = engine::event_channel(32);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let worker_sink = sink.clone();
        let worker_events = events_tx.clone();
        let failure_reporter = events_tx.clone();
        let tracing_dispatch = tracing::dispatcher::get_default(Clone::clone);
        let worker = thread::Builder::new()
            .name("local-engine".into())
            .spawn(move || {
                tracing::dispatcher::with_default(&tracing_dispatch, || {
                    let vad_models_dir = models_dir.clone();
                    let vad_config = vad.clone();
                    let failure_events = worker_events.clone();
                    run_worker(&failure_reporter, &done_tx, || {
                        let result = run_with_loaders(
                            cmds,
                            worker_events,
                            worker_sink,
                            vad,
                            asr.model,
                            move || {
                                build_vad(&vad_models_dir, &vad_config)
                                    .map(|detector| Box::new(detector) as Box<dyn Vad>)
                            },
                            move || {
                                build_recognizer_auto(&models_dir, &asr, hotwords_score)
                                    .map(|recognizer| Box::new(recognizer) as Box<dyn Recognizer>)
                            },
                        );
                        report_model_load_failure(&failure_events, result)
                    });
                });
            })
            .context("spawn local engine worker")?;

        Ok(Self {
            sink,
            events_rx,
            events_tx,
            done_rx,
            worker: Some(worker),
        })
    }
}

/// Runs the optional hotword setup/build path, degrading to the baseline builder on failure.
///
/// Invalid scores are configuration errors and are rejected before materialization. Filesystem
/// and recognizer-construction failures are optional-feature failures, so they are logged and the
/// baseline builder is used instead.
pub(crate) fn with_hotword_fallback<T, M, B, H>(
    hotwords_score: Option<f32>,
    materialize_hotwords: M,
    build_baseline: B,
    build_with_hotwords: H,
) -> anyhow::Result<T>
where
    M: FnOnce() -> anyhow::Result<HotwordSetup>,
    B: FnOnce() -> anyhow::Result<T>,
    H: FnOnce(HotwordSetup, f32) -> anyhow::Result<T>,
{
    let Some(score) = hotwords_score else {
        return build_baseline();
    };
    ensure!(
        score.is_finite() && score > 0.0,
        "hotwords score must be finite and greater than zero, got {score}"
    );

    let setup = match materialize_hotwords() {
        Ok(setup) => setup,
        Err(error) => {
            tracing::warn!(%error, "hotword setup failed; continuing without hotwords");
            return build_baseline();
        }
    };
    match build_with_hotwords(setup, score) {
        Ok(recognizer) => Ok(recognizer),
        Err(error) => {
            tracing::warn!(%error, "hotword recognizer build failed; continuing without hotwords");
            build_baseline()
        }
    }
}

impl Engine for LocalEngine {
    fn sink(&self) -> AudioSink {
        self.sink.clone()
    }

    fn events(&mut self) -> &mut Receiver<EngineMsg> {
        &mut self.events_rx
    }

    fn set_waker(&mut self, waker: Option<Waker>) {
        self.events_tx.set_waker(waker);
    }

    fn shutdown(mut self: Box<Self>) {
        let _ = self.sink.send(EngineCmd::Shutdown);
        join_workers(
            [(&mut self.worker, "local engine worker")],
            &self.done_rx,
            "local engine",
        );
    }
}

fn run_with_loaders<V, A>(
    cmds: Receiver<EngineCmd>,
    events: EventSender,
    sink: AudioSink,
    vad_config: VadConfig,
    asr_model: AsrModel,
    mut make_vad: V,
    mut make_asr: A,
) -> anyhow::Result<()>
where
    V: FnMut() -> anyhow::Result<Box<dyn Vad>> + 'static,
    A: FnMut() -> anyhow::Result<Box<dyn Recognizer>>,
{
    let started = Instant::now();
    let vad = make_vad().map_err(|error| model_load_error(VAD_MODEL_ID, error))?;
    let vad_load_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let asr = make_asr().map_err(|error| model_load_error(model_spec(asr_model).id, error))?;
    let asr_load_ms = started.elapsed().as_secs_f64() * 1_000.0 - vad_load_ms;
    tracing::info!(vad_load_ms, asr_load_ms, "local engine models loaded");
    events
        .send(EngineMsg::Ready)
        .context("send local-engine ready")?;
    let rebuild_vad =
        Box::new(move || make_vad().map_err(|error| model_load_error(VAD_MODEL_ID, error)));
    run_local_worker(cmds, events, sink, vad, asr, &vad_config, rebuild_vad)
}

#[derive(Debug)]
pub(crate) struct ModelLoadError {
    id: &'static str,
    error: anyhow::Error,
}

impl std::fmt::Display for ModelLoadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{:#}", self.error)
    }
}

impl std::error::Error for ModelLoadError {}

pub(crate) fn model_load_error(id: &'static str, error: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(ModelLoadError { id, error })
}

pub(crate) fn report_model_load_failure(
    events: &EventSender,
    result: anyhow::Result<()>,
) -> anyhow::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) => match error.downcast::<ModelLoadError>() {
            Ok(failure) => {
                let _ = events.send(EngineMsg::Disconnected {
                    reason: format!("{failure}"),
                    failed_model: Some(failure.id),
                });
                Ok(())
            }
            Err(error) => Err(error),
        },
    }
}

/// Runs the ordered local-engine decode loop until shutdown or channel closure.
pub fn run_local_worker(
    cmds: Receiver<EngineCmd>,
    events: EventSender,
    sink: AudioSink,
    mut vad: Box<dyn Vad>,
    mut asr: Box<dyn Recognizer>,
    vad_config: &VadConfig,
    mut make_vad: Box<dyn FnMut() -> anyhow::Result<Box<dyn Vad>>>,
) -> anyhow::Result<()> {
    let mut framer = Framer::new(512);
    let mut history = AudioHistory::new(vad_config.max_speech_s);
    let min_real_samples = usize::try_from(vad_config.min_speech_ms.saturating_mul(16))
        .context("minimum speech sample count exceeds address space")?;
    let mut last_segment_end = 0;
    let mut capture = CaptureStats::begin(Instant::now());
    let mut current = None;

    while let Ok(command) = cmds.recv() {
        match command {
            EngineCmd::Begin { gen } => {
                // The previous End was lost, so neither buffer was drained.
                if current.is_some() {
                    framer.reset();
                    reset_or_rebuild(&mut vad, make_vad.as_mut())?;
                }
                current = Some(gen);
                history.clear();
                last_segment_end = 0;
                capture = CaptureStats::begin(Instant::now());
            }
            EngineCmd::Audio(samples) if current.is_some() => {
                capture.record(&samples, Instant::now());
                framer.push(&samples, |frame| {
                    accept_frame(&mut history, vad.as_mut(), frame)
                });
                let vad_close_at = Instant::now();
                let segments = drain_and_transcribe(
                    vad.as_mut(),
                    asr.as_mut(),
                    &history,
                    &mut last_segment_end,
                    None,
                )?;
                let gen = current.expect("active generation checked above");
                for segment in segments {
                    tracing::debug!(mid_utterance = true, segments = 1, "local-engine final");
                    let dropped_chunks = sink.take_dropped();
                    events
                        .send(EngineMsg::Final {
                            gen,
                            terminal: false,
                            text: segment.text,
                            engine_latency_ms: Some(segment.engine_latency_ms),
                            vad_close_at,
                            asr_end_at: segment.asr_end_at,
                            dropped_chunks,
                        })
                        .context("send local-engine mid-utterance final")?;
                }
            }
            EngineCmd::Audio(_) => {
                tracing::trace!("dropping local-engine audio without an active generation");
            }
            EngineCmd::End { gen, pad_ms } if current == Some(gen) => {
                let pad_samples = usize::try_from(pad_ms.saturating_mul(16))
                    .context("silence pad sample count exceeds address space")?;
                let silence = vec![0.0; pad_samples];
                let mut feed = |frame: &[f32]| accept_frame(&mut history, vad.as_mut(), frame);
                framer.push(&silence, &mut feed);
                framer.flush_zero_padded(&mut feed);
                vad.flush();
                let vad_close_at = Instant::now();
                let segments = drain_and_transcribe(
                    vad.as_mut(),
                    asr.as_mut(),
                    &history,
                    &mut last_segment_end,
                    Some(RealAudioEnd {
                        end: capture.samples,
                        min_samples: min_real_samples,
                    }),
                )?;
                let asr_end_at = Instant::now();
                let segment_count = segments.len();
                let text = segments
                    .into_iter()
                    .map(|segment| segment.text)
                    .collect::<String>();
                tracing::debug!(
                    mid_utterance = false,
                    segments = segment_count,
                    "local-engine final"
                );
                // Info, not debug: the default filter drops debug, and these numbers are what
                // tells a late or silent microphone from a VAD rejection when nothing was heard.
                tracing::info!(
                    segments = segment_count,
                    received_samples = capture.samples,
                    first_audio_ms = ?capture.first_audio_ms(),
                    peak = format_args!("{:.4}", capture.peak),
                    "local-engine capture"
                );
                let dropped_chunks = sink.take_dropped();
                events
                    .send(EngineMsg::Final {
                        gen,
                        terminal: true,
                        text,
                        engine_latency_ms: Some(
                            asr_end_at.duration_since(vad_close_at).as_secs_f64() * 1_000.0,
                        ),
                        vad_close_at,
                        asr_end_at,
                        dropped_chunks,
                    })
                    .context("send local-engine final")?;
                reset_or_rebuild(&mut vad, make_vad.as_mut())?;
                current = None;
                history.clear();
                last_segment_end = 0;
                capture = CaptureStats::begin(Instant::now());
            }
            EngineCmd::End { .. } => {
                tracing::debug!("ignoring stale local-engine end command");
            }
            EngineCmd::Cancel { .. } => {
                current = None;
                framer.reset();
                reset_or_rebuild(&mut vad, make_vad.as_mut())?;
                history.clear();
                last_segment_end = 0;
                capture = CaptureStats::begin(Instant::now());
                let _ = sink.take_dropped();
            }
            EngineCmd::Shutdown => return Ok(()),
        }
    }
    Ok(())
}

/// Where real audio ends in the detector stream once the End silence pad has been appended.
struct RealAudioEnd {
    end: usize,
    /// Segments with fewer real (pre-pad) samples than this are dropped undecoded: the decoder
    /// hallucinates short words (はい, あっ) on a segment that is mostly the silence pad.
    min_samples: usize,
}

struct DecodedSegment {
    text: String,
    engine_latency_ms: f64,
    asr_end_at: Instant,
}

fn drain_and_transcribe(
    vad: &mut dyn Vad,
    asr: &mut dyn Recognizer,
    history: &AudioHistory,
    last_segment_end: &mut usize,
    real_audio_end: Option<RealAudioEnd>,
) -> anyhow::Result<Vec<DecodedSegment>> {
    let mut decoded = Vec::new();
    for segment in vad.drain()? {
        let segment_ms = segment.samples.len() as f64 / 16.0;
        if let Some(real) = &real_audio_end {
            let segment_end = segment.start.saturating_add(segment.samples.len());
            let real_samples = segment_end.min(real.end).saturating_sub(segment.start);
            if real_samples < real.min_samples {
                let real_ms = real_samples as f64 / 16.0;
                tracing::debug!(segment_ms, real_ms, "dropping pad-dominated end segment");
                continue;
            }
        }
        let want_start = segment
            .start
            .saturating_sub(PREROLL_SAMPLES)
            .max(*last_segment_end)
            .max(history.base());
        let preroll_samples = segment.start.saturating_sub(want_start);
        let onset_pad_samples = asr.onset_pad_samples().saturating_sub(preroll_samples);
        let mut decode_samples = Vec::with_capacity(
            onset_pad_samples
                .saturating_add(preroll_samples)
                .saturating_add(segment.samples.len()),
        );
        decode_samples.resize(onset_pad_samples, 0.0);
        if want_start < segment.start {
            history.append_range(want_start, segment.start, &mut decode_samples)?;
        }
        decode_samples.extend_from_slice(&segment.samples);
        *last_segment_end = segment.start.saturating_add(segment.samples.len());
        let preroll_ms = preroll_samples as f64 / 16.0;
        let onset_pad_ms = onset_pad_samples as f64 / 16.0;
        let decode_started = Instant::now();
        if let Some(text) = asr.transcribe(&decode_samples) {
            let asr_end_at = Instant::now();
            tracing::debug!(segment_ms, preroll_ms, onset_pad_ms, "decoded VAD segment");
            if !text.is_empty() {
                decoded.push(DecodedSegment {
                    text,
                    engine_latency_ms: asr_end_at.duration_since(decode_started).as_secs_f64()
                        * 1_000.0,
                    asr_end_at,
                });
            }
        } else {
            tracing::warn!("local recognizer returned no result for VAD segment");
        }
    }
    Ok(decoded)
}

fn reset_or_rebuild(
    vad: &mut Box<dyn Vad>,
    make_vad: &mut dyn FnMut() -> anyhow::Result<Box<dyn Vad>>,
) -> anyhow::Result<()> {
    if let Err(error) = vad.reset() {
        tracing::warn!(%error, "VAD reset failed; rebuilding detector");
        *vad = make_vad()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::panic::AssertUnwindSafe;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use kikigaki_core::engine::{self, EngineCmd, EngineMsg};
    use kikigaki_core::models::VAD_MODEL_ID;

    use super::{
        drain_and_transcribe, report_model_load_failure, run_local_worker, run_with_loaders,
        with_hotword_fallback, AudioHistory, CaptureStats, Recognizer, Vad, VadSegment,
    };

    #[test]
    fn hotword_setup_failure_warns_and_selects_baseline_config() {
        let models_dir = std::path::Path::new("/models");
        let asr = kikigaki_core::config::AsrConfig {
            model: kikigaki_core::config::AsrModel::ReazonSpeech,
            ..Default::default()
        };
        let expected = crate::sherpa::recognizer_config(models_dir, &asr, None).unwrap();

        let (actual, warning) = crate::test_support::capture_warnings(|| {
            with_hotword_fallback(
                Some(3.0),
                || anyhow::bail!("injected materialization failure"),
                || crate::sherpa::recognizer_config(models_dir, &asr, None),
                |setup, score| {
                    crate::sherpa::recognizer_config(
                        models_dir,
                        &asr,
                        Some((&setup.hotwords_file, score, &setup.bpe_vocab)),
                    )
                },
            )
        });
        let actual = actual.unwrap();

        assert_eq!(format!("{actual:#?}"), format!("{expected:#?}"));
        assert!(
            warning.contains("injected materialization failure"),
            "{warning:?}"
        );
        assert!(warning.contains("without hotwords"), "{warning:?}");
    }

    struct FakeVad {
        every: usize,
        accepted: usize,
        pending: Vec<VadSegment>,
        fail_reset: Arc<AtomicBool>,
    }

    impl FakeVad {
        fn new(every: usize, fail_reset: Arc<AtomicBool>) -> Self {
            Self {
                every,
                accepted: 0,
                pending: Vec::new(),
                fail_reset,
            }
        }
    }

    impl Vad for FakeVad {
        fn accept(&mut self, frame: &[f32]) {
            self.accepted += 1;
            if self.accepted.is_multiple_of(self.every) {
                self.pending.push(VadSegment {
                    start: (self.accepted - 1) * frame.len(),
                    samples: frame.to_vec(),
                });
            }
        }

        fn flush(&mut self) {}

        fn reset(&mut self) -> anyhow::Result<()> {
            self.accepted = 0;
            self.pending.clear();
            if self.fail_reset.swap(false, Ordering::SeqCst) {
                anyhow::bail!("forced reset failure");
            }
            Ok(())
        }

        fn drain(&mut self) -> anyhow::Result<Vec<VadSegment>> {
            Ok(std::mem::take(&mut self.pending))
        }
    }

    struct OffsetVad {
        pending: Vec<VadSegment>,
        wait_for_reset: bool,
    }

    impl Vad for OffsetVad {
        fn accept(&mut self, _frame: &[f32]) {}

        fn flush(&mut self) {}

        fn reset(&mut self) -> anyhow::Result<()> {
            self.wait_for_reset = false;
            Ok(())
        }

        fn drain(&mut self) -> anyhow::Result<Vec<VadSegment>> {
            if self.wait_for_reset {
                Ok(Vec::new())
            } else {
                Ok(std::mem::take(&mut self.pending))
            }
        }
    }

    struct CapturingRecognizer(Arc<Mutex<Vec<Vec<f32>>>>);

    impl Recognizer for CapturingRecognizer {
        fn transcribe(&mut self, samples: &[f32]) -> Option<String> {
            self.0.lock().unwrap().push(samples.to_vec());
            Some("seg".into())
        }
    }

    struct FakeRecognizer;

    impl Recognizer for FakeRecognizer {
        fn transcribe(&mut self, _samples: &[f32]) -> Option<String> {
            Some("seg".into())
        }
    }

    struct EmptyRecognizer;

    impl Recognizer for EmptyRecognizer {
        fn transcribe(&mut self, _samples: &[f32]) -> Option<String> {
            None
        }
    }

    struct FlushVad {
        inner: FakeVad,
    }

    impl Vad for FlushVad {
        fn accept(&mut self, frame: &[f32]) {
            self.inner.accept(frame);
        }

        fn flush(&mut self) {
            // A trailing segment over all real audio, so the End filter keeps it.
            self.inner.pending.push(VadSegment {
                start: 0,
                samples: vec![0.0; self.inner.accepted * 512],
            });
        }

        fn reset(&mut self) -> anyhow::Result<()> {
            self.inner.reset()
        }

        fn drain(&mut self) -> anyhow::Result<Vec<VadSegment>> {
            self.inner.drain()
        }
    }

    fn captured_segments(
        vad: OffsetVad,
        commands: impl IntoIterator<Item = EngineCmd>,
    ) -> Vec<Vec<f32>> {
        let (sink, cmds) = engine::channel();
        for command in commands {
            sink.send(command).unwrap();
        }
        sink.send(EngineCmd::Shutdown).unwrap();
        let (events_tx, _events_rx) = engine::event_channel(8);
        let captured = Arc::new(Mutex::new(Vec::new()));
        run_local_worker(
            cmds,
            events_tx,
            sink,
            Box::new(vad),
            Box::new(CapturingRecognizer(Arc::clone(&captured))),
            &kikigaki_core::config::VadConfig::default(),
            Box::new(|| Ok(Box::new(FakeVad::new(1, Arc::new(AtomicBool::new(false)))))),
        )
        .unwrap();
        Arc::try_unwrap(captured).unwrap().into_inner().unwrap()
    }

    struct EndVad(OffsetVad);

    impl Vad for EndVad {
        fn accept(&mut self, _frame: &[f32]) {}
        fn flush(&mut self) {
            self.0.wait_for_reset = false;
        }
        fn reset(&mut self) -> anyhow::Result<()> {
            self.0.pending.clear();
            Ok(())
        }
        fn drain(&mut self) -> anyhow::Result<Vec<VadSegment>> {
            self.0.drain()
        }
    }

    fn end_segments(ranges: &[(usize, usize)], audio_end: usize, expected_calls: usize) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let events = run_with_fakes(
            Box::new(EndVad(OffsetVad {
                pending: ranges
                    .iter()
                    .map(|&(start, len)| VadSegment {
                        start,
                        samples: vec![0.5; len],
                    })
                    .collect(),
                wait_for_reset: true,
            })),
            Box::new(CapturingRecognizer(Arc::clone(&captured))),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![0.5; audio_end]),
                EngineCmd::End {
                    gen: 1,
                    pad_ms: 500,
                },
            ],
        );
        assert_eq!(captured.lock().unwrap().len(), expected_calls);
        assert_eq!(
            final_text_and_gen(&events),
            (1, "seg".repeat(expected_calls))
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn end_drops_segment_with_only_100_ms_real_audio() {
        end_segments(&[(14_400, 8_000)], 16_000, 0);
    }

    #[test]
    fn end_keeps_segment_with_250_ms_real_audio_including_framer_carry() {
        // 16,000 is not frame aligned: the last 128 real samples remain in the framer.
        end_segments(&[(12_000, 8_000)], 16_000, 1);
    }

    #[test]
    fn end_keeps_segment_fully_before_audio_end() {
        end_segments(&[(8_000, 4_000)], 16_000, 1);
    }

    #[test]
    fn end_keeps_only_real_segment_before_pad_dominated_segment() {
        end_segments(&[(8_000, 4_000), (14_400, 8_000)], 16_000, 1);
    }

    #[test]
    fn mid_utterance_keeps_150_ms_segment() {
        let captured = captured_segments(
            OffsetVad {
                pending: vec![VadSegment {
                    start: 8_000,
                    samples: vec![0.5; 2_400],
                }],
                wait_for_reset: false,
            },
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![0.5; 16_000]),
            ],
        );
        assert_eq!(captured.len(), 1);
    }

    #[test]
    fn segment_gets_one_second_of_preroll() {
        let history: Vec<f32> = (0..32_768).map(|sample| sample as f32).collect();
        let segment_samples = vec![-1.0; 8_000];
        let captured = captured_segments(
            OffsetVad {
                pending: vec![VadSegment {
                    start: 24_000,
                    samples: segment_samples.clone(),
                }],
                wait_for_reset: false,
            },
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(history.clone()),
            ],
        );

        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].len(), 16_000 + segment_samples.len());
        assert_eq!(&captured[0][..16_000], &history[8_000..24_000]);
        assert_eq!(&captured[0][16_000..], segment_samples);
    }

    #[test]
    fn haas_short_preroll_has_no_synthetic_onset_padding() {
        struct HaasRecognizer(CapturingRecognizer);
        impl Recognizer for HaasRecognizer {
            fn onset_pad_samples(&self) -> usize {
                crate::sherpa::model_spec(kikigaki_core::config::AsrModel::Haas).onset_pad_samples
            }
            fn transcribe(&mut self, samples: &[f32]) -> Option<String> {
                self.0.transcribe(samples)
            }
        }
        let mut history = AudioHistory::new(20.0);
        history.push(&vec![1.0; 1_600]);
        let segment = vec![-1.0; 8_000];
        let mut vad = OffsetVad {
            pending: vec![VadSegment {
                start: 1_600,
                samples: segment.clone(),
            }],
            wait_for_reset: false,
        };
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut recognizer = HaasRecognizer(CapturingRecognizer(Arc::clone(&captured)));
        drain_and_transcribe(&mut vad, &mut recognizer, &history, &mut 0, None).unwrap();
        let captured = captured.lock().unwrap();
        assert_eq!(captured[0].len(), 9_600);
        assert_eq!(&captured[0][..1_600], &vec![1.0; 1_600]);
        assert_eq!(&captured[0][1_600..], segment);
    }

    #[test]
    fn short_preroll_is_zero_padded_to_onset_floor() {
        let history: Vec<f32> = (1..=8_192).map(|sample| sample as f32).collect();
        let segment_samples = vec![-1.0; 8_000];
        let captured = captured_segments(
            OffsetVad {
                pending: vec![VadSegment {
                    start: 1_600,
                    samples: segment_samples.clone(),
                }],
                wait_for_reset: false,
            },
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(history.clone()),
            ],
        );

        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].len(), 6_400 + segment_samples.len());
        assert!(captured[0][..4_800].iter().all(|sample| *sample == 0.0));
        assert_eq!(&captured[0][4_800..6_400], &history[..1_600]);
        assert_eq!(&captured[0][6_400..], segment_samples);
    }

    #[test]
    fn preroll_is_clamped_to_history_base() {
        let mut history = AudioHistory::new(0.0);
        let samples: Vec<f32> = (1..=history.max_samples + 8_000)
            .map(|sample| sample as f32)
            .collect();
        history.push(&samples);
        assert_eq!(history.base(), 8_000);

        let segment_samples = vec![-1.0; 8_000];
        let mut vad = OffsetVad {
            pending: vec![VadSegment {
                start: 12_000,
                samples: segment_samples.clone(),
            }],
            wait_for_reset: false,
        };
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut recognizer = CapturingRecognizer(Arc::clone(&captured));
        let mut last_segment_end = 0;
        drain_and_transcribe(
            &mut vad,
            &mut recognizer,
            &history,
            &mut last_segment_end,
            None,
        )
        .unwrap();
        let captured = captured.lock().unwrap();

        assert_eq!(captured[0].len(), 6_400 + segment_samples.len());
        assert!(captured[0][..2_400].iter().all(|sample| *sample == 0.0));
        assert_eq!(&captured[0][2_400..6_400], &samples[8_000..12_000]);
        assert_eq!(&captured[0][6_400..], segment_samples);
    }

    #[test]
    fn second_segment_preroll_stops_at_previous_segment_end() {
        let history: Vec<f32> = (0..20_480).map(|sample| sample as f32).collect();
        let second_samples = vec![-2.0; 4_000];
        let captured = captured_segments(
            OffsetVad {
                pending: vec![
                    VadSegment {
                        start: 4_000,
                        samples: vec![-1.0; 4_000],
                    },
                    VadSegment {
                        start: 12_000,
                        samples: second_samples.clone(),
                    },
                ],
                wait_for_reset: false,
            },
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(history.clone()),
            ],
        );

        assert_eq!(captured.len(), 2);
        assert_eq!(captured[1].len(), 6_400 + second_samples.len());
        assert!(captured[1][..2_400].iter().all(|sample| *sample == 0.0));
        assert_eq!(&captured[1][2_400..6_400], &history[8_000..12_000]);
        assert_eq!(&captured[1][6_400..], second_samples);
    }

    #[test]
    fn cancel_then_begin_clears_preroll_history() {
        let segment_samples = vec![-1.0; 1_000];
        let captured = captured_segments(
            OffsetVad {
                pending: vec![VadSegment {
                    start: 3_200,
                    samples: segment_samples.clone(),
                }],
                wait_for_reset: true,
            },
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![1.0; 4_096]),
                EngineCmd::Cancel { gen: 1 },
                EngineCmd::Begin { gen: 2 },
                EngineCmd::Audio(vec![2.0; 4_096]),
            ],
        );

        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].len(), 6_400 + segment_samples.len());
        assert!(captured[0][..3_200].iter().all(|sample| *sample == 0.0));
        assert!(captured[0][3_200..6_400]
            .iter()
            .all(|sample| *sample == 2.0));
        assert_eq!(&captured[0][6_400..], segment_samples);
    }

    fn run(
        every: usize,
        fail_reset: Arc<AtomicBool>,
        factory_calls: Arc<AtomicUsize>,
        commands: impl IntoIterator<Item = EngineCmd>,
    ) -> Receiver<EngineMsg> {
        let (sink, cmds) = engine::channel();
        for command in commands {
            sink.send(command).unwrap();
        }
        sink.send(EngineCmd::Shutdown).unwrap();
        let (events_tx, events_rx) = engine::event_channel(8);
        let factory_fail_reset = Arc::clone(&fail_reset);
        run_local_worker(
            cmds,
            events_tx,
            sink,
            Box::new(FakeVad::new(every, fail_reset)),
            Box::new(FakeRecognizer),
            &kikigaki_core::config::VadConfig::default(),
            Box::new(move || {
                factory_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(FakeVad::new(
                    every,
                    Arc::clone(&factory_fail_reset),
                )))
            }),
        )
        .unwrap();
        events_rx
    }

    fn run_with_fakes(
        vad: Box<dyn Vad>,
        recognizer: Box<dyn Recognizer>,
        commands: impl IntoIterator<Item = EngineCmd>,
    ) -> Receiver<EngineMsg> {
        let (sink, cmds) = engine::channel();
        for command in commands {
            sink.send(command).unwrap();
        }
        sink.send(EngineCmd::Shutdown).unwrap();
        let (events_tx, events_rx) = engine::event_channel(8);
        run_local_worker(
            cmds,
            events_tx,
            sink,
            vad,
            recognizer,
            &kikigaki_core::config::VadConfig::default(),
            Box::new(|| Ok(Box::new(FakeVad::new(1, Arc::new(AtomicBool::new(false)))))),
        )
        .unwrap();
        events_rx
    }

    fn final_text_and_gen(events: &Receiver<EngineMsg>) -> (u64, String) {
        let (gen, text, _) = next_final(events);
        (gen, text)
    }

    fn next_final(events: &Receiver<EngineMsg>) -> (u64, String, bool) {
        match events.recv().unwrap() {
            EngineMsg::Final {
                gen,
                text,
                terminal,
                ..
            } => (gen, text, terminal),
            message => panic!("expected final, got {message:?}"),
        }
    }

    #[test]
    fn segments_during_audio_are_emitted_as_finals_before_end() {
        let events = run(
            1,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![0.5; 512 * 2]),
                EngineCmd::Audio(vec![0.5; 512]),
                EngineCmd::End { gen: 1, pad_ms: 0 },
            ],
        );
        for _ in 0..3 {
            assert_eq!(next_final(&events), (1, "seg".into(), false));
        }
        assert_eq!(next_final(&events), (1, String::new(), true));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn three_segments_produce_three_finals_and_one_empty_end_final() {
        let events = run(
            1,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![0.5; 512 * 3]),
                EngineCmd::End { gen: 1, pad_ms: 0 },
            ],
        );
        assert_eq!(final_text_and_gen(&events), (1, "seg".into()));
        assert_eq!(final_text_and_gen(&events), (1, "seg".into()));
        assert_eq!(final_text_and_gen(&events), (1, "seg".into()));
        assert_eq!(final_text_and_gen(&events), (1, String::new()));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn end_final_contains_only_trailing_segments() {
        let events = run_with_fakes(
            Box::new(FlushVad {
                inner: FakeVad::new(16, Arc::new(AtomicBool::new(false))),
            }),
            Box::new(FakeRecognizer),
            [
                EngineCmd::Begin { gen: 1 },
                // 512 ms of real audio, well above the End filter's min_speech_ms.
                EngineCmd::Audio(vec![0.5; 16 * 512]),
                EngineCmd::End { gen: 1, pad_ms: 0 },
            ],
        );
        assert_eq!(next_final(&events), (1, "seg".into(), false));
        assert_eq!(next_final(&events), (1, "seg".into(), true));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn diagnostics_exclude_dictation() {
        const SENTINEL: &str = "synthetic_dictation_8f2b6d91";
        struct SentinelRecognizer;
        impl Recognizer for SentinelRecognizer {
            fn transcribe(&mut self, _: &[f32]) -> Option<String> {
                Some(SENTINEL.into())
            }
        }

        let (events, diagnostics) = crate::test_support::capture_events(
            |_| true,
            || {
                run_with_fakes(
                    Box::new(FlushVad {
                        inner: FakeVad::new(16, Arc::new(AtomicBool::new(false))),
                    }),
                    Box::new(SentinelRecognizer),
                    [
                        EngineCmd::Begin { gen: 1 },
                        EngineCmd::Audio(vec![0.5; 16 * 512]),
                        EngineCmd::End { gen: 1, pad_ms: 0 },
                    ],
                )
            },
        );

        assert_eq!(next_final(&events), (1, SENTINEL.into(), false));
        assert_eq!(next_final(&events), (1, SENTINEL.into(), true));
        assert_eq!(diagnostics.matches("decoded VAD segment").count(), 2);
        assert!(diagnostics.contains("mid_utterance=true"));
        assert!(diagnostics.contains("mid_utterance=false"));
        assert!(!diagnostics.contains(SENTINEL), "{diagnostics}");
    }

    #[test]
    fn empty_recognizer_result_mid_utterance_is_not_emitted() {
        let events = run_with_fakes(
            Box::new(FakeVad::new(1, Arc::new(AtomicBool::new(false)))),
            Box::new(EmptyRecognizer),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![0.5; 512]),
                EngineCmd::End { gen: 1, pad_ms: 0 },
            ],
        );
        assert_eq!(final_text_and_gen(&events), (1, String::new()));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn capture_stats_report_nothing_received_before_any_audio() {
        let begun = Instant::now();
        let stats = CaptureStats::begin(begun);

        assert_eq!(stats.samples, 0);
        assert_eq!(stats.first_audio_ms(), None);
        assert_eq!(stats.peak, 0.0);
    }

    #[test]
    fn capture_stats_time_the_first_chunk_and_count_every_sample() {
        let begun = Instant::now();
        let mut stats = CaptureStats::begin(begun);

        stats.record(&[0.0, 0.0], begun + Duration::from_millis(180));
        stats.record(&[0.0; 3], begun + Duration::from_millis(900));

        assert_eq!(stats.samples, 5);
        assert_eq!(stats.first_audio_ms(), Some(180));
    }

    #[test]
    fn capture_stats_peak_is_the_largest_magnitude_of_either_sign() {
        let begun = Instant::now();
        let mut stats = CaptureStats::begin(begun);

        stats.record(&[0.1, -0.6, 0.3], begun);
        stats.record(&[0.2, f32::NAN], begun);

        assert_eq!(stats.peak, 0.6);
    }

    #[test]
    fn capture_stats_peak_stays_zero_for_nan_only_audio() {
        let begun = Instant::now();
        let mut stats = CaptureStats::begin(begun);

        stats.record(&[f32::NAN, f32::NAN], begun);

        assert_eq!(stats.samples, 2);
        assert_eq!(stats.peak, 0.0);
    }

    #[test]
    fn capture_stats_ignore_empty_chunks_when_timing_first_audio() {
        let begun = Instant::now();
        let mut stats = CaptureStats::begin(begun);

        stats.record(&[], begun + Duration::from_millis(50));
        stats.record(&[0.5], begun + Duration::from_millis(70));

        assert_eq!(stats.first_audio_ms(), Some(70));
    }

    #[test]
    fn zero_segments_produce_one_empty_final() {
        let events = run(
            10,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![0.0; 512]),
                EngineCmd::End { gen: 1, pad_ms: 0 },
            ],
        );
        assert_eq!(final_text_and_gen(&events), (1, String::new()));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn cancel_then_begin_keeps_only_second_utterance() {
        let events = run(
            1,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![0.1; 256]),
                EngineCmd::Cancel { gen: 1 },
                EngineCmd::Begin { gen: 2 },
                EngineCmd::Audio(vec![0.2; 512 * 2]),
                EngineCmd::End { gen: 2, pad_ms: 0 },
            ],
        );
        assert_eq!(final_text_and_gen(&events), (2, "seg".into()));
        assert_eq!(final_text_and_gen(&events), (2, "seg".into()));
        assert_eq!(final_text_and_gen(&events), (2, String::new()));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn vad_factory_runs_only_after_reset_failure() {
        let normal_calls = Arc::new(AtomicUsize::new(0));
        let events = run(
            1,
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&normal_calls),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::End { gen: 1, pad_ms: 0 },
            ],
        );
        let _ = final_text_and_gen(&events);
        assert_eq!(normal_calls.load(Ordering::SeqCst), 0);

        let failed_calls = Arc::new(AtomicUsize::new(0));
        let events = run(
            1,
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&failed_calls),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::End { gen: 1, pad_ms: 0 },
            ],
        );
        let _ = final_text_and_gen(&events);
        assert_eq!(failed_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn every_model_load_site_reports_a_structured_model_id() {
        fn failure_reason(
            asr_model: kikigaki_core::config::AsrModel,
            commands: Vec<EngineCmd>,
            make_vad: impl FnMut() -> anyhow::Result<Box<dyn Vad>> + Send + 'static,
            make_asr: impl FnMut() -> anyhow::Result<Box<dyn Recognizer>> + Send + 'static,
        ) -> (String, Option<&'static str>) {
            let (sink, cmds) = engine::channel();
            for command in commands {
                sink.send(command).unwrap();
            }
            let (events_tx, events_rx) = engine::event_channel(8);
            let worker_events = events_tx.clone();
            let (done_tx, done_rx) = mpsc::sync_channel(1);
            kikigaki_core::engine::run_worker(
                &events_tx,
                &done_tx,
                AssertUnwindSafe(|| {
                    let result = run_with_loaders(
                        cmds,
                        worker_events,
                        sink,
                        kikigaki_core::config::VadConfig::default(),
                        asr_model,
                        make_vad,
                        make_asr,
                    );
                    report_model_load_failure(&events_tx, result)
                }),
            );
            done_rx.recv().unwrap();
            events_rx
                .try_iter()
                .find_map(|message| match message {
                    EngineMsg::Disconnected {
                        reason,
                        failed_model,
                    } => Some((reason, failed_model)),
                    _ => None,
                })
                .expect("worker should emit a disconnect reason")
        }

        let initial_vad = failure_reason(
            kikigaki_core::config::AsrModel::ReazonSpeech,
            Vec::new(),
            || anyhow::bail!("bad initial VAD"),
            || Ok(Box::new(FakeRecognizer)),
        );
        assert!(initial_vad.0.contains("bad initial VAD"), "{initial_vad:?}");
        assert_eq!(initial_vad.1, Some(VAD_MODEL_ID));

        let recognizer = failure_reason(
            kikigaki_core::config::AsrModel::ReazonSpeech,
            Vec::new(),
            || Ok(Box::new(FakeVad::new(1, Arc::new(AtomicBool::new(false))))),
            || anyhow::bail!("bad recognizer"),
        );
        assert!(recognizer.0.contains("bad recognizer"), "{recognizer:?}");
        assert_eq!(
            recognizer.1,
            Some(crate::sherpa::model_spec(kikigaki_core::config::AsrModel::ReazonSpeech).id)
        );

        let haas = failure_reason(
            kikigaki_core::config::AsrModel::Haas,
            Vec::new(),
            || Ok(Box::new(FakeVad::new(1, Arc::new(AtomicBool::new(false))))),
            || anyhow::bail!("bad Haas recognizer"),
        );
        assert!(haas.0.contains("bad Haas recognizer"));
        assert_eq!(
            haas.1,
            Some(crate::sherpa::model_spec(kikigaki_core::config::AsrModel::Haas).id)
        );

        let vad_loads = Arc::new(AtomicUsize::new(0));
        let rebuild_loads = Arc::clone(&vad_loads);
        let rebuild = failure_reason(
            kikigaki_core::config::AsrModel::ReazonSpeech,
            vec![
                EngineCmd::Begin { gen: 7 },
                EngineCmd::End { gen: 7, pad_ms: 0 },
            ],
            move || {
                if rebuild_loads.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(Box::new(FakeVad::new(1, Arc::new(AtomicBool::new(true)))))
                } else {
                    anyhow::bail!("bad rebuilt VAD")
                }
            },
            || Ok(Box::new(FakeRecognizer)),
        );
        assert!(rebuild.0.contains("bad rebuilt VAD"), "{rebuild:?}");
        assert_eq!(rebuild.1, Some(VAD_MODEL_ID));
    }

    #[test]
    fn begin_after_a_lost_end_resets_the_detector() {
        let events = run(
            20,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(vec![0.1; 512 * 19]),
                // End { gen: 1 } was dropped by a full queue.
                EngineCmd::Begin { gen: 2 },
                EngineCmd::Audio(vec![0.2; 512]),
                EngineCmd::End { gen: 2, pad_ms: 0 },
            ],
        );
        assert_eq!(next_final(&events), (2, String::new(), true));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn segment_longer_than_max_speech_keeps_its_preroll() {
        let history: Vec<f32> = (0..272_000).map(|sample| sample as f32).collect(); // 17 s
        let segment = vec![-1.0; 250_000]; // 15.6 s, over the default 12 s
        let captured = captured_segments(
            OffsetVad {
                pending: vec![VadSegment {
                    start: 17_000,
                    samples: segment.clone(),
                }],
                wait_for_reset: false,
            },
            [
                EngineCmd::Begin { gen: 1 },
                EngineCmd::Audio(history.clone()),
            ],
        );
        assert_eq!(captured[0].len(), 16_000 + segment.len());
        assert_eq!(&captured[0][..16_000], &history[1_000..17_000]);
    }
}
