//! A dedicated selection connection per owner or reader. No event masks are
//! changed on toolkit connections. INCR sends advance only on property deletes.
use crate::Desktop;
use anyhow::{Context, Result, bail, ensure};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use x11rb::{
    CURRENT_TIME, NONE,
    connection::{Connection, RequestConnection},
    protocol::{Event, xproto::*},
    wrapper::ConnectionExt as _,
};

x11rb::atom_manager! {
    Atoms: Cookie {
        CLIPBOARD, TARGETS, TIMESTAMP, INCR, MULTIPLE, ATOM_PAIR, XdndSelection,
        _OVENLING_TRANSFER, _OVENLING_SERVER_TIME,
    }
}
const MAX_OUTGOING: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FORMATS: usize = 256;

pub type Offer = Vec<(String, Arc<[u8]>)>;
pub(crate) fn window(d: &Desktop) -> Result<Window> {
    let w = d.generate_id()?;
    d.create_window(
        0,
        w,
        d.root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::PROPERTY_CHANGE),
    )?
    .check()?;
    Ok(w)
}
pub(crate) fn wait(d: &Desktop, deadline: Instant) -> Result<Event> {
    loop {
        if let Some(e) = d.poll_for_event()? {
            return Ok(e);
        }
        let dur = deadline
            .checked_duration_since(Instant::now())
            .context("X11 transfer timed out")?;
        d.flush()?;
        let mut fds = [PollFd::new(d, PollFlags::IN)];
        let timeout = Timespec::try_from(dur)?;
        if poll(&mut fds, Some(&timeout))? == 0 {
            bail!("X11 transfer timed out")
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SelectionEvent {
    Lost,
    Sent(usize),
    Failed,
}

struct Outgoing {
    receiver: Window,
    property: Atom,
    kind: Atom,
    bytes: Arc<[u8]>,
    offset: usize,
    deadline: Instant,
}

pub struct Owner {
    pub(crate) d: Desktop,
    pub(crate) id: Window,
    atoms: Atoms,
    selection: Atom,
    pub(crate) timestamp: Timestamp,
    active: bool,
    payload: Vec<(Atom, Arc<[u8]>)>,
    outgoing: Vec<Outgoing>,
    chunk: usize,
}

impl Owner {
    pub fn clipboard() -> Result<Self> {
        Self::new(false)
    }
    pub(crate) fn new(drag: bool) -> Result<Self> {
        let d = Desktop::connect()?;
        let id = window(&d)?;
        let atoms = Atoms::new(&*d)?.reply()?;
        let selection = if drag {
            atoms.XdndSelection
        } else {
            atoms.CLIPBOARD
        };
        let chunk = (d.maximum_request_bytes() - 64).min(128 * 1024);
        Ok(Self {
            d,
            id,
            selection,
            atoms,
            chunk,
            timestamp: 0,
            active: false,
            payload: vec![],
            outgoing: vec![],
        })
    }
    pub fn display(&self) -> &Desktop {
        &self.d
    }
    pub fn active(&self) -> bool {
        self.active
    }
    pub(crate) fn types(&self) -> Vec<u32> {
        self.payload.iter().map(|(a, _)| *a).collect()
    }
    fn server_time(&self) -> Result<Timestamp> {
        let atom = self.atoms._OVENLING_SERVER_TIME;
        self.d
            .change_property8(PropMode::REPLACE, self.id, atom, AtomEnum::INTEGER, &[1])?;
        self.d.flush()?;
        let end = Instant::now() + TIMEOUT;
        loop {
            let e = wait(&self.d, end)?;
            if let Event::PropertyNotify(p) = e
                && p.window == self.id
                && p.atom == atom
            {
                return Ok(p.time);
            }
            if let Event::SelectionRequest(r) = e {
                // Decline rather than leave a previous client waiting during replacement.
                self.notify(r, NONE)?;
            }
        }
    }
    pub fn claim(&mut self, offer: Offer) -> Result<()> {
        ensure!(
            !offer.is_empty() && offer.len() <= MAX_FORMATS,
            "Invalid X11 offer"
        );
        let mut payload = vec![];
        for (name, data) in offer {
            ensure!(
                !name.is_empty() && name.len() <= 1024 && data.len() <= u32::MAX as usize,
                "Invalid X11 format"
            );
            let atom = self.d.atom(&name)?;
            if !payload.iter().any(|(a, _)| *a == atom) {
                payload.push((atom, data));
            }
        }
        let timestamp = self.server_time()?;
        self.d
            .set_selection_owner(self.id, self.selection, timestamp)?
            .check()?;
        ensure!(
            self.d.get_selection_owner(self.selection)?.reply()?.owner == self.id,
            "X11 selection already replaced"
        );
        self.abandon();
        self.timestamp = timestamp;
        self.active = true;
        self.payload = payload;
        Ok(())
    }
    fn abandon(&mut self) {
        self.active = false;
        self.payload.clear();
        for tr in self.outgoing.drain(..) {
            let _ =
                self.d
                    .change_property8(PropMode::REPLACE, tr.receiver, tr.property, tr.kind, &[]);
            let _ = self.d.change_window_attributes(
                tr.receiver,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            );
        }
    }
    pub fn clear(&mut self) -> Result<()> {
        if self.active {
            // Use the acquisition time so a newer selection cannot be cleared.
            if self.d.get_selection_owner(self.selection)?.reply()?.owner == self.id {
                self.d
                    .set_selection_owner(NONE, self.selection, self.timestamp)?;
            }
            self.abandon();
            self.d.flush()?;
        }
        Ok(())
    }
    /// Drain selection events on the same thread that owns this connection.
    pub fn poll(&mut self) -> Result<Option<SelectionEvent>> {
        self.expire();
        while let Some(e) = self.d.poll_for_event()? {
            if let Some(reply) = self.handle(&e)? {
                return Ok(Some(reply));
            }
        }
        Ok(None)
    }
    pub(crate) fn next_expiry(&self) -> Option<Instant> {
        self.outgoing.iter().map(|tr| tr.deadline).min()
    }
    pub(crate) fn expire(&mut self) {
        let now = Instant::now();
        while let Some(i) = self.outgoing.iter().position(|tr| tr.deadline <= now) {
            self.remove(i);
        }
    }
    fn remove(&mut self, i: usize) {
        let tr = self.outgoing.swap_remove(i);
        if self.outgoing.iter().all(|t| t.receiver != tr.receiver) {
            let _ = self.d.change_window_attributes(
                tr.receiver,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            );
            let _ = self.d.flush();
        }
    }
    pub(crate) fn handle(&mut self, event: &Event) -> Result<Option<SelectionEvent>> {
        match event {
            Event::SelectionClear(e)
                if e.selection == self.selection
                    && self.active
                    && e.time.wrapping_sub(self.timestamp) as i32 >= 0 =>
            {
                self.abandon();
                return Ok(Some(SelectionEvent::Lost));
            }
            Event::SelectionRequest(req) if req.selection == self.selection => {
                let property = if req.property == NONE {
                    req.target
                } else {
                    req.property
                };
                let result = if !self.active
                    || req.owner != self.id
                    || req.requestor == self.id
                    || (req.time != CURRENT_TIME
                        && (req.time.wrapping_sub(self.timestamp) as i32) < 0)
                {
                    None
                } else if req.target == self.atoms.MULTIPLE {
                    self.multiple(req.requestor, property).ok().map(|_| None)
                } else {
                    self.send(req.requestor, req.target, property).ok()
                };
                self.notify(*req, if result.is_some() { property } else { NONE })?;
                if let Some(len) = result.flatten() {
                    return Ok(Some(SelectionEvent::Sent(len)));
                }
            }
            Event::PropertyNotify(e) if e.state == Property::DELETE => {
                if let Some(i) = self
                    .outgoing
                    .iter()
                    .position(|tr| tr.receiver == e.window && tr.property == e.atom)
                {
                    let tr = &mut self.outgoing[i];
                    let end = (tr.offset + self.chunk).min(tr.bytes.len());
                    let done = tr.offset == end;
                    self.d.change_property8(
                        PropMode::REPLACE,
                        tr.receiver,
                        tr.property,
                        tr.kind,
                        &tr.bytes[tr.offset..end],
                    )?;
                    self.d.flush()?;
                    tr.offset = end;
                    tr.deadline = Instant::now() + TIMEOUT;
                    if done {
                        let len = tr.bytes.len();
                        self.remove(i);
                        return Ok(Some(SelectionEvent::Sent(len)));
                    }
                }
            }
            Event::DestroyNotify(e) => self.outgoing.retain(|tr| tr.receiver != e.window),
            Event::Error(e) if self.outgoing.iter().any(|t| t.receiver == e.bad_value) => {
                self.outgoing.retain(|tr| tr.receiver != e.bad_value);
                return Ok(Some(SelectionEvent::Failed));
            }
            _ => {}
        }
        Ok(None)
    }
    fn notify(&self, req: SelectionRequestEvent, property: Atom) -> Result<()> {
        let e = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: req.time,
            requestor: req.requestor,
            selection: req.selection,
            target: req.target,
            property,
        };
        self.d
            .send_event(false, req.requestor, EventMask::NO_EVENT, e)?;
        self.d.flush()?;
        Ok(())
    }
    fn multiple(&mut self, w: Window, property: Atom) -> Result<()> {
        let mut pairs = self.d.property32(w, property, self.atoms.ATOM_PAIR, 64)?;
        ensure!(
            !pairs.is_empty() && pairs.len() % 2 == 0,
            "Invalid selection MULTIPLE request"
        );
        for pair in pairs.chunks_exact_mut(2) {
            if pair[1] == NONE || pair[1] == property || self.send(w, pair[0], pair[1]).is_err() {
                pair[1] = NONE;
            }
        }
        self.d
            .change_property32(PropMode::REPLACE, w, property, self.atoms.ATOM_PAIR, &pairs)?;
        Ok(())
    }
    fn send(&mut self, w: Window, target: Atom, property: Atom) -> Result<Option<usize>> {
        if target == self.atoms.TARGETS {
            let mut list = self.types();
            list.extend([
                self.atoms.TARGETS,
                self.atoms.TIMESTAMP,
                self.atoms.MULTIPLE,
            ]);
            self.d
                .change_property32(PropMode::REPLACE, w, property, AtomEnum::ATOM, &list)?;
        } else if target == self.atoms.TIMESTAMP {
            self.d.change_property32(
                PropMode::REPLACE,
                w,
                property,
                AtomEnum::INTEGER,
                &[self.timestamp],
            )?;
        } else {
            let bytes = &self
                .payload
                .iter()
                .find(|(a, _)| *a == target)
                .context("Unsupported selection format")?
                .1;
            if bytes.len() <= self.chunk {
                self.d
                    .change_property8(PropMode::REPLACE, w, property, target, bytes)?;
                return Ok(Some(bytes.len()));
            }
            ensure!(
                self.outgoing.len() < MAX_OUTGOING
                    && !self
                        .outgoing
                        .iter()
                        .any(|tr| tr.receiver == w && tr.property == property),
                "Busy X11 transfer"
            );
            self.d
                .change_window_attributes(
                    w,
                    &ChangeWindowAttributesAux::new()
                        .event_mask(EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY),
                )?
                .check()?;
            self.d.change_property32(
                PropMode::REPLACE,
                w,
                property,
                self.atoms.INCR,
                &[bytes.len() as u32],
            )?;
            self.outgoing.push(Outgoing {
                receiver: w,
                property,
                kind: target,
                bytes: bytes.clone(),
                offset: 0,
                deadline: Instant::now() + TIMEOUT,
            });
        }
        Ok(None)
    }
}

/// A clipboard read is bound to a specific owner so related representations
/// cannot be accidentally combined across two different copy operations.
pub struct Reader {
    d: Desktop,
    atoms: Atoms,
    selection: Atom,
    owner: Window,
    time: Timestamp,
}

impl Reader {
    pub fn clipboard() -> Result<Self> {
        Self::new(false, CURRENT_TIME)
    }
    pub(crate) fn new(drag: bool, time: Timestamp) -> Result<Self> {
        let d = Desktop::connect()?;
        let atoms = Atoms::new(&*d)?.reply()?;
        let selection = if drag {
            atoms.XdndSelection
        } else {
            atoms.CLIPBOARD
        };
        let owner = d.get_selection_owner(selection)?.reply()?.owner;
        ensure!(owner != NONE, "The X11 selection is empty");
        Ok(Self {
            d,
            atoms,
            selection,
            owner,
            time,
        })
    }
    pub fn formats(&self) -> Result<Vec<String>> {
        let data = self.convert(self.atoms.TARGETS, MAX_FORMATS * 4, TIMEOUT)?;
        let mut targets = Vec::new();
        for chunk in data.chunks_exact(4) {
            let a = u32::from_ne_bytes(chunk.try_into()?);
            if a != NONE
                && ![
                    self.atoms.TIMESTAMP,
                    self.atoms.MULTIPLE,
                    self.atoms.TARGETS,
                ]
                .contains(&a)
                && let Ok(name) = self.d.atom_name(a)
            {
                targets.push(name);
            }
        }
        Ok(targets)
    }
    pub fn read(&self, format: &str, limit: usize, timeout: Duration) -> Result<Vec<u8>> {
        let atom = self.d.intern_atom(true, format.as_bytes())?.reply()?.atom;
        ensure!(atom != NONE, "Unknown X11 selection format");
        self.convert(atom, limit, timeout)
    }
    fn convert(&self, target: Atom, limit: usize, timeout: Duration) -> Result<Vec<u8>> {
        let w = window(&self.d)?;
        let result = self.receive(w, target, limit, timeout);
        let _ = self.d.destroy_window(w);
        let _ = self.d.flush();
        result
    }
    fn receive(&self, w: Window, target: Atom, limit: usize, timeout: Duration) -> Result<Vec<u8>> {
        let d = &self.d;
        let property = self.atoms._OVENLING_TRANSFER;
        ensure!(
            d.get_selection_owner(self.selection)?.reply()?.owner == self.owner,
            "X11 selection changed"
        );
        d.convert_selection(w, self.selection, target, property, self.time)?;
        d.flush()?;
        let deadline = Instant::now() + timeout;
        let mut incremental = false;
        let mut data = Vec::new();
        loop {
            ensure!(Instant::now() < deadline, "X11 selection timed out");
            match wait(d, deadline)? {
                Event::SelectionNotify(e)
                    if e.requestor == w
                        && e.target == target
                        && e.selection == self.selection
                        && !incremental =>
                {
                    ensure!(
                        e.property == property,
                        "X11 source refused this selection format"
                    );
                }
                Event::PropertyNotify(e)
                    if incremental
                        && e.window == w
                        && e.atom == property
                        && e.state == Property::NEW_VALUE => {}
                _ => continue,
            }
            let max = limit.saturating_sub(data.len());
            let words = u32::try_from(max.div_ceil(4).max(1)).unwrap_or(u32::MAX);
            let reply = d
                .get_property(true, w, property, AtomEnum::ANY, 0, words)?
                .reply()?;
            if !incremental && reply.type_ == self.atoms.INCR {
                ensure!(
                    reply.bytes_after == 0
                        && reply
                            .value32()
                            .and_then(|mut n| n.next())
                            .is_some_and(|size| size as usize <= limit),
                    "X11 data exceeds byte limit"
                );
                incremental = true;
                continue;
            }
            ensure!(
                reply.type_ != NONE && reply.bytes_after == 0 && reply.value.len() <= max,
                "X11 data missing or exceeds byte limit"
            );
            if target == self.atoms.TARGETS {
                ensure!(
                    reply.type_ == u32::from(AtomEnum::ATOM) && reply.format == 32,
                    "Invalid X11 format list"
                );
            } else {
                ensure!(reply.format == 8, "Expected 8-bit X11 data");
            }
            let done = !incremental || reply.value.is_empty();
            data.try_reserve(reply.value.len())?;
            data.extend_from_slice(&reply.value);
            if done {
                ensure!(
                    d.get_selection_owner(self.selection)?.reply()?.owner == self.owner,
                    "X11 selection changed"
                );
                return Ok(data);
            }
        }
    }
}

/// Offer UTF-8 text until the process exits or ownership changes.
pub fn publish_text(text: &str) -> Result<()> {
    let bytes = Arc::<[u8]>::from(text.as_bytes());
    let mut owner = Owner::clipboard()?;
    owner.claim(vec![
        ("UTF8_STRING".into(), bytes.clone()),
        ("text/plain;charset=utf-8".into(), bytes.clone()),
        ("text/plain".into(), bytes),
    ])?;
    // A selection is owned by a live connection. Stop as soon as a newer
    // copy takes over, even when this action has long since completed.
    std::thread::Builder::new()
        .name("x11-text-owner".into())
        .spawn(move || {
            loop {
                match owner.poll() {
                    Err(_) | Ok(Some(SelectionEvent::Lost)) => break,
                    Ok(Some(_)) => continue,
                    Ok(None) => {}
                }
                let mut fds = [PollFd::new(owner.display(), PollFlags::IN)];
                if poll(
                    &mut fds,
                    Some(&Timespec {
                        tv_sec: 1,
                        tv_nsec: 0,
                    }),
                )
                .is_err()
                {
                    break;
                }
            }
        })?;
    Ok(())
}
