//! Translating logical keys through the X11 server's active keyboard layout.

use anyhow::{Context, Result, ensure};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        xkb::{self, KeySymMap, KeyType, MapPart},
        xproto::{ConnectionExt as _, KeyButMask, ModMask},
    },
    rust_connection::RustConnection,
};

use crate::computer_use::Modifier;

const SHIFT: u32 = 0xffe1;
const UNAVAILABLE: &str =
    "X11 cannot produce this character or key with the active keyboard layout and lock keys";

pub(super) struct Keymap {
    keys: Vec<MappedKey>,
    /// The state that `keys` were read in, if the server reports it.
    state: Option<State>,
}

/// The active layout and the locked modifiers, such as Caps Lock.
#[derive(Clone, Copy, Eq, PartialEq)]
struct State {
    group: u8,
    locks: u16,
}

struct MappedKey {
    code: u8,
    /// The symbols of the key in the active layout, alone and with Shift.
    label: [u32; 2],
    /// The symbols that a window gets from it now, which locks can change.
    types: [u32; 2],
    /// Its symbols in the other layouts.
    others: Vec<u32>,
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

impl State {
    fn read(connection: &RustConnection) -> Result<Self> {
        let state = xkb::get_state(connection, xkb::ID::USE_CORE_KBD.into())?.reply()?;
        Ok(Self {
            group: state.group.into(),
            locks: (state.locked_mods | state.latched_mods).into(),
        })
    }
}

impl Keymap {
    pub(super) fn read(connection: &RustConnection) -> Result<Self> {
        let has_xkb = connection
            .extension_information(xkb::X11_EXTENSION_NAME)?
            .is_some()
            && xkb::use_extension(connection, 1, 0)?.reply()?.supported;
        if !has_xkb {
            return Self::read_without_layouts(connection);
        }
        let state = State::read(connection)?;
        let map = xkb::get_map(
            connection,
            xkb::ID::USE_CORE_KBD.into(),
            MapPart::KEY_TYPES | MapPart::KEY_SYMS,
            MapPart::default(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            xkb::VMod::default(),
            0,
            0,
            0,
            0,
            0,
            0,
        )?
        .reply()?;
        let (Some(types), Some(keys)) = (map.map.types_rtrn, map.map.syms_rtrn) else {
            anyhow::bail!("X11 keyboard map is empty");
        };
        Ok(Self {
            keys: mapped_keys(map.first_key_sym, &keys, &types, state),
            state: Some(state),
        })
    }

    /// Read the map of a server without XKB. It has one layout, and does not
    /// tell which keys its lock changes.
    fn read_without_layouts(connection: &RustConnection) -> Result<Self> {
        let setup = connection.setup();
        let pointer = connection.query_pointer(setup.roots[0].root)?.reply()?;
        ensure!(
            !pointer.mask.contains(KeyButMask::LOCK),
            "Caps Lock is on, and this X11 server does not tell what it changes"
        );
        let first = setup.min_keycode;
        let count = setup.max_keycode - first + 1;
        let mapping = connection.get_keyboard_mapping(first, count)?.reply()?;
        ensure!(mapping.keysyms_per_keycode > 0, "X11 keyboard map is empty");
        let keys = (first..=setup.max_keycode)
            .zip(
                mapping
                    .keysyms
                    .chunks_exact(usize::from(mapping.keysyms_per_keycode)),
            )
            .map(|(code, symbols)| {
                let label = [symbols[0], symbols.get(1).copied().unwrap_or_default()];
                MappedKey {
                    code,
                    label,
                    types: label,
                    others: Vec::new(),
                }
            })
            .collect();
        Ok(Self { keys, state: None })
    }

    /// Fail if the layout or a lock is not the one that the map was read in.
    pub(super) fn check_unchanged(&self, connection: &RustConnection) -> Result<()> {
        if let Some(state) = self.state {
            ensure!(
                State::read(connection)? == state,
                "the X11 keyboard layout or a lock key changed"
            );
        }
        Ok(())
    }

    pub(super) fn key(&self, name: &str, modifiers: &[Modifier]) -> Result<Key> {
        let symbol = keysym(name).context("unknown X11 logical key")?;
        let pressed = if modifiers.iter().all(|held| *held == Modifier::Shift) {
            // The window takes the symbol as it is. A lock that changes the key
            // would change it back while Shift is held.
            self.press(symbol, |key| {
                if modifiers.is_empty() || key.types == key.label {
                    key.types
                } else {
                    [0; 2]
                }
            })?
        } else {
            // A shortcut is the key with that label, whatever the locks do.
            // Applications also look for it in the layouts that are not active.
            match self.press(symbol, |key| key.label)? {
                Some(pressed) => Some(pressed),
                None => self
                    .keys
                    .iter()
                    .find(|key| key.others.contains(&symbol))
                    .map(|key| Key {
                        modifiers: vec![],
                        code: key.code,
                    }),
            }
        };
        let mut pressed = pressed.context(UNAVAILABLE)?;
        for modifier in modifiers {
            let code = self.modifier(match modifier {
                Modifier::Ctrl => 0xffe3,
                Modifier::Shift => SHIFT,
                Modifier::Alt => 0xffe9,
                Modifier::Meta => 0xffeb,
            })?;
            if code != pressed.code && !pressed.modifiers.contains(&code) {
                pressed.modifiers.push(code);
            }
        }
        Ok(pressed)
    }

    pub(super) fn text(&self, text: &str) -> Result<Vec<Key>> {
        text.chars()
            .map(|character| {
                ensure!(
                    !character.is_control(),
                    "X11 literal text contains a control character"
                );
                self.press(char_keysym(character), |key| key.types)?
                    .context(UNAVAILABLE)
            })
            .collect()
    }

    /// The key with `symbol` among its `symbols`, and Shift if it takes that.
    fn press(&self, symbol: u32, symbols: impl Fn(&MappedKey) -> [u32; 2]) -> Result<Option<Key>> {
        for shifted in [false, true] {
            let key = self
                .keys
                .iter()
                .find(|key| symbols(key)[usize::from(shifted)] == symbol);
            if let Some(key) = key {
                let modifiers = if shifted {
                    vec![self.modifier(SHIFT)?]
                } else {
                    vec![]
                };
                return Ok(Some(Key {
                    modifiers,
                    code: key.code,
                }));
            }
        }
        Ok(None)
    }

    fn modifier(&self, symbol: u32) -> Result<u8> {
        self.keys
            .iter()
            .find(|key| key.label[0] == symbol)
            .map(|key| key.code)
            .context("X11 keyboard modifier is unavailable")
    }
}

fn mapped_keys(first: u8, keys: &[KeySymMap], types: &[KeyType], state: State) -> Vec<MappedKey> {
    let shift = u16::from(ModMask::SHIFT);
    (first..=u8::MAX)
        .zip(keys)
        .filter_map(|(code, key)| {
            let group = key_group(key.group_info, state.group)?;
            let typed = |group, modifiers| symbol(key, types, group, modifiers);
            Some(MappedKey {
                code,
                label: [typed(group, 0), typed(group, shift)],
                types: [typed(group, state.locks), typed(group, state.locks | shift)],
                others: (0..key.group_info & 0x0f)
                    .filter(|other| *other != group)
                    .map(|other| typed(other, 0))
                    .collect(),
            })
        })
        .collect()
}

/// The layout that a key uses while `active` is the one of the keyboard. Many
/// keys have fewer layouts, and `info` says what happens then.
fn key_group(info: u8, active: u8) -> Option<u8> {
    let count = info & 0x0f;
    if active < count {
        return Some(active);
    }
    let last = count.checked_sub(1)?;
    Some(match info & 0xc0 {
        // Clamp to the last layout.
        0x40 => last,
        // Redirect to the layout that the key names.
        0x80 => Some((info & 0x30) >> 4)
            .filter(|group| *group < count)
            .unwrap_or_default(),
        _ => active % count,
    })
}

/// The symbol that a window gets from `key` in layout `group` while `modifiers`
/// are set, or 0 if there is none or it depends on the window.
fn symbol(key: &KeySymMap, types: &[KeyType], group: u8, modifiers: u16) -> u32 {
    let kind = key
        .kt_index
        .get(usize::from(group))
        .and_then(|index| types.get(usize::from(*index)));
    let Some(kind) = kind else {
        return 0;
    };
    let used = u16::from(kind.mods_mask);
    let level = kind
        .map
        .iter()
        .find(|entry| entry.active && u16::from(entry.mods_mask) == modifiers & used)
        .map_or(0, |entry| entry.level);
    let symbol = key
        .syms
        .get(usize::from(group) * usize::from(key.width) + usize::from(level))
        .copied()
        .unwrap_or_default();
    // Windows capitalize a letter on their own if its key does not use Caps Lock.
    let lock = u16::from(ModMask::LOCK);
    let is_letter = match symbol {
        0x20..=0xff => char::from_u32(symbol),
        0x0100_0000.. => char::from_u32(symbol - 0x0100_0000),
        _ => None,
    }
    .is_some_and(|character| character.is_lowercase() || character.is_uppercase());
    if modifiers & !used & lock != 0 && is_letter {
        return 0;
    }
    symbol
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

#[cfg(test)]
mod tests {
    use x11rb::protocol::xkb::KTMapEntry;

    use super::*;

    /// A keyboard with an English and a Russian layout, and these key codes:
    /// Ctrl 10, Shift 11, the digit 1 on 12, and the letter L on 13.
    fn keymap(group: u8, locks: ModMask) -> Keymap {
        let level = |mods_mask, level| KTMapEntry {
            active: true,
            mods_mask,
            level,
            ..Default::default()
        };
        let types = [
            KeyType::default(),
            KeyType {
                mods_mask: ModMask::SHIFT,
                map: vec![level(ModMask::SHIFT, 1)],
                ..Default::default()
            },
            // Shift and Caps Lock together give the small letter.
            KeyType {
                mods_mask: ModMask::SHIFT | ModMask::LOCK,
                map: vec![level(ModMask::SHIFT, 1), level(ModMask::LOCK, 1)],
                ..Default::default()
            },
        ];
        let key = |kind, group_info, width, syms: &[u32]| KeySymMap {
            kt_index: [kind; 4],
            group_info,
            width,
            syms: syms.to_vec(),
        };
        let keys = [
            key(0, 1, 1, &[0xffe3]),
            key(0, 1, 1, &[SHIFT]),
            key(1, 1, 2, &['1', '!'].map(char_keysym)),
            key(2, 2, 2, &['l', 'L', 'д', 'Д'].map(char_keysym)),
        ];
        let state = State {
            group,
            locks: locks.into(),
        };
        Keymap {
            keys: mapped_keys(10, &keys, &types, state),
            state: Some(state),
        }
    }

    fn typed(keymap: &Keymap, text: &str) -> Option<Vec<Vec<u8>>> {
        let keys = keymap.text(text).ok()?;
        Some(keys.iter().map(|key| key.codes().collect()).collect())
    }

    #[test]
    fn text_uses_the_active_layout_and_the_locks() {
        let english = keymap(0, ModMask::default());
        let capitals = keymap(0, ModMask::LOCK);
        let russian = keymap(1, ModMask::default());
        assert_eq!(
            typed(&english, "lL1!"),
            Some(vec![vec![13], vec![11, 13], vec![12], vec![11, 12]])
        );
        assert_eq!(
            typed(&capitals, "lL1!"),
            Some(vec![vec![11, 13], vec![13], vec![12], vec![11, 12]])
        );
        assert_eq!(typed(&russian, "д1"), Some(vec![vec![13], vec![12]]));
        assert_eq!(typed(&russian, "l"), None);
    }

    #[test]
    fn shortcuts_find_their_key_in_every_layout() {
        let russian = keymap(1, ModMask::default());
        let shortcut = russian.key("l", &[Modifier::Ctrl]).expect("Ctrl+L");
        assert_eq!(shortcut.codes().collect::<Vec<_>>(), [10, 13]);
        assert!(russian.key("l", &[]).is_err());
        // Shift would give the small letter while Caps Lock is on.
        assert!(
            keymap(0, ModMask::LOCK)
                .key("l", &[Modifier::Shift])
                .is_err()
        );
    }
}
