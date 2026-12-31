//! Thread-owned X11 and Wayland clipboard selection service.
//!
//! Ext/wlr data-control ownership uses a connection independent from capture
//! and editor surfaces. Core data-device ownership stays on the initiating
//! runtime connection, then moves to its own event queue and bounded thread.
//! Both forms keep an `image/png` selection alive after initiating surfaces are
//! torn down. Commands, event reports, live protocol sources, and pending
//! transfer writes are all bounded. Clipboard payload contents are never
//! formatted or logged.
//! Optional startup retries use interruptible, capped backoff. Copy
//! requests during recovery are rejected and never replayed.
//! Losing a connection after readiness remains terminal for the owner to handle.

use std::{
    collections::BTreeMap,
    fmt,
    io::ErrorKind,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    memory::{ImageMemoryBudget, ImageMemoryReservation, MemoryError},
    notification::EventNotifier,
};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::Errno,
};
use thiserror::Error;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::WaylandError,
    event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_registry, wl_seat,
    },
};

use ovenling_wayland::{
    WaylandSetupWatchdog, WaylandSetupWatchdogOutcome, connect_wayland_to_env_cancellable,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1, ext_data_control_manager_v1, ext_data_control_offer_v1,
    ext_data_control_source_v1,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1,
};

const PNG_MIME_TYPE: &str = "image/png";
const MAX_CHANNEL_CAPACITY: usize = 1_024;
const MAX_LIVE_SOURCES: usize = 32;
const WRITER_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const CLIPBOARD_SETUP_TIMEOUT: Duration = Duration::from_secs(5);
const CLIPBOARD_INITIAL_RETRY_DELAY: Duration = Duration::from_secs(1);
const CLIPBOARD_MAXIMUM_RETRY_DELAY: Duration = Duration::from_secs(30);
#[allow(
    clippy::duration_suboptimal_units,
    reason = "Duration::from_mins is newer than the workspace MSRV"
)]
const MAX_TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);

/// Clipboard protocol selected for the service-owned Wayland connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipboardBackend {
    /// X11 CLIPBOARD selection owned by the background process.
    X11,
    ExtDataControlV1,
    WlrDataControlV1,
    CoreDataDevice,
}

/// Stable, content-free failure classification reported by the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipboardFailure {
    Connect,
    Registry,
    NoDataControlBackend,
    InputSerialRequired,
    InvalidCoreClaim,
    NoPointerKeyboardSeat,
    SeatRemoved,
    DeviceFinished,
    Dispatch,
    Flush,
    Disconnected,
    SourceLimit,
    GenerationOverflow,
    UnsupportedMimeType,
    TransferQueueFull,
    TransferSetup,
    TransferWrite,
    TransferTimedOut,
    TransferCancelled,
    WorkerSpawn,
    WorkerPanicked,
}

/// Lifecycle of the dedicated clipboard connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClipboardLifecycle {
    Starting,
    /// Initial setup failed; the same worker is waiting or attempting recovery.
    Retrying,
    Ready,
    Failed,
    Stopped,
}

/// Authoritative status snapshot available even if event reports were not drained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardStatus {
    pub lifecycle: ClipboardLifecycle,
    /// Whether this service ever completed backend discovery and became
    /// usable. This remains true after failure so an owner can distinguish
    /// startup degradation from loss of a live Wayland connection.
    pub ever_ready: bool,
    pub backend: Option<ClipboardBackend>,
    pub claimed: bool,
    pub request_id: Option<u64>,
    pub generation: Option<u64>,
    /// Most recent claim-cancellation command processed and flushed to the
    /// compositor. This remains authoritative when the bounded event queue
    /// drops its corresponding report.
    pub last_rollback_request_id: Option<u64>,
    pub last_failure: Option<ClipboardFailure>,
    pub dropped_event_reports: u64,
}

impl Default for ClipboardStatus {
    fn default() -> Self {
        Self {
            lifecycle: ClipboardLifecycle::Starting,
            ever_ready: false,
            backend: None,
            claimed: false,
            request_id: None,
            generation: None,
            last_rollback_request_id: None,
            last_failure: None,
            dropped_event_reports: 0,
        }
    }
}

/// Bounded asynchronous reports emitted by the clipboard thread and writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardEvent {
    BackendReady {
        backend: ClipboardBackend,
    },
    Claimed {
        backend: ClipboardBackend,
        request_id: u64,
        generation: u64,
        byte_len: usize,
    },
    Cancelled {
        backend: ClipboardBackend,
        request_id: u64,
        generation: u64,
        was_current: bool,
    },
    Cleared {
        backend: ClipboardBackend,
    },
    TransferCompleted {
        backend: ClipboardBackend,
        request_id: u64,
        generation: u64,
        byte_len: usize,
    },
    Failure {
        backend: Option<ClipboardBackend>,
        request_id: Option<u64>,
        generation: Option<u64>,
        failure: ClipboardFailure,
    },
    Stopped,
}

/// Resource and latency bounds for the clipboard service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardServiceConfig {
    /// Use a native X11 selection instead of connecting to Wayland.
    pub x11: bool,
    /// Retry only initial Wayland setup. A lost, previously ready connection
    /// remains terminal so the caller can decide how to recover.
    pub retry_startup: bool,
    pub maximum_png_bytes: usize,
    pub command_capacity: usize,
    pub event_capacity: usize,
    pub transfer_capacity: usize,
    pub transfer_timeout: Duration,
}

impl Default for ClipboardServiceConfig {
    fn default() -> Self {
        Self {
            x11: false,
            retry_startup: false,
            maximum_png_bytes: 256 * 1024 * 1024,
            command_capacity: 32,
            event_capacity: 128,
            transfer_capacity: 16,
            transfer_timeout: Duration::from_secs(5),
        }
    }
}

impl ClipboardServiceConfig {
    fn validate(self) -> Result<Self, ClipboardServiceError> {
        if self.maximum_png_bytes == 0 {
            return Err(ClipboardServiceError::InvalidConfig(
                "maximum_png_bytes must be positive",
            ));
        }
        for (name, value) in [
            ("command_capacity", self.command_capacity),
            ("event_capacity", self.event_capacity),
            ("transfer_capacity", self.transfer_capacity),
        ] {
            if !(1..=MAX_CHANNEL_CAPACITY).contains(&value) {
                return Err(ClipboardServiceError::InvalidConfig(match name {
                    "command_capacity" => "command_capacity must be between 1 and 1024",
                    "event_capacity" => "event_capacity must be between 1 and 1024",
                    _ => "transfer_capacity must be between 1 and 1024",
                }));
            }
        }
        if self.transfer_timeout.is_zero() || self.transfer_timeout > MAX_TRANSFER_TIMEOUT {
            return Err(ClipboardServiceError::InvalidConfig(
                "transfer_timeout must be positive and at most sixty seconds",
            ));
        }
        Ok(self)
    }
}

/// Synchronous API submission/startup errors. Wayland failures are reported
/// through [`ClipboardStatus`] and [`ClipboardEvent`].
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ClipboardServiceError {
    #[error("invalid clipboard service configuration: {0}")]
    InvalidConfig(&'static str),
    #[error("clipboard PNG payload must not be empty")]
    EmptyPayload,
    #[error("clipboard PNG payload uses {actual} bytes, exceeding the {limit}-byte limit")]
    PayloadTooLarge { actual: usize, limit: usize },
    #[error("clipboard image-memory budget is exhausted: required {required} bytes, limit {limit}")]
    MemoryBudgetExceeded { required: u64, limit: u64 },
    #[error("clipboard payload reservation belongs to a different image-memory budget")]
    ForeignMemoryReservation,
    #[error(
        "clipboard payload reservation covers {reserved} bytes, but the PNG needs {required} bytes"
    )]
    InsufficientMemoryReservation { reserved: u64, required: u64 },
    #[error("clipboard command queue is full")]
    CommandQueueFull,
    #[error("clipboard service is no longer running")]
    ServiceStopped,
    #[error("clipboard service is recovering from a startup failure")]
    StartupRetrying,
    #[error("could not create the clipboard command wakeup socket")]
    WakeupCreation,
    #[error("could not spawn the clipboard service thread")]
    ThreadSpawn,
    #[error("the clipboard service thread panicked")]
    ThreadPanicked,
    #[error("clipboard request identifiers are exhausted")]
    RequestIdExhausted,
    #[error("clipboard source generations are exhausted")]
    GenerationExhausted,
    #[error("the active clipboard backend does not use an input serial")]
    CoreBackendInactive,
}

/// Cloneable capability for claiming the core clipboard on the same Wayland
/// client connection which received an input serial.
///
/// Construct this from the editor or pin runtime's existing registry. It does
/// not open a connection and cannot accept a serial from another client.
#[derive(Clone)]
pub struct CoreClipboardConnection {
    connection: Connection,
    registry: wl_registry::WlRegistry,
    manager_name: u32,
    manager_version: u32,
}

impl fmt::Debug for CoreClipboardConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CoreClipboardConnection")
            .field("manager_name", &self.manager_name)
            .field("manager_version", &self.manager_version)
            .finish_non_exhaustive()
    }
}

impl CoreClipboardConnection {
    /// Captures the core data-device global from an existing client
    /// connection. `None` means the compositor did not advertise it.
    #[must_use]
    pub fn from_globals(connection: &Connection, globals: &GlobalList) -> Option<Self> {
        if !proxy_belongs_to_connection(globals.registry(), connection) {
            return None;
        }
        let global = globals
            .contents()
            .clone_list()
            .into_iter()
            .filter(|global| {
                global.interface == wl_data_device_manager::WlDataDeviceManager::interface().name
                    && global.version >= 1
            })
            .min_by_key(|global| global.name)?;
        Some(Self {
            connection: connection.clone(),
            registry: globals.registry().clone(),
            manager_name: global.name,
            manager_version: global
                .version
                .min(wl_data_device_manager::WlDataDeviceManager::interface().version),
        })
    }
}

fn proxy_belongs_to_connection(proxy: &impl Proxy, connection: &Connection) -> bool {
    proxy.is_alive()
        && proxy
            .backend()
            .upgrade()
            .is_some_and(|backend| backend == connection.backend())
}

/// A focused helper retaining its own core selection and connection.
/// Dropping the owner must synchronously terminate it and close all transfers.
pub trait ExternalClipboardOwner: Send + 'static {
    /// Dispatch until the helper changes state or the service wake fd is readable.
    /// Return false when the helper has relinquished its selection.
    ///
    /// # Errors
    /// Returns a stable failure if the helper connection or dispatch fails.
    fn dispatch(&mut self, wake: &UnixStream) -> Result<bool, ClipboardFailure>;
}

/// One validated PNG claim awaiting activation with a connection-local input
/// serial. Payload bytes are intentionally omitted from `Debug` output.
pub struct CoreClipboardRequest {
    payload: OwnedPayload,
    generation: u64,
    config: ClipboardServiceConfig,
    reports: ReportSink,
    owner_slot: CoreOwnerSlot,
}

impl fmt::Debug for CoreClipboardRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CoreClipboardRequest")
            .field("request_id", &self.payload.request_id)
            .field("generation", &self.generation)
            .field("byte_len", &self.payload.bytes.len())
            .finish_non_exhaustive()
    }
}

impl CoreClipboardRequest {
    #[must_use]
    pub const fn request_id(&self) -> u64 {
        self.payload.request_id
    }

    /// Validated payload for a focused helper on a different Wayland connection.
    #[must_use]
    pub fn png_bytes(&self) -> &[u8] {
        &self.payload.bytes
    }

    /// Adopt a helper that has flushed its connection-local selection claim.
    /// The caller must budget the helper's copy before sending the payload.
    ///
    /// # Errors
    /// Returns a cancellation, worker setup or owner activation failure.
    pub fn adopt_external(
        self,
        owner: Box<dyn ExternalClipboardOwner>,
        cancelled: &AtomicBool,
    ) -> Result<(), ClipboardFailure> {
        if cancelled.load(Ordering::Acquire) {
            self.reject(ClipboardFailure::TransferCancelled);
            return Err(ClipboardFailure::TransferCancelled);
        }
        let result = CoreClipboardOwner::external(&self, owner);
        if let Err(failure) = result {
            self.reports.failure(
                Some(ClipboardBackend::CoreDataDevice),
                Some(self.payload.request_id),
                Some(self.generation),
                failure,
                false,
            );
        }
        result
    }

    /// Claims the regular selection through core `wl_data_device` on the
    /// runtime connection which received `serial`.
    ///
    /// The request is flushed before a normal [`ClipboardEvent::Claimed`] is
    /// emitted. Ownership then moves to a bounded background dispatcher and
    /// survives teardown of the initiating editor or pin surfaces.
    ///
    /// # Errors
    ///
    /// Returns a stable protocol/service failure. A failed activation never
    /// installs a live owner in the clipboard service.
    pub fn claim(
        self,
        connection: &CoreClipboardConnection,
        seat: &wl_seat::WlSeat,
        serial: u32,
        cancelled: &AtomicBool,
    ) -> Result<(), ClipboardFailure> {
        let request_id = self.payload.request_id;
        let generation = self.generation;
        let reports = self.reports.clone();
        let result = CoreClipboardOwner::claim(&self, connection, seat, serial, cancelled);
        if let Err(failure) = result {
            reports.failure(
                Some(ClipboardBackend::CoreDataDevice),
                Some(request_id),
                Some(generation),
                failure,
                false,
            );
        }
        result
    }

    /// Reports that the initiating runtime could not provide a valid
    /// connection-local input serial. This consumes the request without
    /// claiming or changing the selection.
    pub fn reject(self, failure: ClipboardFailure) {
        self.reports.failure(
            Some(ClipboardBackend::CoreDataDevice),
            Some(self.payload.request_id),
            Some(self.generation),
            failure,
            false,
        );
    }
}

/// Handle to the dedicated connection-owning clipboard thread.
pub struct ClipboardService {
    commands: Option<SyncSender<Command>>,
    wake_writer: UnixStream,
    events: Receiver<ClipboardEvent>,
    status: Arc<Mutex<ClipboardStatus>>,
    next_request_id: AtomicU64,
    next_core_generation: AtomicU64,
    config: ClipboardServiceConfig,
    memory_budget: ImageMemoryBudget,
    reports: ReportSink,
    core_owner: CoreOwnerSlot,
    stop: Arc<AtomicBool>,
    worker_finished: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for ClipboardService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClipboardService")
            .field("status", &self.status())
            .field("config", &self.config)
            .field("memory_budget", &self.memory_budget)
            .field("thread_running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl ClipboardService {
    /// Starts a worker which connects to Wayland from inside its own thread.
    /// This never claims the clipboard until [`Self::claim_png`] is called.
    ///
    /// # Errors
    ///
    /// Returns an error when limits are invalid, the wakeup pair cannot be
    /// created, or the clipboard thread cannot be spawned.
    pub fn spawn(config: ClipboardServiceConfig) -> Result<Self, ClipboardServiceError> {
        let maximum_png_bytes = u64::try_from(config.maximum_png_bytes).map_err(|_| {
            ClipboardServiceError::InvalidConfig(
                "maximum_png_bytes does not fit the memory counter",
            )
        })?;
        Self::spawn_with_budget(config, ImageMemoryBudget::new(maximum_png_bytes))
    }

    /// Starts the service against a process-wide image-payload budget.
    ///
    /// Every queued claim, live protocol source, and pending writer job shares
    /// one reservation for its immutable PNG allocation.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid limits, local socket creation, or thread startup.
    pub fn spawn_with_budget(
        config: ClipboardServiceConfig,
        memory_budget: ImageMemoryBudget,
    ) -> Result<Self, ClipboardServiceError> {
        Self::spawn_with_budget_and_notifier(config, memory_budget, EventNotifier::default())
    }

    /// Starts the service with a wake notifier for its owner loop.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid limits, local socket creation, or thread startup.
    pub fn spawn_with_budget_and_notifier(
        config: ClipboardServiceConfig,
        memory_budget: ImageMemoryBudget,
        notifier: EventNotifier,
    ) -> Result<Self, ClipboardServiceError> {
        let config = config.validate()?;
        let (wake_reader, wake_writer) =
            UnixStream::pair().map_err(|_| ClipboardServiceError::WakeupCreation)?;
        wake_reader
            .set_nonblocking(true)
            .map_err(|_| ClipboardServiceError::WakeupCreation)?;
        wake_writer
            .set_nonblocking(true)
            .map_err(|_| ClipboardServiceError::WakeupCreation)?;
        let (command_sender, command_receiver) = mpsc::sync_channel(config.command_capacity);
        let (event_sender, event_receiver) = mpsc::sync_channel(config.event_capacity);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events: event_sender.clone(),
            status: Arc::clone(&status),
            notifier,
        };
        let thread_reports = reports.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let worker_finished = Arc::new(AtomicBool::new(false));
        let thread_finished = Arc::clone(&worker_finished);
        let completion_notifier = reports.notifier.clone();
        let thread = thread::Builder::new()
            .name("ovenling-clipboard".to_owned())
            .spawn(move || {
                let _completion = ClipboardThreadCompletion {
                    finished: thread_finished,
                    notifier: completion_notifier,
                };
                clipboard_thread(
                    &wake_reader,
                    &command_receiver,
                    &thread_reports,
                    config,
                    &thread_stop,
                );
            })
            .map_err(|_| ClipboardServiceError::ThreadSpawn)?;

        Ok(Self {
            commands: Some(command_sender),
            wake_writer,
            events: event_receiver,
            status,
            next_request_id: AtomicU64::new(1),
            next_core_generation: AtomicU64::new(1),
            config,
            memory_budget,
            core_owner: CoreOwnerSlot::new(reports.clone()),
            reports,
            stop,
            worker_finished,
            thread: Some(thread),
        })
    }

    /// Claims or replaces the regular clipboard selection with `image/png`.
    /// The command retains the supplied allocation by reference-counted ownership.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty or oversized payload, a full command
    /// queue, or a service which has already stopped.
    pub fn claim_png(&self, bytes: Arc<[u8]>) -> Result<u64, ClipboardServiceError> {
        if bytes.is_empty() {
            return Err(ClipboardServiceError::EmptyPayload);
        }
        if bytes.len() > self.config.maximum_png_bytes {
            return Err(ClipboardServiceError::PayloadTooLarge {
                actual: bytes.len(),
                limit: self.config.maximum_png_bytes,
            });
        }
        let byte_len = u64::try_from(bytes.len()).map_err(|_| {
            ClipboardServiceError::MemoryBudgetExceeded {
                required: u64::MAX,
                limit: self.memory_budget.limit(),
            }
        })?;
        let reservation = self
            .memory_budget
            .try_reserve(byte_len)
            .map_err(|error| memory_budget_error(&error, self.memory_budget.limit()))?;
        self.claim_png_budgeted(bytes, reservation)
    }

    /// Claims a PNG whose allocation is already charged to this service's
    /// shared process budget. Cloning the lease does not double-charge the
    /// reference-counted payload.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid payloads or reservations, or if the
    /// bounded service command cannot be queued.
    pub fn claim_png_budgeted(
        &self,
        bytes: Arc<[u8]>,
        reservation: ImageMemoryReservation,
    ) -> Result<u64, ClipboardServiceError> {
        submit_clipboard_claim(&self.status, || {
            let payload = self.prepare_payload(bytes, reservation)?;
            let request_id = payload.request_id;
            self.submit(Command::ClaimPng { payload })?;
            Ok(request_id)
        })
    }

    /// Validates a core clipboard claim for activation on the editor or pin
    /// connection which received the triggering input serial.
    ///
    /// # Errors
    ///
    /// Returns an error when core is not the active fallback, the payload or
    /// reservation is invalid, or identifiers are exhausted.
    pub fn prepare_core_png_budgeted(
        &self,
        bytes: Arc<[u8]>,
        reservation: ImageMemoryReservation,
    ) -> Result<CoreClipboardRequest, ClipboardServiceError> {
        let status = self.status();
        if status.lifecycle != ClipboardLifecycle::Ready
            || status.backend != Some(ClipboardBackend::CoreDataDevice)
            || self.is_finished()
        {
            return Err(ClipboardServiceError::CoreBackendInactive);
        }
        let payload = self.prepare_payload(bytes, reservation)?;
        let generation = allocate_generation(&self.next_core_generation)?;
        Ok(CoreClipboardRequest {
            payload,
            generation,
            config: self.config,
            reports: self.reports.clone(),
            owner_slot: self.core_owner.clone(),
        })
    }

    fn prepare_payload(
        &self,
        bytes: Arc<[u8]>,
        reservation: ImageMemoryReservation,
    ) -> Result<OwnedPayload, ClipboardServiceError> {
        if bytes.is_empty() {
            return Err(ClipboardServiceError::EmptyPayload);
        }
        if bytes.len() > self.config.maximum_png_bytes {
            return Err(ClipboardServiceError::PayloadTooLarge {
                actual: bytes.len(),
                limit: self.config.maximum_png_bytes,
            });
        }
        if !self.memory_budget.owns(&reservation) {
            return Err(ClipboardServiceError::ForeignMemoryReservation);
        }
        let required = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if reservation.bytes() < required {
            return Err(ClipboardServiceError::InsufficientMemoryReservation {
                reserved: reservation.bytes(),
                required,
            });
        }
        let request_id = allocate_request_id(&self.next_request_id)?;
        Ok(OwnedPayload {
            request_id,
            bytes,
            reservation,
        })
    }

    /// Cancels `request_id` if it is still this service's current claim.
    ///
    /// When a prior `Cookie Cutter` claim exists, the service recreates that
    /// selection from its retained, reference-counted PNG. Wayland data-source
    /// objects are single-use, so a restored claim receives a fresh internal
    /// generation while retaining its original request identifier. A stale
    /// request is ignored and cannot disturb a newer selection.
    ///
    /// # Errors
    ///
    /// Returns an error if the bounded command queue is full or stopped.
    pub fn cancel_claim(&self, request_id: u64) -> Result<(), ClipboardServiceError> {
        if self.status().backend == Some(ClipboardBackend::CoreDataDevice) {
            return self.core_owner.cancel_claim(request_id);
        }
        self.submit(Command::CancelClaim { request_id })
    }

    /// Clears the regular clipboard selection owned through this service.
    ///
    /// # Errors
    ///
    /// Returns an error if the bounded command queue is full or stopped.
    pub fn clear(&self) -> Result<(), ClipboardServiceError> {
        if self.status().backend == Some(ClipboardBackend::CoreDataDevice) {
            return self.core_owner.clear();
        }
        self.submit(Command::Clear)
    }

    /// Returns an authoritative content-free status snapshot.
    #[must_use]
    pub fn status(&self) -> ClipboardStatus {
        lock_status(&self.status).clone()
    }

    /// Returns whether the clipboard worker has already exited.
    ///
    /// This liveness check is independent of the last status/event update, so
    /// an unexpected worker panic cannot leave callers reporting a stale Ready
    /// snapshot.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.worker_finished.load(Ordering::Acquire)
            || self.thread.as_ref().is_none_or(JoinHandle::is_finished)
            || self.core_owner.has_panicked_owner()
    }

    /// Returns one pending report without waiting.
    pub fn try_event(&self) -> Option<ClipboardEvent> {
        self.events.try_recv().ok()
    }

    /// Waits for one report for at most `timeout`.
    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<ClipboardEvent> {
        self.events.recv_timeout(timeout).ok()
    }

    /// Clears the selection, stops both workers, and joins the service thread.
    ///
    /// # Errors
    ///
    /// Returns an error if the core owner or worker fails to shut down, or if
    /// the shutdown command cannot be delivered while the worker still needs it.
    pub fn shutdown(mut self) -> Result<(), ClipboardServiceError> {
        self.stop.store(true, Ordering::Release);
        let core_result = self.core_owner.shutdown();
        let submit_result = self.submit(Command::Shutdown);
        self.commands.take();
        let _ = wake(&self.wake_writer);
        self.join_thread()?;
        core_result?;
        // The stop flag can let the worker exit before the command or its wake arrives.
        match submit_result {
            Err(ClipboardServiceError::ServiceStopped)
                if self.status().lifecycle == ClipboardLifecycle::Stopped =>
            {
                Ok(())
            }
            result => result,
        }
    }

    fn submit(&self, command: Command) -> Result<(), ClipboardServiceError> {
        let commands = self
            .commands
            .as_ref()
            .ok_or(ClipboardServiceError::ServiceStopped)?;
        match commands.try_send(command) {
            Ok(()) => wake(&self.wake_writer),
            Err(TrySendError::Full(_)) => Err(ClipboardServiceError::CommandQueueFull),
            Err(TrySendError::Disconnected(_)) => Err(ClipboardServiceError::ServiceStopped),
        }
    }

    fn join_thread(&mut self) -> Result<(), ClipboardServiceError> {
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| ClipboardServiceError::ThreadPanicked)?;
        }
        Ok(())
    }
}

fn submit_clipboard_claim(
    status: &Mutex<ClipboardStatus>,
    submit: impl FnOnce() -> Result<u64, ClipboardServiceError>,
) -> Result<u64, ClipboardServiceError> {
    // Linearize acceptance with startup_retrying: a request is either queued
    // before the failed attempt is drained, or rejected throughout recovery.
    let status = lock_status(status);
    if status.lifecycle == ClipboardLifecycle::Retrying {
        return Err(ClipboardServiceError::StartupRetrying);
    }
    let result = submit();
    drop(status);
    result
}

fn allocate_request_id(counter: &AtomicU64) -> Result<u64, ClipboardServiceError> {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(1)
        })
        .map_err(|_| ClipboardServiceError::RequestIdExhausted)
}

fn allocate_generation(counter: &AtomicU64) -> Result<u64, ClipboardServiceError> {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(1)
        })
        .map_err(|_| ClipboardServiceError::GenerationExhausted)
}

impl Drop for ClipboardService {
    fn drop(&mut self) {
        let _ = self.core_owner.shutdown();
        if self.thread.is_none() {
            return;
        }
        self.stop.store(true, Ordering::Release);
        if let Some(commands) = self.commands.take() {
            let _ = commands.try_send(Command::Shutdown);
            drop(commands);
        }
        let _ = wake(&self.wake_writer);
        let _ = self.join_thread();
    }
}

enum Command {
    ClaimPng { payload: OwnedPayload },
    CancelClaim { request_id: u64 },
    Clear,
    Shutdown,
}

impl fmt::Debug for Command {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClaimPng { payload } => formatter
                .debug_struct("ClaimPng")
                .field("request_id", &payload.request_id)
                .field("byte_len", &payload.bytes.len())
                .finish(),
            Self::CancelClaim { request_id } => formatter
                .debug_struct("CancelClaim")
                .field("request_id", request_id)
                .finish(),
            Self::Clear => formatter.write_str("Clear"),
            Self::Shutdown => formatter.write_str("Shutdown"),
        }
    }
}

#[derive(Clone)]
struct OwnedPayload {
    request_id: u64,
    bytes: Arc<[u8]>,
    reservation: ImageMemoryReservation,
}

#[derive(Clone)]
struct CoreOwnerSlot {
    owner: Arc<Mutex<Option<CoreClipboardOwner>>>,
    reports: ReportSink,
}

impl fmt::Debug for CoreOwnerSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let owner = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        formatter
            .debug_struct("CoreOwnerSlot")
            .field("request_id", &owner.as_ref().map(|owner| owner.request_id))
            .finish_non_exhaustive()
    }
}

impl CoreOwnerSlot {
    fn new(reports: ReportSink) -> Self {
        Self {
            owner: Arc::new(Mutex::new(None)),
            reports,
        }
    }

    fn has_panicked_owner(&self) -> bool {
        self.owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(CoreClipboardOwner::panicked)
    }

    fn install(
        &self,
        owner: CoreClipboardOwner,
        byte_len: usize,
        generation: u64,
    ) -> Result<(), ClipboardFailure> {
        let request_id = owner.request_id;
        let (previous, failed, activation_failed) = {
            let mut slot = self
                .owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous = slot.replace(owner);
            // Publishing while holding the slot lock linearizes a concurrent
            // rollback after installation and before its normal Claim report.
            self.reports.claimed(
                ClipboardBackend::CoreDataDevice,
                request_id,
                generation,
                byte_len,
            );
            let activation_result = slot
                .as_mut()
                .map_or(Err(ClipboardServiceError::ServiceStopped), |installed| {
                    installed.activate()
                });
            let activation_failed = activation_result.is_err();
            let failed = activation_failed.then(|| slot.take()).flatten();
            (previous, failed, activation_failed)
        };
        if let Some(previous) = previous {
            previous.retire();
        }
        if activation_failed {
            if let Some(mut failed) = failed {
                let _ = failed.join();
            }
            self.reports.failure(
                Some(ClipboardBackend::CoreDataDevice),
                Some(request_id),
                Some(generation),
                ClipboardFailure::WorkerSpawn,
                true,
            );
            return Err(ClipboardFailure::WorkerSpawn);
        }
        Ok(())
    }

    fn cancel_claim(&self, request_id: u64) -> Result<(), ClipboardServiceError> {
        let finished_owner = {
            let mut slot = self
                .owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(owner) = slot.as_ref() else {
                self.reports
                    .rollback_acknowledged(ClipboardBackend::CoreDataDevice, request_id);
                return Ok(());
            };
            if owner.is_finished() {
                slot.take()
            } else {
                if owner.request_id != request_id {
                    self.reports
                        .rollback_acknowledged(ClipboardBackend::CoreDataDevice, request_id);
                    return Ok(());
                }
                match owner.submit(CoreOwnerCommand::Cancel { request_id }) {
                    Ok(()) => return Ok(()),
                    Err(ClipboardServiceError::ServiceStopped) => slot.take(),
                    Err(error) => return Err(error),
                }
            }
        };
        if let Some(mut owner) = finished_owner {
            owner.join()?;
        }
        self.reports
            .rollback_acknowledged(ClipboardBackend::CoreDataDevice, request_id);
        Ok(())
    }

    fn clear(&self) -> Result<(), ClipboardServiceError> {
        let finished_owner = {
            let mut slot = self
                .owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(owner) = slot.as_ref() else {
                self.reports.cleared(ClipboardBackend::CoreDataDevice);
                return Ok(());
            };
            if owner.is_finished() {
                slot.take()
            } else {
                match owner.submit(CoreOwnerCommand::Clear) {
                    Ok(()) => return Ok(()),
                    Err(ClipboardServiceError::ServiceStopped) => slot.take(),
                    Err(error) => return Err(error),
                }
            }
        };
        if let Some(mut owner) = finished_owner {
            owner.join()?;
        }
        self.reports.cleared(ClipboardBackend::CoreDataDevice);
        Ok(())
    }

    fn shutdown(&self) -> Result<(), ClipboardServiceError> {
        let owner = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        owner.map_or(Ok(()), CoreClipboardOwner::shutdown)
    }
}

struct CoreClipboardOwner {
    request_id: u64,
    commands: SyncSender<CoreOwnerCommand>,
    wake_writer: UnixStream,
    activation: Option<SyncSender<()>>,
    completion: Arc<CoreOwnerCompletion>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct CoreOwnerCompletion {
    finished: AtomicBool,
    panicked: AtomicBool,
}

impl fmt::Debug for CoreClipboardOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CoreClipboardOwner")
            .field("request_id", &self.request_id)
            .field(
                "thread_running",
                &self
                    .thread
                    .as_ref()
                    .is_some_and(|thread| !thread.is_finished()),
            )
            .finish_non_exhaustive()
    }
}

impl CoreClipboardOwner {
    fn is_finished(&self) -> bool {
        self.completion.finished.load(Ordering::Acquire)
            || self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    fn panicked(&self) -> bool {
        self.completion.panicked.load(Ordering::Acquire)
    }

    fn activate(&mut self) -> Result<(), ClipboardServiceError> {
        let Some(activation) = self.activation.take() else {
            return Ok(());
        };
        activation
            .try_send(())
            .map_err(|_| ClipboardServiceError::ServiceStopped)
    }

    fn claim(
        request: &CoreClipboardRequest,
        context: &CoreClipboardConnection,
        seat: &wl_seat::WlSeat,
        serial: u32,
        cancelled: &AtomicBool,
    ) -> Result<(), ClipboardFailure> {
        if !proxy_belongs_to_connection(seat, &context.connection) {
            return Err(ClipboardFailure::InvalidCoreClaim);
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(ClipboardFailure::TransferCancelled);
        }
        let (wake_reader, wake_writer) =
            UnixStream::pair().map_err(|_| ClipboardFailure::WorkerSpawn)?;
        wake_reader
            .set_nonblocking(true)
            .map_err(|_| ClipboardFailure::WorkerSpawn)?;
        wake_writer
            .set_nonblocking(true)
            .map_err(|_| ClipboardFailure::WorkerSpawn)?;
        let (commands, command_receiver) = mpsc::sync_channel(request.config.command_capacity);
        let writer = WriterWorker::spawn(
            request.config.transfer_capacity,
            request.config.transfer_timeout,
            request.reports.clone(),
        )?;
        let mut event_queue = context.connection.new_event_queue::<CoreClipboardState>();
        let queue_handle = event_queue.handle();
        let manager: wl_data_device_manager::WlDataDeviceManager = context.registry.bind(
            context.manager_name,
            context.manager_version,
            &queue_handle,
            (),
        );
        let device = manager.get_data_device(seat, &queue_handle, ());
        let source_data = SourceData {
            backend: ClipboardBackend::CoreDataDevice,
            request_id: request.payload.request_id,
            generation: request.generation,
            payload: request.payload.clone(),
        };
        let source = manager.create_data_source(&queue_handle, source_data.clone());
        source.offer(PNG_MIME_TYPE.to_owned());
        device.set_selection(Some(&source), serial);
        context
            .connection
            .flush()
            .map_err(|_| ClipboardFailure::Flush)?;
        if cancelled.load(Ordering::Acquire) {
            device.set_selection(None, serial);
            let _ = context.connection.flush();
            source.destroy();
            if device.version() >= 2 {
                device.release();
            }
            return Err(ClipboardFailure::TransferCancelled);
        }

        let request_id = request.payload.request_id;
        let generation = request.generation;
        let byte_len = request.payload.bytes.len();
        let reports = request.reports.clone();
        let connection = context.connection.clone();
        let mut state = CoreClipboardState {
            _manager: manager,
            device,
            source,
            source_data,
            incoming_offer: None,
            selection_offer: None,
            writer: writer.commands.clone(),
            reports: reports.clone(),
            source_cancelled: false,
        };
        let (activation, activated) = mpsc::sync_channel(1);
        let completion = Arc::new(CoreOwnerCompletion::default());
        let thread_completion = Arc::clone(&completion);
        let completion_reports = reports.clone();
        let completion_notifier = reports.notifier.clone();
        let thread = thread::Builder::new()
            .name("ovenling-core-clipboard".to_owned())
            .spawn(move || {
                let _completion = CoreOwnerThreadCompletion {
                    state: thread_completion,
                    reports: completion_reports,
                    notifier: completion_notifier,
                    request_id,
                    generation,
                };
                if activated.recv().is_err() {
                    state.destroy();
                    writer.shutdown();
                    let _ = connection.flush();
                    return;
                }
                let result = core_owner_loop(
                    &connection,
                    &mut event_queue,
                    &mut state,
                    &wake_reader,
                    &command_receiver,
                    serial,
                );
                let source_was_cancelled = state.source_cancelled;
                state.destroy();
                writer.shutdown();
                let _ = connection.flush();
                if let Err(failure) = result
                    && !source_was_cancelled
                {
                    reports.failure(
                        Some(ClipboardBackend::CoreDataDevice),
                        Some(request_id),
                        Some(generation),
                        failure,
                        true,
                    );
                }
            });
        let Ok(thread) = thread else {
            // Dropping the captured state destroys the just-created source.
            // Flush that destruction on the still-live client so a
            // thread-spawn failure cannot strand selection ownership.
            let _ = context.connection.flush();
            return Err(ClipboardFailure::WorkerSpawn);
        };
        request.owner_slot.install(
            Self {
                request_id,
                commands,
                wake_writer,
                activation: Some(activation),
                completion,
                thread: Some(thread),
            },
            byte_len,
            generation,
        )?;
        Ok(())
    }

    fn external(
        request: &CoreClipboardRequest,
        mut owner: Box<dyn ExternalClipboardOwner>,
    ) -> Result<(), ClipboardFailure> {
        let (wake_reader, wake_writer) =
            UnixStream::pair().map_err(|_| ClipboardFailure::WorkerSpawn)?;
        wake_reader
            .set_nonblocking(true)
            .map_err(|_| ClipboardFailure::WorkerSpawn)?;
        wake_writer
            .set_nonblocking(true)
            .map_err(|_| ClipboardFailure::WorkerSpawn)?;
        let (commands, receiver) = mpsc::sync_channel(request.config.command_capacity);
        let (activation, activated) = mpsc::sync_channel(1);
        let completion = Arc::new(CoreOwnerCompletion::default());
        let thread_completion = Arc::clone(&completion);
        let reports = request.reports.clone();
        let request_id = request.payload.request_id;
        let generation = request.generation;
        let payload = request.payload.clone();
        let byte_len = payload.bytes.len();
        let thread = thread::Builder::new()
            .name("ovenling-helper-clipboard".into())
            .spawn(move || {
                let _completion = CoreOwnerThreadCompletion {
                    state: thread_completion,
                    reports: reports.clone(),
                    notifier: reports.notifier.clone(),
                    request_id,
                    generation,
                };
                // Preserve the original PNG reservation through helper ownership.
                let _payload = payload;
                if activated.recv().is_err() {
                    return;
                }
                let outcome = loop {
                    match receiver.try_recv() {
                        Ok(CoreOwnerCommand::Cancel { request_id: id }) if id != request_id => {
                            reports.rollback_acknowledged(ClipboardBackend::CoreDataDevice, id);
                            continue;
                        }
                        Ok(command) => break Ok(Some(command)),
                        Err(TryRecvError::Disconnected) => {
                            break Ok(Some(CoreOwnerCommand::Retire));
                        }
                        Err(TryRecvError::Empty) => {}
                    }
                    match owner.dispatch(&wake_reader) {
                        Ok(true) => {
                            let _ = drain_wake(&wake_reader);
                        }
                        Ok(false) => break Ok(None),
                        Err(failure) => break Err(failure),
                    }
                };
                // Termination closes the owner's Wayland socket before privacy/rollback ack.
                drop(owner);
                match outcome {
                    Ok(Some(CoreOwnerCommand::Clear | CoreOwnerCommand::Shutdown)) => reports
                        .cleared_if_current(
                            ClipboardBackend::CoreDataDevice,
                            request_id,
                            generation,
                        ),
                    Ok(Some(CoreOwnerCommand::Retire)) => {}
                    Ok(_) => {
                        let current = reports.is_current(
                            ClipboardBackend::CoreDataDevice,
                            request_id,
                            generation,
                        );
                        reports.cancelled(
                            ClipboardBackend::CoreDataDevice,
                            request_id,
                            generation,
                            current,
                            None,
                        );
                    }
                    Err(failure) => reports.failure(
                        Some(ClipboardBackend::CoreDataDevice),
                        Some(request_id),
                        Some(generation),
                        failure,
                        true,
                    ),
                }
            })
            .map_err(|_| ClipboardFailure::WorkerSpawn)?;
        request.owner_slot.install(
            Self {
                request_id,
                commands,
                wake_writer,
                activation: Some(activation),
                completion,
                thread: Some(thread),
            },
            byte_len,
            generation,
        )
    }

    fn submit(&self, command: CoreOwnerCommand) -> Result<(), ClipboardServiceError> {
        match self.commands.try_send(command) {
            Ok(()) => wake(&self.wake_writer),
            Err(TrySendError::Full(_)) => Err(ClipboardServiceError::CommandQueueFull),
            Err(TrySendError::Disconnected(_)) => Err(ClipboardServiceError::ServiceStopped),
        }
    }

    fn retire(mut self) {
        let _ = self.submit(CoreOwnerCommand::Retire);
        let _ = self.join();
    }

    fn shutdown(mut self) -> Result<(), ClipboardServiceError> {
        let result = self.submit(CoreOwnerCommand::Shutdown);
        let join = self.join();
        match (result, join) {
            (Err(ClipboardServiceError::ServiceStopped) | Ok(()), Ok(())) => Ok(()),
            (_, Err(error)) | (Err(error), Ok(())) => Err(error),
        }
    }

    fn join(&mut self) -> Result<(), ClipboardServiceError> {
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| ClipboardServiceError::ThreadPanicked)?;
        }
        Ok(())
    }
}

impl Drop for CoreClipboardOwner {
    fn drop(&mut self) {
        if self.thread.is_none() {
            return;
        }
        let _ = self.submit(CoreOwnerCommand::Shutdown);
        let _ = self.join();
    }
}

struct CoreOwnerThreadCompletion {
    state: Arc<CoreOwnerCompletion>,
    reports: ReportSink,
    notifier: EventNotifier,
    request_id: u64,
    generation: u64,
}

impl Drop for CoreOwnerThreadCompletion {
    fn drop(&mut self) {
        let panicked = thread::panicking();
        self.state.panicked.store(panicked, Ordering::Release);
        self.state.finished.store(true, Ordering::Release);
        if panicked {
            self.reports.failure(
                Some(ClipboardBackend::CoreDataDevice),
                Some(self.request_id),
                Some(self.generation),
                ClipboardFailure::WorkerPanicked,
                true,
            );
        }
        // A full report queue must not suppress liveness publication.
        self.notifier.notify();
    }
}

#[derive(Debug, Clone, Copy)]
enum CoreOwnerCommand {
    Cancel { request_id: u64 },
    Clear,
    Retire,
    Shutdown,
}

struct CoreClipboardState {
    _manager: wl_data_device_manager::WlDataDeviceManager,
    device: wl_data_device::WlDataDevice,
    source: wl_data_source::WlDataSource,
    source_data: SourceData,
    incoming_offer: Option<wl_data_offer::WlDataOffer>,
    selection_offer: Option<wl_data_offer::WlDataOffer>,
    writer: SyncSender<WriteCommand>,
    reports: ReportSink,
    source_cancelled: bool,
}

impl fmt::Debug for CoreClipboardState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CoreClipboardState")
            .field("request_id", &self.source_data.request_id)
            .field("generation", &self.source_data.generation)
            .field("source_cancelled", &self.source_cancelled)
            .finish_non_exhaustive()
    }
}

impl CoreClipboardState {
    fn destroy(&mut self) {
        destroy_offer(self.incoming_offer.take());
        destroy_offer(self.selection_offer.take());
        if self.source.is_alive() {
            self.source.destroy();
        }
        if self.device.is_alive() && self.device.version() >= 2 {
            self.device.release();
        }
        // wl_data_device_manager has no destructor in the client protocol
        // version used by this workspace; dropping the proxy is sufficient.
    }

    fn send_payload(&self, mime_type: &str, fd: OwnedFd) {
        if mime_type != PNG_MIME_TYPE {
            drop(fd);
            self.reports.failure(
                Some(ClipboardBackend::CoreDataDevice),
                Some(self.source_data.request_id),
                Some(self.source_data.generation),
                ClipboardFailure::UnsupportedMimeType,
                false,
            );
            return;
        }
        let job = WriteJob {
            backend: ClipboardBackend::CoreDataDevice,
            request_id: self.source_data.request_id,
            generation: self.source_data.generation,
            payload: self.source_data.payload.clone(),
            fd,
        };
        match self.writer.try_send(WriteCommand::Write(job)) {
            Ok(()) => {}
            Err(TrySendError::Full(WriteCommand::Write(job))) => {
                drop(job);
                self.reports.failure(
                    Some(ClipboardBackend::CoreDataDevice),
                    Some(self.source_data.request_id),
                    Some(self.source_data.generation),
                    ClipboardFailure::TransferQueueFull,
                    false,
                );
            }
            Err(TrySendError::Disconnected(WriteCommand::Write(job))) => {
                drop(job);
                self.reports.failure(
                    Some(ClipboardBackend::CoreDataDevice),
                    Some(self.source_data.request_id),
                    Some(self.source_data.generation),
                    ClipboardFailure::TransferWrite,
                    false,
                );
            }
            Err(
                TrySendError::Full(WriteCommand::Shutdown)
                | TrySendError::Disconnected(WriteCommand::Shutdown),
            ) => unreachable!("only write commands are submitted from a source event"),
        }
    }
}

impl Drop for CoreClipboardState {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn destroy_offer(offer: Option<wl_data_offer::WlDataOffer>) {
    if let Some(offer) = offer
        && offer.is_alive()
    {
        offer.destroy();
    }
}

impl fmt::Debug for OwnedPayload {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OwnedPayload")
            .field("request_id", &self.request_id)
            .field("byte_len", &self.bytes.len())
            .field("reserved_bytes", &self.reservation.bytes())
            .finish()
    }
}

#[derive(Debug, Clone)]
struct OwnedClaim {
    generation: u64,
    payload: OwnedPayload,
}

#[derive(Debug, Clone)]
enum ClaimCancellation {
    Stale,
    Cleared {
        request_id: u64,
        generation: u64,
    },
    Restored {
        request_id: u64,
        generation: u64,
        restored: OwnedClaim,
    },
}

#[derive(Debug, Clone)]
struct OwnershipTracker {
    next_generation: u64,
    current: Option<OwnedClaim>,
    previous: Option<OwnedPayload>,
}

impl Default for OwnershipTracker {
    fn default() -> Self {
        Self {
            next_generation: 1,
            current: None,
            previous: None,
        }
    }
}

impl OwnershipTracker {
    fn allocate_generation(&mut self) -> Result<u64, ClipboardFailure> {
        let generation = self.next_generation;
        self.next_generation = generation
            .checked_add(1)
            .ok_or(ClipboardFailure::GenerationOverflow)?;
        Ok(generation)
    }

    fn begin_claim(&mut self, payload: OwnedPayload) -> Result<u64, ClipboardFailure> {
        let generation = self.allocate_generation()?;
        self.previous = self.current.take().map(|claim| claim.payload);
        self.current = Some(OwnedClaim {
            generation,
            payload,
        });
        Ok(generation)
    }

    fn current_request_id(&self) -> Option<u64> {
        self.current.as_ref().map(|claim| claim.payload.request_id)
    }

    fn has_previous(&self) -> bool {
        self.previous.is_some()
    }

    fn cancel_claim(&mut self, request_id: u64) -> Result<ClaimCancellation, ClipboardFailure> {
        let Some(current) = self.current.as_ref() else {
            return Ok(ClaimCancellation::Stale);
        };
        if current.payload.request_id != request_id {
            return Ok(ClaimCancellation::Stale);
        }

        let generation = current.generation;
        let previous = self.previous.take();
        if let Some(payload) = previous {
            let restored_generation = self.allocate_generation()?;
            let restored = OwnedClaim {
                generation: restored_generation,
                payload,
            };
            self.current = Some(restored.clone());
            Ok(ClaimCancellation::Restored {
                request_id,
                generation,
                restored,
            })
        } else {
            self.current = None;
            Ok(ClaimCancellation::Cleared {
                request_id,
                generation,
            })
        }
    }

    fn source_cancelled(&mut self, generation: u64) -> bool {
        if self.current.as_ref().map(|claim| claim.generation) != Some(generation) {
            return false;
        }
        self.current = None;
        self.previous = None;
        true
    }

    fn clear(&mut self) {
        self.current = None;
        self.previous = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingReport {
    Claimed {
        backend: ClipboardBackend,
        request_id: u64,
        generation: u64,
        byte_len: usize,
    },
    Cancelled {
        backend: ClipboardBackend,
        request_id: u64,
        generation: u64,
        restored_request_id: Option<u64>,
        restored_generation: Option<u64>,
    },
    RollbackAcknowledged {
        backend: ClipboardBackend,
        request_id: u64,
    },
    Cleared {
        backend: ClipboardBackend,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SeatKey(u32);

#[derive(Debug)]
struct SeatRecord {
    proxy: wl_seat::WlSeat,
    has_pointer: bool,
    has_keyboard: bool,
}

#[derive(Clone)]
struct SourceData {
    backend: ClipboardBackend,
    request_id: u64,
    generation: u64,
    payload: OwnedPayload,
}

impl fmt::Debug for SourceData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SourceData")
            .field("backend", &self.backend)
            .field("request_id", &self.request_id)
            .field("generation", &self.generation)
            .field("byte_len", &self.payload.bytes.len())
            .finish()
    }
}

#[derive(Debug)]
enum BackendObjects {
    Ext {
        manager: ext_data_control_manager_v1::ExtDataControlManagerV1,
        device: ext_data_control_device_v1::ExtDataControlDeviceV1,
    },
    Wlr {
        manager: zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        device: zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
    },
    /// Core selection ownership must be established on the editor's client
    /// connection because wlroots validates the initiating input serial
    /// against that exact client. The dedicated service connection therefore
    /// records capability only; it never sends a cross-client serial.
    CoreDataDevice,
}

impl BackendObjects {
    const fn backend(&self) -> ClipboardBackend {
        match self {
            Self::Ext { .. } => ClipboardBackend::ExtDataControlV1,
            Self::Wlr { .. } => ClipboardBackend::WlrDataControlV1,
            Self::CoreDataDevice => ClipboardBackend::CoreDataDevice,
        }
    }

    fn clear_selection(&self) {
        match self {
            Self::Ext { device, .. } => device.set_selection(None),
            Self::Wlr { device, .. } => device.set_selection(None),
            Self::CoreDataDevice => {}
        }
    }

    fn destroy(self) {
        match self {
            Self::Ext { manager, device } => {
                device.destroy();
                manager.destroy();
            }
            Self::Wlr { manager, device } => {
                device.destroy();
                manager.destroy();
            }
            Self::CoreDataDevice => {}
        }
    }
}

#[derive(Debug)]
enum LiveSource {
    Ext(ext_data_control_source_v1::ExtDataControlSourceV1),
    Wlr(zwlr_data_control_source_v1::ZwlrDataControlSourceV1),
}

impl LiveSource {
    fn destroy(self) {
        match self {
            Self::Ext(source) => source.destroy(),
            Self::Wlr(source) => source.destroy(),
        }
    }
}

#[derive(Debug, Default)]
struct IncomingOffers {
    ext_selection: Option<ext_data_control_offer_v1::ExtDataControlOfferV1>,
    ext_primary: Option<ext_data_control_offer_v1::ExtDataControlOfferV1>,
    wlr_selection: Option<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1>,
    wlr_primary: Option<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1>,
}

impl IncomingOffers {
    fn replace_ext_selection(
        &mut self,
        offer: Option<ext_data_control_offer_v1::ExtDataControlOfferV1>,
    ) {
        if let Some(previous) = self.ext_selection.replace_or_take(offer) {
            previous.destroy();
        }
    }

    fn replace_ext_primary(
        &mut self,
        offer: Option<ext_data_control_offer_v1::ExtDataControlOfferV1>,
    ) {
        if let Some(previous) = self.ext_primary.replace_or_take(offer) {
            previous.destroy();
        }
    }

    fn replace_wlr_selection(
        &mut self,
        offer: Option<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1>,
    ) {
        if let Some(previous) = self.wlr_selection.replace_or_take(offer) {
            previous.destroy();
        }
    }

    fn replace_wlr_primary(
        &mut self,
        offer: Option<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1>,
    ) {
        if let Some(previous) = self.wlr_primary.replace_or_take(offer) {
            previous.destroy();
        }
    }

    fn destroy(mut self) {
        self.replace_ext_selection(None);
        self.replace_ext_primary(None);
        self.replace_wlr_selection(None);
        self.replace_wlr_primary(None);
    }
}

trait ReplaceOrTake<T> {
    fn replace_or_take(&mut self, value: Option<T>) -> Option<T>;
}

impl<T> ReplaceOrTake<T> for Option<T> {
    fn replace_or_take(&mut self, value: Option<T>) -> Option<T> {
        std::mem::replace(self, value)
    }
}

#[derive(Debug)]
struct ClipboardWaylandState {
    seats: BTreeMap<u32, SeatRecord>,
    selected_seat: Option<u32>,
    backend_objects: Option<BackendObjects>,
    sources: BTreeMap<u64, LiveSource>,
    offers: IncomingOffers,
    ownership: OwnershipTracker,
    pending_reports: Vec<PendingReport>,
    writer: SyncSender<WriteCommand>,
    reports: ReportSink,
    fatal_failure: Option<ClipboardFailure>,
    device_inert: bool,
}

impl ClipboardWaylandState {
    fn new(writer: SyncSender<WriteCommand>, reports: ReportSink) -> Self {
        Self {
            seats: BTreeMap::new(),
            selected_seat: None,
            backend_objects: None,
            sources: BTreeMap::new(),
            offers: IncomingOffers::default(),
            ownership: OwnershipTracker::default(),
            pending_reports: Vec::new(),
            writer,
            reports,
            fatal_failure: None,
            device_inert: false,
        }
    }

    fn backend(&self) -> Option<ClipboardBackend> {
        self.backend_objects.as_ref().map(BackendObjects::backend)
    }

    fn select_seat(&mut self) -> Result<wl_seat::WlSeat, ClipboardFailure> {
        let Some((registry_name, seat)) = self
            .seats
            .iter()
            .find(|(_, seat)| seat.has_pointer && seat.has_keyboard)
        else {
            return Err(ClipboardFailure::NoPointerKeyboardSeat);
        };
        self.selected_seat = Some(*registry_name);
        Ok(seat.proxy.clone())
    }

    fn claim_png(
        &mut self,
        payload: OwnedPayload,
        queue_handle: &QueueHandle<Self>,
    ) -> Result<(), ClipboardFailure> {
        if self.sources.len() >= MAX_LIVE_SOURCES {
            return Err(ClipboardFailure::SourceLimit);
        }
        let backend_objects = self
            .backend_objects
            .as_ref()
            .ok_or(ClipboardFailure::NoDataControlBackend)?;
        let backend = backend_objects.backend();
        let request_id = payload.request_id;
        let byte_len = payload.bytes.len();
        let generation = self.ownership.begin_claim(payload.clone())?;
        let data = SourceData {
            backend,
            request_id,
            generation,
            payload,
        };
        let source = match backend_objects {
            BackendObjects::Ext {
                manager, device, ..
            } => {
                let source = manager.create_data_source(queue_handle, data);
                source.offer(PNG_MIME_TYPE.to_owned());
                device.set_selection(Some(&source));
                LiveSource::Ext(source)
            }
            BackendObjects::Wlr {
                manager, device, ..
            } => {
                let source = manager.create_data_source(queue_handle, data);
                source.offer(PNG_MIME_TYPE.to_owned());
                device.set_selection(Some(&source));
                LiveSource::Wlr(source)
            }
            BackendObjects::CoreDataDevice => {
                return Err(ClipboardFailure::InputSerialRequired);
            }
        };
        self.sources.insert(generation, source);
        self.pending_reports.push(PendingReport::Claimed {
            backend,
            request_id,
            generation,
            byte_len,
        });
        Ok(())
    }

    fn cancel_claim(
        &mut self,
        request_id: u64,
        queue_handle: &QueueHandle<Self>,
    ) -> Result<(), ClipboardFailure> {
        if self.ownership.current_request_id() != Some(request_id) {
            let backend = self
                .backend_objects
                .as_ref()
                .ok_or(ClipboardFailure::NoDataControlBackend)?
                .backend();
            self.pending_reports
                .push(PendingReport::RollbackAcknowledged {
                    backend,
                    request_id,
                });
            return Ok(());
        }
        if self.ownership.has_previous() && self.sources.len() >= MAX_LIVE_SOURCES {
            return Err(ClipboardFailure::SourceLimit);
        }

        let backend_objects = self
            .backend_objects
            .as_ref()
            .ok_or(ClipboardFailure::NoDataControlBackend)?;
        let backend = backend_objects.backend();
        match self.ownership.cancel_claim(request_id)? {
            ClaimCancellation::Stale => {}
            ClaimCancellation::Cleared {
                request_id,
                generation,
            } => {
                backend_objects.clear_selection();
                self.pending_reports.push(PendingReport::Cancelled {
                    backend,
                    request_id,
                    generation,
                    restored_request_id: None,
                    restored_generation: None,
                });
            }
            ClaimCancellation::Restored {
                request_id,
                generation,
                restored,
            } => {
                let restored_request_id = restored.payload.request_id;
                let restored_generation = restored.generation;
                let data = SourceData {
                    backend,
                    request_id: restored_request_id,
                    generation: restored_generation,
                    payload: restored.payload.clone(),
                };
                let source = match backend_objects {
                    BackendObjects::Ext {
                        manager, device, ..
                    } => {
                        let source = manager.create_data_source(queue_handle, data);
                        source.offer(PNG_MIME_TYPE.to_owned());
                        device.set_selection(Some(&source));
                        LiveSource::Ext(source)
                    }
                    BackendObjects::Wlr {
                        manager, device, ..
                    } => {
                        let source = manager.create_data_source(queue_handle, data);
                        source.offer(PNG_MIME_TYPE.to_owned());
                        device.set_selection(Some(&source));
                        LiveSource::Wlr(source)
                    }
                    BackendObjects::CoreDataDevice => {
                        return Err(ClipboardFailure::InputSerialRequired);
                    }
                };
                self.sources.insert(restored_generation, source);
                self.pending_reports.push(PendingReport::Cancelled {
                    backend,
                    request_id,
                    generation,
                    restored_request_id: Some(restored_request_id),
                    restored_generation: Some(restored_generation),
                });
            }
        }
        Ok(())
    }

    fn clear(&mut self) -> Result<(), ClipboardFailure> {
        let backend_objects = self
            .backend_objects
            .as_ref()
            .ok_or(ClipboardFailure::NoDataControlBackend)?;
        backend_objects.clear_selection();
        let backend = backend_objects.backend();
        self.ownership.clear();
        self.pending_reports
            .push(PendingReport::Cleared { backend });
        Ok(())
    }

    fn source_cancelled(&mut self, backend: ClipboardBackend, request_id: u64, generation: u64) {
        if let Some(source) = self.sources.remove(&generation) {
            source.destroy();
        }
        let was_current = self.ownership.source_cancelled(generation);
        self.reports
            .cancelled(backend, request_id, generation, was_current, None);
    }

    fn send_payload(&mut self, data: &SourceData, mime_type: &str, fd: OwnedFd) {
        if mime_type != PNG_MIME_TYPE {
            drop(fd);
            self.reports.failure(
                Some(data.backend),
                Some(data.request_id),
                Some(data.generation),
                ClipboardFailure::UnsupportedMimeType,
                false,
            );
            return;
        }
        let job = WriteJob {
            backend: data.backend,
            request_id: data.request_id,
            generation: data.generation,
            payload: data.payload.clone(),
            fd,
        };
        match self.writer.try_send(WriteCommand::Write(job)) {
            Ok(()) => {}
            Err(TrySendError::Full(WriteCommand::Write(job))) => {
                drop(job);
                self.reports.failure(
                    Some(data.backend),
                    Some(data.request_id),
                    Some(data.generation),
                    ClipboardFailure::TransferQueueFull,
                    false,
                );
            }
            Err(TrySendError::Disconnected(WriteCommand::Write(job))) => {
                drop(job);
                self.reports.failure(
                    Some(data.backend),
                    Some(data.request_id),
                    Some(data.generation),
                    ClipboardFailure::TransferWrite,
                    false,
                );
            }
            Err(
                TrySendError::Full(WriteCommand::Shutdown)
                | TrySendError::Disconnected(WriteCommand::Shutdown),
            ) => unreachable!("only write commands are submitted from a source event"),
        }
    }

    fn take_fatal_failure(&mut self) -> Option<ClipboardFailure> {
        self.fatal_failure.take()
    }

    fn report_flushed_commands(&mut self) {
        for report in std::mem::take(&mut self.pending_reports) {
            match report {
                PendingReport::Claimed {
                    backend,
                    request_id,
                    generation,
                    byte_len,
                } => self
                    .reports
                    .claimed(backend, request_id, generation, byte_len),
                PendingReport::Cancelled {
                    backend,
                    request_id,
                    generation,
                    restored_request_id,
                    restored_generation,
                } => self.reports.cancelled(
                    backend,
                    request_id,
                    generation,
                    true,
                    restored_request_id.zip(restored_generation),
                ),
                PendingReport::RollbackAcknowledged {
                    backend,
                    request_id,
                } => self.reports.rollback_acknowledged(backend, request_id),
                PendingReport::Cleared { backend } => self.reports.cleared(backend),
            }
        }
    }

    fn fail_pending_commands(&mut self, failure: ClipboardFailure) {
        for report in std::mem::take(&mut self.pending_reports) {
            match report {
                PendingReport::Claimed {
                    backend,
                    request_id,
                    generation,
                    ..
                }
                | PendingReport::Cancelled {
                    backend,
                    request_id,
                    generation,
                    ..
                } => self.reports.failure(
                    Some(backend),
                    Some(request_id),
                    Some(generation),
                    failure,
                    false,
                ),
                PendingReport::RollbackAcknowledged {
                    backend,
                    request_id,
                } => self
                    .reports
                    .failure(Some(backend), Some(request_id), None, failure, false),
                PendingReport::Cleared { backend } => {
                    self.reports
                        .failure(Some(backend), None, None, failure, false);
                }
            }
        }
    }

    fn destroy(mut self) {
        if !self.device_inert
            && let Some(backend) = self.backend_objects.as_ref()
        {
            backend.clear_selection();
        }
        for (_, source) in std::mem::take(&mut self.sources) {
            source.destroy();
        }
        self.offers.destroy();
        if let Some(objects) = self.backend_objects.take() {
            objects.destroy();
        }
    }
}

#[derive(Clone)]
struct ReportSink {
    events: SyncSender<ClipboardEvent>,
    status: Arc<Mutex<ClipboardStatus>>,
    notifier: EventNotifier,
}

impl fmt::Debug for ReportSink {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReportSink")
            .field("status", &lock_status(&self.status))
            .finish_non_exhaustive()
    }
}

impl ReportSink {
    fn is_current(&self, backend: ClipboardBackend, request_id: u64, generation: u64) -> bool {
        let status = lock_status(&self.status);
        status.backend == Some(backend)
            && status.claimed
            && status.request_id == Some(request_id)
            && status.generation == Some(generation)
    }

    fn startup_retrying(&self, failure: ClipboardFailure) {
        {
            let mut status = lock_status(&self.status);
            debug_assert!(!status.ever_ready);
            status.lifecycle = ClipboardLifecycle::Retrying;
            status.last_failure = Some(failure);
            status.backend = None;
            status.claimed = false;
            status.request_id = None;
            status.generation = None;
        }
        self.emit(ClipboardEvent::Failure {
            backend: None,
            request_id: None,
            generation: None,
            failure,
        });
    }

    fn backend_ready(&self, backend: ClipboardBackend) {
        {
            let mut status = lock_status(&self.status);
            status.lifecycle = ClipboardLifecycle::Ready;
            status.ever_ready = true;
            status.backend = Some(backend);
            status.claimed = false;
            status.request_id = None;
            status.generation = None;
            status.last_failure = None;
        }
        self.emit(ClipboardEvent::BackendReady { backend });
    }

    fn claimed(
        &self,
        backend: ClipboardBackend,
        request_id: u64,
        generation: u64,
        byte_len: usize,
    ) {
        {
            let mut status = lock_status(&self.status);
            status.lifecycle = ClipboardLifecycle::Ready;
            status.backend = Some(backend);
            status.claimed = true;
            status.request_id = Some(request_id);
            status.generation = Some(generation);
            status.last_failure = None;
        }
        self.emit(ClipboardEvent::Claimed {
            backend,
            request_id,
            generation,
            byte_len,
        });
    }

    fn cancelled(
        &self,
        backend: ClipboardBackend,
        request_id: u64,
        generation: u64,
        was_current: bool,
        restored: Option<(u64, u64)>,
    ) {
        if was_current {
            let mut status = lock_status(&self.status);
            status.claimed = restored.is_some();
            status.request_id = restored.map(|(request_id, _)| request_id);
            status.generation = restored.map(|(_, generation)| generation);
            status.last_rollback_request_id = Some(request_id);
        }
        self.emit(ClipboardEvent::Cancelled {
            backend,
            request_id,
            generation,
            was_current,
        });
    }

    fn rollback_acknowledged(&self, backend: ClipboardBackend, request_id: u64) {
        {
            let mut status = lock_status(&self.status);
            status.lifecycle = ClipboardLifecycle::Ready;
            status.backend = Some(backend);
            status.last_rollback_request_id = Some(request_id);
        }
    }

    fn cleared(&self, backend: ClipboardBackend) {
        {
            let mut status = lock_status(&self.status);
            status.claimed = false;
            status.request_id = None;
            status.generation = None;
        }
        self.emit(ClipboardEvent::Cleared { backend });
    }

    fn cleared_if_current(&self, backend: ClipboardBackend, request_id: u64, generation: u64) {
        if self.is_current(backend, request_id, generation) {
            self.cleared(backend);
        }
    }

    fn transfer_completed(
        &self,
        backend: ClipboardBackend,
        request_id: u64,
        generation: u64,
        byte_len: usize,
    ) {
        self.emit(ClipboardEvent::TransferCompleted {
            backend,
            request_id,
            generation,
            byte_len,
        });
    }

    fn failure(
        &self,
        backend: Option<ClipboardBackend>,
        request_id: Option<u64>,
        generation: Option<u64>,
        failure: ClipboardFailure,
        terminal: bool,
    ) {
        {
            let mut status = lock_status(&self.status);
            status.last_failure = Some(failure);
            if terminal {
                status.lifecycle = ClipboardLifecycle::Failed;
                status.claimed = false;
                status.request_id = None;
                status.generation = None;
            }
            if status.backend.is_none() {
                status.backend = backend;
            }
        }
        self.emit(ClipboardEvent::Failure {
            backend,
            request_id,
            generation,
            failure,
        });
    }

    fn stopped(&self) {
        {
            let mut status = lock_status(&self.status);
            if status.lifecycle != ClipboardLifecycle::Failed {
                status.lifecycle = ClipboardLifecycle::Stopped;
                status.claimed = false;
                status.request_id = None;
                status.generation = None;
            }
        }
        self.emit(ClipboardEvent::Stopped);
    }

    fn emit(&self, event: ClipboardEvent) {
        match self.events.try_send(event) {
            Ok(()) => self.notifier.notify(),
            Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => {
                let mut status = lock_status(&self.status);
                status.dropped_event_reports = status.dropped_event_reports.saturating_add(1);
            }
        }
    }
}

fn lock_status(status: &Mutex<ClipboardStatus>) -> std::sync::MutexGuard<'_, ClipboardStatus> {
    status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct WriteJob {
    backend: ClipboardBackend,
    request_id: u64,
    generation: u64,
    payload: OwnedPayload,
    fd: OwnedFd,
}

impl fmt::Debug for WriteJob {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WriteJob")
            .field("backend", &self.backend)
            .field("request_id", &self.request_id)
            .field("generation", &self.generation)
            .field("byte_len", &self.payload.bytes.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
enum WriteCommand {
    Write(WriteJob),
    Shutdown,
}

#[derive(Debug)]
struct WriterWorker {
    commands: SyncSender<WriteCommand>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WriterWorker {
    fn spawn(
        capacity: usize,
        timeout: Duration,
        reports: ReportSink,
    ) -> Result<Self, ClipboardFailure> {
        let (commands, receiver) = mpsc::sync_channel(capacity);
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let thread = thread::Builder::new()
            .name("ovenling-clipboard-writer".to_owned())
            .spawn(move || writer_thread(&receiver, timeout, &reports, &thread_shutdown))
            .map_err(|_| ClipboardFailure::WorkerSpawn)?;
        Ok(Self {
            commands,
            shutdown,
            thread: Some(thread),
        })
    }

    fn shutdown(mut self) {
        self.stop_and_join();
    }

    fn stop_and_join(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.commands.try_send(WriteCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for WriterWorker {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn writer_thread(
    receiver: &Receiver<WriteCommand>,
    timeout: Duration,
    reports: &ReportSink,
    shutdown: &AtomicBool,
) {
    while !shutdown.load(Ordering::Acquire) {
        let Ok(command) = receiver.recv() else {
            break;
        };
        match command {
            WriteCommand::Write(job) => {
                let backend = job.backend;
                let request_id = job.request_id;
                let generation = job.generation;
                let byte_len = job.payload.bytes.len();
                match bounded_write_with_cancel(job.fd, &job.payload.bytes, timeout, shutdown) {
                    Ok(()) => {
                        reports.transfer_completed(backend, request_id, generation, byte_len);
                    }
                    Err(ClipboardFailure::TransferCancelled) => break,
                    Err(failure) => {
                        reports.failure(
                            Some(backend),
                            Some(request_id),
                            Some(generation),
                            failure,
                            false,
                        );
                    }
                }
            }
            WriteCommand::Shutdown => break,
        }
    }
}

#[cfg(test)]
fn bounded_write(fd: OwnedFd, bytes: &[u8], timeout: Duration) -> Result<(), ClipboardFailure> {
    let shutdown = AtomicBool::new(false);
    bounded_write_with_cancel(fd, bytes, timeout, &shutdown)
}

fn bounded_write_with_cancel(
    fd: OwnedFd,
    bytes: &[u8],
    timeout: Duration,
    shutdown: &AtomicBool,
) -> Result<(), ClipboardFailure> {
    let result = bounded_write_borrowed(&fd, bytes, timeout, shutdown);
    drop(fd);
    result
}

fn bounded_write_borrowed(
    fd: &OwnedFd,
    bytes: &[u8],
    timeout: Duration,
    shutdown: &AtomicBool,
) -> Result<(), ClipboardFailure> {
    if shutdown.load(Ordering::Acquire) {
        return Err(ClipboardFailure::TransferCancelled);
    }
    let flags = fcntl_getfl(fd).map_err(|_| ClipboardFailure::TransferSetup)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK).map_err(|_| ClipboardFailure::TransferSetup)?;
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(ClipboardFailure::TransferTimedOut)?;
    let mut offset = 0;
    while offset < bytes.len() {
        if shutdown.load(Ordering::Acquire) {
            return Err(ClipboardFailure::TransferCancelled);
        }
        match rustix::io::write(fd, &bytes[offset..]) {
            Ok(0) => return Err(ClipboardFailure::TransferWrite),
            Ok(written) => offset += written,
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                let remaining = deadline
                    .checked_duration_since(Instant::now())
                    .ok_or(ClipboardFailure::TransferTimedOut)?;
                let timeout = duration_to_timespec(remaining.min(WRITER_CANCEL_POLL_INTERVAL));
                let mut poll_fds = [PollFd::new(fd, PollFlags::OUT)];
                let ready = poll(&mut poll_fds, Some(&timeout))
                    .map_err(|_| ClipboardFailure::TransferWrite)?;
                if ready == 0 {
                    if Instant::now() >= deadline {
                        return Err(ClipboardFailure::TransferTimedOut);
                    }
                    continue;
                }
                if poll_fds[0]
                    .revents()
                    .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                {
                    return Err(ClipboardFailure::TransferWrite);
                }
            }
            Err(_) => return Err(ClipboardFailure::TransferWrite),
        }
    }
    Ok(())
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}

struct ClipboardThreadCompletion {
    finished: Arc<AtomicBool>,
    notifier: EventNotifier,
}

impl Drop for ClipboardThreadCompletion {
    fn drop(&mut self) {
        self.finished.store(true, Ordering::Release);
        self.notifier.notify();
    }
}

fn clipboard_thread(
    wake_reader: &UnixStream,
    commands: &Receiver<Command>,
    reports: &ReportSink,
    config: ClipboardServiceConfig,
    stop: &Arc<AtomicBool>,
) {
    if config.x11 {
        use ovenling_x11::publisher::{self, Command as Publish, Status};
        let backend = ClipboardBackend::X11;
        let result = publisher::run(
            wake_reader,
            commands,
            stop,
            |command| match command {
                Command::ClaimPng { payload } => Publish::Publish {
                    id: payload.request_id,
                    mime: "image/png".into(),
                    bytes: payload.bytes,
                    token: payload.reservation,
                },
                Command::CancelClaim { request_id } => Publish::Cancel(request_id),
                Command::Clear => Publish::Clear,
                Command::Shutdown => Publish::Stop,
            },
            |event| match event {
                Status::Ready => reports.backend_ready(backend),
                Status::Claimed(id, generation, len) => {
                    reports.claimed(backend, id, generation, len);
                }
                Status::Sent(id, generation, len) => {
                    reports.transfer_completed(backend, id, generation, len);
                }
                Status::Cancelled(id, generation) => {
                    reports.cancelled(backend, id, generation, true, None);
                }
                Status::Inactive(id) => reports.rollback_acknowledged(backend, id),
                Status::Failed(id, generation) => reports.failure(
                    Some(backend),
                    Some(id),
                    generation,
                    ClipboardFailure::TransferWrite,
                    false,
                ),
                Status::Cleared => reports.cleared(backend),
            },
        );
        if result.is_err() && !stop.load(Ordering::Acquire) {
            let failure = ClipboardFailure::Disconnected;
            fail_unprocessed_commands(commands, reports, failure);
            reports.failure(Some(backend), None, None, failure, true);
        }
        reports.stopped();
        return;
    }
    let mut retry_delay = CLIPBOARD_INITIAL_RETRY_DELAY;
    while !stop.load(Ordering::Acquire) {
        // Retry waits consume commands directly; discard their already-handled
        // wake bytes before entering another Wayland event loop.
        if let Err(failure) = drain_wake(wake_reader) {
            fail_unprocessed_commands(commands, reports, failure);
            reports.failure(None, None, None, failure, true);
            break;
        }
        let result = match WriterWorker::spawn(
            config.transfer_capacity,
            config.transfer_timeout,
            reports.clone(),
        ) {
            Ok(writer) => {
                let result =
                    run_clipboard_loop(wake_reader, commands, &writer.commands, reports, stop);
                writer.shutdown();
                result
            }
            Err(failure) => Err(failure),
        };
        let Err(failure) = result else {
            break;
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        if !config.retry_startup || lock_status(&reports.status).ever_ready {
            fail_unprocessed_commands(commands, reports, failure);
            let backend = lock_status(&reports.status).backend;
            reports.failure(backend, None, None, failure, true);
            break;
        }

        // Only initial discovery is retried. A lost live connection still
        // requires the owner's existing fail-closed teardown/restart path.
        reports.startup_retrying(failure);
        fail_unprocessed_commands(commands, reports, failure);
        if !wait_for_startup_retry(commands, reports, stop, failure, retry_delay) {
            break;
        }
        retry_delay = next_startup_retry_delay(retry_delay);
    }
    reports.stopped();
}

fn next_startup_retry_delay(previous: Duration) -> Duration {
    previous
        .saturating_mul(2)
        .min(CLIPBOARD_MAXIMUM_RETRY_DELAY)
}

fn wait_for_startup_retry(
    commands: &Receiver<Command>,
    reports: &ReportSink,
    stop: &AtomicBool,
    failure: ClipboardFailure,
    delay: Duration,
) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        if stop.load(Ordering::Acquire) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        match commands.recv_timeout(remaining) {
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => return !stop.load(Ordering::Acquire),
            Ok(command) => reject_startup_command(command, reports, failure),
        }
    }
}

fn reject_startup_command(command: Command, reports: &ReportSink, failure: ClipboardFailure) {
    match command {
        Command::ClaimPng { payload } => {
            reports.failure(None, Some(payload.request_id), None, failure, false);
        }
        Command::CancelClaim { request_id } => {
            reports.failure(None, Some(request_id), None, failure, false);
        }
        Command::Clear | Command::Shutdown => {}
    }
}

fn fail_unprocessed_commands(
    commands: &Receiver<Command>,
    reports: &ReportSink,
    failure: ClipboardFailure,
) {
    while let Ok(command) = commands.try_recv() {
        reject_startup_command(command, reports, failure);
    }
}

fn run_clipboard_loop(
    wake_reader: &UnixStream,
    commands: &Receiver<Command>,
    writer: &SyncSender<WriteCommand>,
    reports: &ReportSink,
    stop: &Arc<AtomicBool>,
) -> Result<(), ClipboardFailure> {
    let connection = connect_wayland_to_env_cancellable(CLIPBOARD_SETUP_TIMEOUT, stop)
        .map_err(|_| ClipboardFailure::Connect)?;
    let (globals, mut event_queue) = clipboard_registry_init(&connection, stop)?;
    let queue_handle = event_queue.handle();
    let mut state = ClipboardWaylandState::new(writer.clone(), reports.clone());
    bind_initial_seats(&globals, &queue_handle, &mut state);
    clipboard_setup_roundtrip(&connection, &mut event_queue, &mut state, stop)?;
    let seat = state.select_seat()?;
    state.backend_objects = Some(bind_backend(&globals, &queue_handle, &seat)?);
    clipboard_setup_roundtrip(&connection, &mut event_queue, &mut state, stop)?;
    connection.flush().map_err(|_| ClipboardFailure::Flush)?;
    if stop.load(Ordering::Acquire) {
        return Err(ClipboardFailure::Disconnected);
    }
    let backend = state
        .backend()
        .ok_or(ClipboardFailure::NoDataControlBackend)?;
    reports.backend_ready(backend);

    let loop_result = event_loop(
        &connection,
        &mut event_queue,
        &mut state,
        wake_reader,
        commands,
    );
    state.destroy();
    let _ = connection.flush();
    loop_result
}

fn clipboard_registry_init(
    connection: &Connection,
    stop: &Arc<AtomicBool>,
) -> Result<(GlobalList, EventQueue<ClipboardWaylandState>), ClipboardFailure> {
    let watchdog = WaylandSetupWatchdog::arm_cancellable(
        connection,
        CLIPBOARD_SETUP_TIMEOUT,
        Arc::clone(stop),
    )
    .map_err(|_| ClipboardFailure::Registry)?;
    let registry_result = registry_queue_init::<ClipboardWaylandState>(connection);
    let outcome = watchdog.disarm().map_err(|_| ClipboardFailure::Registry)?;
    clipboard_setup_outcome(outcome, ClipboardFailure::Registry)?;
    registry_result.map_err(|_| ClipboardFailure::Registry)
}

fn clipboard_setup_roundtrip(
    connection: &Connection,
    event_queue: &mut EventQueue<ClipboardWaylandState>,
    state: &mut ClipboardWaylandState,
    stop: &Arc<AtomicBool>,
) -> Result<(), ClipboardFailure> {
    let watchdog = WaylandSetupWatchdog::arm_cancellable(
        connection,
        CLIPBOARD_SETUP_TIMEOUT,
        Arc::clone(stop),
    )
    .map_err(|_| ClipboardFailure::Dispatch)?;
    let roundtrip_result = event_queue.roundtrip(state);
    let outcome = watchdog.disarm().map_err(|_| ClipboardFailure::Dispatch)?;
    clipboard_setup_outcome(outcome, ClipboardFailure::Dispatch)?;
    roundtrip_result
        .map(|_| ())
        .map_err(|_| ClipboardFailure::Dispatch)
}

fn clipboard_setup_outcome(
    outcome: WaylandSetupWatchdogOutcome,
    failure: ClipboardFailure,
) -> Result<(), ClipboardFailure> {
    match outcome {
        WaylandSetupWatchdogOutcome::Disarmed => Ok(()),
        WaylandSetupWatchdogOutcome::TimedOut
        | WaylandSetupWatchdogOutcome::Cancelled
        | WaylandSetupWatchdogOutcome::SocketShutdownFailed { .. } => Err(failure),
    }
}

fn bind_initial_seats(
    globals: &GlobalList,
    queue_handle: &QueueHandle<ClipboardWaylandState>,
    state: &mut ClipboardWaylandState,
) {
    let mut seats: Vec<_> = globals
        .contents()
        .clone_list()
        .into_iter()
        .filter(|global| global.interface == wl_seat::WlSeat::interface().name)
        .collect();
    seats.sort_by_key(|global| global.name);
    for global in seats {
        if global.version == 0 {
            continue;
        }
        let version = global.version.min(wl_seat::WlSeat::interface().version);
        let proxy =
            globals
                .registry()
                .bind(global.name, version, queue_handle, SeatKey(global.name));
        state.seats.insert(
            global.name,
            SeatRecord {
                proxy,
                has_pointer: false,
                has_keyboard: false,
            },
        );
    }
}

fn bind_backend(
    globals: &GlobalList,
    queue_handle: &QueueHandle<ClipboardWaylandState>,
    seat: &wl_seat::WlSeat,
) -> Result<BackendObjects, ClipboardFailure> {
    let advertised = globals.contents().clone_list();
    let ext = advertised
        .iter()
        .filter(|global| {
            global.interface
                == ext_data_control_manager_v1::ExtDataControlManagerV1::interface().name
                && global.version >= 1
        })
        .min_by_key(|global| global.name);
    let wlr = advertised
        .iter()
        .filter(|global| {
            global.interface
                == zwlr_data_control_manager_v1::ZwlrDataControlManagerV1::interface().name
                && global.version >= 1
        })
        .min_by_key(|global| global.name);
    let core = advertised.iter().any(|global| {
        global.interface == wl_data_device_manager::WlDataDeviceManager::interface().name
            && global.version >= 1
    });

    match preferred_backend(ext.is_some(), wlr.is_some(), core)? {
        ClipboardBackend::ExtDataControlV1 => {
            let global = ext.expect("preferred ext backend was advertised");
            let manager: ext_data_control_manager_v1::ExtDataControlManagerV1 =
                globals.registry().bind(global.name, 1, queue_handle, ());
            let device = manager.get_data_device(seat, queue_handle, ());
            Ok(BackendObjects::Ext { manager, device })
        }
        ClipboardBackend::WlrDataControlV1 => {
            let global = wlr.expect("preferred wlr backend was advertised");
            let version = global
                .version
                .min(zwlr_data_control_manager_v1::ZwlrDataControlManagerV1::interface().version);
            let manager: zwlr_data_control_manager_v1::ZwlrDataControlManagerV1 = globals
                .registry()
                .bind(global.name, version, queue_handle, ());
            let device = manager.get_data_device(seat, queue_handle, ());
            Ok(BackendObjects::Wlr { manager, device })
        }
        ClipboardBackend::X11 => Err(ClipboardFailure::NoDataControlBackend),
        ClipboardBackend::CoreDataDevice => Ok(BackendObjects::CoreDataDevice),
    }
}

fn preferred_backend(
    ext_advertised: bool,
    wlr_advertised: bool,
    core_advertised: bool,
) -> Result<ClipboardBackend, ClipboardFailure> {
    if ext_advertised {
        Ok(ClipboardBackend::ExtDataControlV1)
    } else if wlr_advertised {
        Ok(ClipboardBackend::WlrDataControlV1)
    } else if core_advertised {
        Ok(ClipboardBackend::CoreDataDevice)
    } else {
        Err(ClipboardFailure::NoDataControlBackend)
    }
}

fn poll_clipboard_fds(poll_fds: &mut [PollFd<'_>]) -> Result<(), ClipboardFailure> {
    poll_clipboard_fds_with(poll_fds, poll)
}

fn poll_clipboard_fds_with(
    poll_fds: &mut [PollFd<'_>],
    mut poll_once: impl FnMut(&mut [PollFd<'_>], Option<&Timespec>) -> rustix::io::Result<usize>,
) -> Result<(), ClipboardFailure> {
    loop {
        match poll_once(poll_fds, None) {
            Ok(_) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(_) => return Err(ClipboardFailure::Disconnected),
        }
    }
}

fn event_loop(
    connection: &Connection,
    event_queue: &mut EventQueue<ClipboardWaylandState>,
    state: &mut ClipboardWaylandState,
    wake_reader: &UnixStream,
    commands: &Receiver<Command>,
) -> Result<(), ClipboardFailure> {
    loop {
        event_queue
            .dispatch_pending(state)
            .map_err(|_| ClipboardFailure::Dispatch)?;
        if let Some(failure) = state.take_fatal_failure() {
            return Err(failure);
        }
        let shutdown = process_commands(commands, state, &event_queue.handle())?;
        if connection.flush().is_err() {
            state.fail_pending_commands(ClipboardFailure::Flush);
            return Err(ClipboardFailure::Flush);
        }
        state.report_flushed_commands();
        if shutdown {
            return Ok(());
        }

        let Some(read_guard) = connection.prepare_read() else {
            continue;
        };
        let mut poll_fds = [
            PollFd::new(event_queue, PollFlags::IN),
            PollFd::new(wake_reader, PollFlags::IN),
        ];
        poll_clipboard_fds(&mut poll_fds)?;
        let wayland_events = poll_fds[0].revents();
        let wake_events = poll_fds[1].revents();
        if wayland_events.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
            drop(read_guard);
            return Err(ClipboardFailure::Disconnected);
        }
        if wayland_events.contains(PollFlags::IN) {
            match read_guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return Err(ClipboardFailure::Disconnected),
            }
        } else {
            drop(read_guard);
        }
        if wake_events.contains(PollFlags::IN) {
            drain_wake(wake_reader)?;
        }
        if wake_events.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
            return Err(ClipboardFailure::Disconnected);
        }
    }
}

fn process_commands(
    commands: &Receiver<Command>,
    state: &mut ClipboardWaylandState,
    queue_handle: &QueueHandle<ClipboardWaylandState>,
) -> Result<bool, ClipboardFailure> {
    loop {
        match commands.try_recv() {
            Ok(Command::ClaimPng { payload }) => {
                let request_id = payload.request_id;
                if let Err(failure) = state.claim_png(payload, queue_handle) {
                    state
                        .reports
                        .failure(state.backend(), Some(request_id), None, failure, false);
                }
            }
            Ok(Command::CancelClaim { request_id }) => {
                if let Err(failure) = state.cancel_claim(request_id, queue_handle) {
                    state
                        .reports
                        .failure(state.backend(), Some(request_id), None, failure, false);
                }
            }
            Ok(Command::Clear) => {
                if let Err(failure) = state.clear() {
                    state
                        .reports
                        .failure(state.backend(), None, None, failure, false);
                }
            }
            Ok(Command::Shutdown) | Err(TryRecvError::Disconnected) => return Ok(true),
            Err(TryRecvError::Empty) => return Ok(false),
        }
    }
}

fn core_owner_loop(
    connection: &Connection,
    event_queue: &mut EventQueue<CoreClipboardState>,
    state: &mut CoreClipboardState,
    wake_reader: &UnixStream,
    commands: &Receiver<CoreOwnerCommand>,
    serial: u32,
) -> Result<(), ClipboardFailure> {
    loop {
        event_queue
            .dispatch_pending(state)
            .map_err(|_| ClipboardFailure::Dispatch)?;
        if state.source_cancelled {
            return Ok(());
        }
        if process_core_owner_commands(connection, state, commands, serial)? {
            return Ok(());
        }
        connection.flush().map_err(|_| ClipboardFailure::Flush)?;

        let Some(read_guard) = connection.prepare_read() else {
            continue;
        };
        let mut poll_fds = [
            PollFd::new(event_queue, PollFlags::IN),
            PollFd::new(wake_reader, PollFlags::IN),
        ];
        poll_clipboard_fds(&mut poll_fds)?;
        let wayland_events = poll_fds[0].revents();
        let wake_events = poll_fds[1].revents();
        if wayland_events.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
            drop(read_guard);
            return Err(ClipboardFailure::Disconnected);
        }
        if wayland_events.contains(PollFlags::IN) {
            match read_guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return Err(ClipboardFailure::Disconnected),
            }
        } else {
            drop(read_guard);
        }
        if wake_events.contains(PollFlags::IN) {
            drain_wake(wake_reader)?;
        }
        if wake_events.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
            return Err(ClipboardFailure::Disconnected);
        }
    }
}

fn process_core_owner_commands(
    connection: &Connection,
    state: &mut CoreClipboardState,
    commands: &Receiver<CoreOwnerCommand>,
    serial: u32,
) -> Result<bool, ClipboardFailure> {
    loop {
        match commands.try_recv() {
            Ok(CoreOwnerCommand::Cancel { request_id }) => {
                if request_id != state.source_data.request_id {
                    state
                        .reports
                        .rollback_acknowledged(ClipboardBackend::CoreDataDevice, request_id);
                    continue;
                }
                state.device.set_selection(None, serial);
                connection.flush().map_err(|_| ClipboardFailure::Flush)?;
                let was_current = state.reports.is_current(
                    ClipboardBackend::CoreDataDevice,
                    state.source_data.request_id,
                    state.source_data.generation,
                );
                state.reports.cancelled(
                    ClipboardBackend::CoreDataDevice,
                    state.source_data.request_id,
                    state.source_data.generation,
                    was_current,
                    None,
                );
                return Ok(true);
            }
            Ok(CoreOwnerCommand::Clear | CoreOwnerCommand::Shutdown) => {
                state.device.set_selection(None, serial);
                connection.flush().map_err(|_| ClipboardFailure::Flush)?;
                state.reports.cleared_if_current(
                    ClipboardBackend::CoreDataDevice,
                    state.source_data.request_id,
                    state.source_data.generation,
                );
                return Ok(true);
            }
            Ok(CoreOwnerCommand::Retire) | Err(TryRecvError::Disconnected) => return Ok(true),
            Err(TryRecvError::Empty) => return Ok(false),
        }
    }
}

fn memory_budget_error(error: &MemoryError, fallback_limit: u64) -> ClipboardServiceError {
    match error {
        MemoryError::ResourceLimit {
            required, limit, ..
        } => ClipboardServiceError::MemoryBudgetExceeded {
            required: *required,
            limit: *limit,
        },
        _ => ClipboardServiceError::MemoryBudgetExceeded {
            required: u64::MAX,
            limit: fallback_limit,
        },
    }
}

fn wake(writer: &UnixStream) -> Result<(), ClipboardServiceError> {
    loop {
        match rustix::io::write(writer, &[1]) {
            Ok(_) | Err(Errno::AGAIN) => return Ok(()),
            Err(Errno::INTR) => {}
            Err(_) => return Err(ClipboardServiceError::ServiceStopped),
        }
    }
}

fn drain_wake(reader: &UnixStream) -> Result<(), ClipboardFailure> {
    let mut buffer = [0_u8; 256];
    loop {
        match rustix::io::read(reader, &mut buffer) {
            Ok(0) | Err(Errno::AGAIN) => return Ok(()),
            Ok(_) | Err(Errno::INTR) => {}
            Err(_) => return Err(ClipboardFailure::Disconnected),
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClipboardWaylandState {
    fn event(
        state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event
            && state.selected_seat == Some(name)
        {
            state.device_inert = true;
            state.fatal_failure = Some(ClipboardFailure::SeatRemoved);
        }
    }
}

impl Dispatch<wl_seat::WlSeat, SeatKey> for ClipboardWaylandState {
    fn event(
        state: &mut Self,
        _seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        data: &SeatKey,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        let Some(record) = state.seats.get_mut(&data.0) else {
            return;
        };
        if let wl_seat::Event::Capabilities { capabilities } = event {
            let capabilities = match capabilities {
                WEnum::Value(capabilities) => Some(capabilities),
                WEnum::Unknown(_) => None,
            };
            record.has_pointer = capabilities
                .as_ref()
                .is_some_and(|value| value.contains(wl_seat::Capability::Pointer));
            record.has_keyboard = capabilities
                .as_ref()
                .is_some_and(|value| value.contains(wl_seat::Capability::Keyboard));
            if state.selected_seat == Some(data.0) && (!record.has_pointer || !record.has_keyboard)
            {
                state.device_inert = true;
                state.fatal_failure = Some(ClipboardFailure::SeatRemoved);
            }
        }
    }
}

impl Dispatch<ext_data_control_manager_v1::ExtDataControlManagerV1, ()> for ClipboardWaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ext_data_control_manager_v1::ExtDataControlManagerV1,
        _event: ext_data_control_manager_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ext_data_control_device_v1::ExtDataControlDeviceV1, ()> for ClipboardWaylandState {
    event_created_child!(
        ClipboardWaylandState,
        ext_data_control_device_v1::ExtDataControlDeviceV1,
        [0 => (ext_data_control_offer_v1::ExtDataControlOfferV1, ())]
    );

    fn event(
        state: &mut Self,
        _device: &ext_data_control_device_v1::ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::Selection { id } => {
                state.offers.replace_ext_selection(id);
            }
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                state.offers.replace_ext_primary(id);
            }
            ext_data_control_device_v1::Event::Finished => {
                state.device_inert = true;
                state.fatal_failure = Some(ClipboardFailure::DeviceFinished);
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_data_control_source_v1::ExtDataControlSourceV1, SourceData>
    for ClipboardWaylandState
{
    fn event(
        state: &mut Self,
        _source: &ext_data_control_source_v1::ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        data: &SourceData,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.send_payload(data, &mime_type, fd);
            }
            ext_data_control_source_v1::Event::Cancelled => {
                state.source_cancelled(data.backend, data.request_id, data.generation);
            }
            _ => {}
        }
    }
}

impl Dispatch<ext_data_control_offer_v1::ExtDataControlOfferV1, ()> for ClipboardWaylandState {
    fn event(
        _state: &mut Self,
        _offer: &ext_data_control_offer_v1::ExtDataControlOfferV1,
        _event: ext_data_control_offer_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, ()>
    for ClipboardWaylandState
{
    fn event(
        _state: &mut Self,
        _proxy: &zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        _event: zwlr_data_control_manager_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for ClipboardWaylandState {
    event_created_child!(
        ClipboardWaylandState,
        zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        [0 => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ())]
    );

    fn event(
        state: &mut Self,
        _device: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.offers.replace_wlr_selection(id);
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                state.offers.replace_wlr_primary(id);
            }
            zwlr_data_control_device_v1::Event::Finished => {
                state.device_inert = true;
                state.fatal_failure = Some(ClipboardFailure::DeviceFinished);
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_data_control_source_v1::ZwlrDataControlSourceV1, SourceData>
    for ClipboardWaylandState
{
    fn event(
        state: &mut Self,
        _source: &zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        data: &SourceData,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.send_payload(data, &mime_type, fd);
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                state.source_cancelled(data.backend, data.request_id, data.generation);
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for ClipboardWaylandState {
    fn event(
        _state: &mut Self,
        _offer: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        _event: zwlr_data_control_offer_v1::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for CoreClipboardState {
    fn event(
        _state: &mut Self,
        _manager: &wl_data_device_manager::WlDataDeviceManager,
        _event: wl_data_device_manager::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for CoreClipboardState {
    event_created_child!(
        CoreClipboardState,
        wl_data_device::WlDataDevice,
        [0 => (wl_data_offer::WlDataOffer, ())]
    );

    fn event(
        state: &mut Self,
        _device: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                destroy_offer(state.incoming_offer.replace(id));
            }
            wl_data_device::Event::Selection { id } => {
                destroy_offer(state.selection_offer.take());
                if let Some(id) = id {
                    state.selection_offer = if state.incoming_offer.as_ref() == Some(&id) {
                        state.incoming_offer.take()
                    } else {
                        destroy_offer(state.incoming_offer.take());
                        Some(id)
                    };
                } else {
                    destroy_offer(state.incoming_offer.take());
                }
            }
            wl_data_device::Event::Enter { id, .. } => {
                let offer = id.and_then(|id| {
                    if state.incoming_offer.as_ref() == Some(&id) {
                        state.incoming_offer.take()
                    } else {
                        Some(id)
                    }
                });
                destroy_offer(offer);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, SourceData> for CoreClipboardState {
    fn event(
        state: &mut Self,
        _source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        data: &SourceData,
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { mime_type, fd } => {
                state.send_payload(&mime_type, fd);
            }
            wl_data_source::Event::Cancelled => {
                let was_current = state.reports.is_current(
                    ClipboardBackend::CoreDataDevice,
                    data.request_id,
                    data.generation,
                );
                state.source_cancelled = true;
                state.reports.cancelled(
                    ClipboardBackend::CoreDataDevice,
                    data.request_id,
                    data.generation,
                    was_current,
                    None,
                );
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for CoreClipboardState {
    fn event(
        _state: &mut Self,
        _offer: &wl_data_offer::WlDataOffer,
        _event: wl_data_offer::Event,
        _data: &(),
        _connection: &Connection,
        _queue_handle: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod recovery_tests;

#[cfg(test)]
mod tests {
    use std::{
        io::Read,
        os::fd::OwnedFd,
        sync::{atomic::AtomicUsize, mpsc::TrySendError},
        thread,
    };

    use super::*;

    fn owned_payload(request_id: u64, bytes: Arc<[u8]>) -> OwnedPayload {
        let budget = ImageMemoryBudget::new(u64::try_from(bytes.len()).unwrap());
        let reservation = budget
            .try_reserve(u64::try_from(bytes.len()).unwrap())
            .unwrap();
        OwnedPayload {
            request_id,
            bytes,
            reservation,
        }
    }

    fn payload(request_id: u64, bytes: &'static [u8]) -> OwnedPayload {
        owned_payload(request_id, Arc::from(bytes))
    }

    fn report_sink(capacity: usize) -> (ReportSink, Receiver<ClipboardEvent>) {
        let (events, receiver) = mpsc::sync_channel(capacity);
        (
            ReportSink {
                events,
                status: Arc::new(Mutex::new(ClipboardStatus::default())),
                notifier: EventNotifier::default(),
            },
            receiver,
        )
    }

    fn finished_core_owner(request_id: u64) -> CoreClipboardOwner {
        let (commands, command_receiver) = mpsc::sync_channel(1);
        drop(command_receiver);
        let (wake_reader, wake_writer) = UnixStream::pair().unwrap();
        drop(wake_reader);
        let thread = thread::spawn(|| {});
        while !thread.is_finished() {
            thread::yield_now();
        }
        let completion = Arc::new(CoreOwnerCompletion::default());
        completion.finished.store(true, Ordering::Release);
        CoreClipboardOwner {
            request_id,
            commands,
            wake_writer,
            activation: None,
            completion,
            thread: Some(thread),
        }
    }

    struct TestExternalOwner(Arc<AtomicBool>);
    impl ExternalClipboardOwner for TestExternalOwner {
        fn dispatch(&mut self, wake: &UnixStream) -> Result<bool, ClipboardFailure> {
            let mut fds = [PollFd::new(wake, PollFlags::IN)];
            poll(&mut fds, None).map_err(|_| ClipboardFailure::Dispatch)?;
            Ok(true)
        }
    }
    impl Drop for TestExternalOwner {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    fn external_request(
        id: u64,
        reports: &ReportSink,
        slot: &CoreOwnerSlot,
        budget: &ImageMemoryBudget,
    ) -> CoreClipboardRequest {
        CoreClipboardRequest {
            payload: OwnedPayload {
                request_id: id,
                bytes: Arc::from(&b"png"[..]),
                reservation: budget.try_reserve(3).unwrap(),
            },
            generation: id,
            config: ClipboardServiceConfig::default(),
            owner_slot: slot.clone(),
            reports: reports.clone(),
        }
    }
    #[test]
    fn helper_clipboard_replacement_and_clear_release_process_and_payload() {
        let (reports, events) = report_sink(16);
        let slot = CoreOwnerSlot::new(reports.clone());
        let budget = ImageMemoryBudget::new(6);
        let first = Arc::new(AtomicBool::new(false));
        external_request(41, &reports, &slot, &budget)
            .adopt_external(
                Box::new(TestExternalOwner(first.clone())),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClipboardEvent::Claimed { request_id: 41, .. }
        ));
        assert_eq!(budget.in_use(), 3);
        let second = Arc::new(AtomicBool::new(false));
        external_request(42, &reports, &slot, &budget)
            .adopt_external(
                Box::new(TestExternalOwner(second.clone())),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(first.load(Ordering::Acquire));
        assert_eq!(budget.in_use(), 3);
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClipboardEvent::Claimed { request_id: 42, .. }
        ));
        slot.clear().unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClipboardEvent::Cleared { .. }
        ));
        assert!(second.load(Ordering::Acquire));
        slot.shutdown().unwrap();
        assert_eq!(budget.in_use(), 0);
    }
    #[test]
    fn helper_clipboard_cancel_and_preclaim_cancellation_drop_owner() {
        let (reports, events) = report_sink(16);
        let slot = CoreOwnerSlot::new(reports.clone());
        let budget = ImageMemoryBudget::new(3);
        let owner = Arc::new(AtomicBool::new(false));
        external_request(41, &reports, &slot, &budget)
            .adopt_external(
                Box::new(TestExternalOwner(owner.clone())),
                &AtomicBool::new(true),
            )
            .unwrap_err();
        assert!(owner.load(Ordering::Acquire));
        assert_eq!(budget.in_use(), 0);
        assert!(matches!(
            events.try_recv().unwrap(),
            ClipboardEvent::Failure { .. }
        ));
        let owner = Arc::new(AtomicBool::new(false));
        external_request(42, &reports, &slot, &budget)
            .adopt_external(
                Box::new(TestExternalOwner(owner.clone())),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClipboardEvent::Claimed { .. }
        ));
        slot.cancel_claim(42).unwrap();
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(1)).unwrap(),
            ClipboardEvent::Cancelled { request_id: 42, .. }
        ));
        assert!(owner.load(Ordering::Acquire));
        slot.shutdown().unwrap();
        assert_eq!(budget.in_use(), 0);
    }

    #[test]
    fn data_control_offer_events_install_child_factories() {
        let (client, _server) = UnixStream::pair().unwrap();
        let connection = Connection::from_socket(client).unwrap();
        let event_queue = connection.new_event_queue::<ClipboardWaylandState>();
        let queue_handle = event_queue.handle();

        let _ext_offer = <ClipboardWaylandState as Dispatch<
            ext_data_control_device_v1::ExtDataControlDeviceV1,
            (),
        >>::event_created_child(0, &queue_handle);
        let _wlr_offer = <ClipboardWaylandState as Dispatch<
            zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
            (),
        >>::event_created_child(0, &queue_handle);
    }

    #[test]
    fn backend_preference_keeps_ext_then_wlr_ahead_of_core() {
        assert_eq!(
            preferred_backend(true, true, true),
            Ok(ClipboardBackend::ExtDataControlV1)
        );
        assert_eq!(
            preferred_backend(false, true, true),
            Ok(ClipboardBackend::WlrDataControlV1)
        );
        assert_eq!(
            preferred_backend(false, false, true),
            Ok(ClipboardBackend::CoreDataDevice)
        );
        assert_eq!(
            preferred_backend(false, false, false),
            Err(ClipboardFailure::NoDataControlBackend)
        );
    }

    #[test]
    fn rejected_core_request_reports_its_exact_correlation() {
        let (reports, events) = report_sink(2);
        let request = CoreClipboardRequest {
            payload: payload(41, b"png"),
            generation: 7,
            config: ClipboardServiceConfig::default(),
            owner_slot: CoreOwnerSlot::new(reports.clone()),
            reports,
        };

        request.reject(ClipboardFailure::InputSerialRequired);

        assert!(matches!(
            events.try_recv(),
            Ok(ClipboardEvent::Failure {
                backend: Some(ClipboardBackend::CoreDataDevice),
                request_id: Some(41),
                generation: Some(7),
                failure: ClipboardFailure::InputSerialRequired,
            })
        ));
    }

    #[test]
    fn installed_core_owner_receives_correlated_cancel_and_clear_commands() {
        let (reports, events) = report_sink(4);
        let slot = CoreOwnerSlot::new(reports);
        let (commands, command_receiver) = mpsc::sync_channel(4);
        let (_wake_reader, wake_writer) = UnixStream::pair().unwrap();
        slot.install(
            CoreClipboardOwner {
                request_id: 41,
                commands,
                wake_writer,
                activation: None,
                completion: Arc::new(CoreOwnerCompletion::default()),
                thread: None,
            },
            3,
            7,
        )
        .unwrap();
        assert!(matches!(
            events.try_recv(),
            Ok(ClipboardEvent::Claimed {
                request_id: 41,
                generation: 7,
                ..
            })
        ));

        slot.cancel_claim(41).unwrap();
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(CoreOwnerCommand::Cancel { request_id: 41 })
        ));
        slot.clear().unwrap();
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(CoreOwnerCommand::Clear)
        ));
        slot.shutdown().unwrap();
        assert!(matches!(
            command_receiver.try_recv(),
            Ok(CoreOwnerCommand::Shutdown)
        ));
    }

    #[test]
    fn finished_core_owner_is_reaped_before_idempotent_cancel_and_clear() {
        let (reports, events) = report_sink(8);
        let slot = CoreOwnerSlot::new(reports.clone());

        slot.install(finished_core_owner(41), 3, 7).unwrap();
        reports.cancelled(ClipboardBackend::CoreDataDevice, 41, 7, true, None);
        slot.cancel_claim(41).unwrap();
        assert!(
            slot.owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
        assert_eq!(
            lock_status(&reports.status).last_rollback_request_id,
            Some(41)
        );

        slot.install(finished_core_owner(42), 3, 8).unwrap();
        reports.cancelled(ClipboardBackend::CoreDataDevice, 42, 8, true, None);
        slot.clear().unwrap();
        assert!(
            slot.owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
        assert!(events.try_iter().any(|event| matches!(
            event,
            ClipboardEvent::Cleared {
                backend: ClipboardBackend::CoreDataDevice
            }
        )));
    }

    #[test]
    fn externally_cancelled_core_owner_finishes_before_idempotent_shutdown() {
        let wake_count = Arc::new(AtomicUsize::new(0));
        let observed_wakes = Arc::clone(&wake_count);
        let (events, event_receiver) = mpsc::sync_channel(8);
        let reports = ReportSink {
            events,
            status: Arc::new(Mutex::new(ClipboardStatus::default())),
            notifier: EventNotifier::new(move || {
                observed_wakes.fetch_add(1, Ordering::Relaxed);
            }),
        };
        let slot = CoreOwnerSlot::new(reports.clone());
        let (commands, command_receiver) = mpsc::sync_channel(1);
        let (_wake_reader, wake_writer) = UnixStream::pair().unwrap();
        let (activation, activated) = mpsc::sync_channel(1);
        let completion = Arc::new(CoreOwnerCompletion::default());
        let thread_completion = Arc::clone(&completion);
        let thread_reports = reports.clone();
        let completion_notifier = reports.notifier.clone();
        let thread = thread::spawn(move || {
            let _completion = CoreOwnerThreadCompletion {
                state: thread_completion,
                reports: thread_reports.clone(),
                notifier: completion_notifier,
                request_id: 41,
                generation: 7,
            };
            activated.recv().unwrap();
            drop(command_receiver);
            thread_reports.cancelled(ClipboardBackend::CoreDataDevice, 41, 7, true, None);
        });

        slot.install(
            CoreClipboardOwner {
                request_id: 41,
                commands,
                wake_writer,
                activation: Some(activation),
                completion,
                thread: Some(thread),
            },
            3,
            7,
        )
        .unwrap();

        assert!(matches!(
            event_receiver.recv_timeout(Duration::from_secs(1)),
            Ok(ClipboardEvent::Claimed {
                request_id: 41,
                generation: 7,
                ..
            })
        ));
        assert!(matches!(
            event_receiver.recv_timeout(Duration::from_secs(1)),
            Ok(ClipboardEvent::Cancelled {
                request_id: 41,
                generation: 7,
                was_current: true,
                ..
            })
        ));
        slot.shutdown().unwrap();
        let status = lock_status(&reports.status);
        assert_eq!(status.lifecycle, ClipboardLifecycle::Ready);
        assert!(!status.claimed);
        assert!(wake_count.load(Ordering::Relaxed) >= 3);
    }

    #[test]
    fn panicked_core_owner_publishes_terminal_status_and_wakes_its_owner() {
        let wake_count = Arc::new(AtomicUsize::new(0));
        let observed_wakes = Arc::clone(&wake_count);
        let (events, event_receiver) = mpsc::sync_channel(8);
        let reports = ReportSink {
            events,
            status: Arc::new(Mutex::new(ClipboardStatus::default())),
            notifier: EventNotifier::new(move || {
                observed_wakes.fetch_add(1, Ordering::Relaxed);
            }),
        };
        let slot = CoreOwnerSlot::new(reports.clone());
        let (commands, command_receiver) = mpsc::sync_channel(1);
        let (_wake_reader, wake_writer) = UnixStream::pair().unwrap();
        let (activation, activated) = mpsc::sync_channel(1);
        let completion = Arc::new(CoreOwnerCompletion::default());
        let thread_completion = Arc::clone(&completion);
        let completion_reports = reports.clone();
        let completion_notifier = reports.notifier.clone();
        let thread = thread::spawn(move || {
            let _completion = CoreOwnerThreadCompletion {
                state: thread_completion,
                reports: completion_reports,
                notifier: completion_notifier,
                request_id: 42,
                generation: 8,
            };
            activated.recv().unwrap();
            drop(command_receiver);
            panic!("synthetic core clipboard owner panic");
        });

        slot.install(
            CoreClipboardOwner {
                request_id: 42,
                commands,
                wake_writer,
                activation: Some(activation),
                completion,
                thread: Some(thread),
            },
            3,
            8,
        )
        .unwrap();

        assert!(matches!(
            event_receiver.recv_timeout(Duration::from_secs(1)),
            Ok(ClipboardEvent::Claimed {
                request_id: 42,
                generation: 8,
                ..
            })
        ));
        assert!(matches!(
            event_receiver.recv_timeout(Duration::from_secs(1)),
            Ok(ClipboardEvent::Failure {
                backend: Some(ClipboardBackend::CoreDataDevice),
                request_id: Some(42),
                generation: Some(8),
                failure: ClipboardFailure::WorkerPanicked,
            })
        ));
        assert!(slot.has_panicked_owner());
        let status = lock_status(&reports.status);
        assert_eq!(status.lifecycle, ClipboardLifecycle::Failed);
        assert_eq!(status.last_failure, Some(ClipboardFailure::WorkerPanicked));
        assert!(!status.claimed);
        drop(status);
        assert_eq!(slot.shutdown(), Err(ClipboardServiceError::ThreadPanicked));
        assert!(wake_count.load(Ordering::Relaxed) >= 3);
    }

    #[test]
    fn clipboard_completion_guard_publishes_before_waking_owner() {
        let finished = Arc::new(AtomicBool::new(false));
        let observed_finished = Arc::clone(&finished);
        let wake_count = Arc::new(AtomicUsize::new(0));
        let observed_wakes = Arc::clone(&wake_count);
        {
            let _guard = ClipboardThreadCompletion {
                finished,
                notifier: EventNotifier::new(move || {
                    assert!(observed_finished.load(Ordering::Acquire));
                    observed_wakes.fetch_add(1, Ordering::Relaxed);
                }),
            };
        }
        assert_eq!(wake_count.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn steady_state_poll_is_unbounded_and_retries_interrupts() {
        let mut attempts = 0;
        poll_clipboard_fds_with(&mut [], |_, timeout| {
            assert!(timeout.is_none());
            attempts += 1;
            if attempts == 1 {
                Err(Errno::INTR)
            } else {
                Ok(0)
            }
        })
        .unwrap();

        assert_eq!(attempts, 2);
    }

    #[test]
    fn proxy_connection_identity_rejects_another_wayland_client() {
        let (client_a, _server_a) = UnixStream::pair().unwrap();
        let (client_b, _server_b) = UnixStream::pair().unwrap();
        let connection_a = Connection::from_socket(client_a).unwrap();
        let connection_b = Connection::from_socket(client_b).unwrap();
        let display_a = connection_a.display();

        assert!(proxy_belongs_to_connection(&display_a, &connection_a));
        assert!(!proxy_belongs_to_connection(&display_a, &connection_b));
    }

    #[test]
    fn config_enforces_every_bound() {
        let defaults = ClipboardServiceConfig::default();
        assert_eq!(defaults.validate().unwrap(), defaults);
        assert!(matches!(
            ClipboardServiceConfig {
                command_capacity: 0,
                ..defaults
            }
            .validate(),
            Err(ClipboardServiceError::InvalidConfig(_))
        ));
        assert!(matches!(
            ClipboardServiceConfig {
                event_capacity: MAX_CHANNEL_CAPACITY + 1,
                ..defaults
            }
            .validate(),
            Err(ClipboardServiceError::InvalidConfig(_))
        ));
        assert!(matches!(
            ClipboardServiceConfig {
                transfer_timeout: Duration::ZERO,
                ..defaults
            }
            .validate(),
            Err(ClipboardServiceError::InvalidConfig(_))
        ));
    }

    #[test]
    fn ownership_generations_are_fresh_and_old_cancellation_is_not_current() {
        let mut ownership = OwnershipTracker::default();
        let first = ownership.begin_claim(payload(10, b"first")).unwrap();
        let second = ownership.begin_claim(payload(11, b"second")).unwrap();
        assert_ne!(first, second);
        assert_eq!(ownership.current_request_id(), Some(11));
        assert!(!ownership.source_cancelled(first));
        assert_eq!(ownership.current_request_id(), Some(11));
        assert!(ownership.source_cancelled(second));
        assert_eq!(ownership.current_request_id(), None);
    }

    #[test]
    fn clear_does_not_reuse_a_source_generation() {
        let mut ownership = OwnershipTracker::default();
        let first = ownership.begin_claim(payload(10, b"first")).unwrap();
        ownership.clear();
        let second = ownership.begin_claim(payload(11, b"second")).unwrap();
        assert!(second > first);
    }

    #[test]
    fn cancelling_current_claim_restores_previous_arc_with_fresh_generation() {
        let mut ownership = OwnershipTracker::default();
        let first_bytes: Arc<[u8]> = Arc::from(&b"first"[..]);
        let first_generation = ownership
            .begin_claim(owned_payload(10, Arc::clone(&first_bytes)))
            .unwrap();
        let second_generation = ownership.begin_claim(payload(11, b"second")).unwrap();

        let ClaimCancellation::Restored {
            request_id,
            generation,
            restored,
        } = ownership.cancel_claim(11).unwrap()
        else {
            panic!("current claim should restore its predecessor");
        };
        assert_eq!(request_id, 11);
        assert_eq!(generation, second_generation);
        assert_eq!(restored.payload.request_id, 10);
        assert!(restored.generation > second_generation);
        assert_ne!(restored.generation, first_generation);
        assert!(Arc::ptr_eq(&restored.payload.bytes, &first_bytes));
        assert_eq!(ownership.current_request_id(), Some(10));
        assert!(!ownership.has_previous());
    }

    #[test]
    fn cancelling_stale_claim_does_not_touch_current_or_previous() {
        let mut ownership = OwnershipTracker::default();
        ownership.begin_claim(payload(10, b"first")).unwrap();
        let second_generation = ownership.begin_claim(payload(11, b"second")).unwrap();

        assert!(matches!(
            ownership.cancel_claim(10).unwrap(),
            ClaimCancellation::Stale
        ));
        assert_eq!(ownership.current_request_id(), Some(11));
        assert_eq!(
            ownership.current.as_ref().map(|claim| claim.generation),
            Some(second_generation)
        );
        assert_eq!(
            ownership
                .previous
                .as_ref()
                .map(|payload| payload.request_id),
            Some(10)
        );
    }

    #[test]
    fn request_identifiers_are_monotonic_and_fail_before_wrapping() {
        let counter = AtomicU64::new(1);
        assert_eq!(allocate_request_id(&counter).unwrap(), 1);
        assert_eq!(allocate_request_id(&counter).unwrap(), 2);
        counter.store(u64::MAX, Ordering::Relaxed);
        assert_eq!(
            allocate_request_id(&counter).unwrap_err(),
            ClipboardServiceError::RequestIdExhausted
        );
    }

    #[test]
    fn claimed_report_is_withheld_until_the_flush_gate() {
        let (events, receiver) = mpsc::sync_channel(4);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events,
            status,
            notifier: EventNotifier::default(),
        };
        let (writer, _writer_receiver) = mpsc::sync_channel(1);
        let mut state = ClipboardWaylandState::new(writer, reports);
        state.pending_reports.push(PendingReport::Claimed {
            backend: ClipboardBackend::ExtDataControlV1,
            request_id: 41,
            generation: 7,
            byte_len: 128,
        });

        assert!(matches!(receiver.try_recv(), Err(TryRecvError::Empty)));
        assert!(!lock_status(&state.reports.status).claimed);
        state.report_flushed_commands();
        assert!(matches!(
            receiver.try_recv(),
            Ok(ClipboardEvent::Claimed {
                request_id: 41,
                generation: 7,
                ..
            })
        ));
        let status = lock_status(&state.reports.status);
        assert!(status.claimed);
        assert_eq!(status.request_id, Some(41));
        assert_eq!(status.generation, Some(7));
    }

    #[test]
    fn failed_flush_reports_the_correlated_request() {
        let (events, receiver) = mpsc::sync_channel(4);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events,
            status,
            notifier: EventNotifier::default(),
        };
        let (writer, _writer_receiver) = mpsc::sync_channel(1);
        let mut state = ClipboardWaylandState::new(writer, reports);
        state.pending_reports.push(PendingReport::Claimed {
            backend: ClipboardBackend::WlrDataControlV1,
            request_id: 99,
            generation: 3,
            byte_len: 256,
        });

        state.fail_pending_commands(ClipboardFailure::Flush);
        assert!(matches!(
            receiver.try_recv(),
            Ok(ClipboardEvent::Failure {
                request_id: Some(99),
                generation: Some(3),
                failure: ClipboardFailure::Flush,
                ..
            })
        ));
    }

    #[test]
    fn old_source_cancellation_cannot_clear_a_replacement_claim() {
        let (events, _receiver) = mpsc::sync_channel(8);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events,
            status,
            notifier: EventNotifier::default(),
        };
        reports.claimed(ClipboardBackend::ExtDataControlV1, 10, 1, 100);
        reports.claimed(ClipboardBackend::ExtDataControlV1, 11, 2, 200);
        reports.cancelled(ClipboardBackend::ExtDataControlV1, 10, 1, false, None);

        let status = lock_status(&reports.status);
        assert!(status.claimed);
        assert_eq!(status.request_id, Some(11));
        assert_eq!(status.generation, Some(2));
    }

    #[test]
    fn correlated_cancellation_status_identifies_the_restored_claim() {
        let (events, _receiver) = mpsc::sync_channel(8);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events,
            status,
            notifier: EventNotifier::default(),
        };
        reports.claimed(ClipboardBackend::ExtDataControlV1, 11, 2, 200);
        reports.cancelled(
            ClipboardBackend::ExtDataControlV1,
            11,
            2,
            true,
            Some((10, 3)),
        );

        let status = lock_status(&reports.status);
        assert!(status.claimed);
        assert_eq!(status.request_id, Some(10));
        assert_eq!(status.generation, Some(3));
        assert_eq!(status.last_rollback_request_id, Some(11));
    }

    #[test]
    fn status_remembers_that_a_stopped_service_was_live() {
        let (events, _receiver) = mpsc::sync_channel(2);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events,
            status,
            notifier: EventNotifier::default(),
        };
        reports.backend_ready(ClipboardBackend::ExtDataControlV1);
        reports.stopped();

        let status = lock_status(&reports.status);
        assert!(status.ever_ready);
        assert_eq!(status.lifecycle, ClipboardLifecycle::Stopped);
    }

    #[test]
    fn stale_rollback_tombstone_is_published_only_after_flush_gate() {
        let (events, _receiver) = mpsc::sync_channel(1);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events,
            status,
            notifier: EventNotifier::default(),
        };
        let (writer, _writer_receiver) = mpsc::sync_channel(1);
        let mut state = ClipboardWaylandState::new(writer, reports);
        state
            .pending_reports
            .push(PendingReport::RollbackAcknowledged {
                backend: ClipboardBackend::ExtDataControlV1,
                request_id: 77,
            });

        assert_eq!(
            lock_status(&state.reports.status).last_rollback_request_id,
            None
        );
        state.report_flushed_commands();
        assert_eq!(
            lock_status(&state.reports.status).last_rollback_request_id,
            Some(77)
        );
    }

    #[test]
    fn command_debug_redacts_payload_contents() {
        const PRIVATE_BYTES: &[u8] = &[17, 93, 201, 44, 178, 61];
        let owned = payload(7, PRIVATE_BYTES);
        let command = Command::ClaimPng {
            payload: owned.clone(),
        };
        let source = SourceData {
            backend: ClipboardBackend::ExtDataControlV1,
            request_id: 7,
            generation: 3,
            payload: owned.clone(),
        };
        let (reports, _events) = report_sink(1);
        let request = CoreClipboardRequest {
            payload: owned.clone(),
            generation: 3,
            config: ClipboardServiceConfig::default(),
            reports: reports.clone(),
            owner_slot: CoreOwnerSlot::new(reports),
        };
        let (_reader, writer) = UnixStream::pair().unwrap();
        let job = WriteJob {
            backend: ClipboardBackend::ExtDataControlV1,
            request_id: 7,
            generation: 3,
            payload: owned.clone(),
            fd: writer.into(),
        };

        let debug = [
            format!("{owned:?}"),
            format!("{command:?}"),
            format!("{source:?}"),
            format!("{request:?}"),
            format!("{job:?}"),
        ]
        .join("\n");

        assert!(debug.len() < 1_024);
        assert!(debug.contains("byte_len"));
        assert!(!debug.contains("[17, 93, 201, 44, 178, 61]"));
    }

    #[test]
    fn command_channel_is_strictly_bounded() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        sender.try_send(Command::Clear).unwrap();
        assert!(matches!(
            sender.try_send(Command::Shutdown),
            Err(TrySendError::Full(Command::Shutdown))
        ));
    }

    #[test]
    fn queued_unique_pngs_share_one_aggregate_budget() {
        let budget = ImageMemoryBudget::new(10);
        let (commands, command_receiver) = mpsc::sync_channel(32);
        let (wake_reader, wake_writer) = UnixStream::pair().unwrap();
        wake_reader.set_nonblocking(true).unwrap();
        wake_writer.set_nonblocking(true).unwrap();
        let (event_sender, event_receiver) = mpsc::sync_channel(1);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events: event_sender,
            status: Arc::clone(&status),
            notifier: EventNotifier::default(),
        };
        let service = ClipboardService {
            commands: Some(commands),
            wake_writer,
            events: event_receiver,
            status,
            next_request_id: AtomicU64::new(1),
            next_core_generation: AtomicU64::new(1),
            config: ClipboardServiceConfig {
                maximum_png_bytes: 10,
                command_capacity: 32,
                ..ClipboardServiceConfig::default()
            },
            memory_budget: budget.clone(),
            reports: reports.clone(),
            core_owner: CoreOwnerSlot::new(reports),
            stop: Arc::new(AtomicBool::new(false)),
            worker_finished: Arc::new(AtomicBool::new(false)),
            thread: None,
        };

        assert_eq!(service.claim_png(Arc::from(&b"123456"[..])).unwrap(), 1);
        for _ in 0..31 {
            assert!(matches!(
                service.claim_png(Arc::from(&b"abcdef"[..])),
                Err(ClipboardServiceError::MemoryBudgetExceeded {
                    required: 12,
                    limit: 10,
                })
            ));
        }
        assert_eq!(budget.in_use(), 6);
        drop(command_receiver.recv().unwrap());
        assert_eq!(budget.in_use(), 0);
    }

    #[test]
    fn bounded_writer_closes_after_complete_repeated_requests() {
        let payload: Arc<[u8]> = Arc::from(&b"png-bytes"[..]);
        for _ in 0..2 {
            let (mut reader, writer) = UnixStream::pair().unwrap();
            let fd: OwnedFd = writer.into();
            bounded_write(fd, &payload, Duration::from_secs(1)).unwrap();
            let mut received = Vec::new();
            reader.read_to_end(&mut received).unwrap();
            assert_eq!(received, payload.as_ref());
        }
    }

    #[test]
    fn bounded_writer_closes_fd_when_shutdown_is_already_requested() {
        let (mut reader, writer) = UnixStream::pair().unwrap();
        let fd: OwnedFd = writer.into();
        let shutdown = AtomicBool::new(true);
        assert_eq!(
            bounded_write_with_cancel(fd, b"not-written", Duration::from_secs(1), &shutdown,)
                .unwrap_err(),
            ClipboardFailure::TransferCancelled
        );
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        assert!(received.is_empty());
    }

    #[test]
    fn bounded_writer_waits_across_poll_quanta_until_transfer_deadline() {
        let payload = vec![0xa5; 8 * 1_024 * 1_024];
        let (mut reader, writer) = UnixStream::pair().unwrap();
        let (reader_started, wait_for_reader) = mpsc::sync_channel(0);
        let reader_thread = thread::spawn(move || {
            reader_started.send(()).unwrap();
            thread::sleep(WRITER_CANCEL_POLL_INTERVAL * 3);
            let mut received = Vec::new();
            reader.read_to_end(&mut received).unwrap();
            received
        });
        wait_for_reader.recv().unwrap();

        bounded_write(writer.into(), &payload, Duration::from_secs(2)).unwrap();

        assert_eq!(reader_thread.join().unwrap(), payload);
    }

    #[test]
    fn startup_failure_is_correlated_to_queued_claims() {
        let (commands, receiver) = mpsc::sync_channel(2);
        commands
            .try_send(Command::ClaimPng {
                payload: payload(77, b"png"),
            })
            .unwrap();
        let (events, event_receiver) = mpsc::sync_channel(2);
        let reports = ReportSink {
            events,
            status: Arc::new(Mutex::new(ClipboardStatus::default())),
            notifier: EventNotifier::default(),
        };

        fail_unprocessed_commands(&receiver, &reports, ClipboardFailure::Connect);
        assert!(matches!(
            event_receiver.try_recv(),
            Ok(ClipboardEvent::Failure {
                request_id: Some(77),
                failure: ClipboardFailure::Connect,
                ..
            })
        ));
    }

    #[test]
    fn pre_cancelled_startup_does_not_report_backend_readiness() {
        let (wake_reader, _wake_writer) = UnixStream::pair().unwrap();
        let (_commands, command_receiver) = mpsc::sync_channel(1);
        let (writer, _writer_receiver) = mpsc::sync_channel(1);
        let (events, event_receiver) = mpsc::sync_channel(1);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events,
            status: Arc::clone(&status),
            notifier: EventNotifier::default(),
        };
        let stop = Arc::new(AtomicBool::new(true));

        assert_eq!(
            run_clipboard_loop(&wake_reader, &command_receiver, &writer, &reports, &stop,),
            Err(ClipboardFailure::Connect)
        );
        assert_eq!(lock_status(&status).lifecycle, ClipboardLifecycle::Starting);
        assert!(matches!(
            event_receiver.try_recv(),
            Err(TryRecvError::Empty)
        ));
    }

    #[test]
    fn report_overflow_is_counted_without_blocking() {
        let (events, receiver) = mpsc::sync_channel(1);
        let status = Arc::new(Mutex::new(ClipboardStatus::default()));
        let reports = ReportSink {
            events,
            status,
            notifier: EventNotifier::default(),
        };
        reports.backend_ready(ClipboardBackend::ExtDataControlV1);
        reports.cleared(ClipboardBackend::ExtDataControlV1);
        assert_eq!(lock_status(&reports.status).dropped_event_reports, 1);
        assert!(matches!(
            receiver.try_recv(),
            Ok(ClipboardEvent::BackendReady {
                backend: ClipboardBackend::ExtDataControlV1
            })
        ));
    }
}
