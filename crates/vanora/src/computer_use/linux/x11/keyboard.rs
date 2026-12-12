//! Translating logical keys through the X11 server's active keyboard map.

use anyhow::{Context, Result, ensure};
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConnectionExt as _, GetKeyboardMappingReply},
    rust_connection::RustConnection,
};

use crate::computer_use::Modifier;

const SHIFT: u32 = 0xffe1;

pub(super) struct Keymap {
    first: u8,
    mapping: GetKeyboardMappingReply,
}

pub(super) struct Key {
    modifiers: Vec<u8>,
    code: u8,
}

impl Key {
    pub(super) fn codes(&self) -> impl DoubleEndedIterator<Item = u8> + '_ {
        self.modifiers
            .iter()
            .copied()
            .chain(std::iter::once(self.code))
    }
}

impl Keymap {
    pub(super) fn read(connection: &RustConnection) -> Result<Self> {
        let setup = connection.setup();
        let first = setup.min_keycode;
        let count = setup.max_keycode - first + 1;
        let mapping = connection.get_keyboard_mapping(first, count)?.reply()?;
        ensure!(mapping.keysyms_per_keycode > 0, "X11 keyboard map is empty");
        Ok(Self { first, mapping })
    }

    pub(super) fn key(&self, name: &str, modifiers: &[Modifier]) -> Result<Key> {
        let mut mapped = self.binding(keysym(name).context("unknown X11 logical key")?)?;
        for modifier in modifiers {
            let symbol = match modifier {
                Modifier::Ctrl => 0xffe3,
                Modifier::Shift => SHIFT,
                Modifier::Alt => 0xffe9,
                Modifier::Meta => 0xffeb,
            };
            let code = self
                .find(symbol, 0)
                .context("X11 keyboard modifier is unavailable")?;
            if code != mapped.code && !mapped.modifiers.contains(&code) {
                mapped.modifiers.push(code);
            }
        }
        Ok(mapped)
    }

    pub(super) fn text(&self, text: &str) -> Result<Vec<Key>> {
        text.chars()
            .map(|character| {
                ensure!(
                    !character.is_control(),
                    "X11 literal text contains a control character"
                );
                self.binding(char_keysym(character))
            })
            .collect()
    }

    fn binding(&self, symbol: u32) -> Result<Key> {
        if let Some(code) = self.find(symbol, 0) {
            return Ok(Key {
                modifiers: vec![],
                code,
            });
        }
        let code = self
            .find(symbol, 1)
            .context("X11 active keyboard layout cannot produce this character or key")?;
        let shift = self
            .find(SHIFT, 0)
            .context("X11 active keyboard layout has no Shift key")?;
        Ok(Key {
            modifiers: vec![shift],
            code,
        })
    }

    fn find(&self, symbol: u32, column: usize) -> Option<u8> {
        self.mapping
            .keysyms
            .chunks_exact(usize::from(self.mapping.keysyms_per_keycode))
            .position(|codes| codes.get(column) == Some(&symbol))
            .and_then(|offset| self.first.checked_add(u8::try_from(offset).ok()?))
    }
}

pub(in crate::computer_use::linux) fn keysym(name: &str) -> Option<u32> {
    let symbol = match name {
        "Backspace" => 0xff08,
        "Tab" => 0xff09,
        "Enter" => 0xff0d,
        "Escape" => 0xff1b,
        "Home" => 0xff50,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "End" => 0xff57,
        "Insert" => 0xff63,
        "Delete" => 0xffff,
        "Ctrl" => 0xffe3,
        "Shift" => SHIFT,
        "Alt" => 0xffe9,
        "Meta" => 0xffeb,
        "Space" => 0x20,
        _ => {
            let mut characters = name.chars();
            let first = characters.next()?;
            if characters.next().is_none() && !first.is_control() {
                return Some(char_keysym(first.to_ascii_lowercase()));
            }
            let function = name.strip_prefix('F')?.parse::<u32>().ok()?;
            if !(1..=24).contains(&function) {
                return None;
            }
            0xffbd + function
        }
    };
    Some(symbol)
}

pub(in crate::computer_use::linux) fn char_keysym(character: char) -> u32 {
    let unicode = u32::from(character);
    if unicode < 0x100 {
        unicode
    } else {
        0x0100_0000 | unicode
    }
}
