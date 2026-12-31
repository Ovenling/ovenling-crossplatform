use std::{
    ops::Deref,
    os::fd::{AsFd, BorrowedFd},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use x11rb::{
    NONE,
    connection::Connection,
    protocol::{randr::ConnectionExt as _, xinerama::ConnectionExt as _, xproto::*},
    rust_connection::RustConnection,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x
            && y >= self.y
            && x.abs_diff(self.x) < self.width
            && y.abs_diff(self.y) < self.height
    }
    pub fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let end = |a: i32, b: u32| i64::from(a) + i64::from(b);
        let width = end(self.x, self.width).min(end(other.x, other.width)) - i64::from(x);
        let height = end(self.y, self.height).min(end(other.y, other.height)) - i64::from(y);
        (width > 0 && height > 0).then_some(Self {
            x,
            y,
            width: width as u32,
            height: height as u32,
        })
    }
    pub(crate) fn checked(self) -> Result<Rectangle> {
        ensure!(
            (1..=32767).contains(&self.width) && (1..=32767).contains(&self.height),
            "Invalid X11 window size: {self:?}"
        );
        Ok(Rectangle {
            x: self.x.try_into()?,
            y: self.y.try_into()?,
            width: self.width as u16,
            height: self.height as u16,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub name: String,
    pub rect: Rect,
    pub primary: bool,
}

#[derive(Clone, Debug)]
pub struct WindowInfo {
    pub id: Window,
    pub rect: Rect,
    pub instance: String,
    pub class: String,
    pub title: String,
    pub pid: Option<u32>,
}

/// A single X screen and event queue. Clones share the queue.
#[derive(Clone)]
pub struct Desktop {
    pub(crate) conn: Arc<RustConnection>,
    pub(crate) index: usize,
    pub root: Window,
}

impl Deref for Desktop {
    type Target = RustConnection;
    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

impl AsFd for Desktop {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream().as_fd()
    }
}

impl Desktop {
    pub fn connect() -> Result<Self> {
        let (conn, index) = x11rb::connect(None).context("Cannot open X11 display")?;
        let root = conn.setup().roots[index].root;
        Ok(Self {
            conn: Arc::new(conn),
            index,
            root,
        })
    }
    pub fn screen(&self) -> &Screen {
        &self.setup().roots[self.index]
    }
    pub fn atom(&self, name: &str) -> Result<Atom> {
        Ok(self.intern_atom(false, name.as_bytes())?.reply()?.atom)
    }
    pub fn atom_name(&self, id: Atom) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.get_atom_name(id)?.reply()?.name).into_owned())
    }
    pub fn pointer(&self) -> Result<QueryPointerReply> {
        Ok(self.query_pointer(self.root)?.reply()?)
    }
    pub fn bounds(&self) -> Result<Rect> {
        let g = self.get_geometry(self.root)?.reply()?;
        Ok(Rect {
            x: 0,
            y: 0,
            width: g.width.into(),
            height: g.height.into(),
        })
    }
    pub fn monitors(&self) -> Result<Vec<Monitor>> {
        let bounds = self.bounds()?;
        let mut result = Vec::<Monitor>::new();
        let mut push = |name: String, rect: Rect, primary| {
            if let Some(rect) = rect.intersection(bounds)
                && !result.iter().any(|m| m.rect == rect)
            {
                result.push(Monitor {
                    name,
                    rect,
                    primary,
                });
            }
        };
        // Check the version first. Sending a RandR 1.5 request to an older
        // server produces an asynchronous BadRequest on some X proxies.
        if let Ok(v) = self.randr_query_version(1, 5).map(|r| r.reply())
            && let Ok(v) = v
            && (v.major_version, v.minor_version) >= (1, 5)
            && let Ok(reply) = self.randr_get_monitors(self.root, true)?.reply()
        {
            for m in reply.monitors {
                let rect = Rect {
                    x: m.x.into(),
                    y: m.y.into(),
                    width: m.width.into(),
                    height: m.height.into(),
                };
                let name = self
                    .atom_name(m.name)
                    .unwrap_or_else(|_| format!("monitor-{}", m.name));
                push(name, rect, m.primary);
            }
        }
        if result.is_empty()
            && let Ok(Ok(reply)) = self.xinerama_query_screens().map(|r| r.reply())
        {
            for (index, m) in reply.screen_info.into_iter().enumerate() {
                let rect = Rect {
                    x: m.x_org.into(),
                    y: m.y_org.into(),
                    width: m.width.into(),
                    height: m.height.into(),
                };
                if let Some(rect) = rect.intersection(bounds)
                    && !result.iter().any(|m| m.rect == rect)
                {
                    result.push(Monitor {
                        name: format!("screen-{index}"),
                        rect,
                        primary: index == 0,
                    });
                }
            }
        }
        if result.is_empty() {
            result.push(Monitor {
                name: format!("screen-{}", self.index),
                rect: bounds,
                primary: true,
            });
        }
        Ok(result)
    }
    /// Listen for changes without selecting events on another client's windows.
    pub fn watch_monitors(&self) -> Result<()> {
        use x11rb::protocol::randr::NotifyMask;
        // Root-only and Xinerama-only servers still support static layouts.
        // Their geometry is checked again at capture and presentation time.
        if !self.query_extension(b"RANDR")?.reply()?.present {
            return Ok(());
        }
        self.randr_select_input(
            self.root,
            NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE,
        )?
        .check()?;
        Ok(())
    }

    pub fn property32(
        &self,
        w: Window,
        property: Atom,
        kind: Atom,
        limit: u32,
    ) -> Result<Vec<u32>> {
        let reply = self
            .get_property(false, w, property, kind, 0, limit)?
            .reply()?;
        ensure!(reply.bytes_after == 0, "X11 property exceeds limit");
        Ok(reply.value32().into_iter().flatten().collect())
    }
    fn bytes(&self, w: Window, property: Atom) -> Result<Vec<u8>> {
        let reply = self
            .get_property(false, w, property, AtomEnum::ANY, 0, 4096)?
            .reply()?;
        Ok(reply.value)
    }
    pub fn window_info(&self, id: Window) -> Result<WindowInfo> {
        let g = self.get_geometry(id)?;
        let pos = self.translate_coordinates(id, self.root, 0, 0)?;
        let g = g.reply()?;
        let pos = pos.reply()?;
        let rect = Rect {
            x: pos.dst_x.into(),
            y: pos.dst_y.into(),
            width: g.width.into(),
            height: g.height.into(),
        };
        let class = self.bytes(id, AtomEnum::WM_CLASS.into())?;
        let mut fields = class.split(|&b| b == 0);
        let mut next = || String::from_utf8_lossy(fields.next().unwrap_or_default()).into_owned();
        let instance = next();
        let class = next();
        let mut title = self.bytes(id, self.atom("_NET_WM_NAME")?)?;
        if title.is_empty() {
            title = self.bytes(id, AtomEnum::WM_NAME.into())?;
        }
        let title = String::from_utf8_lossy(&title)
            .trim_end_matches('\0')
            .to_owned();
        let pid = self
            .property32(id, self.atom("_NET_WM_PID")?, AtomEnum::CARDINAL.into(), 1)
            .ok()
            .and_then(|p| p.first().copied());
        Ok(WindowInfo {
            id,
            rect,
            instance,
            class,
            title,
            pid,
        })
    }
    pub fn active_window(&self) -> Option<WindowInfo> {
        let w = self
            .property32(
                self.root,
                self.atom("_NET_ACTIVE_WINDOW").ok()?,
                AtomEnum::WINDOW.into(),
                1,
            )
            .ok()
            .and_then(|v| v.first().copied())
            .filter(|id| *id != NONE)
            .or_else(|| Some(self.get_input_focus().ok()?.reply().ok()?.focus))?;
        if w == self.root || w <= 1 {
            return None;
        }
        self.window_info(w).ok()
    }
    /// Topmost first. Ignore hidden clients and tolerate clients disappearing
    /// while a window list is being inspected.
    pub fn windows(&self) -> Result<Vec<WindowInfo>> {
        let mut ids = self
            .property32(
                self.root,
                self.atom("_NET_CLIENT_LIST_STACKING")?,
                AtomEnum::WINDOW.into(),
                4096,
            )
            .unwrap_or_default();
        if ids.is_empty() {
            ids = self.query_tree(self.root)?.reply()?.children;
        }
        let kinds = self.atom("_NET_WM_WINDOW_TYPE")?;
        let desktop = self.atom("_NET_WM_WINDOW_TYPE_DESKTOP")?;
        let mut windows = vec![];
        for id in ids.into_iter().rev().take(4096) {
            let Ok(attrs) = self.get_window_attributes(id)?.reply() else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE
                || attrs.class == WindowClass::INPUT_ONLY
                || attrs.override_redirect
            {
                continue;
            }
            if self
                .property32(id, kinds, AtomEnum::ATOM.into(), 32)
                .is_ok_and(|v| v.contains(&desktop))
            {
                continue;
            }
            if let Ok(info) = self.window_info(id) {
                windows.push(info);
            }
        }
        Ok(windows)
    }
    /// X resource database DPI is per display, independent of monitor dimensions.
    pub fn scale(&self) -> f64 {
        let bytes = self
            .get_property(
                false,
                self.root,
                AtomEnum::RESOURCE_MANAGER,
                AtomEnum::STRING,
                0,
                65536,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|v| v.value)
            .unwrap_or_default();
        String::from_utf8_lossy(&bytes)
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                if key.trim() != "Xft.dpi" {
                    return None;
                }
                value
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|dpi| dpi.is_finite() && *dpi > 0.0)
            })
            .map_or(1.0, |dpi| (dpi / 96.0).clamp(0.5, 4.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clipping_and_half_open_edges() {
        let a = Rect {
            x: -20,
            y: 10,
            width: 80,
            height: 40,
        };
        assert!(a.contains(-20, 10));
        assert!(!a.contains(60, 11));
        assert_eq!(
            a.intersection(Rect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            }),
            Some(Rect {
                x: 0,
                width: 60,
                ..a
            })
        );
        assert_eq!(a.intersection(Rect { x: 60, ..a }), None);
        assert!(Rect { x: 40000, ..a }.checked().is_err());
    }
}
