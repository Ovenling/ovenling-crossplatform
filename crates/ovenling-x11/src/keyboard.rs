//! Lookup for overlay navigation and synthetic keys. Text editors should
//! continue to use their toolkit's input-method implementation.
use crate::{Desktop, Keysym, Result};
use x11rb::{connection::Connection, protocol::xproto::*};

pub struct Keyboard {
    first: u8,
    mapping: GetKeyboardMappingReply,
}
impl Keyboard {
    pub fn load(d: &Desktop) -> Result<Self> {
        let s = d.setup();
        let mapping = d
            .get_keyboard_mapping(s.min_keycode, s.max_keycode - s.min_keycode + 1)?
            .reply()?;
        anyhow::ensure!(mapping.keysyms_per_keycode > 0, "Empty X11 keyboard");
        Ok(Self {
            first: s.min_keycode,
            mapping,
        })
    }
    pub fn symbol(&self, code: u8, state: KeyButMask) -> Keysym {
        let count = usize::from(self.mapping.keysyms_per_keycode);
        let start = usize::from(code.saturating_sub(self.first)) * count;
        let Some(row) = self.mapping.keysyms.get(start..start + count) else {
            return Keysym::new(0);
        };
        let group = usize::from((u16::from(state) >> 13) & 3);
        let base = if state.contains(KeyButMask::MOD5) && row.get(4).is_some_and(|v| *v != 0) {
            4
        } else if row.get(2 * group).is_some_and(|v| *v != 0) {
            2 * group
        } else {
            0
        };
        let lower = Keysym::new(row[base]);
        let caps =
            state.contains(KeyButMask::LOCK) && lower.key_char().is_some_and(char::is_alphabetic);
        if caps ^ state.contains(KeyButMask::SHIFT)
            && let Some(&upper) = row.get(base + 1)
            && upper != 0
        {
            return Keysym::new(upper);
        }
        lower
    }
    /// Resolve a level-one or shifted key in the primary layout.
    pub fn code(&self, symbol: Keysym) -> Option<(u8, bool)> {
        if symbol.raw() == 0 {
            return None;
        }
        for (index, row) in self
            .mapping
            .keysyms
            .chunks_exact(usize::from(self.mapping.keysyms_per_keycode))
            .enumerate()
        {
            if let Some(slot) = row.iter().take(2).position(|v| *v == symbol.raw()) {
                return Some((self.first + u8::try_from(index).ok()?, slot == 1));
            }
        }
        None
    }
}
