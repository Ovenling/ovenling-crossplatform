//! Copy-only XDND v3–5. The pointer's original implicit grab belongs to the
//! toolkit that received ButtonPress. Observe that gesture on a separate X
//! connection instead of stealing it, grabbing the whole desktop, or warping.
use crate::{
    Desktop, Rect, Surface,
    selection::{self, Offer, Owner, Reader, SelectionEvent},
};
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};
use x11rb::{
    CURRENT_TIME, NONE,
    connection::Connection,
    protocol::{Event, xproto::*},
    wrapper::ConnectionExt as _,
};

x11rb::atom_manager! {
    Atoms: Cookie {
        XdndAware,XdndProxy,XdndEnter,XdndLeave,XdndPosition,XdndStatus,
        XdndActionCopy,XdndDrop,XdndFinished,XdndTypeList,XdndActionList,
    }
}
const VERSION: u32 = 5;
fn message(
    d: &Desktop,
    destination: Window,
    subject: Window,
    kind: Atom,
    fields: [u32; 5],
) -> Result<()> {
    d.send_event(
        false,
        destination,
        EventMask::NO_EVENT,
        ClientMessageEvent::new(32, subject, kind, fields),
    )?;
    d.flush()?;
    Ok(())
}
fn single(d: &Desktop, w: Window, property: Atom, kind: Atom) -> Option<u32> {
    d.property32(w, property, kind, 1).ok()?.first().copied()
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Endpoint {
    window: Window,
    proxy: Window,
    version: u32,
}
impl Endpoint {
    fn send(self, d: &Desktop, kind: Atom, fields: [u32; 5]) -> Result<()> {
        message(d, self.proxy, self.window, kind, fields)
    }
}
fn endpoint(d: &Desktop, a: &Atoms, w: Window) -> Option<Endpoint> {
    let proxy = single(d, w, a.XdndProxy, AtomEnum::WINDOW.into())
        .filter(|p| *p != NONE && single(d, *p, a.XdndProxy, AtomEnum::WINDOW.into()) == Some(*p))
        .unwrap_or(w);
    let version = single(d, proxy, a.XdndAware, AtomEnum::ATOM.into())?.min(VERSION);
    (version >= 3).then_some(Endpoint {
        window: w,
        proxy,
        version,
    })
}

/// A source is advanced by the application's event loop every 10–16 ms
/// until it reports completion. Dropping it cancels the offer and preview.
pub struct Source {
    owner: Owner,
    atoms: Atoms,
    target: Option<Endpoint>,
    accepted: bool,
    waiting: bool,
    last_point: Option<(i16, i16)>,
    last_sent: Instant,
    release: Option<Instant>,
    dropped: bool,
    preview: Option<Surface>,
    escape: Option<u8>,
    done: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragEvent {
    Moving,
    Released,
    Waiting,
    Finished(bool),
}
impl Source {
    pub fn start(offer: Offer) -> Result<Self> {
        let mut owner = Owner::new(true)?;
        let d = owner.d.clone();
        ensure!(
            d.pointer()?.mask.contains(KeyButMask::BUTTON1),
            "The drag button was released"
        );
        let atoms = Atoms::new(&*d)?.reply()?;
        owner.claim(offer)?;
        d.change_property32(
            PropMode::REPLACE,
            owner.id,
            atoms.XdndTypeList,
            AtomEnum::ATOM,
            &owner.types(),
        )?;
        d.change_property32(
            PropMode::REPLACE,
            owner.id,
            atoms.XdndActionList,
            AtomEnum::ATOM,
            &[atoms.XdndActionCopy],
        )?;
        let setup = d.setup();
        let mapping = d
            .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)?
            .reply()?;
        let escape = mapping
            .keysyms
            .chunks_exact(usize::from(mapping.keysyms_per_keycode).max(1))
            .position(|row| row[0] == xkeysym::key::Escape)
            .map(|index| index as u8 + setup.min_keycode);
        Ok(Self {
            owner,
            atoms,
            target: None,
            accepted: false,
            waiting: false,
            last_point: None,
            last_sent: Instant::now(),
            release: None,
            dropped: false,
            preview: None,
            escape,
            done: false,
        })
    }
    pub fn preview(&mut self, width: u32, height: u32, pixels: &[u8]) -> Result<()> {
        let d = &self.owner.d;
        let p = d.pointer()?;
        let mut surface = Surface::new(
            d,
            Rect {
                x: i32::from(p.root_x) + 12,
                y: i32::from(p.root_y) + 12,
                width,
                height,
            },
            "ovenling-drag",
            "Drag",
            true,
        )?;
        surface.input(Some(&[]))?;
        surface.present(pixels)?;
        surface.show()?;
        self.preview = Some(surface);
        Ok(())
    }
    pub fn released(&self) -> bool {
        self.release.is_some()
    }
    fn leave(&mut self) {
        if let Some(target) = self.target.take()
            && !self.dropped
        {
            let _ = target.send(
                &self.owner.d,
                self.atoms.XdndLeave,
                [self.owner.id, 0, 0, 0, 0],
            );
        }
        self.last_point = None;
        self.accepted = false;
        self.waiting = false;
    }
    fn finish(&mut self, accepted: bool) -> DragEvent {
        self.leave();
        self.preview = None;
        self.done = true;
        let _ = self.owner.clear();
        DragEvent::Finished(accepted)
    }
    fn locate(&self, p: &QueryPointerReply) -> Option<Endpoint> {
        let mut child = p.child;
        let d = &self.owner.d;
        // A window manager may reparent its clients under an undecorated frame.
        for _ in 0..16 {
            if child == NONE {
                break;
            }
            if let Some(target) = endpoint(d, &self.atoms, child) {
                return Some(target);
            }
            child = d
                .translate_coordinates(d.root, child, p.root_x, p.root_y)
                .ok()?
                .reply()
                .ok()?
                .child;
        }
        None
    }
    pub fn tick(&mut self) -> Result<DragEvent> {
        ensure!(!self.done, "Drag has ended");
        self.owner.expire();
        let d = self.owner.d.clone();
        for _ in 0..128 {
            let Some(event) = d.poll_for_event()? else {
                break;
            };
            if self.owner.handle(&event)? == Some(SelectionEvent::Lost) {
                return Ok(self.finish(false));
            }
            if let Event::ClientMessage(e) = event
                && e.window == self.owner.id
                && e.format == 32
                && let Some(t) = self.target
            {
                let data = e.data.as_data32();
                if data[0] != t.window && data[0] != t.proxy {
                    continue;
                }
                if e.type_ == self.atoms.XdndStatus && !self.dropped {
                    self.accepted = data[1] & 1 != 0 && data[4] == self.atoms.XdndActionCopy;
                    self.waiting = false;
                } else if e.type_ == self.atoms.XdndFinished && self.dropped {
                    return Ok(self.finish(t.version < 5 || data[1] & 1 != 0));
                }
            }
        }
        if let Some(release) = self.release {
            if self.dropped {
                if release.elapsed() > Duration::from_secs(30) {
                    return Ok(self.finish(false));
                }
                return Ok(DragEvent::Waiting);
            }
            if self.waiting && release.elapsed() < Duration::from_millis(800) {
                return Ok(DragEvent::Waiting);
            }
            if let Some(t) = self.target
                && self.accepted
                && !self.waiting
            {
                t.send(
                    &d,
                    self.atoms.XdndDrop,
                    [self.owner.id, 0, self.owner.timestamp, 0, 0],
                )?;
                self.dropped = true;
                return Ok(DragEvent::Waiting);
            }
            return Ok(self.finish(false));
        }
        let p = d.pointer()?;
        if p.mask.contains(KeyButMask::BUTTON3)
            || (self.escape.is_some_and(|code| {
                d.query_keymap()
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|m| m.keys[usize::from(code / 8)] & (1 << (code % 8)) != 0)
            }))
        {
            return Ok(self.finish(false));
        }
        let point = (p.root_x, p.root_y);
        if let Some(surface) = self.preview.as_mut() {
            surface.configure(Rect {
                x: (i32::from(p.root_x) + 12).min(i16::MAX.into()),
                y: (i32::from(p.root_y) + 12).min(i16::MAX.into()),
                ..surface.rect()
            })?;
        }
        let target = self.locate(&p);
        if target != self.target {
            self.leave();
            self.target = target;
            if let Some(t) = target {
                let types = self.owner.types();
                let mut fields = [
                    self.owner.id,
                    t.version << 24 | u32::from(types.len() > 3),
                    0,
                    0,
                    0,
                ];
                for (slot, ty) in fields[2..].iter_mut().zip(types) {
                    *slot = ty;
                }
                t.send(&d, self.atoms.XdndEnter, fields)?;
            }
        }
        if let Some(t) = target
            && (self.last_point != Some(point)
                || self.last_sent.elapsed() >= Duration::from_millis(180))
        {
            let xy = u32::from(p.root_x as u16) << 16 | u32::from(p.root_y as u16);
            t.send(
                &d,
                self.atoms.XdndPosition,
                [
                    self.owner.id,
                    0,
                    xy,
                    self.owner.timestamp,
                    self.atoms.XdndActionCopy,
                ],
            )?;
            self.last_sent = Instant::now();
            self.last_point = Some(point);
            self.waiting = true;
        }
        if !p.mask.contains(KeyButMask::BUTTON1) {
            self.preview = None;
            self.release = Some(Instant::now());
            return Ok(DragEvent::Released);
        }
        Ok(DragEvent::Moving)
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        self.leave();
    }
}

/// A target uses the XDND proxy protocol so toolkit windows can still handle
/// senders that only understand their built-in file-drop path.
pub struct Target {
    d: Desktop,
    window: Window,
    proxy: Window,
    atoms: Atoms,
    source: Option<Window>,
    formats: Vec<String>,
    point: Option<[i32; 2]>,
    previous: Option<u32>,
    position_time: Timestamp,
}
pub enum DropEvent {
    Hover([i32; 2]),
    Leave,
    Drop(Transfer),
}
pub struct Transfer {
    d: Desktop,
    source: Window,
    window: Window,
    time: Timestamp,
    finished: Atom,
    copy: Atom,
    pub point: [i32; 2],
    pub formats: Vec<String>,
}
impl Transfer {
    pub fn reader(&self) -> Result<Reader> {
        Reader::new(true, self.time)
    }
    pub fn finish(mut self, success: bool) -> Result<()> {
        self.respond(success)
    }
    fn respond(&mut self, success: bool) -> Result<()> {
        let source = std::mem::replace(&mut self.source, NONE);
        if source == NONE {
            return Ok(());
        }
        message(
            &self.d,
            source,
            source,
            self.finished,
            [
                self.window,
                u32::from(success),
                if success { self.copy } else { NONE },
                0,
                0,
            ],
        )
    }
}
impl Drop for Transfer {
    fn drop(&mut self) {
        let _ = self.respond(false);
    }
}

impl Target {
    pub fn attach(window: Window) -> Result<Self> {
        let d = Desktop::connect()?;
        let atoms = Atoms::new(&*d)?.reply()?;
        let proxy = selection::window(&d)?;
        let previous = single(&d, window, atoms.XdndAware, AtomEnum::ATOM.into());
        ensure!(
            single(&d, window, atoms.XdndProxy, AtomEnum::WINDOW.into()).is_none(),
            "The window already has a drag proxy"
        );
        for w in [proxy, window] {
            d.change_property32(
                PropMode::REPLACE,
                w,
                atoms.XdndAware,
                AtomEnum::ATOM,
                &[VERSION],
            )?
            .check()?;
            d.change_property32(
                PropMode::REPLACE,
                w,
                atoms.XdndProxy,
                AtomEnum::WINDOW,
                &[proxy],
            )?
            .check()?;
        }
        Ok(Self {
            d,
            atoms,
            window,
            proxy,
            previous,
            position_time: CURRENT_TIME,
            source: None,
            formats: Vec::new(),
            point: None,
        })
    }
    /// Inspect an active drag before the button is released, for example
    /// to select a file-specific menu. No data is requested until read().
    pub fn reader(&self) -> Result<Reader> {
        ensure!(
            self.source.is_some() && self.point.is_some(),
            "No accepted drag"
        );
        Reader::new(true, self.position_time)
    }
    pub fn display(&self) -> &Desktop {
        &self.d
    }
    /// Physical, window-local coordinates. Reject unsupported types before drop.
    pub fn poll(&mut self, accept: impl Fn(&[String]) -> bool) -> Result<Option<DropEvent>> {
        let d = &self.d;
        let a = &self.atoms;
        while let Some(e) = d.poll_for_event()? {
            let Event::ClientMessage(e) = e else {
                continue;
            };
            if e.format != 32 || (e.window != self.window && e.window != self.proxy) {
                continue;
            }
            let data = e.data.as_data32();
            let source = data[0];
            if source == NONE {
                continue;
            }
            if e.type_ == a.XdndEnter {
                self.source = None;
                self.formats.clear();
                self.point = None;
                if data[1] >> 24 < 3 {
                    continue;
                }
                let ids = if data[1] & 1 != 0 {
                    d.property32(source, a.XdndTypeList, AtomEnum::ATOM.into(), 256)
                        .unwrap_or_default()
                } else {
                    data[2..].to_vec()
                };
                for id in ids.into_iter().filter(|id| *id != NONE) {
                    if let Ok(name) = d.atom_name(id) {
                        self.formats.push(name);
                    }
                }
                self.source = Some(source);
            } else if self.source == Some(source) {
                if e.type_ == a.XdndPosition {
                    let xy = data[2];
                    self.position_time = data[3];
                    let p = d
                        .translate_coordinates(d.root, self.window, (xy >> 16) as i16, xy as i16)?
                        .reply()?;
                    let yes = accept(&self.formats);
                    self.point = yes.then_some([i32::from(p.dst_x), i32::from(p.dst_y)]);
                    message(
                        d,
                        source,
                        source,
                        a.XdndStatus,
                        [
                            self.window,
                            2 | u32::from(yes),
                            0,
                            0,
                            if yes { a.XdndActionCopy } else { NONE },
                        ],
                    )?;
                    return Ok(Some(self.point.map_or(DropEvent::Leave, DropEvent::Hover)));
                } else if e.type_ == a.XdndLeave {
                    self.source = None;
                    self.point = None;
                    return Ok(Some(DropEvent::Leave));
                } else if e.type_ == a.XdndDrop {
                    self.source = None;
                    let Some(point) = self.point.take() else {
                        message(d, source, source, a.XdndFinished, [self.window, 0, 0, 0, 0])?;
                        return Ok(Some(DropEvent::Leave));
                    };
                    return Ok(Some(DropEvent::Drop(Transfer {
                        d: d.clone(),
                        source,
                        window: self.window,
                        time: if data[2] == 0 { CURRENT_TIME } else { data[2] },
                        finished: a.XdndFinished,
                        copy: a.XdndActionCopy,
                        point,
                        formats: std::mem::take(&mut self.formats),
                    })));
                }
            }
        }
        Ok(None)
    }
}
impl Drop for Target {
    fn drop(&mut self) {
        let d = &self.d;
        if single(
            d,
            self.window,
            self.atoms.XdndProxy,
            AtomEnum::WINDOW.into(),
        ) == Some(self.proxy)
        {
            let _ = d.delete_property(self.window, self.atoms.XdndProxy);
            if let Some(old) = self.previous {
                let _ = d.change_property32(
                    PropMode::REPLACE,
                    self.window,
                    self.atoms.XdndAware,
                    AtomEnum::ATOM,
                    &[old],
                );
            } else {
                let _ = d.delete_property(self.window, self.atoms.XdndAware);
            }
            let _ = d.flush();
        }
        let _ = d.destroy_window(self.proxy);
    }
}
