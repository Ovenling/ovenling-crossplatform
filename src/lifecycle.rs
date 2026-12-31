//! Bounded logind lifecycle notifications for the daemon owner loop.
//!
//! The monitor deliberately owns a separate system-bus connection. D-Bus setup
//! and signal reception happen on one cancellable worker so the compositor
//! owner loop never blocks on logind. Initial setup and delay-inhibitor
//! acquisition complete through a bounded startup handshake; later connection
//! failures are reported as [`LifecycleEvent::MonitorFailed`].

use std::{
    collections::HashMap,
    io,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    },
    task::{Context, Poll, Waker},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::notification::EventNotifier;
use async_io::Timer;
use futures_lite::{StreamExt, future};
use ordered_stream::{IntoStream, Join};
use thiserror::Error;
use zbus::{
    Connection, Proxy,
    proxy::SignalStream,
    zvariant::{OwnedFd, OwnedObjectPath, OwnedValue},
};

const LOGIN1_SERVICE: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER_INTERFACE: &str = "org.freedesktop.login1.Manager";
const SESSION_INTERFACE: &str = "org.freedesktop.login1.Session";
const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const PROPERTIES_CHANGED: &str = "PropertiesChanged";
const LOCKED_HINT: &str = "LockedHint";
const USER_INTERFACE: &str = "org.freedesktop.login1.User";
const PREPARE_FOR_SLEEP: &str = "PrepareForSleep";
const LOCK: &str = "Lock";
const UNLOCK: &str = "Unlock";
const INHIBIT: &str = "Inhibit";
const INHIBIT_WHAT: &str = "sleep";
const INHIBIT_WHY: &str = "Hide screenshot surfaces before suspend";
const INHIBIT_MODE: &str = "delay";

const DEFAULT_EVENT_CAPACITY: usize = 16;
const MAX_EVENT_CAPACITY: usize = 128;
const DEFAULT_SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_INHIBITOR_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_SLEEP_ACKNOWLEDGEMENT_TIMEOUT: Duration = Duration::from_secs(4);
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(20);
const ACKNOWLEDGEMENT_IDLE: u8 = 0;
const ACKNOWLEDGEMENT_WAITING: u8 = 1;
const ACKNOWLEDGEMENT_CLAIMED: u8 = 2;

/// A lock or sleep transition observed from this process's logind session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleEvent {
    /// logind is about to suspend the machine.
    SleepStarting,
    /// logind reports that the machine has resumed.
    SleepFinished,
    /// This process's logind session was locked.
    Locked,
    /// This process's logind session was unlocked.
    Unlocked,
    /// Monitoring could not start or stopped unexpectedly.
    MonitorFailed(LifecycleMonitorFailure),
}

/// Non-sensitive failure categories emitted by [`LifecycleMonitor`].
///
/// The underlying D-Bus error string is intentionally not retained: lifecycle
/// events and daemon logs never need image, path, session-id, or bus-address
/// data to decide on a fail-safe action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleMonitorFailure {
    SystemBusUnavailable,
    SessionLookupFailed,
    SignalSubscriptionFailed,
    SetupTimedOut,
    InhibitorAcquisitionFailed,
    InhibitorAcquisitionTimedOut,
    InhibitorReacquisitionFailed,
    InhibitorReacquisitionTimedOut,
    SleepAcknowledgementTimedOut,
    SleepAcknowledgementUnavailable,
    InvalidSignal,
    ConnectionClosed,
    WorkerPanicked,
}

/// Resource and timing bounds for the lifecycle worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleMonitorConfig {
    /// Application name displayed by logind while the sleep inhibitor is held.
    pub application: &'static str,
    /// Maximum number of undrained owner-loop events.
    pub event_capacity: usize,
    /// Maximum total time for system-bus connection, session lookup, and
    /// signal subscription.
    pub setup_timeout: Duration,
    /// Maximum time for each initial or post-resume logind inhibitor request.
    pub inhibitor_timeout: Duration,
    /// Maximum time logind is held after `PrepareForSleep(true)` while the
    /// owner synchronously tears down screenshot surfaces.
    pub sleep_acknowledgement_timeout: Duration,
    /// Maximum time [`LifecycleMonitor::shutdown`] or `Drop` waits for the
    /// cancellable worker to finish.
    pub shutdown_timeout: Duration,
}

impl Default for LifecycleMonitorConfig {
    fn default() -> Self {
        Self {
            application: "Ovenling",
            event_capacity: DEFAULT_EVENT_CAPACITY,
            setup_timeout: DEFAULT_SETUP_TIMEOUT,
            inhibitor_timeout: DEFAULT_INHIBITOR_TIMEOUT,
            sleep_acknowledgement_timeout: DEFAULT_SLEEP_ACKNOWLEDGEMENT_TIMEOUT,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }
}

/// Failure to allocate a lifecycle monitor worker.
#[derive(Debug, Error)]
pub enum LifecycleMonitorStartError {
    #[error("lifecycle event capacity must be between 1 and {MAX_EVENT_CAPACITY}")]
    InvalidEventCapacity,
    #[error("lifecycle timeouts must all be non-zero")]
    InvalidTimeout,
    #[error("failed to spawn lifecycle monitor worker")]
    Spawn(#[source] io::Error),
    #[error("lifecycle monitor startup failed: {0:?}")]
    Startup(LifecycleMonitorFailure),
}

/// Failure to finish the lifecycle worker cleanly.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleMonitorShutdownError {
    #[error("lifecycle monitor did not stop within {0:?}")]
    TimedOut(Duration),
    #[error("lifecycle monitor worker panicked")]
    WorkerPanicked,
}

/// Failure to acknowledge a delivered sleep-starting event.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleMonitorAcknowledgeError {
    #[error("the lifecycle monitor has stopped")]
    MonitorStopped,
    #[error("no sleep-starting event is awaiting acknowledgement")]
    NoSleepTransitionPending,
    #[error("the sleep-starting event has already been acknowledged")]
    AlreadyAcknowledged,
    #[error("the bounded sleep acknowledgement channel is unavailable")]
    ChannelUnavailable,
}

#[derive(Debug)]
struct LifecycleShutdownSignal {
    stop: Arc<AtomicBool>,
    waker: Mutex<Option<Waker>>,
}

impl LifecycleShutdownSignal {
    fn new(stop: Arc<AtomicBool>) -> Self {
        Self {
            stop,
            waker: Mutex::new(None),
        }
    }

    fn request(&self) {
        self.stop.store(true, Ordering::Release);
        let waker = self
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn poll_requested(&self, context: &Context<'_>) -> Poll<()> {
        if self.stop.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        let mut registered = self
            .waker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.stop.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        if registered
            .as_ref()
            .is_none_or(|waker| !waker.will_wake(context.waker()))
        {
            *registered = Some(context.waker().clone());
        }
        Poll::Pending
    }
}

/// Handle polled by the daemon owner loop.
///
/// Events are delivered through a bounded channel. The worker applies
/// backpressure rather than dropping a lock or sleep transition; while the
/// queue is full it still checks the shutdown flag every 20 ms.
#[derive(Debug)]
pub struct LifecycleMonitor {
    events: Receiver<LifecycleEvent>,
    completion_published: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    shutdown_signal: Arc<LifecycleShutdownSignal>,
    sleep_acknowledgements: SyncSender<()>,
    sleep_acknowledgement_state: Arc<AtomicU8>,
    finished: Receiver<()>,
    worker: Option<JoinHandle<()>>,
    shutdown_timeout: Duration,
    initial_locked: bool,
}

impl LifecycleMonitor {
    /// Starts a logind monitor and acquires its sleep delay inhibitor.
    ///
    /// This returns only after signal subscriptions are installed and the
    /// initial inhibitor file descriptor is held. The combined setup and
    /// inhibitor waits are bounded by their configured timeouts.
    ///
    /// # Errors
    ///
    /// Returns an error when the configured bounds are invalid, the worker
    /// thread cannot be allocated, or initial D-Bus setup/inhibition fails.
    /// Runtime D-Bus failures after readiness are events instead.
    pub fn spawn(config: LifecycleMonitorConfig) -> Result<Self, LifecycleMonitorStartError> {
        Self::spawn_with_notifier(config, EventNotifier::default())
    }

    /// Starts the monitor and invokes `owner_wake` after each event is queued
    /// or the worker stops.
    ///
    /// # Errors
    ///
    /// Returns an error when the configured bounds are invalid, the worker
    /// thread cannot be allocated, or initial D-Bus setup/inhibition fails.
    pub fn spawn_with_notifier(
        config: LifecycleMonitorConfig,
        owner_wake: EventNotifier,
    ) -> Result<Self, LifecycleMonitorStartError> {
        Self::spawn_worker_with_notifier(
            config,
            owner_wake,
            move |events, shutdown_signal, acknowledgements, startup| {
                monitor_worker(events, shutdown_signal, acknowledgements, startup, config);
            },
        )
    }

    /// Returns the session lock state captured by the bounded startup
    /// handshake before this monitor was reported ready.
    #[must_use]
    pub const fn initial_locked(&self) -> bool {
        self.initial_locked
    }

    /// Returns the next lifecycle event without blocking the owner loop.
    ///
    /// # Errors
    ///
    /// Returns `Empty` when no event is ready, or `Disconnected` after the
    /// worker has exited and every queued event was drained.
    pub fn try_recv(&self) -> Result<LifecycleEvent, TryRecvError> {
        match self.events.try_recv() {
            Err(TryRecvError::Empty) if self.completion_published.load(Ordering::Acquire) => {
                Err(TryRecvError::Disconnected)
            }
            result => result,
        }
    }

    /// Returns the next lifecycle event, waiting for at most `timeout`.
    ///
    /// # Errors
    ///
    /// Returns `Timeout` when the bound expires, or `Disconnected` after the
    /// worker has exited and every queued event was drained.
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<LifecycleEvent, mpsc::RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// Confirms that the owner has synchronously handled `SleepStarting`.
    ///
    /// This method never blocks: a single atomic transition claims the pending
    /// acknowledgement and a one-slot channel delivers it to the lifecycle
    /// worker. The worker retains logind's delay-inhibitor file descriptor
    /// until this acknowledgement arrives or the configured timeout expires.
    ///
    /// # Errors
    ///
    /// Returns a typed error if the monitor stopped, no sleep transition is
    /// pending, the transition was already acknowledged, or the bounded
    /// channel is unavailable.
    pub fn acknowledge_sleep_starting(&self) -> Result<(), LifecycleMonitorAcknowledgeError> {
        if self.stop.load(Ordering::Acquire) {
            return Err(LifecycleMonitorAcknowledgeError::MonitorStopped);
        }
        match self.sleep_acknowledgement_state.compare_exchange(
            ACKNOWLEDGEMENT_WAITING,
            ACKNOWLEDGEMENT_CLAIMED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(ACKNOWLEDGEMENT_CLAIMED) => {
                return Err(LifecycleMonitorAcknowledgeError::AlreadyAcknowledged);
            }
            Err(_) => return Err(LifecycleMonitorAcknowledgeError::NoSleepTransitionPending),
        }
        match self.sleep_acknowledgements.try_send(()) {
            Ok(()) => Ok(()),
            Err(TrySendError::Disconnected(()) | TrySendError::Full(())) => {
                self.sleep_acknowledgement_state
                    .store(ACKNOWLEDGEMENT_IDLE, Ordering::Release);
                Err(LifecycleMonitorAcknowledgeError::ChannelUnavailable)
            }
        }
    }

    /// Requests shutdown. This operation is idempotent.
    pub fn request_shutdown(&self) {
        self.shutdown_signal.request();
    }

    /// Stops and joins the monitor within the configured shutdown bound.
    ///
    /// # Errors
    ///
    /// Returns an error if the worker exceeds the shutdown bound or panicked.
    pub fn shutdown(mut self) -> Result<(), LifecycleMonitorShutdownError> {
        let result = self.stop_and_join();
        if result.is_err() {
            // The worker only performs cancellable waits. Detaching is a final
            // bounded fallback for a zbus/runtime bug, and avoids blocking the
            // daemon's own orderly shutdown forever.
            self.worker.take();
        }
        result
    }

    #[cfg(test)]
    fn spawn_worker<F>(
        config: LifecycleMonitorConfig,
        worker_main: F,
    ) -> Result<Self, LifecycleMonitorStartError>
    where
        F: FnOnce(
                LifecycleEventSender,
                Arc<AtomicBool>,
                SleepAcknowledgements,
                SyncSender<Result<bool, LifecycleMonitorFailure>>,
            ) + Send
            + 'static,
    {
        Self::spawn_worker_with_notifier(
            config,
            EventNotifier::default(),
            move |events, shutdown_signal, acknowledgements, startup| {
                worker_main(
                    events,
                    Arc::clone(&shutdown_signal.stop),
                    acknowledgements,
                    startup,
                );
            },
        )
    }

    fn spawn_worker_with_notifier<F>(
        config: LifecycleMonitorConfig,
        owner_wake: EventNotifier,
        worker_main: F,
    ) -> Result<Self, LifecycleMonitorStartError>
    where
        F: FnOnce(
                LifecycleEventSender,
                Arc<LifecycleShutdownSignal>,
                SleepAcknowledgements,
                SyncSender<Result<bool, LifecycleMonitorFailure>>,
            ) + Send
            + 'static,
    {
        validate_config(config)?;

        let (events_sender, events) = mpsc::sync_channel(config.event_capacity);
        let events_sender = LifecycleEventSender {
            sender: events_sender,
            owner_wake: owner_wake.clone(),
        };
        let (sleep_acknowledgements, worker_sleep_acknowledgements) = mpsc::sync_channel(1);
        let sleep_acknowledgement_state = Arc::new(AtomicU8::new(ACKNOWLEDGEMENT_IDLE));
        let (startup_sender, startup) = mpsc::sync_channel(1);
        let (finished_sender, finished) = mpsc::sync_channel(1);
        let completion_published = Arc::new(AtomicBool::new(false));
        let worker_completion_published = Arc::clone(&completion_published);
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown_signal = Arc::new(LifecycleShutdownSignal::new(Arc::clone(&stop)));
        let worker_shutdown_signal = Arc::clone(&shutdown_signal);
        let panic_events = events_sender.clone();
        let panic_stop = Arc::clone(&stop);
        let worker_acknowledgements = SleepAcknowledgements {
            receiver: worker_sleep_acknowledgements,
            state: Arc::clone(&sleep_acknowledgement_state),
        };
        let worker = thread::Builder::new()
            .name("ovenling-logind".to_owned())
            .spawn(move || {
                let _finished = FinishedGuard {
                    sender: finished_sender,
                    completion_published: worker_completion_published,
                    owner_wake,
                };
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    worker_main(
                        events_sender,
                        worker_shutdown_signal,
                        worker_acknowledgements,
                        startup_sender,
                    );
                }));
                if let Err(payload) = outcome {
                    let _ = emit_event(
                        &panic_events,
                        &panic_stop,
                        LifecycleEvent::MonitorFailed(LifecycleMonitorFailure::WorkerPanicked),
                    );
                    resume_unwind(payload);
                }
            })
            .map_err(LifecycleMonitorStartError::Spawn)?;

        let mut monitor = Self {
            events,
            completion_published,
            stop,
            shutdown_signal,
            sleep_acknowledgements,
            sleep_acknowledgement_state,
            finished,
            worker: Some(worker),
            shutdown_timeout: config.shutdown_timeout,
            initial_locked: false,
        };
        let startup_bound = config
            .setup_timeout
            .saturating_add(config.inhibitor_timeout)
            .saturating_add(CANCELLATION_POLL_INTERVAL);
        match startup.recv_timeout(startup_bound) {
            Ok(Ok(initial_locked)) => {
                monitor.initial_locked = initial_locked;
                Ok(monitor)
            }
            Ok(Err(failure)) => {
                let _ = monitor.stop_and_join();
                Err(LifecycleMonitorStartError::Startup(failure))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = monitor.stop_and_join();
                Err(LifecycleMonitorStartError::Startup(
                    LifecycleMonitorFailure::SetupTimedOut,
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let failure = match monitor.stop_and_join() {
                    Err(LifecycleMonitorShutdownError::WorkerPanicked) => {
                        LifecycleMonitorFailure::WorkerPanicked
                    }
                    Ok(()) | Err(LifecycleMonitorShutdownError::TimedOut(_)) => {
                        LifecycleMonitorFailure::ConnectionClosed
                    }
                };
                Err(LifecycleMonitorStartError::Startup(failure))
            }
        }
    }

    fn stop_and_join(&mut self) -> Result<(), LifecycleMonitorShutdownError> {
        self.request_shutdown();
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };

        match self.finished.recv_timeout(self.shutdown_timeout) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => worker
                .join()
                .map_err(|_| LifecycleMonitorShutdownError::WorkerPanicked),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.worker = Some(worker);
                Err(LifecycleMonitorShutdownError::TimedOut(
                    self.shutdown_timeout,
                ))
            }
        }
    }
}

impl Drop for LifecycleMonitor {
    fn drop(&mut self) {
        if self.stop_and_join().is_err() {
            self.worker.take();
        }
    }
}

fn validate_config(config: LifecycleMonitorConfig) -> Result<(), LifecycleMonitorStartError> {
    if config.event_capacity == 0 || config.event_capacity > MAX_EVENT_CAPACITY {
        return Err(LifecycleMonitorStartError::InvalidEventCapacity);
    }
    if config.setup_timeout.is_zero()
        || config.inhibitor_timeout.is_zero()
        || config.sleep_acknowledgement_timeout.is_zero()
        || config.shutdown_timeout.is_zero()
    {
        return Err(LifecycleMonitorStartError::InvalidTimeout);
    }
    Ok(())
}

struct FinishedGuard {
    sender: SyncSender<()>,
    completion_published: Arc<AtomicBool>,
    owner_wake: EventNotifier,
}

impl Drop for FinishedGuard {
    fn drop(&mut self) {
        let _ = self.sender.try_send(());
        self.completion_published.store(true, Ordering::Release);
        self.owner_wake.notify();
    }
}

#[derive(Debug, Clone)]
struct LifecycleEventSender {
    sender: SyncSender<LifecycleEvent>,
    owner_wake: EventNotifier,
}

struct SleepAcknowledgements {
    receiver: Receiver<()>,
    state: Arc<AtomicU8>,
}

fn monitor_worker(
    events: LifecycleEventSender,
    shutdown_signal: Arc<LifecycleShutdownSignal>,
    acknowledgements: SleepAcknowledgements,
    startup: SyncSender<Result<bool, LifecycleMonitorFailure>>,
    config: LifecycleMonitorConfig,
) {
    async_io::block_on(async move {
        let stop = Arc::clone(&shutdown_signal.stop);
        let setup = future::race(
            async {
                match prepare_signal_streams().await {
                    Ok(streams) => SetupOutcome::Ready(Box::new(streams)),
                    Err(failure) => SetupOutcome::Failed(LifecycleEvent::MonitorFailed(failure)),
                }
            },
            wait_for_setup_interruption(Arc::clone(&stop), config.setup_timeout),
        )
        .await;

        let mut streams = match setup {
            SetupOutcome::Ready(streams) => *streams,
            SetupOutcome::Failed(event) => {
                let LifecycleEvent::MonitorFailed(failure) = event else {
                    unreachable!("setup failures are monitor failures");
                };
                let _ = startup.try_send(Err(failure));
                return;
            }
            SetupOutcome::Shutdown => return,
            SetupOutcome::TimedOut => {
                let _ = startup.try_send(Err(LifecycleMonitorFailure::SetupTimedOut));
                return;
            }
        };

        let inhibitor = match acquire_inhibitor(
            &streams.manager,
            Arc::clone(&stop),
            config,
            InhibitorAcquisition::Initial,
        )
        .await
        {
            InhibitorOutcome::Acquired(inhibitor) => inhibitor,
            InhibitorOutcome::Failed(failure) => {
                let _ = startup.try_send(Err(failure));
                return;
            }
            InhibitorOutcome::Shutdown => return,
        };
        if startup.try_send(Ok(streams.initial_locked)).is_err() {
            return;
        }
        receive_signals(
            &mut streams,
            inhibitor,
            &events,
            &shutdown_signal,
            &acknowledgements,
            config,
        )
        .await;
    });
}

#[derive(Debug)]
struct SignalStreams {
    manager: Proxy<'static>,
    sleep: SignalStream<'static>,
    session: SessionSignals,
    initial_locked: bool,
}

async fn prepare_signal_streams() -> Result<SignalStreams, LifecycleMonitorFailure> {
    let connection = Connection::system()
        .await
        .map_err(|_| LifecycleMonitorFailure::SystemBusUnavailable)?;
    let manager: Proxy<'static> = Proxy::new_owned(
        connection.clone(),
        LOGIN1_SERVICE.to_owned(),
        MANAGER_PATH.to_owned(),
        MANAGER_INTERFACE.to_owned(),
    )
    .await
    .map_err(|_| LifecycleMonitorFailure::SessionLookupFailed)?;
    // A systemd user service runs in the per-user manager scope rather than
    // the graphical login session scope, so GetSessionByPID cannot identify
    // the session whose lock state the daemon must follow. Resolve logind's
    // active display session for the daemon UID instead.
    let user_path: OwnedObjectPath = manager
        .call("GetUser", &rustix::process::getuid().as_raw())
        .await
        .map_err(|_| LifecycleMonitorFailure::SessionLookupFailed)?;
    let user: Proxy<'static> = Proxy::new_owned(
        connection.clone(),
        LOGIN1_SERVICE.to_owned(),
        user_path,
        USER_INTERFACE.to_owned(),
    )
    .await
    .map_err(|_| LifecycleMonitorFailure::SessionLookupFailed)?;
    let display: (String, OwnedObjectPath) = user
        .get_property("Display")
        .await
        .map_err(|_| LifecycleMonitorFailure::SessionLookupFailed)?;
    let session_path = display_session_path(display)?;
    let session: Proxy<'static> = Proxy::new_owned(
        connection,
        LOGIN1_SERVICE.to_owned(),
        session_path,
        SESSION_INTERFACE.to_owned(),
    )
    .await
    .map_err(|_| LifecycleMonitorFailure::SessionLookupFailed)?;

    let sleep = manager
        .receive_signal(PREPARE_FOR_SLEEP)
        .await
        .map_err(|_| LifecycleMonitorFailure::SignalSubscriptionFailed)?;
    let session_signals = receive_session_signals(&session).await?;
    // Subscribe before reading the advisory state. A transition racing this
    // query remains queued in `session_signals`; duplicate lock-state events
    // are harmless to the owner's idempotent state flags.
    let initial_locked = session
        .get_property::<bool>(LOCKED_HINT)
        .await
        .map_err(|_| LifecycleMonitorFailure::SessionLookupFailed)?;

    Ok(SignalStreams {
        manager,
        sleep,
        session: session_signals,
        initial_locked,
    })
}

type SessionSignals = IntoStream<Join<SignalStream<'static>, SignalStream<'static>>>;

async fn receive_session_signals(
    session: &Proxy<'_>,
) -> Result<SessionSignals, LifecycleMonitorFailure> {
    // PropertiesChanged uses the D-Bus Properties interface. Keep zbus's
    // unique-owner validation for each subscription and merge in receive
    // order so a property update cannot overtake a Lock/Unlock signal.
    let properties = Proxy::new_owned(
        session.connection().clone(),
        session.destination().to_owned(),
        session.path().to_owned(),
        PROPERTIES_INTERFACE.to_owned(),
    )
    .await
    .map_err(|_| LifecycleMonitorFailure::SignalSubscriptionFailed)?;
    let session_signals = session
        .receive_all_signals()
        .await
        .map_err(|_| LifecycleMonitorFailure::SignalSubscriptionFailed)?;
    let property_signals = properties
        .receive_signal_with_args(PROPERTIES_CHANGED, &[(0, SESSION_INTERFACE)])
        .await
        .map_err(|_| LifecycleMonitorFailure::SignalSubscriptionFailed)?;
    Ok(ordered_stream::OrderedStreamExt::into_stream(
        ordered_stream::join(session_signals, property_signals),
    ))
}

fn display_session_path(
    (session_id, session_path): (String, OwnedObjectPath),
) -> Result<OwnedObjectPath, LifecycleMonitorFailure> {
    if session_id.is_empty() || session_path.as_str() == "/" {
        Err(LifecycleMonitorFailure::SessionLookupFailed)
    } else {
        Ok(session_path)
    }
}

enum SetupOutcome {
    Ready(Box<SignalStreams>),
    Failed(LifecycleEvent),
    Shutdown,
    TimedOut,
}

async fn wait_for_setup_interruption(stop: Arc<AtomicBool>, timeout: Duration) -> SetupOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        if stop.load(Ordering::Acquire) {
            return SetupOutcome::Shutdown;
        }
        let now = Instant::now();
        if now >= deadline {
            return SetupOutcome::TimedOut;
        }
        Timer::after(CANCELLATION_POLL_INTERVAL.min(deadline - now)).await;
    }
}

enum SignalWake {
    Sleep(Option<zbus::Message>),
    Session(Option<zbus::Message>),
    Shutdown,
}

#[derive(Debug, Clone, Copy)]
enum InhibitorAcquisition {
    Initial,
    Resume,
}

enum InhibitorOutcome {
    Acquired(OwnedFd),
    Failed(LifecycleMonitorFailure),
    Shutdown,
}

async fn acquire_inhibitor(
    manager: &Proxy<'static>,
    stop: Arc<AtomicBool>,
    config: LifecycleMonitorConfig,
    acquisition: InhibitorAcquisition,
) -> InhibitorOutcome {
    let timeout = config.inhibitor_timeout;
    future::race(
        async {
            let result: zbus::Result<OwnedFd> = manager
                .call(
                    INHIBIT,
                    &(INHIBIT_WHAT, config.application, INHIBIT_WHY, INHIBIT_MODE),
                )
                .await;
            match result {
                Ok(inhibitor) => InhibitorOutcome::Acquired(inhibitor),
                Err(_) => InhibitorOutcome::Failed(match acquisition {
                    InhibitorAcquisition::Initial => {
                        LifecycleMonitorFailure::InhibitorAcquisitionFailed
                    }
                    InhibitorAcquisition::Resume => {
                        LifecycleMonitorFailure::InhibitorReacquisitionFailed
                    }
                }),
            }
        },
        wait_for_inhibitor_interruption(stop, timeout, acquisition),
    )
    .await
}

async fn wait_for_inhibitor_interruption(
    stop: Arc<AtomicBool>,
    timeout: Duration,
    acquisition: InhibitorAcquisition,
) -> InhibitorOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        if stop.load(Ordering::Acquire) {
            return InhibitorOutcome::Shutdown;
        }
        let now = Instant::now();
        if now >= deadline {
            return InhibitorOutcome::Failed(match acquisition {
                InhibitorAcquisition::Initial => {
                    LifecycleMonitorFailure::InhibitorAcquisitionTimedOut
                }
                InhibitorAcquisition::Resume => {
                    LifecycleMonitorFailure::InhibitorReacquisitionTimedOut
                }
            });
        }
        Timer::after(CANCELLATION_POLL_INTERVAL.min(deadline - now)).await;
    }
}

enum SleepStartOutcome {
    Acknowledged,
    Failed(LifecycleMonitorFailure),
    Shutdown,
}

fn begin_sleep<I>(
    inhibitor: &mut Option<I>,
    events: &LifecycleEventSender,
    stop: &AtomicBool,
    acknowledgements: &SleepAcknowledgements,
    timeout: Duration,
) -> SleepStartOutcome {
    if acknowledgements
        .state
        .compare_exchange(
            ACKNOWLEDGEMENT_IDLE,
            ACKNOWLEDGEMENT_WAITING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return SleepStartOutcome::Failed(LifecycleMonitorFailure::SleepAcknowledgementUnavailable);
    }
    if !emit_event(events, stop, LifecycleEvent::SleepStarting) {
        acknowledgements
            .state
            .store(ACKNOWLEDGEMENT_IDLE, Ordering::Release);
        return SleepStartOutcome::Shutdown;
    }

    let outcome = wait_for_sleep_acknowledgement(acknowledgements, stop, timeout);
    // Releasing this descriptor is logind's signal that screenshot surfaces
    // have been torn down and suspend may proceed. It must happen after the
    // owner acknowledgement, never merely after event publication.
    inhibitor.take();
    outcome
}

fn wait_for_sleep_acknowledgement(
    acknowledgements: &SleepAcknowledgements,
    stop: &AtomicBool,
    timeout: Duration,
) -> SleepStartOutcome {
    let deadline = Instant::now() + timeout;
    loop {
        if stop.load(Ordering::Acquire) {
            acknowledgements
                .state
                .store(ACKNOWLEDGEMENT_IDLE, Ordering::Release);
            return SleepStartOutcome::Shutdown;
        }
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match acknowledgements
            .receiver
            .recv_timeout(CANCELLATION_POLL_INTERVAL.min(deadline - now))
        {
            Ok(()) => {
                acknowledgements
                    .state
                    .store(ACKNOWLEDGEMENT_IDLE, Ordering::Release);
                return SleepStartOutcome::Acknowledged;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                acknowledgements
                    .state
                    .store(ACKNOWLEDGEMENT_IDLE, Ordering::Release);
                return SleepStartOutcome::Failed(
                    LifecycleMonitorFailure::SleepAcknowledgementUnavailable,
                );
            }
        }
    }

    // If the non-blocking owner API won the atomic claim exactly at the
    // deadline, allow one cancellation-poll quantum for its immediate send.
    // This keeps the handshake bounded while avoiding a false timeout race.
    if acknowledgements.state.load(Ordering::Acquire) == ACKNOWLEDGEMENT_CLAIMED {
        match acknowledgements
            .receiver
            .recv_timeout(CANCELLATION_POLL_INTERVAL)
        {
            Ok(()) => {
                acknowledgements
                    .state
                    .store(ACKNOWLEDGEMENT_IDLE, Ordering::Release);
                return SleepStartOutcome::Acknowledged;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                acknowledgements
                    .state
                    .store(ACKNOWLEDGEMENT_IDLE, Ordering::Release);
                return SleepStartOutcome::Failed(
                    LifecycleMonitorFailure::SleepAcknowledgementUnavailable,
                );
            }
        }
    }
    acknowledgements
        .state
        .store(ACKNOWLEDGEMENT_IDLE, Ordering::Release);
    SleepStartOutcome::Failed(LifecycleMonitorFailure::SleepAcknowledgementTimedOut)
}

async fn receive_signals(
    streams: &mut SignalStreams,
    initial_inhibitor: OwnedFd,
    events: &LifecycleEventSender,
    shutdown_signal: &Arc<LifecycleShutdownSignal>,
    acknowledgements: &SleepAcknowledgements,
    config: LifecycleMonitorConfig,
) {
    let stop = &shutdown_signal.stop;
    let mut inhibitor = Some(initial_inhibitor);
    let mut sleeping = false;
    loop {
        let wake = future::race(
            async { SignalWake::Sleep(streams.sleep.next().await) },
            future::race(
                async { SignalWake::Session(streams.session.next().await) },
                wait_for_shutdown(Arc::clone(shutdown_signal)),
            ),
        )
        .await;

        let event = match wake {
            SignalWake::Sleep(Some(message)) => {
                let event = match decode_sleep_event(&message) {
                    Ok(event) => event,
                    Err(failure) => {
                        let _ = emit_event(events, stop, LifecycleEvent::MonitorFailed(failure));
                        return;
                    }
                };
                match event {
                    LifecycleEvent::SleepStarting if !sleeping => {
                        match begin_sleep(
                            &mut inhibitor,
                            events,
                            stop,
                            acknowledgements,
                            config.sleep_acknowledgement_timeout,
                        ) {
                            SleepStartOutcome::Acknowledged => sleeping = true,
                            SleepStartOutcome::Failed(failure) => {
                                let _ = emit_event(
                                    events,
                                    stop,
                                    LifecycleEvent::MonitorFailed(failure),
                                );
                                return;
                            }
                            SleepStartOutcome::Shutdown => return,
                        }
                        continue;
                    }
                    LifecycleEvent::SleepFinished if sleeping => {
                        match acquire_inhibitor(
                            &streams.manager,
                            Arc::clone(stop),
                            config,
                            InhibitorAcquisition::Resume,
                        )
                        .await
                        {
                            InhibitorOutcome::Acquired(reacquired) => {
                                inhibitor = Some(reacquired);
                                sleeping = false;
                            }
                            InhibitorOutcome::Failed(failure) => {
                                let _ = emit_event(
                                    events,
                                    stop,
                                    LifecycleEvent::MonitorFailed(failure),
                                );
                                return;
                            }
                            InhibitorOutcome::Shutdown => return,
                        }
                        LifecycleEvent::SleepFinished
                    }
                    // logind transitions are state notifications. Ignore a
                    // duplicate edge rather than releasing or reacquiring the
                    // inhibitor twice.
                    LifecycleEvent::SleepStarting | LifecycleEvent::SleepFinished => continue,
                    _ => unreachable!("sleep decoding only returns sleep events"),
                }
            }
            SignalWake::Session(Some(message)) => {
                let Some(event) = decode_session_event(&message) else {
                    continue;
                };
                event
            }
            SignalWake::Sleep(None) | SignalWake::Session(None) => {
                LifecycleEvent::MonitorFailed(LifecycleMonitorFailure::ConnectionClosed)
            }
            SignalWake::Shutdown => return,
        };

        let terminal = matches!(event, LifecycleEvent::MonitorFailed(_));
        if !emit_event(events, stop, event) || terminal {
            return;
        }
    }
}

async fn wait_for_shutdown(shutdown_signal: Arc<LifecycleShutdownSignal>) -> SignalWake {
    std::future::poll_fn(|context| shutdown_signal.poll_requested(context)).await;
    SignalWake::Shutdown
}

fn decode_sleep_event(message: &zbus::Message) -> Result<LifecycleEvent, LifecycleMonitorFailure> {
    message
        .body()
        .deserialize::<bool>()
        .map(|starting| {
            if starting {
                LifecycleEvent::SleepStarting
            } else {
                LifecycleEvent::SleepFinished
            }
        })
        .map_err(|_| LifecycleMonitorFailure::InvalidSignal)
}

fn lock_event(locked: bool) -> LifecycleEvent {
    if locked {
        LifecycleEvent::Locked
    } else {
        LifecycleEvent::Unlocked
    }
}

fn decode_session_event(message: &zbus::Message) -> Option<LifecycleEvent> {
    let header = message.header();
    let interface = header.interface()?.as_str();
    let member = header.member()?.as_str();
    match (interface, member) {
        (SESSION_INTERFACE, LOCK) => Some(LifecycleEvent::Locked),
        (SESSION_INTERFACE, UNLOCK) => Some(LifecycleEvent::Unlocked),
        (PROPERTIES_INTERFACE, PROPERTIES_CHANGED) => {
            let invalid = Some(LifecycleEvent::MonitorFailed(
                LifecycleMonitorFailure::InvalidSignal,
            ));
            let Ok((interface, changed, invalidated)) =
                message
                    .body()
                    .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
            else {
                return invalid;
            };
            if interface != SESSION_INTERFACE {
                return None;
            }
            if let Some(value) = changed.get(LOCKED_HINT) {
                match bool::try_from(value) {
                    Ok(locked) => Some(lock_event(locked)),
                    Err(_) => invalid,
                }
            } else if invalidated.iter().any(|property| property == LOCKED_HINT) {
                // logind's LockedHint contract emits the value on change.
                // Losing that value must disable capture rather than infer an
                // unlock or block reception of lock/suspend notifications.
                invalid
            } else {
                None
            }
        }
        _ => None,
    }
}

fn emit_event(sender: &LifecycleEventSender, stop: &AtomicBool, event: LifecycleEvent) -> bool {
    let mut pending = event;
    loop {
        match sender.sender.try_send(pending) {
            Ok(()) => {
                sender.owner_wake.notify();
                return true;
            }
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(event)) => pending = event,
        }
        if stop.load(Ordering::Acquire) {
            return false;
        }
        thread::park_timeout(CANCELLATION_POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::atomic::AtomicUsize, task::Wake};
    use zbus::message::Message;

    #[derive(Debug)]
    struct CountingWake(AtomicUsize);

    struct TestSession(Arc<AtomicBool>);

    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl TestSession {
        #[zbus(property)]
        fn locked_hint(&self) -> bool {
            self.0.load(Ordering::Acquire)
        }
    }

    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn test_config() -> LifecycleMonitorConfig {
        LifecycleMonitorConfig {
            application: "Test",
            event_capacity: 1,
            setup_timeout: Duration::from_millis(100),
            inhibitor_timeout: Duration::from_millis(100),
            sleep_acknowledgement_timeout: Duration::from_millis(100),
            shutdown_timeout: Duration::from_millis(500),
        }
    }

    #[test]
    fn active_display_session_path_must_identify_a_real_session() {
        let path = OwnedObjectPath::try_from("/org/freedesktop/login1/session/_34").unwrap();
        assert_eq!(
            display_session_path(("4".to_owned(), path.clone())),
            Ok(path)
        );

        let root = OwnedObjectPath::try_from("/").unwrap();
        assert_eq!(
            display_session_path((String::new(), root.clone())),
            Err(LifecycleMonitorFailure::SessionLookupFailed)
        );
        assert_eq!(
            display_session_path(("4".to_owned(), root)),
            Err(LifecycleMonitorFailure::SessionLookupFailed)
        );
    }

    #[test]
    fn shutdown_signal_wakes_a_registered_waiter_without_a_timer() {
        let stop = Arc::new(AtomicBool::new(false));
        let signal = LifecycleShutdownSignal::new(Arc::clone(&stop));
        let wake = Arc::new(CountingWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&wake));
        let context = Context::from_waker(&waker);

        assert_eq!(signal.poll_requested(&context), Poll::Pending);
        signal.request();
        signal.request();

        assert!(stop.load(Ordering::Acquire));
        assert_eq!(wake.0.load(Ordering::Relaxed), 1);
        assert_eq!(signal.poll_requested(&context), Poll::Ready(()));
    }

    #[test]
    fn prepare_for_sleep_true_and_false_map_to_distinct_events() {
        let starting = Message::signal(MANAGER_PATH, MANAGER_INTERFACE, PREPARE_FOR_SLEEP)
            .unwrap()
            .build(&true)
            .unwrap();
        let finished = Message::signal(MANAGER_PATH, MANAGER_INTERFACE, PREPARE_FOR_SLEEP)
            .unwrap()
            .build(&false)
            .unwrap();

        assert_eq!(
            decode_sleep_event(&starting),
            Ok(LifecycleEvent::SleepStarting)
        );
        assert_eq!(
            decode_sleep_event(&finished),
            Ok(LifecycleEvent::SleepFinished)
        );
    }

    #[test]
    fn malformed_sleep_signal_fails_closed_without_preserving_body_data() {
        let message = Message::signal(MANAGER_PATH, MANAGER_INTERFACE, PREPARE_FOR_SLEEP)
            .unwrap()
            .build(&"not-a-boolean")
            .unwrap();

        assert_eq!(
            decode_sleep_event(&message),
            Err(LifecycleMonitorFailure::InvalidSignal)
        );
    }

    #[test]
    fn session_lock_and_unlock_are_recognized_and_other_members_are_ignored() {
        let lock = Message::signal(
            "/org/freedesktop/login1/session/_test",
            SESSION_INTERFACE,
            LOCK,
        )
        .unwrap()
        .build(&())
        .unwrap();
        let unlock = Message::signal(
            "/org/freedesktop/login1/session/_test",
            SESSION_INTERFACE,
            UNLOCK,
        )
        .unwrap()
        .build(&())
        .unwrap();
        let changed = Message::signal(
            "/org/freedesktop/login1/session/_test",
            SESSION_INTERFACE,
            "PropertiesChanged",
        )
        .unwrap()
        .build(&())
        .unwrap();

        assert_eq!(decode_session_event(&lock), Some(LifecycleEvent::Locked));
        assert_eq!(
            decode_session_event(&unlock),
            Some(LifecycleEvent::Unlocked)
        );
        assert_eq!(decode_session_event(&changed), None);
    }

    #[test]
    fn session_subscription_receives_property_updates_in_lock_signal_order() {
        async_io::block_on(async {
            let (server_socket, client_socket) = std::os::unix::net::UnixStream::pair().unwrap();
            let locked = Arc::new(AtomicBool::new(true));
            let (server, client) = future::zip(
                zbus::connection::Builder::async_io_unix_stream(server_socket)
                    .server(zbus::Guid::generate())
                    .unwrap()
                    .p2p()
                    .unique_name(":1.1")
                    .unwrap()
                    .serve_at(
                        "/org/freedesktop/login1/session/_test",
                        TestSession(Arc::clone(&locked)),
                    )
                    .unwrap()
                    .build(),
                zbus::connection::Builder::async_io_unix_stream(client_socket)
                    .p2p()
                    .build(),
            )
            .await;
            let server = server.unwrap();
            let session = Proxy::new_owned(
                client.unwrap(),
                ":1.1".to_owned(),
                "/org/freedesktop/login1/session/_test".to_owned(),
                SESSION_INTERFACE.to_owned(),
            )
            .await
            .unwrap();
            let mut signals = receive_session_signals(&session).await.unwrap();
            assert!(session.get_property::<bool>(LOCKED_HINT).await.unwrap());

            // A directed signal with the right path still needs the logind
            // sender identity; bus subscription rules alone are insufficient.
            let forged_unlock = Message::signal(session.path(), SESSION_INTERFACE, UNLOCK)
                .unwrap()
                .sender(":1.999")
                .unwrap()
                .build(&())
                .unwrap();
            server.send(&forged_unlock).await.unwrap();
            let forged_property =
                Message::signal(session.path(), PROPERTIES_INTERFACE, PROPERTIES_CHANGED)
                    .unwrap()
                    .sender(":1.999")
                    .unwrap()
                    .build(&(
                        SESSION_INTERFACE,
                        HashMap::from([(LOCKED_HINT, zbus::zvariant::Value::from(false))]),
                        Vec::<&str>::new(),
                    ))
                    .unwrap();
            server.send(&forged_property).await.unwrap();

            // A different session must not affect this daemon's lock state.
            server
                .emit_signal(
                    None::<&str>,
                    "/org/freedesktop/login1/session/_other",
                    SESSION_INTERFACE,
                    UNLOCK,
                    &(),
                )
                .await
                .unwrap();
            // Start with the advisory state locked, as in a daemon restart
            // during a lock. Then unlock using only the property notification.
            for is_locked in [true, false] {
                locked.store(is_locked, Ordering::Release);
                server
                    .emit_signal(
                        None::<&str>,
                        session.path(),
                        PROPERTIES_INTERFACE,
                        PROPERTIES_CHANGED,
                        &(
                            SESSION_INTERFACE,
                            HashMap::from([(LOCKED_HINT, zbus::zvariant::Value::from(is_locked))]),
                            Vec::<&str>::new(),
                        ),
                    )
                    .await
                    .unwrap();
            }
            server
                .emit_signal(None::<&str>, session.path(), SESSION_INTERFACE, LOCK, &())
                .await
                .unwrap();
            server
                .emit_signal(None::<&str>, session.path(), SESSION_INTERFACE, UNLOCK, &())
                .await
                .unwrap();

            for expected in [
                LifecycleEvent::Locked,
                LifecycleEvent::Unlocked,
                LifecycleEvent::Locked,
                LifecycleEvent::Unlocked,
            ] {
                let message = future::race(async { signals.next().await.unwrap() }, async {
                    Timer::after(Duration::from_secs(2)).await;
                    panic!("session lock notification did not reach the monitor");
                })
                .await;
                assert_eq!(decode_session_event(&message), Some(expected));
            }
        });
    }

    #[test]
    fn locked_hint_changes_report_both_lock_edges_without_session_signals() {
        for (locked, expected) in [
            (true, LifecycleEvent::Locked),
            (false, LifecycleEvent::Unlocked),
        ] {
            let changed = HashMap::from([
                ("LockedHint", zbus::zvariant::Value::from(locked)),
                ("Active", zbus::zvariant::Value::from(true)),
            ]);
            let message = Message::signal(
                "/org/freedesktop/login1/session/_test",
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
            )
            .unwrap()
            .build(&(SESSION_INTERFACE, changed, Vec::<&str>::new()))
            .unwrap();

            assert_eq!(decode_session_event(&message), Some(expected));
        }
    }

    #[test]
    fn unrelated_property_changes_do_not_unlock_the_session() {
        for (interface, property) in [
            (SESSION_INTERFACE, "Active"),
            (USER_INTERFACE, "LockedHint"),
        ] {
            let changed = HashMap::from([(property, zbus::zvariant::Value::from(false))]);
            let message = Message::signal(
                "/org/freedesktop/login1/session/_test",
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
            )
            .unwrap()
            .build(&(interface, changed, Vec::<&str>::new()))
            .unwrap();

            assert_eq!(decode_session_event(&message), None);
        }
    }

    #[test]
    fn malformed_locked_hint_fails_closed() {
        let changed = HashMap::from([("LockedHint", zbus::zvariant::Value::from("false"))]);
        let message = Message::signal(
            "/org/freedesktop/login1/session/_test",
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
        )
        .unwrap()
        .build(&(SESSION_INTERFACE, changed, Vec::<&str>::new()))
        .unwrap();

        assert_eq!(
            decode_session_event(&message),
            Some(LifecycleEvent::MonitorFailed(
                LifecycleMonitorFailure::InvalidSignal
            ))
        );
    }

    #[test]
    fn unexpected_locked_hint_invalidation_fails_closed() {
        let message = Message::signal(
            "/org/freedesktop/login1/session/_test",
            PROPERTIES_INTERFACE,
            PROPERTIES_CHANGED,
        )
        .unwrap()
        .build(&(
            SESSION_INTERFACE,
            HashMap::<&str, zbus::zvariant::Value<'_>>::new(),
            vec![LOCKED_HINT],
        ))
        .unwrap();

        assert_eq!(
            decode_session_event(&message),
            Some(LifecycleEvent::MonitorFailed(
                LifecycleMonitorFailure::InvalidSignal
            ))
        );
    }

    #[test]
    fn config_rejects_unbounded_or_zero_sized_resources() {
        let mut config = test_config();
        config.event_capacity = 0;
        assert!(matches!(
            validate_config(config),
            Err(LifecycleMonitorStartError::InvalidEventCapacity)
        ));

        config.event_capacity = MAX_EVENT_CAPACITY + 1;
        assert!(matches!(
            validate_config(config),
            Err(LifecycleMonitorStartError::InvalidEventCapacity)
        ));

        config.event_capacity = 1;
        config.setup_timeout = Duration::ZERO;
        assert!(matches!(
            validate_config(config),
            Err(LifecycleMonitorStartError::InvalidTimeout)
        ));
    }

    #[test]
    fn startup_handshake_carries_the_initial_locked_state() {
        let monitor =
            LifecycleMonitor::spawn_worker(test_config(), |_events, stop, _acks, startup| {
                startup.send(Ok(true)).unwrap();
                while !stop.load(Ordering::Acquire) {
                    thread::yield_now();
                }
            })
            .unwrap();

        assert!(monitor.initial_locked());
        monitor.shutdown().unwrap();
    }

    #[test]
    fn queued_lifecycle_event_notifies_the_owner() {
        let (observed, notifications) = mpsc::channel();
        let monitor = LifecycleMonitor::spawn_worker_with_notifier(
            test_config(),
            EventNotifier::new(move || {
                observed.send(()).unwrap();
            }),
            |events, shutdown_signal, _acks, startup| {
                startup.send(Ok(false)).unwrap();
                assert!(emit_event(
                    &events,
                    &shutdown_signal.stop,
                    LifecycleEvent::Locked
                ));
            },
        )
        .unwrap();

        notifications
            .recv_timeout(Duration::from_millis(100))
            .unwrap();
        assert_eq!(
            monitor.recv_timeout(Duration::from_millis(100)).unwrap(),
            LifecycleEvent::Locked
        );
        monitor.shutdown().unwrap();
    }

    #[test]
    fn shutdown_unblocks_a_worker_backpressured_by_a_full_event_queue() {
        let monitor =
            LifecycleMonitor::spawn_worker(test_config(), |events, stop, _acks, startup| {
                startup.send(Ok(false)).unwrap();
                assert!(emit_event(&events, &stop, LifecycleEvent::Locked));
                let _ = emit_event(&events, &stop, LifecycleEvent::Unlocked);
            })
            .unwrap();

        let started = Instant::now();
        monitor.shutdown().unwrap();

        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn worker_panics_are_typed_and_the_thread_remains_joinable() {
        let monitor =
            LifecycleMonitor::spawn_worker(test_config(), |_events, _stop, _acks, startup| {
                startup.send(Ok(false)).unwrap();
                panic!("test panic");
            })
            .unwrap();

        assert_eq!(
            monitor.recv_timeout(Duration::from_millis(200)).unwrap(),
            LifecycleEvent::MonitorFailed(LifecycleMonitorFailure::WorkerPanicked)
        );
        assert_eq!(
            monitor.shutdown(),
            Err(LifecycleMonitorShutdownError::WorkerPanicked)
        );
    }

    #[derive(Debug)]
    struct DropProbe(Arc<AtomicBool>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn delay_inhibitor_is_retained_until_owner_acknowledgement() {
        let dropped = Arc::new(AtomicBool::new(false));
        let worker_dropped = Arc::clone(&dropped);
        let monitor = LifecycleMonitor::spawn_worker(
            test_config(),
            move |events, stop, acknowledgements, startup| {
                let mut inhibitor = Some(DropProbe(worker_dropped));
                startup.send(Ok(false)).unwrap();
                assert!(matches!(
                    begin_sleep(
                        &mut inhibitor,
                        &events,
                        &stop,
                        &acknowledgements,
                        Duration::from_millis(200),
                    ),
                    SleepStartOutcome::Acknowledged
                ));
                assert!(inhibitor.is_none());
                let _ = emit_event(&events, &stop, LifecycleEvent::Unlocked);
            },
        )
        .unwrap();

        assert_eq!(
            monitor.recv_timeout(Duration::from_millis(100)).unwrap(),
            LifecycleEvent::SleepStarting
        );
        assert!(!dropped.load(Ordering::Acquire));
        monitor.acknowledge_sleep_starting().unwrap();
        assert_eq!(
            monitor.recv_timeout(Duration::from_millis(100)).unwrap(),
            LifecycleEvent::Unlocked
        );
        assert!(dropped.load(Ordering::Acquire));
        monitor.shutdown().unwrap();
    }

    #[test]
    fn missing_owner_acknowledgement_fails_typed_and_releases_inhibitor() {
        let dropped = Arc::new(AtomicBool::new(false));
        let worker_dropped = Arc::clone(&dropped);
        let monitor = LifecycleMonitor::spawn_worker(
            test_config(),
            move |events, stop, acknowledgements, startup| {
                let mut inhibitor = Some(DropProbe(worker_dropped));
                startup.send(Ok(false)).unwrap();
                let SleepStartOutcome::Failed(failure) = begin_sleep(
                    &mut inhibitor,
                    &events,
                    &stop,
                    &acknowledgements,
                    Duration::from_millis(20),
                ) else {
                    panic!("sleep acknowledgement unexpectedly succeeded");
                };
                let _ = emit_event(&events, &stop, LifecycleEvent::MonitorFailed(failure));
            },
        )
        .unwrap();

        assert_eq!(
            monitor.recv_timeout(Duration::from_millis(100)).unwrap(),
            LifecycleEvent::SleepStarting
        );
        assert_eq!(
            monitor.recv_timeout(Duration::from_millis(100)).unwrap(),
            LifecycleEvent::MonitorFailed(LifecycleMonitorFailure::SleepAcknowledgementTimedOut)
        );
        assert!(dropped.load(Ordering::Acquire));
        assert_eq!(
            monitor.acknowledge_sleep_starting(),
            Err(LifecycleMonitorAcknowledgeError::NoSleepTransitionPending)
        );
        monitor.shutdown().unwrap();
    }

    #[test]
    fn inhibitor_timeouts_distinguish_initial_acquisition_and_reacquisition() {
        let initial = async_io::block_on(wait_for_inhibitor_interruption(
            Arc::new(AtomicBool::new(false)),
            Duration::from_millis(1),
            InhibitorAcquisition::Initial,
        ));
        let resume = async_io::block_on(wait_for_inhibitor_interruption(
            Arc::new(AtomicBool::new(false)),
            Duration::from_millis(1),
            InhibitorAcquisition::Resume,
        ));

        assert!(matches!(
            initial,
            InhibitorOutcome::Failed(LifecycleMonitorFailure::InhibitorAcquisitionTimedOut)
        ));
        assert!(matches!(
            resume,
            InhibitorOutcome::Failed(LifecycleMonitorFailure::InhibitorReacquisitionTimedOut)
        ));
    }

    #[test]
    fn spawn_returns_only_after_worker_reports_inhibitor_ready() {
        let inhibitor_dropped = Arc::new(AtomicBool::new(false));
        let worker_dropped = Arc::clone(&inhibitor_dropped);
        let started = Instant::now();
        let monitor = LifecycleMonitor::spawn_worker(
            test_config(),
            move |_events, stop, _acknowledgements, startup| {
                let _inhibitor = DropProbe(worker_dropped);
                thread::sleep(Duration::from_millis(20));
                startup.send(Ok(false)).unwrap();
                while !stop.load(Ordering::Acquire) {
                    thread::park_timeout(CANCELLATION_POLL_INTERVAL);
                }
            },
        )
        .unwrap();

        assert!(started.elapsed() >= Duration::from_millis(20));
        assert!(!inhibitor_dropped.load(Ordering::Acquire));
        monitor.shutdown().unwrap();
        assert!(inhibitor_dropped.load(Ordering::Acquire));
    }

    #[test]
    fn startup_inhibitor_failure_is_returned_instead_of_degraded() {
        let result = LifecycleMonitor::spawn_worker(
            test_config(),
            |_events, _stop, _acknowledgements, startup| {
                startup
                    .send(Err(LifecycleMonitorFailure::InhibitorAcquisitionFailed))
                    .unwrap();
            },
        );

        assert!(matches!(
            result,
            Err(LifecycleMonitorStartError::Startup(
                LifecycleMonitorFailure::InhibitorAcquisitionFailed
            ))
        ));
    }
}
