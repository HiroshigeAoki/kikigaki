//! Test-only helpers shared by this crate's unit tests.

use std::sync::{Arc, Mutex};

/// Runs `run` while capturing any `tracing::warn!` events emitted during the call.
///
/// Returns `run`'s result alongside the captured warnings, one per line in emission order. Each
/// line renders every field of its event (including `message`), so callers can assert on either
/// the message text or structured fields attached with `tracing::warn!(field = value, "...")`.
pub(crate) fn capture_warnings<T>(run: impl FnOnce() -> T) -> (T, String) {
    capture_events(|level| level == tracing::Level::WARN, run)
}

/// Captures all fields of matching events on the calling thread.
pub(crate) fn capture_events<T>(
    enabled: fn(tracing::Level) -> bool,
    run: impl FnOnce() -> T,
) -> (T, String) {
    // Two keepalive dispatchers make has_just_one false before the first capture registers.
    // Otherwise JustOne can register a callsite against another thread's NoSubscriber
    // and overwrite the capture's interest; multiple dispatchers consult every capture.
    static KEEPALIVE: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
    KEEPALIVE.get_or_init(|| {
        std::array::from_fn(
            |_| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
        )
    });

    let messages = Arc::new(Mutex::new(Vec::new()));
    let subscriber = CaptureSubscriber {
        enabled,
        messages: Arc::clone(&messages),
    };
    let result = tracing::subscriber::with_default(subscriber, run);
    let output = messages.lock().unwrap().join("\n");
    (result, output)
}

struct CaptureSubscriber {
    enabled: fn(tracing::Level) -> bool,
    messages: Arc<Mutex<Vec<String>>>,
}

impl tracing::Subscriber for CaptureSubscriber {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        (self.enabled)(*metadata.level())
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        struct Visitor(String);
        impl tracing::field::Visit for Visitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{}={value:?} ", field.name()));
            }
        }
        let mut visitor = Visitor(String::new());
        event.record(&mut visitor);
        self.messages.lock().unwrap().push(visitor.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[cfg(test)]
mod tests {
    use super::capture_warnings;

    #[test]
    fn captures_warning_first_registered_on_another_thread() {
        fn warn() {
            tracing::warn!("warning first registered on another thread");
        }

        let (_, warnings) = capture_warnings(|| {
            // The spawned thread has no thread default and only registers the callsite; the capturing thread's second warn() satisfies the assertion.
            std::thread::spawn(warn).join().unwrap();
            warn();
        });

        assert!(
            warnings.contains("warning first registered on another thread"),
            "expected captured warning, got: {warnings:?}"
        );
    }
}
