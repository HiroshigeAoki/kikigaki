use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::engine::{join_workers, EngineMsg, SinkError, Waker};
use crate::protocol;
use crate::punct::nfkc;
use crate::replace::{ReplaceFile, Rules};
use crate::text::{strip_engine_punct, strip_trailing_period};

/// Adds punctuation to transcription text.
pub trait Punctuator: Send {
    /// Whether the model is already in memory, independent of its files.
    fn is_loaded(&self) -> bool {
        true
    }

    /// Returns punctuated text or an error that leaves the pipeline input unchanged.
    fn punctuate(&mut self, text: &str) -> anyhow::Result<String>;
}

/// Punctuator that returns its input unchanged.
pub struct NoopPunctuator;

impl Punctuator for NoopPunctuator {
    fn is_loaded(&self) -> bool {
        false
    }

    fn punctuate(&mut self, text: &str) -> anyhow::Result<String> {
        Ok(text.to_owned())
    }
}

type PunctuatorLoader = Box<dyn FnMut() -> anyhow::Result<Option<Box<dyn Punctuator>>> + Send>;

/// Retries while files are absent and caches a successful load.
/// A load failure warns once and disables loading for this process.
pub struct LazyPunctuator {
    loader: PunctuatorLoader,
    loaded: Option<Box<dyn Punctuator>>,
    failed: bool,
}

impl LazyPunctuator {
    /// Defers loading until punctuation is requested.
    pub fn new(loader: PunctuatorLoader) -> Self {
        Self {
            loader,
            loaded: None,
            failed: false,
        }
    }
}

impl Punctuator for LazyPunctuator {
    fn is_loaded(&self) -> bool {
        self.loaded.is_some()
    }

    fn punctuate(&mut self, text: &str) -> anyhow::Result<String> {
        if self.failed {
            return Ok(text.to_owned());
        }
        if self.loaded.is_none() {
            match (self.loader)() {
                Ok(Some(punctuator)) => self.loaded = Some(punctuator),
                Ok(None) => return Ok(text.to_owned()),
                Err(error) => {
                    tracing::warn!(%error, "punctuator load failed; keeping unpunctuated text until the app restarts");
                    self.failed = true;
                    return Ok(text.to_owned());
                }
            }
        }
        self.loaded
            .as_mut()
            .expect("loaded punctuator")
            .punctuate(text)
    }
}

/// Both files must be present before the runtime loader can try Mojicast.
pub fn mojicast_files_present(models_dir: &std::path::Path) -> bool {
    let dir = models_dir.join("mojicast-punct");
    dir.join("punct_bert.int8.onnx").is_file() && dir.join("vocab.txt").is_file()
}

/// Loads installed mojicast eagerly, or waits for both model files before trying the loader.
/// Eager load failures are propagated. Missing files are checked again on each request;
/// a deferred load failure with both files still present disables retries.
pub fn optional_mojicast_punctuator(
    models_dir: std::path::PathBuf,
    mut loader: impl FnMut() -> anyhow::Result<Box<dyn Punctuator>> + Send + 'static,
) -> anyhow::Result<Box<dyn Punctuator>> {
    if mojicast_files_present(&models_dir) {
        return loader();
    }
    Ok(Box::new(LazyPunctuator::new(Box::new(move || {
        if !mojicast_files_present(&models_dir) {
            return Ok(None);
        }
        match loader() {
            Err(_) if !mojicast_files_present(&models_dir) => Ok(None),
            result => result.map(Some),
        }
    }))))
}

/// Runtime text processing choices for one engine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PostprocessSettings {
    /// Whether to run the local punctuator.
    pub local_punct: bool,
    /// Whether to remove one trailing Japanese or ASCII period.
    pub strip_trailing_period: bool,
    /// Whether to strip engine-generated punctuation and whitespace outside ASCII words
    /// after normalization and replacement, before local punctuation.
    pub strip_engine_punct: bool,
}

/// Ordered normalization, replacement, punctuation, and trailing-period processing.
pub struct Pipeline {
    /// Hot-reloaded replacement dictionary.
    pub replace: ReplaceFile,
    /// Punctuation implementation owned by this pipeline.
    pub punctuator: Box<dyn Punctuator>,
    /// Runtime text processing settings.
    pub settings: PostprocessSettings,
    builtin: Arc<Rules>,
    builtin_enabled: bool,
    learned: Arc<Rules>,
    effective: Arc<Rules>,
    effective_replace_generation: u64,
}

/// Text and elapsed time produced by one pipeline run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Processed {
    /// Fully processed transcription text.
    pub text: String,
    /// Wall-clock pipeline duration in milliseconds.
    pub postprocess_ms: u64,
}

impl Pipeline {
    /// Constructs a pipeline and its initial effective-rule cache.
    pub fn new(
        replace: ReplaceFile,
        punctuator: Box<dyn Punctuator>,
        settings: PostprocessSettings,
        builtin: Arc<Rules>,
        builtin_enabled: bool,
        learned: Arc<Rules>,
    ) -> Self {
        let effective_replace_generation = replace.generation();
        let mut pipeline = Self {
            replace,
            punctuator,
            settings,
            builtin,
            builtin_enabled,
            learned,
            effective: Arc::new(Rules::default()),
            effective_replace_generation,
        };
        pipeline.rebuild_effective();
        pipeline
    }

    /// Replaces the learned overlay and immediately rebuilds the effective-rule cache.
    pub fn set_learned(&mut self, learned: Arc<Rules>) {
        self.learned = learned;
        self.rebuild_effective();
    }

    /// Enables or disables the builtin dictionary and rebuilds only on change.
    pub fn set_builtin_enabled(&mut self, enabled: bool) {
        if self.builtin_enabled == enabled {
            return;
        }
        self.builtin_enabled = enabled;
        self.rebuild_effective();
    }

    /// Rebuilds builtin, user-file, and learned rules.
    ///
    /// Exact-source overrides across tiers, longest match otherwise.
    fn rebuild_effective(&mut self) {
        let empty = Rules::default();
        let builtin_or_empty = if self.builtin_enabled {
            self.builtin.as_ref()
        } else {
            &empty
        };
        let builtin_and_user = Rules::merge(builtin_or_empty, self.replace.rules());
        self.effective = Arc::new(Rules::merge(&builtin_and_user, &self.learned));
        self.effective_replace_generation = self.replace.generation();
    }

    /// Runs trim, normalization, replacement, punctuation, and trailing-period removal in order.
    pub fn run(&mut self, raw: &str) -> Processed {
        let started = Instant::now();
        let _ = self.replace.rules();
        if self.replace.generation() != self.effective_replace_generation {
            self.rebuild_effective();
        }
        let normalized = nfkc(raw.trim());
        let replaced = self.effective.apply(&normalized);
        let replaced = if self.settings.strip_engine_punct {
            strip_engine_punct(&replaced)
        } else {
            replaced
        };
        let punctuated = if self.settings.local_punct {
            match self.punctuator.punctuate(&replaced) {
                Ok(text) => text,
                Err(error) => {
                    tracing::warn!(%error, "punctuation failed; keeping unpunctuated text");
                    replaced
                }
            }
        } else {
            replaced
        };
        let text = if self.settings.strip_trailing_period {
            strip_trailing_period(&punctuated)
        } else {
            punctuated
        };
        Processed {
            text,
            postprocess_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
        }
    }
}

/// Post-processed final plus engine timing and drop metadata.
#[derive(Debug, Clone)]
pub struct ProcessedFinal {
    /// Session generation assigned to the transcription.
    pub gen: u64,
    /// Whether this final can complete the generation after release.
    pub terminal: bool,
    /// Pre-replacement transcription text.
    pub raw: String,
    /// Fully processed transcription text.
    pub text: String,
    /// Wall-clock pipeline duration in milliseconds.
    pub postprocess_ms: u64,
    /// Engine-reported processing latency in milliseconds, when available.
    pub engine_latency_ms: Option<f64>,
    /// Time at which voice activity detection closed.
    pub vad_close_at: Instant,
    /// Time at which speech recognition finished.
    pub asr_end_at: Instant,
    /// Audio chunks dropped for this generation.
    pub dropped_chunks: u64,
}

enum Work {
    Submit {
        gen: u64,
        msg: EngineMsg,
        settings: PostprocessSettings,
    },
    ReloadRules(Arc<Rules>),
    SetBuiltinEnabled(bool),
    Shutdown,
}

/// Dedicated ordered worker that owns a post-processing pipeline.
pub struct PostprocessWorker {
    punctuator_loaded: Arc<AtomicBool>,
    tx: Option<Sender<Work>>,
    rx: Receiver<ProcessedFinal>,
    done_rx: Receiver<()>,
    worker: Option<JoinHandle<()>>,
}

impl PostprocessWorker {
    /// Spawns the dedicated pipeline thread.
    pub fn spawn(pipeline: Pipeline) -> Self {
        Self::spawn_with_waker(pipeline, None)
    }

    /// Spawns the dedicated pipeline thread with an optional result-ready callback.
    pub fn spawn_with_waker(mut pipeline: Pipeline, waker: Option<Waker>) -> Self {
        let (tx, work_rx) = mpsc::channel();
        let (result_tx, rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let punctuator_loaded = Arc::new(AtomicBool::new(pipeline.punctuator.is_loaded()));
        let loaded = Arc::clone(&punctuator_loaded);
        let worker = thread::Builder::new()
            .name("postprocess".into())
            .spawn(move || {
                while let Ok(work) = work_rx.recv() {
                    match work {
                        Work::Submit {
                            gen,
                            settings,
                            msg:
                                EngineMsg::Final {
                                    terminal,
                                    text,
                                    engine_latency_ms,
                                    vad_close_at,
                                    asr_end_at,
                                    dropped_chunks,
                                    ..
                                },
                        } => {
                            pipeline.settings = settings;
                            let processed = pipeline.run(&text);
                            loaded.store(pipeline.punctuator.is_loaded(), Ordering::Relaxed);
                            if result_tx
                                .send(ProcessedFinal {
                                    gen,
                                    terminal,
                                    raw: text,
                                    text: processed.text,
                                    postprocess_ms: processed.postprocess_ms,
                                    engine_latency_ms,
                                    vad_close_at,
                                    asr_end_at,
                                    dropped_chunks,
                                })
                                .is_err()
                            {
                                break;
                            }
                            if let Some(waker) = waker.as_ref() {
                                waker();
                            }
                        }
                        Work::Submit { .. } => {
                            tracing::warn!("post-processing worker received a non-final event");
                        }
                        Work::ReloadRules(rules) => pipeline.set_learned(rules),
                        Work::SetBuiltinEnabled(enabled) => {
                            pipeline.set_builtin_enabled(enabled);
                        }
                        Work::Shutdown => break,
                    }
                }
                let _ = done_tx.send(());
            })
            .expect("spawn post-processing worker");
        Self {
            punctuator_loaded,
            tx: Some(tx),
            rx,
            done_rx,
            worker: Some(worker),
        }
    }

    /// Includes both eager loading at spawn and subsequent lazy loads.
    pub fn punctuator_loaded(&self) -> bool {
        self.punctuator_loaded.load(Ordering::Relaxed)
    }

    /// Submits one engine final for ordered post-processing.
    pub fn submit(
        &self,
        gen: u64,
        msg: EngineMsg,
        settings: PostprocessSettings,
    ) -> Result<(), SinkError> {
        self.tx
            .as_ref()
            .ok_or(SinkError::Closed)?
            .send(Work::Submit { gen, msg, settings })
            .map_err(|_| SinkError::Closed)
    }

    /// Replaces the learned-rule overlay before subsequently queued finals.
    pub fn reload_rules(&self, rules: Arc<Rules>) -> Result<(), SinkError> {
        self.tx
            .as_ref()
            .ok_or(SinkError::Closed)?
            .send(Work::ReloadRules(rules))
            .map_err(|_| SinkError::Closed)
    }

    /// Applies the builtin-dictionary setting before subsequently queued finals.
    pub fn set_builtin_enabled(&self, enabled: bool) -> Result<(), SinkError> {
        self.tx
            .as_ref()
            .ok_or(SinkError::Closed)?
            .send(Work::SetBuiltinEnabled(enabled))
            .map_err(|_| SinkError::Closed)
    }

    /// Attempts to receive the next processed final without blocking.
    pub fn try_recv(&self) -> Option<ProcessedFinal> {
        self.rx.try_recv().ok()
    }
}

impl Drop for PostprocessWorker {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Work::Shutdown);
        }
        join_workers(
            [(&mut self.worker, "post-processing worker")],
            &self.done_rx,
            "post-processing worker",
        );
    }
}

/// Converts processed engine output into the protocol final consumed by the session.
pub fn to_protocol_final(processed: &ProcessedFinal) -> protocol::Final {
    protocol::Final {
        gen: processed.gen,
        terminal: processed.terminal,
        text: processed.text.clone(),
        lang: String::new(),
        engine_latency_ms: processed.engine_latency_ms,
        dropped_chunks: processed.dropped_chunks,
        vad_close_to_asr_end_ms: Some(
            processed
                .asr_end_at
                .saturating_duration_since(processed.vad_close_at)
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        ),
        postprocess_ms: Some(processed.postprocess_ms),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::bail;

    use super::*;

    #[test]
    fn lazy_punctuator_retries_then_caches_and_forwards() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let mut punct = LazyPunctuator::new(Box::new(move || {
            if count.fetch_add(1, Ordering::SeqCst) < 2 {
                return Ok(None);
            }
            Ok(Some(Box::new(RecordingPunctuator(Arc::clone(&recorded)))))
        }));
        assert_eq!(punct.punctuate("一").unwrap(), "一");
        assert_eq!(punct.punctuate("二").unwrap(), "二");
        assert!(!punct.failed);
        assert_eq!(punct.punctuate("三").unwrap(), "三。");
        assert_eq!(punct.punctuate("四").unwrap(), "四。");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(*seen.lock().unwrap(), ["三", "四"]);
    }

    #[test]
    fn optional_mojicast_checks_both_files_and_loads_after_install() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("mojicast-punct");
        std::fs::create_dir(&model).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let mut punct = optional_mojicast_punctuator(dir.path().to_owned(), move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(NoopPunctuator))
        })
        .unwrap();
        assert_eq!(punct.punctuate("missing").unwrap(), "missing");
        std::fs::write(model.join("punct_bert.int8.onnx"), "").unwrap();
        punct.punctuate("partial").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        std::fs::write(model.join("vocab.txt"), "").unwrap();
        punct.punctuate("installed").unwrap();
        punct.punctuate("cached").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            optional_mojicast_punctuator(dir.path().to_owned(), || bail!("bad model")).is_err()
        );
    }

    #[test]
    fn lazy_punctuator_warns_once_across_retries() {
        struct Warnings(Arc<AtomicUsize>);
        impl tracing::Subscriber for Warnings {
            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                *metadata.level() == tracing::Level::WARN
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, _: &tracing::Event<'_>) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        let warnings = Arc::new(AtomicUsize::new(0));
        tracing::subscriber::with_default(Warnings(Arc::clone(&warnings)), || {
            let mut attempts = 0;
            let mut punct = LazyPunctuator::new(Box::new(move || {
                attempts += 1;
                if attempts <= 2 {
                    Ok(None)
                } else {
                    bail!("bad model")
                }
            }));
            for _ in 0..2 {
                assert_eq!(punct.punctuate("missing").unwrap(), "missing");
            }
            assert_eq!(warnings.load(Ordering::SeqCst), 0);
            for _ in 0..3 {
                assert_eq!(punct.punctuate("text").unwrap(), "text");
            }
        });
        assert_eq!(warnings.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn lazy_punctuator_load_failure_is_not_retried() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let mut punct = LazyPunctuator::new(Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            bail!("bad model")
        }));
        for text in ["one", "two", "three"] {
            assert_eq!(punct.punctuate(text).unwrap(), text);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn optional_mojicast_retries_when_file_disappears_during_lazy_load() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("mojicast-punct");
        std::fs::create_dir(&model).unwrap();
        let vocab = model.join("vocab.txt");
        let mut first = true;
        let mut punct = optional_mojicast_punctuator(dir.path().to_owned(), move || {
            if first {
                first = false;
                std::fs::remove_file(&vocab).unwrap();
                bail!("vocabulary disappeared");
            }
            Ok(Box::new(RecordingPunctuator(Default::default())))
        })
        .unwrap();
        std::fs::write(model.join("punct_bert.int8.onnx"), "").unwrap();
        std::fs::write(model.join("vocab.txt"), "").unwrap();
        assert_eq!(punct.punctuate("一").unwrap(), "一");
        std::fs::write(model.join("vocab.txt"), "").unwrap();
        assert_eq!(punct.punctuate("二").unwrap(), "二。");
    }

    #[test]
    fn optional_mojicast_deferred_load_failure_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let mut punct = optional_mojicast_punctuator(dir.path().to_owned(), move || {
            count.fetch_add(1, Ordering::SeqCst);
            bail!("bad model")
        })
        .unwrap();
        assert_eq!(punct.punctuate("missing").unwrap(), "missing");
        let model = dir.path().join("mojicast-punct");
        std::fs::create_dir(&model).unwrap();
        std::fs::write(model.join("punct_bert.int8.onnx"), "").unwrap();
        std::fs::write(model.join("vocab.txt"), "").unwrap();
        for text in ["one", "two", "three"] {
            assert_eq!(punct.punctuate(text).unwrap(), text);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn lazy_punctuator_forwards_loaded_errors() {
        let mut punct = LazyPunctuator::new(Box::new(|| Ok(Some(Box::new(FailingPunctuator)))));
        assert!(punct.punctuate("text").is_err());
    }

    struct FailingPunctuator;

    impl Punctuator for FailingPunctuator {
        fn punctuate(&mut self, _text: &str) -> anyhow::Result<String> {
            bail!("punctuation failed")
        }
    }

    struct RecordingPunctuator(Arc<Mutex<Vec<String>>>);

    impl Punctuator for RecordingPunctuator {
        fn punctuate(&mut self, text: &str) -> anyhow::Result<String> {
            self.0.lock().unwrap().push(text.to_owned());
            Ok(format!("{text}。"))
        }
    }

    fn replace_file(body: &str) -> (tempfile::TempDir, ReplaceFile) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("replace.toml");
        std::fs::write(&path, body).unwrap();
        (temp, ReplaceFile::new(path))
    }

    fn pipeline(punctuator: Box<dyn Punctuator>, strip: bool) -> (tempfile::TempDir, Pipeline) {
        let (temp, replace) = replace_file("");
        (
            temp,
            Pipeline::new(
                replace,
                punctuator,
                PostprocessSettings {
                    local_punct: true,
                    strip_trailing_period: strip,
                    strip_engine_punct: false,
                },
                Arc::new(crate::replace::Rules::default()),
                false,
                Arc::new(crate::replace::Rules::default()),
            ),
        )
    }

    fn final_msg(gen: u64, text: &str) -> EngineMsg {
        let vad_close_at = Instant::now();
        EngineMsg::Final {
            gen,
            terminal: true,
            text: text.into(),
            engine_latency_ms: Some(12.5),
            vad_close_at,
            asr_end_at: vad_close_at + Duration::from_millis(7),
            dropped_chunks: gen,
        }
    }

    fn recv(worker: &PostprocessWorker) -> ProcessedFinal {
        for _ in 0..100 {
            if let Some(final_) = worker.try_recv() {
                return final_;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("post-processing result not received")
    }

    #[test]
    fn pipeline_strips_engine_punct_after_nfkc() {
        let (_temp, replace) = replace_file("[[rule]]\nfrom = [\"ABC\"]\nto = \"置換、語。\"\n");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: true,
            },
            Arc::new(Rules::default()),
            false,
            Arc::new(Rules::default()),
        );
        assert_eq!(pipeline.run("ＡＢＣ､｡？?，．").text, "置換語,.");
    }

    #[test]
    fn engine_spaces_are_stripped_before_punctuation() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (_temp, replace) = replace_file("");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(RecordingPunctuator(Arc::clone(&seen))),
            PostprocessSettings {
                local_punct: true,
                strip_engine_punct: true,
                ..PostprocessSettings::default()
            },
            Arc::new(Rules::default()),
            false,
            Arc::new(Rules::default()),
        );
        pipeline.run("他の確認事項を出してください あともすでに mac には");
        assert_eq!(
            *seen.lock().unwrap(),
            ["他の確認事項を出してくださいあともすでにmacには"]
        );
    }

    #[test]
    fn per_job_settings_apply_to_that_final_only() {
        let (_temp, pipeline) = pipeline(
            Box::new(RecordingPunctuator(Arc::new(Mutex::new(Vec::new())))),
            false,
        );
        let worker = PostprocessWorker::spawn(pipeline);
        worker
            .submit(
                1,
                final_msg(1, "一、二。"),
                PostprocessSettings {
                    local_punct: false,
                    strip_trailing_period: false,
                    strip_engine_punct: true,
                },
            )
            .unwrap();
        worker
            .submit(
                2,
                final_msg(2, "三、四"),
                PostprocessSettings {
                    local_punct: true,
                    strip_trailing_period: true,
                    strip_engine_punct: false,
                },
            )
            .unwrap();
        let first = recv(&worker);
        let second = recv(&worker);
        assert_eq!((first.gen, first.text.as_str()), (1, "一二"));
        assert_eq!((second.gen, second.text.as_str()), (2, "三、四"));
    }

    #[test]
    fn trims_whitespace_and_strips_one_trailing_period() {
        let (_temp, mut pipeline) = pipeline(Box::new(NoopPunctuator), true);
        assert_eq!(pipeline.run("  a。。  ").text, "a。");
        assert_eq!(pipeline.run("  b..  ").text, "b.");
    }

    #[test]
    fn keeps_trailing_period_when_disabled() {
        let (_temp, mut pipeline) = pipeline(Box::new(NoopPunctuator), false);
        assert_eq!(pipeline.run("  a。  ").text, "a。");
    }

    #[test]
    fn nfkc_runs_when_punctuation_is_disabled() {
        let (_temp, mut pipeline) = pipeline(Box::new(NoopPunctuator), false);
        pipeline.settings.local_punct = false;

        assert_eq!(pipeline.run("ＡＢＣ①㍉").text, "ABC1ミリ");
    }

    #[test]
    fn nfkc_runs_before_enabled_punctuation() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (_temp, mut pipeline) =
            pipeline(Box::new(RecordingPunctuator(Arc::clone(&seen))), false);

        assert_eq!(pipeline.run("ＡＢＣ").text, "ABC。");
        assert_eq!(*seen.lock().unwrap(), ["ABC"]);
    }

    #[test]
    fn replacement_matches_nfkc_normalized_engine_output() {
        let (_temp, replace) =
            replace_file("[[rule]]\nfrom = [\"ABCカタカナ\"]\nto = \"matched\"\n");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::Rules::default()),
            false,
            Arc::new(crate::replace::Rules::default()),
        );

        assert_eq!(pipeline.run("ＡＢＣｶﾀｶﾅ").text, "matched");
    }

    #[test]
    fn failing_punctuator_leaves_text_intact() {
        let (_temp, mut pipeline) = pipeline(Box::new(FailingPunctuator), false);
        assert_eq!(pipeline.run("  intact  ").text, "intact");
    }

    #[test]
    fn builtin_rule_applies_when_enabled() {
        let (_temp, replace) = replace_file("");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::builtin_rules().unwrap()),
            true,
            Arc::new(crate::replace::Rules::default()),
        );

        assert_eq!(pipeline.run("クバネティス").text, "Kubernetes");
    }

    #[test]
    fn builtin_tier_is_inert_when_disabled() {
        let (_temp, replace) = replace_file("");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::builtin_rules().unwrap()),
            false,
            Arc::new(crate::replace::Rules::default()),
        );

        assert_eq!(pipeline.run("クバネティス").text, "クバネティス");
    }

    #[test]
    fn user_rule_overrides_builtin_on_shared_source() {
        let (_temp, replace) =
            replace_file("[[rule]]\nfrom = [\"クバネティス\"]\nto = \"user Kubernetes\"\n");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::builtin_rules().unwrap()),
            true,
            Arc::new(crate::replace::Rules::default()),
        );

        assert_eq!(pipeline.run("クバネティス").text, "user Kubernetes");
    }

    #[test]
    fn learned_wins_three_way_collision_after_toggle_and_user_hot_reload() {
        let source = "コリジョン";
        let (temp, replace) =
            replace_file(&format!("[[rule]]\nfrom = [\"{source}\"]\nto = \"user\"\n"));
        let builtin = Arc::new(
            crate::replace::Rules::parse(&format!(
                "[[rule]]\nfrom = [\"{source}\"]\nto = \"builtin\"\n"
            ))
            .unwrap(),
        );
        let learned = Arc::new(
            crate::replace::Rules::parse(&format!(
                "[[rule]]\nfrom = [\"{source}\"]\nto = \"learned\"\n"
            ))
            .unwrap(),
        );
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            builtin,
            true,
            learned,
        );

        assert_eq!(pipeline.run(source).text, "learned");
        pipeline.set_builtin_enabled(false);
        assert_eq!(pipeline.run(source).text, "learned");

        thread::sleep(Duration::from_millis(2));
        std::fs::write(
            temp.path().join("replace.toml"),
            format!("[[rule]]\nfrom = [\"{source}\"]\nto = \"user reloaded\"\n"),
        )
        .unwrap();
        assert_eq!(pipeline.run(source).text, "learned");
    }

    #[test]
    fn replace_file_hot_reload_keeps_builtin_rules() {
        let (temp, replace) = replace_file("");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::builtin_rules().unwrap()),
            true,
            Arc::new(crate::replace::Rules::default()),
        );
        assert_eq!(pipeline.run("クバネティス").text, "Kubernetes");

        thread::sleep(Duration::from_millis(2));
        std::fs::write(
            temp.path().join("replace.toml"),
            "[[rule]]\nfrom = [\"別の語\"]\nto = \"other\"\n",
        )
        .unwrap();

        assert_eq!(pipeline.run("クバネティス").text, "Kubernetes");
    }

    #[test]
    fn builtin_toggle_applies_on_next_run_and_noop_preserves_cache() {
        let (_temp, replace) = replace_file("");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::builtin_rules().unwrap()),
            false,
            Arc::new(crate::replace::Rules::default()),
        );
        let disabled_cache = Arc::clone(&pipeline.effective);

        pipeline.set_builtin_enabled(false);
        assert!(Arc::ptr_eq(&disabled_cache, &pipeline.effective));
        assert_eq!(pipeline.run("クバネティス").text, "クバネティス");

        pipeline.set_builtin_enabled(true);
        assert!(!Arc::ptr_eq(&disabled_cache, &pipeline.effective));
        assert_eq!(pipeline.run("クバネティス").text, "Kubernetes");

        pipeline.set_builtin_enabled(false);
        assert_eq!(pipeline.run("クバネティス").text, "クバネティス");
    }

    #[test]
    fn longer_builtin_source_wins_over_overlapping_shorter_user_source() {
        let (_temp, replace) =
            replace_file("[[rule]]\nfrom = [\"クラウド\"]\nto = \"user-short\"\n");
        let builtin = Arc::new(
            crate::replace::Rules::parse(
                "[[rule]]\nfrom = [\"クラウドフレア\"]\nto = \"Cloudflare\"\n",
            )
            .unwrap(),
        );
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            builtin,
            true,
            Arc::new(crate::replace::Rules::default()),
        );

        // Sources differ, so tier priority does not apply; longest match wins.
        assert_eq!(
            pipeline.run("クラウドフレアを使う").text,
            "Cloudflareを使う"
        );
    }

    #[test]
    fn replacement_runs_before_punctuation() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (_temp, replace) = replace_file("[[rule]]\nfrom = [\"raw\"]\nto = \"replaced\"\n");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(RecordingPunctuator(Arc::clone(&seen))),
            PostprocessSettings {
                local_punct: true,
                strip_trailing_period: true,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::Rules::default()),
            false,
            Arc::new(crate::replace::Rules::default()),
        );
        assert_eq!(pipeline.run("raw").text, "replaced");
        assert_eq!(*seen.lock().unwrap(), ["replaced"]);
    }

    #[test]
    fn worker_preserves_final_order_and_fields() {
        let (_temp, pipeline) = pipeline(Box::new(NoopPunctuator), false);
        let worker = PostprocessWorker::spawn(pipeline);
        worker
            .submit(
                1,
                final_msg(1, "first"),
                PostprocessSettings {
                    local_punct: true,
                    ..PostprocessSettings::default()
                },
            )
            .unwrap();
        worker
            .submit(
                2,
                final_msg(2, "second"),
                PostprocessSettings {
                    local_punct: true,
                    ..PostprocessSettings::default()
                },
            )
            .unwrap();
        let first = recv(&worker);
        let second = recv(&worker);
        assert_eq!((first.gen, first.text.as_str()), (1, "first"));
        assert_eq!((second.gen, second.text.as_str()), (2, "second"));
        assert_eq!(first.engine_latency_ms, Some(12.5));
        assert_eq!(first.dropped_chunks, 1);
    }

    #[test]
    fn worker_wakes_once_per_processed_result() {
        let (_temp, pipeline) = pipeline(Box::new(NoopPunctuator), false);
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_count = Arc::clone(&wakes);
        let worker = PostprocessWorker::spawn_with_waker(
            pipeline,
            Some(Arc::new(move || {
                wake_count.fetch_add(1, Ordering::Relaxed);
            })),
        );

        worker
            .submit(
                1,
                final_msg(1, "first"),
                PostprocessSettings {
                    local_punct: true,
                    ..PostprocessSettings::default()
                },
            )
            .unwrap();
        worker
            .submit(
                2,
                final_msg(2, "second"),
                PostprocessSettings {
                    local_punct: true,
                    ..PostprocessSettings::default()
                },
            )
            .unwrap();
        recv(&worker);
        recv(&worker);

        assert_eq!(wakes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn worker_keeps_text_when_punctuation_fails() {
        let (_temp, pipeline) = pipeline(Box::new(FailingPunctuator), false);
        let worker = PostprocessWorker::spawn(pipeline);
        worker
            .submit(
                9,
                final_msg(9, "intact"),
                PostprocessSettings {
                    local_punct: true,
                    ..PostprocessSettings::default()
                },
            )
            .unwrap();
        assert_eq!(recv(&worker).text, "intact");
    }

    #[test]
    fn job_settings_toggle_punctuation_and_strip_without_rebuilding_pipeline() {
        let (_temp, pipeline) = pipeline(
            Box::new(RecordingPunctuator(Arc::new(Mutex::new(Vec::new())))),
            false,
        );
        let worker = PostprocessWorker::spawn(pipeline);
        worker
            .submit(
                1,
                final_msg(1, "one"),
                PostprocessSettings {
                    local_punct: true,
                    ..PostprocessSettings::default()
                },
            )
            .unwrap();
        assert_eq!(recv(&worker).text, "one。");

        worker
            .submit(2, final_msg(2, "two"), PostprocessSettings::default())
            .unwrap();
        assert_eq!(recv(&worker).text, "two");

        worker
            .submit(
                3,
                final_msg(3, "three"),
                PostprocessSettings {
                    local_punct: true,
                    strip_trailing_period: true,
                    strip_engine_punct: false,
                },
            )
            .unwrap();
        assert_eq!(recv(&worker).text, "three");
    }

    #[test]
    fn effective_rules_are_cached_across_finals_and_rebuilt_only_after_reload() {
        let (_temp, replace) = replace_file("[[rule]]\nfrom = [\"a\"]\nto = \"b\"\n");
        let learned_rules: Vec<crate::replace::Rule> = (0..500)
            .map(|i| crate::replace::Rule {
                from: vec![format!("w{i}")],
                to: format!("r{i}"),
                whole_word: false,
            })
            .collect();
        let learned = std::sync::Arc::new(
            crate::replace::Rules::from_learned_checked(learned_rules).unwrap(),
        );
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: true,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::Rules::default()),
            false,
            learned,
        );
        pipeline.run("a");
        let cached = std::sync::Arc::clone(&pipeline.effective);
        for _ in 0..50 {
            pipeline.run("a");
        }
        assert!(std::sync::Arc::ptr_eq(&cached, &pipeline.effective));
        pipeline.set_learned(std::sync::Arc::new(crate::replace::Rules::default()));
        assert!(!std::sync::Arc::ptr_eq(&cached, &pipeline.effective));
    }

    #[test]
    fn reload_rules_replaces_learned_rules_and_takes_effect_on_the_next_final() {
        let (_temp, mut pipeline) = pipeline(Box::new(NoopPunctuator), false);
        pipeline.set_learned(std::sync::Arc::new(
            crate::replace::Rules::parse("[[rule]]\nfrom = [\"x\"]\nto = \"y\"\n").unwrap(),
        ));
        let worker = PostprocessWorker::spawn(pipeline);
        worker
            .submit(
                1,
                final_msg(1, "x"),
                PostprocessSettings {
                    local_punct: true,
                    ..PostprocessSettings::default()
                },
            )
            .unwrap();
        assert_eq!(recv(&worker).text, "y");
        worker
            .reload_rules(std::sync::Arc::new(
                crate::replace::Rules::parse("[[rule]]\nfrom = [\"x\"]\nto = \"z\"\n").unwrap(),
            ))
            .unwrap();
        worker
            .submit(
                2,
                final_msg(2, "x"),
                PostprocessSettings {
                    local_punct: true,
                    ..PostprocessSettings::default()
                },
            )
            .unwrap();
        assert_eq!(recv(&worker).text, "z");
    }

    #[test]
    fn worker_orders_builtin_toggle_between_finals() {
        let (_temp, replace) = replace_file("");
        let pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            Arc::new(crate::replace::builtin_rules().unwrap()),
            false,
            Arc::new(crate::replace::Rules::default()),
        );
        let worker = PostprocessWorker::spawn(pipeline);

        worker.set_builtin_enabled(true).unwrap();
        worker
            .submit(
                1,
                final_msg(1, "クバネティス"),
                PostprocessSettings::default(),
            )
            .unwrap();
        worker.set_builtin_enabled(false).unwrap();
        worker
            .submit(
                2,
                final_msg(2, "クバネティス"),
                PostprocessSettings::default(),
            )
            .unwrap();

        assert_eq!(recv(&worker).text, "Kubernetes");
        assert_eq!(recv(&worker).text, "クバネティス");
    }

    #[test]
    #[ignore = "release-mode performance benchmark"]
    fn bench_apply_full_dictionary() {
        fn synthetic_source(index: usize) -> String {
            const DIGITS: &[u8] = "アイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワヲン".as_bytes();
            const WIDTH: usize = 3;
            let digit_count = DIGITS.len() / WIDTH;
            let first = &DIGITS[index % digit_count * WIDTH..index % digit_count * WIDTH + WIDTH];
            let second_index = index / digit_count % digit_count;
            let second = &DIGITS[second_index * WIDTH..second_index * WIDTH + WIDTH];
            let third_index = index / digit_count / digit_count;
            let third = &DIGITS[third_index * WIDTH..third_index * WIDTH + WIDTH];
            format!(
                "ヲ{}{}{}",
                std::str::from_utf8(first).unwrap(),
                std::str::from_utf8(second).unwrap(),
                std::str::from_utf8(third).unwrap()
            )
        }

        fn utterance(seed: &str) -> String {
            seed.chars().cycle().take(100).collect()
        }

        let rules = (0..2_000)
            .map(|index| crate::replace::Rule {
                from: vec![synthetic_source(index)],
                to: format!("term{index}"),
                whole_word: false,
            })
            .collect();
        let builtin = Arc::new(crate::replace::Rules::from_learned_checked(rules).unwrap());
        let corpus = [
            utterance(&format!(
                "{}{}を使って音声認識を検証する。",
                synthetic_source(0),
                synthetic_source(1_999)
            )),
            utterance(&format!(
                "新しい{}と{}の組み合わせを試す。",
                synthetic_source(731),
                synthetic_source(1_204)
            )),
            utterance("今日は静かな会議室で長い日本語の文章を読み上げました。"),
            utterance("辞書には存在しない一般的な表現がそのまま残ることを確認します。"),
        ];
        assert!(corpus.iter().all(|text| text.chars().count() == 100));

        let (_temp, replace) = replace_file("");
        let mut pipeline = Pipeline::new(
            replace,
            Box::new(NoopPunctuator),
            PostprocessSettings {
                local_punct: false,
                strip_trailing_period: false,
                strip_engine_punct: false,
            },
            builtin,
            true,
            Arc::new(crate::replace::Rules::default()),
        );

        let run_iterations = |pipeline: &mut Pipeline, iterations: usize| {
            let started = Instant::now();
            for _ in 0..iterations {
                for text in &corpus {
                    std::hint::black_box(pipeline.run(std::hint::black_box(text)).text);
                }
            }
            started.elapsed()
        };

        run_iterations(&mut pipeline, 10);
        let enabled_elapsed = run_iterations(&mut pipeline, 100);
        pipeline.set_builtin_enabled(false);
        run_iterations(&mut pipeline, 10);
        let disabled_elapsed = run_iterations(&mut pipeline, 100);
        let utterance_count = (100 * corpus.len()) as f64;
        let enabled_ms = enabled_elapsed.as_secs_f64() * 1_000.0 / utterance_count;
        let disabled_ms = disabled_elapsed.as_secs_f64() * 1_000.0 / utterance_count;

        println!(
            "2,000 rules, 100 chars/utterance: enabled={enabled_ms:.3} ms, disabled={disabled_ms:.3} ms"
        );
        assert!(
            enabled_ms < 1.0,
            "enabled dictionary took {enabled_ms:.3} ms per 100-char utterance"
        );
        assert!(
            disabled_ms < 1.0,
            "disabled dictionary took {disabled_ms:.3} ms per 100-char utterance"
        );
    }

    #[test]
    fn converts_processed_final_to_protocol_fields() {
        let vad_close_at = Instant::now();
        let processed = ProcessedFinal {
            gen: 4,
            terminal: false,
            raw: "raw text".into(),
            text: "done".into(),
            postprocess_ms: 3,
            engine_latency_ms: Some(10.0),
            vad_close_at,
            asr_end_at: vad_close_at + Duration::from_millis(8),
            dropped_chunks: 2,
        };
        assert_eq!(
            to_protocol_final(&processed),
            crate::protocol::Final {
                gen: 4,
                terminal: false,
                text: "done".into(),
                lang: String::new(),
                engine_latency_ms: Some(10.0),
                dropped_chunks: 2,
                vad_close_to_asr_end_ms: Some(8),
                postprocess_ms: Some(3),
            }
        );
    }
}
