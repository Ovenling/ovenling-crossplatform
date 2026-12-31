//! Platform-independent notification callback injection.
//!
//! This module deliberately owns no file descriptor, event loop, IPC, or
//! compositor policy. Runtime crates may inject a cheap callback when a
//! producer needs to wake its owner after publishing an event.

use std::{fmt, sync::Arc};

/// Cloneable, non-blocking callback used to announce newly published work.
///
/// The default notifier is a no-op so library APIs and deterministic unit
/// tests do not need an operating-system wake primitive.
#[derive(Clone, Default)]
pub struct EventNotifier {
    callback: Option<Arc<dyn Fn() + Send + Sync + 'static>>,
}

impl EventNotifier {
    /// Wraps an injected callback.
    pub fn new(callback: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            callback: Some(Arc::new(callback)),
        }
    }

    /// Announces that a producer published work for its owner.
    pub fn notify(&self) {
        if let Some(callback) = self.callback.as_ref() {
            callback();
        }
    }

    /// Returns whether this notifier has an injected callback.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.callback.is_some()
    }
}

impl fmt::Debug for EventNotifier {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EventNotifier")
            .field("configured", &self.is_configured())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn clones_share_the_injected_callback_without_exposing_it_in_debug() {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let notifier = EventNotifier::new(move || {
            observed.fetch_add(1, Ordering::Relaxed);
        });

        notifier.clone().notify();

        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            format!("{notifier:?}"),
            "EventNotifier { configured: true, .. }"
        );
    }

    #[test]
    fn default_notifier_is_an_unconfigured_noop() {
        let notifier = EventNotifier::default();
        notifier.notify();
        assert!(!notifier.is_configured());
    }
}
