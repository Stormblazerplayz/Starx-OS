//! Typing text, as opposed to pressing keys.
//!
//! The control socket could already press keys, but only by keycode: `key 38`
//! is the letter A on a US keyboard and something else on a French one, and
//! nothing at all if you have to work out the number first. That is a fine
//! interface for testing a shortcut and a useless one for anything that wants
//! to fill in a search box.
//!
//! So this turns a string into the presses that would produce it, by asking
//! the keymap rather than by assuming a layout: for every key the keyboard
//! has, what character does it give unshifted, and what does it give shifted.
//! Reversed, that is a table from character to keystroke, and it is correct
//! for whatever layout the machine is actually configured with.
//!
//! What it deliberately does not do is compose: a character reachable only
//! through a dead key or a third shift level is reported as unavailable
//! instead of being typed as something else. Being told "I cannot type é" is
//! recoverable. Silently typing "e" is not.

use std::collections::HashMap;
use std::sync::OnceLock;

use smithay::input::keyboard::xkb;

/// Left Shift, in the X convention the Wayland protocol uses: the evdev code
/// plus 8. Injected as part of the chord for any character that needs it.
pub const SHIFT: u32 = 50;

/// How many shift levels to look at. Level 0 is the bare key and level 1 is
/// the shifted one; the levels above that need modifiers we do not inject.
const LEVELS: u32 = 2;

/// Character -> (keycode, needs shift), built once from the live keymap.
fn table() -> &'static HashMap<char, (u32, bool)> {
    static TABLE: OnceLock<HashMap<char, (u32, bool)>> = OnceLock::new();
    TABLE.get_or_init(build)
}

fn build() -> HashMap<char, (u32, bool)> {
    let mut map = HashMap::new();
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    // Empty names on purpose. libxkbcommon then resolves the layout from the
    // XKB_DEFAULT_* environment, which is the same place the seat's own keymap
    // came from — smithay's default XkbConfig is empty names too. Naming a
    // layout here would let the two drift apart, and a typing table that
    // disagrees with the keyboard is worse than none.
    let keymap = match xkb::Keymap::new_from_names(
        &ctx,
        "",
        "",
        "",
        "",
        None,
        xkb::KEYMAP_COMPILE_NO_FLAGS,
    ) {
        Some(k) => k,
        None => return map,
    };

    for code in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
        let key = xkb::Keycode::from(code);
        let levels = keymap.num_levels_for_key(key, 0).min(LEVELS);
        for level in 0..levels {
            let Some(sym) = keymap.key_get_syms_by_level(key, 0, level).first() else {
                continue;
            };
            let Some(ch) = sym.key_char() else { continue };
            // First key wins. Numbers appear twice on a full keyboard — once
            // on the top row and once on the keypad — and the top row is both
            // the lower keycode and the one a person would use.
            map.entry(ch).or_insert((code, level == 1));
        }
    }
    map
}

/// The chords that would type `text`, in the form [`InjectKeys`] takes, plus
/// the distinct characters this keyboard cannot produce.
///
/// The unavailable ones are returned rather than dropped so the caller can say
/// so. A control socket that silently types most of a string is a socket whose
/// answers cannot be trusted.
///
/// [`InjectKeys`]: crate::Action::InjectKeys
pub fn chords(text: &str) -> (Vec<Vec<u32>>, String) {
    chords_from(table(), text)
}

/// The same, against a table given rather than the machine's own.
///
/// Split out so the rules above the table -- which characters need shift,
/// what a newline means, what happens to a character the keyboard cannot
/// produce -- can be tested without a keymap. Building one needs
/// xkeyboard-config installed and reads the environment, so a test that
/// went through table() would be testing the machine it ran on.
fn chords_from(table: &HashMap<char, (u32, bool)>, text: &str)
    -> (Vec<Vec<u32>>, String)
{
    let mut out = Vec::new();
    let mut missing = String::new();
    for ch in text.chars() {
        // A newline in a command means Return, and Return's keysym is
        // carriage return -- the keymap has no '\n' in it at all.
        let ch = if ch == '\n' { '\r' } else { ch };
        match table.get(&ch) {
            Some(&(code, false)) => out.push(vec![code]),
            Some(&(code, true)) => out.push(vec![SHIFT, code]),
            None if !missing.contains(ch) => missing.push(ch),
            None => {}
        }
    }
    (out, missing)
}

#[cfg(test)]
mod tests {
    use super::{chords_from, SHIFT};
    use std::collections::HashMap;

    /// A keyboard with four keys on it: a, A on the same key, 1, and
    /// Return. Enough to state every rule; a real keymap would only make
    /// the tests depend on the machine.
    fn keyboard() -> HashMap<char, (u32, bool)> {
        HashMap::from([
            ('a', (38, false)),
            ('A', (38, true)),
            ('1', (10, false)),
            ('\r', (36, false)),
        ])
    }

    #[test]
    fn a_capital_is_the_same_key_with_shift_held() {
        let (out, missing) = chords_from(&keyboard(), "aA");
        assert_eq!(out, vec![vec![38], vec![SHIFT, 38]]);
        assert_eq!(missing, "");
    }

    #[test]
    fn a_newline_is_typed_as_return() {
        // What the caller writes is '\n'; what the keyboard has is Return,
        // whose keysym is carriage return. Nothing else in the table
        // would match, so without this a newline would be reported as a
        // character the keyboard cannot produce.
        let (out, missing) = chords_from(&keyboard(), "a\n");
        assert_eq!(out, vec![vec![38], vec![36]]);
        assert_eq!(missing, "");
    }

    #[test]
    fn an_unavailable_character_is_named_once() {
        // Twice in the text, once in the report: the caller is being told
        // which characters it cannot have, not how often it asked.
        let (out, missing) = chords_from(&keyboard(), "eae");
        assert_eq!(out, vec![vec![38]]);
        assert_eq!(missing, "e");
    }

    #[test]
    fn the_rest_of_the_string_still_gets_typed() {
        // The half that can be typed is typed. Dropping the whole string
        // because one character of it is unreachable would make a single
        // stray character silently lose the command.
        let (out, missing) = chords_from(&keyboard(), "a\u{e9}1");
        assert_eq!(out, vec![vec![38], vec![10]]);
        assert_eq!(missing, "\u{e9}");
    }
}
