//! Bounded guard for Wayland helpers that only expose blocking setup calls.
//!
//! `wayland_client::globals::registry_queue_init` performs an internal
//! synchronous roundtrip before returning its event queue. Callers therefore
//! cannot drive that first roundtrip with an external poll loop. This module
//! provides a narrow compatibility boundary: a watchdog shuts down the setup
//! connection on timeout or cancellation, which wakes the blocked socket read.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use rustix::{
    io::Errno,
    net::{Shutdown, shutdown},
};
use thiserror::Error;
use wayland_client::Connection;

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Reason a blocking Wayland setup connection was interrupted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaylandSetupInterruption {
    Timeout,
    Cancellation,
}

/// Synchronized outcome of [`WaylandSetupWatchdog::disarm`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaylandSetupWatchdogOutcome {
    /// Setup completed (or otherwise returned) before the watchdog fired.
    Disarmed,
    /// The overall setup deadline expired and socket shutdown succeeded.
    TimedOut,
    /// The caller's cancellation flag was set and socket shutdown succeeded.
    Cancelled,
    /// The watchdog fired but could not shut down the Wayland socket.
    ///
    /// The connection must still be discarded. On a valid Wayland connection
    /// this is unexpected because its poll descriptor is a Unix socket.
    SocketShutdownFailed {
        interruption: WaylandSetupInterruption,
        error: Errno,
    },
}

impl WaylandSetupWatchdogOutcome {
    /// Returns whether setup completed without watchdog interruption.
    #[must_use]
    pub fn is_disarmed(self) -> bool {
        matches!(self, Self::Disarmed)
    }
}

/// Failure to allocate or join a setup watchdog.
#[derive(Debug, Error)]
pub enum WaylandSetupWatchdogError {
    #[error("Wayland setup timeout overflows the monotonic clock")]
    TimeoutOverflow,
    #[error("could not start the Wayland setup watchdog")]
    Spawn(#[source] io::Error),
    #[error("the Wayland setup watchdog panicked")]
    WorkerPanicked,
}

/// RAII deadline/cancellation guard for blocking Wayland setup helpers.
///
/// Arm the watchdog immediately before `registry_queue_init` or a setup
/// `EventQueue::roundtrip`, then call [`Self::disarm`] as soon as the blocking
/// sequence returns. A non-[`WaylandSetupWatchdogOutcome::Disarmed`] result
/// means the connection was interrupted and must be discarded, even if the
/// blocking helper happened to return success in the same scheduling race.
///
/// Dropping the guard disarms and joins its worker synchronously. The worker is
/// never detached. The guarded connection must not have another concurrent
/// prepared read: socket shutdown wakes the ordinary single-owner setup wait,
/// but cannot resolve an unrelated user-space read-guard coordination wait.
///
/// # Example
///
/// ```no_run
/// use std::{sync::Arc, sync::atomic::AtomicBool, time::Duration};
/// use ovenling_wayland::{WaylandSetupWatchdog, WaylandSetupWatchdogOutcome};
/// use wayland_client::{Connection, globals::registry_queue_init};
///
/// # struct State;
/// # impl wayland_client::Dispatch<
/// #     wayland_client::protocol::wl_registry::WlRegistry,
/// #     wayland_client::globals::GlobalListContents,
/// # > for State {
/// #     fn event(
/// #         _: &mut Self,
/// #         _: &wayland_client::protocol::wl_registry::WlRegistry,
/// #         _: wayland_client::protocol::wl_registry::Event,
/// #         _: &wayland_client::globals::GlobalListContents,
/// #         _: &Connection,
/// #         _: &wayland_client::QueueHandle<Self>,
/// #     ) {}
/// # }
/// let connection = Connection::connect_to_env()?;
/// let cancelled = Arc::new(AtomicBool::new(false));
/// let watchdog = WaylandSetupWatchdog::arm_cancellable(
///     &connection,
///     Duration::from_secs(5),
///     cancelled,
/// )?;
/// let registry_result = registry_queue_init::<State>(&connection);
/// let outcome = watchdog.disarm()?;
/// if outcome != WaylandSetupWatchdogOutcome::Disarmed {
///     // Discard `connection`; `registry_result` was interrupted.
/// }
/// # let _ = registry_result;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug)]
pub struct WaylandSetupWatchdog {
    disarm: SyncSender<()>,
    worker: Option<JoinHandle<WaylandSetupWatchdogOutcome>>,
}

impl WaylandSetupWatchdog {
    /// Arms a timeout-only watchdog for `connection`.
    ///
    /// # Errors
    ///
    /// Returns an error if `timeout` cannot be represented as a monotonic
    /// deadline or the watchdog thread cannot be allocated.
    pub fn arm(
        connection: &Connection,
        timeout: Duration,
    ) -> Result<Self, WaylandSetupWatchdogError> {
        Self::arm_cancellable(connection, timeout, Arc::new(AtomicBool::new(false)))
    }

    /// Arms a timeout and cancellation watchdog for `connection`.
    ///
    /// Cancellation is observed before the deadline and at most every 20 ms
    /// while setup is blocked.
    ///
    /// # Errors
    ///
    /// Returns an error if `timeout` cannot be represented as a monotonic
    /// deadline or the watchdog thread cannot be allocated.
    pub fn arm_cancellable(
        connection: &Connection,
        timeout: Duration,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, WaylandSetupWatchdogError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(WaylandSetupWatchdogError::TimeoutOverflow)?;
        let connection = connection.clone();
        let (disarm, disarm_receiver) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("ovenling-wayland-setup-watchdog".to_owned())
            .spawn(move || watchdog_worker(&connection, deadline, &cancel, &disarm_receiver))
            .map_err(WaylandSetupWatchdogError::Spawn)?;
        Ok(Self {
            disarm,
            worker: Some(worker),
        })
    }

    /// Disarms and joins the watchdog.
    ///
    /// Call this immediately after the blocking setup sequence returns. A
    /// non-`Disarmed` outcome means that sequence raced with or was woken by an
    /// interruption, so the guarded connection must not be used.
    ///
    /// # Errors
    ///
    /// Returns [`WaylandSetupWatchdogError::WorkerPanicked`] if the watchdog
    /// thread panicked.
    pub fn disarm(mut self) -> Result<WaylandSetupWatchdogOutcome, WaylandSetupWatchdogError> {
        self.disarm_and_join()
    }

    fn disarm_and_join(
        &mut self,
    ) -> Result<WaylandSetupWatchdogOutcome, WaylandSetupWatchdogError> {
        let Some(worker) = self.worker.take() else {
            return Ok(WaylandSetupWatchdogOutcome::Disarmed);
        };
        // A disconnected channel means the worker has already produced its
        // interruption outcome. A full channel is harmless and can only mean a
        // prior disarm request won the race.
        let _ = self.disarm.try_send(());
        worker
            .join()
            .map_err(|_| WaylandSetupWatchdogError::WorkerPanicked)
    }
}

impl Drop for WaylandSetupWatchdog {
    fn drop(&mut self) {
        let _ = self.disarm_and_join();
    }
}

fn watchdog_worker(
    connection: &Connection,
    deadline: Instant,
    cancel: &AtomicBool,
    disarm: &Receiver<()>,
) -> WaylandSetupWatchdogOutcome {
    loop {
        if cancel.load(Ordering::Acquire) {
            return interrupt_connection(connection, WaylandSetupInterruption::Cancellation);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return interrupt_connection(connection, WaylandSetupInterruption::Timeout);
        };
        match disarm.recv_timeout(remaining.min(CANCELLATION_POLL_INTERVAL)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                return WaylandSetupWatchdogOutcome::Disarmed;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn interrupt_connection(
    connection: &Connection,
    interruption: WaylandSetupInterruption,
) -> WaylandSetupWatchdogOutcome {
    match shutdown(connection, Shutdown::Both) {
        Ok(()) => match interruption {
            WaylandSetupInterruption::Timeout => WaylandSetupWatchdogOutcome::TimedOut,
            WaylandSetupInterruption::Cancellation => WaylandSetupWatchdogOutcome::Cancelled,
        },
        Err(error) => WaylandSetupWatchdogOutcome::SocketShutdownFailed {
            interruption,
            error,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        os::unix::net::UnixStream,
        sync::{Arc, atomic::AtomicBool},
    };

    use wayland_client::{
        Dispatch, QueueHandle,
        globals::{GlobalListContents, registry_queue_init},
        protocol::wl_registry,
    };

    use super::*;

    #[derive(Debug)]
    struct TestState;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for TestState {
        fn event(
            _state: &mut Self,
            _registry: &wl_registry::WlRegistry,
            _event: wl_registry::Event,
            _data: &GlobalListContents,
            _connection: &Connection,
            _queue_handle: &QueueHandle<Self>,
        ) {
        }
    }

    fn silent_connection() -> (Connection, UnixStream, UnixStream) {
        let (client, server) = UnixStream::pair().expect("create local Wayland socket pair");
        let probe = client.try_clone().expect("clone local Wayland socket");
        let connection = Connection::from_socket(client).expect("wrap local Wayland socket");
        (connection, probe, server)
    }

    #[test]
    fn disarm_joins_without_touching_the_socket() {
        let (connection, mut probe, mut server) = silent_connection();
        let watchdog =
            WaylandSetupWatchdog::arm(&connection, Duration::from_secs(5)).expect("arm watchdog");

        assert_eq!(
            watchdog.disarm().expect("join watchdog"),
            WaylandSetupWatchdogOutcome::Disarmed
        );
        probe.write_all(b"x").expect("socket remains writable");
        let mut byte = [0_u8; 1];
        server.read_exact(&mut byte).expect("peer remains readable");
        assert_eq!(byte, *b"x");
    }

    #[test]
    fn timeout_interrupts_registry_queue_init_and_joins() {
        let (connection, _probe, _server) = silent_connection();
        let watchdog = WaylandSetupWatchdog::arm(&connection, Duration::from_millis(35))
            .expect("arm watchdog");
        let started = Instant::now();

        let registry = registry_queue_init::<TestState>(&connection);
        let outcome = watchdog.disarm().expect("join watchdog");

        assert!(registry.is_err());
        assert_eq!(outcome, WaylandSetupWatchdogOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn cancellation_interrupts_registry_queue_init_and_joins() {
        let (connection, _probe, _server) = silent_connection();
        let cancel = Arc::new(AtomicBool::new(true));
        let watchdog =
            WaylandSetupWatchdog::arm_cancellable(&connection, Duration::from_secs(5), cancel)
                .expect("arm watchdog");

        let registry = registry_queue_init::<TestState>(&connection);
        let outcome = watchdog.disarm().expect("join watchdog");

        assert!(registry.is_err());
        assert_eq!(outcome, WaylandSetupWatchdogOutcome::Cancelled);
    }

    #[test]
    fn drop_disarms_and_joins_without_touching_the_socket() {
        let (connection, mut probe, mut server) = silent_connection();
        let watchdog =
            WaylandSetupWatchdog::arm(&connection, Duration::from_secs(5)).expect("arm watchdog");

        drop(watchdog);
        probe.write_all(b"x").expect("socket remains writable");
        let mut byte = [0_u8; 1];
        server.read_exact(&mut byte).expect("peer remains readable");
        assert_eq!(byte, *b"x");
    }
}
