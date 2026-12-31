use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with,
        sockopt::socket_error,
    },
};
use std::{
    env,
    os::fd::{AsFd, BorrowedFd},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use thiserror::Error;
use wayland_client::{ConnectError, Connection, DispatchError, backend::WaylandError};
const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(20);
#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("could not connect to the Wayland compositor from the process environment: {0}")]
    Connect(#[from] ConnectError),
    #[error("Wayland event dispatch failed: {0}")]
    Dispatch(#[from] DispatchError),
    #[error("flushing the Wayland connection failed: {0}")]
    Flush(#[from] WaylandError),
    #[error("Wayland discovery timed out after {timeout_ms} ms")]
    Timeout { timeout_ms: u128 },
    #[error("Wayland discovery was cancelled")]
    Cancelled,
    #[error("Wayland discovery timeout overflows the monotonic clock")]
    TimeoutOverflow,
    #[error("Wayland discovery {operation} poll failed: {source}")]
    Poll {
        operation: &'static str,
        #[source]
        source: Errno,
    },
    #[error("Wayland discovery socket closed during {operation} ({readiness:?})")]
    SocketClosed {
        operation: &'static str,
        readiness: PollFlags,
    },
}

/// Connects to the Wayland display selected by the environment.
///
/// # Errors
/// Returns a discovery error if the display cannot be reached or the timeout expires.
pub fn connect_wayland_to_env_with_timeout(
    timeout: Duration,
) -> Result<Connection, DiscoveryError> {
    connect_wayland_to_env_cancellable(timeout, &AtomicBool::new(false))
}

/// Connects to the configured Wayland display while observing cancellation.
///
/// # Errors
/// Returns a discovery error on cancellation, an invalid or expired deadline,
/// or failure to open the display connection.
pub fn connect_wayland_to_env_cancellable(
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Connection, DiscoveryError> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or(DiscoveryError::TimeoutOverflow)?;
    let timeout_ms = timeout.as_millis();
    connect_wayland_until(deadline, timeout_ms, cancel)
}

/// Open the display within a deadline shared with later registry barriers.
/// The original timeout in milliseconds is used for diagnostics.
pub fn connect_wayland_until(
    deadline: Instant,
    timeout_ms: u128,
    cancel: &AtomicBool,
) -> Result<Connection, DiscoveryError> {
    checkpoint(deadline, timeout_ms, cancel)?;
    // WAYLAND_SOCKET is already connected. Preserve wayland-client's ownership,
    // CLOEXEC, and environment-removal semantics for this uncommon handoff.
    if env::var_os("WAYLAND_SOCKET").is_some() {
        return Connection::connect_to_env().map_err(DiscoveryError::Connect);
    }

    let socket_path = compositor_socket_path()?;
    let address = SocketAddrUnix::new(&socket_path)
        .map_err(|_| DiscoveryError::Connect(ConnectError::NoCompositor))?;
    let socket = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|_| DiscoveryError::Connect(ConnectError::NoCompositor))?;

    match connect(&socket, &address) {
        Ok(()) => {}
        Err(error) if connect_in_progress(error) => {
            let readiness = wait_for_fd(
                socket.as_fd(),
                PollFlags::OUT,
                "socket connection",
                deadline,
                timeout_ms,
                cancel,
            )?;
            reject_closed_readiness("socket connection", readiness)?;
            socket_error(&socket)
                .map_err(|source| DiscoveryError::Poll {
                    operation: "socket connection status",
                    source,
                })?
                .map_err(|_| DiscoveryError::Connect(ConnectError::NoCompositor))?;
        }
        Err(_) => return Err(DiscoveryError::Connect(ConnectError::NoCompositor)),
    }

    checkpoint(deadline, timeout_ms, cancel)?;
    let stream = UnixStream::from(socket);
    Connection::from_socket(stream).map_err(DiscoveryError::Connect)
}

fn compositor_socket_path() -> Result<PathBuf, DiscoveryError> {
    let socket_name = env::var_os("WAYLAND_DISPLAY")
        .map(PathBuf::from)
        .ok_or(DiscoveryError::Connect(ConnectError::NoCompositor))?;
    if socket_name.is_absolute() {
        return Ok(socket_name);
    }

    let mut runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or(DiscoveryError::Connect(ConnectError::NoCompositor))?;
    runtime.push(socket_name);
    Ok(runtime)
}

fn connect_in_progress(error: Errno) -> bool {
    error == Errno::INPROGRESS || error == Errno::AGAIN || error == Errno::WOULDBLOCK
}

fn wait_for_fd(
    fd: BorrowedFd<'_>,
    interest: PollFlags,
    operation: &'static str,
    deadline: Instant,
    timeout_ms: u128,
    cancel: &AtomicBool,
) -> Result<PollFlags, DiscoveryError> {
    loop {
        let remaining = checkpoint(deadline, timeout_ms, cancel)?;
        let wait = remaining.min(CANCELLATION_POLL_INTERVAL);
        let timeout = Timespec {
            tv_sec: i64::try_from(wait.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(wait.subsec_nanos()),
        };
        let mut descriptor = [PollFd::from_borrowed_fd(
            fd,
            interest | PollFlags::ERR | PollFlags::HUP,
        )];
        match poll(&mut descriptor, Some(&timeout)) {
            Ok(0) | Err(Errno::INTR) => {}
            Ok(_) => return Ok(descriptor[0].revents()),
            Err(source) => return Err(DiscoveryError::Poll { operation, source }),
        }
    }
}

fn checkpoint(
    deadline: Instant,
    timeout_ms: u128,
    cancel: &AtomicBool,
) -> Result<Duration, DiscoveryError> {
    if cancel.load(Ordering::Acquire) {
        return Err(DiscoveryError::Cancelled);
    }
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or(DiscoveryError::Timeout { timeout_ms })
}

fn reject_closed_readiness(
    operation: &'static str,
    readiness: PollFlags,
) -> Result<(), DiscoveryError> {
    if readiness.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
        return Err(DiscoveryError::SocketClosed {
            operation,
            readiness,
        });
    }
    Ok(())
}

/// Dispatch until the requested condition becomes true, without extending
/// the caller's setup deadline on unrelated traffic or interrupted polls.
pub fn dispatch_until<State: 'static>(
    connection: &Connection,
    event_queue: &mut wayland_client::EventQueue<State>,
    state: &mut State,
    ready: impl Fn(&State) -> bool,
    deadline: Instant,
    timeout_ms: u128,
    cancel: &AtomicBool,
) -> Result<(), DiscoveryError> {
    loop {
        checkpoint(deadline, timeout_ms, cancel)?;
        event_queue.dispatch_pending(state)?;
        if ready(state) {
            return Ok(());
        }

        match connection.flush() {
            Ok(()) => {}
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let readiness = wait_for_fd(
                    connection.as_fd(),
                    PollFlags::OUT,
                    "setup request flush",
                    deadline,
                    timeout_ms,
                    cancel,
                )?;
                reject_closed_readiness("setup request flush", readiness)?;
                continue;
            }
            Err(error) => return Err(DiscoveryError::Flush(error)),
        }

        let Some(read_guard) = connection.prepare_read() else {
            continue;
        };
        let readiness = match wait_for_fd(
            read_guard.connection_fd(),
            PollFlags::IN,
            "setup response",
            deadline,
            timeout_ms,
            cancel,
        ) {
            Ok(readiness) => readiness,
            Err(error) => {
                drop(read_guard);
                return Err(error);
            }
        };
        if let Err(error) = reject_closed_readiness("setup response", readiness) {
            drop(read_guard);
            return Err(error);
        }
        if !readiness.contains(PollFlags::IN) {
            drop(read_guard);
            continue;
        }
        match read_guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(DiscoveryError::Dispatch(DispatchError::Backend(error))),
        }
    }
}
