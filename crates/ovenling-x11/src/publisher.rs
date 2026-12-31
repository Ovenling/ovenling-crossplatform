//! Clipboard lifecycle for resident processes. The token held alongside the
//! current bytes lets the client account for its own memory reservation.
use crate::{
    Result,
    selection::{Owner, SelectionEvent},
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    io::Read,
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
};

pub enum Command<T> {
    Publish {
        id: u64,
        mime: String,
        bytes: Arc<[u8]>,
        token: T,
    },
    Cancel(u64),
    Clear,
    Stop,
}
#[derive(Clone, Copy, Debug)]
pub enum Status {
    Ready,
    Claimed(u64, u64, usize),
    Sent(u64, u64, usize),
    Cancelled(u64, u64),
    Inactive(u64),
    Failed(u64, Option<u64>),
    Cleared,
}

/// Send a wake byte after enqueueing a command or setting the stop flag.
/// The publisher sleeps indefinitely when no incremental transfer is active.
pub fn run<C, T>(
    mut wake: &UnixStream,
    commands: &Receiver<C>,
    stop: &AtomicBool,
    translate: impl Fn(C) -> Command<T>,
    report: impl Fn(Status),
) -> Result<()> {
    let mut owner = Owner::clipboard()?;
    let mut current = None::<(u64, T)>;
    let mut generation = 0u64;
    report(Status::Ready);
    while !stop.load(Ordering::Acquire) {
        while let Some(event) = owner.poll()? {
            if let Some((id, _)) = current.as_ref() {
                match event {
                    SelectionEvent::Sent(n) => report(Status::Sent(*id, generation, n)),
                    SelectionEvent::Failed => report(Status::Failed(*id, Some(generation))),
                    SelectionEvent::Lost => {
                        report(Status::Cancelled(*id, generation));
                        current = None;
                    }
                }
            }
        }
        let mut handled = false;
        for command in commands.try_iter().take(64) {
            handled = true;
            match translate(command) {
                Command::Publish {
                    id,
                    mime,
                    bytes,
                    token,
                } => {
                    let n = bytes.len();
                    if owner.claim(vec![(mime, bytes)]).is_err() {
                        report(Status::Failed(id, None));
                        continue;
                    }
                    generation = generation
                        .checked_add(1)
                        .ok_or_else(|| anyhow::anyhow!("X11 clipboard generation overflow"))?;
                    current = Some((id, token));
                    report(Status::Claimed(id, generation, n));
                }
                Command::Cancel(id) => {
                    if current.as_ref().is_some_and(|(request, _)| *request == id) {
                        owner.clear()?;
                        current = None;
                        report(Status::Cancelled(id, generation));
                    } else {
                        report(Status::Inactive(id));
                    }
                }
                Command::Clear => {
                    owner.clear()?;
                    current = None;
                    report(Status::Cleared);
                }
                Command::Stop => return Ok(()),
            }
        }
        // A wake can cover more than one batch, and X11 round trips may
        // have buffered events in the client while processing commands.
        if handled {
            continue;
        }
        let mut fds = [
            PollFd::new(owner.display(), PollFlags::IN),
            PollFd::new(wake, PollFlags::IN),
        ];
        let timeout = owner
            .next_expiry()
            .map(|deadline| {
                Timespec::try_from(deadline.saturating_duration_since(std::time::Instant::now()))
            })
            .transpose()?;
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_)
                if fds[1]
                    .revents()
                    .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) =>
            {
                return Ok(());
            }
            Ok(_) if fds[1].revents().contains(PollFlags::IN) => {
                let mut bytes = [0; 64];
                while wake.read(&mut bytes).is_ok_and(|n| n > 0) {}
            }
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
