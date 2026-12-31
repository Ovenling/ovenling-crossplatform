use rustix::event::{PollFd, PollFlags};
use std::time::Duration;
use wayland_client::{Connection, EventQueue, backend::WaylandError};

/// Dispatch pending events or poll once. The caller rechecks its deadline and
/// cancellation state after every wakeup, including timeouts and interruptions.
pub fn dispatch_once<State: 'static>(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    remaining: Duration,
) -> Result<(), String> {
    if queue
        .dispatch_pending(state)
        .map_err(|error| error.to_string())?
        > 0
    {
        return Ok(());
    }
    read_once(conn, queue, remaining)
}

/// Flush pending writes and wait once for an event without dispatching it.
/// Used when the owner must observe state changes between dispatches.
pub fn read_once<State: 'static>(
    conn: &Connection,
    queue: &EventQueue<State>,
    remaining: Duration,
) -> Result<(), String> {
    let mut flags = PollFlags::IN;
    match conn.flush() {
        Ok(()) => (),
        Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {
            flags |= PollFlags::OUT;
        }
        Err(error) => return Err(error.to_string()),
    }
    let Some(guard) = queue.prepare_read() else {
        return Ok(());
    };
    let timeout =
        rustix::event::Timespec::try_from(remaining).map_err(|error| error.to_string())?;
    let mut fds = [PollFd::new(conn, flags)];
    match rustix::event::poll(&mut fds, Some(&timeout)) {
        Ok(_) => (),
        Err(rustix::io::Errno::INTR) => return Ok(()),
        Err(error) => return Err(error.to_string()),
    }
    if fds[0]
        .revents()
        .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
    {
        return Err("Wayland connection closed".into());
    }
    if fds[0].revents().contains(PollFlags::IN) {
        match guard.read() {
            Ok(_) => (),
            Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiscoveryError, dispatch_until};
    use std::{os::unix::net::UnixStream, sync::atomic::AtomicBool, time::Instant};

    #[test]
    fn a_quiet_display_times_out_then_remains_usable() {
        let (socket, server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let mut queue = conn.new_event_queue::<()>();
        let remaining = Duration::from_millis(15);
        dispatch_once(&conn, &mut queue, &mut (), remaining).unwrap();
        let cancel = AtomicBool::new(false);
        let timeout = dispatch_until(
            &conn,
            &mut queue,
            &mut (),
            |_| false,
            Instant::now() + remaining,
            15,
            &cancel,
        );
        assert!(matches!(
            timeout,
            Err(DiscoveryError::Timeout { timeout_ms: 15 })
        ));
        // A timeout releases the guard so a later read can observe disconnect.
        drop(server);
        assert!(read_once(&conn, &queue, remaining).is_err());
    }

    #[test]
    fn cancellation_wins_over_a_completed_barrier() {
        let (socket, _server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let mut queue = conn.new_event_queue::<()>();
        let cancelled = dispatch_until(
            &conn,
            &mut queue,
            &mut (),
            |_| true,
            Instant::now() + Duration::from_secs(1),
            1000,
            &AtomicBool::new(true),
        );
        assert!(matches!(cancelled, Err(DiscoveryError::Cancelled)));
    }
}
