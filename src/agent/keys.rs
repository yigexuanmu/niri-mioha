//! Pressing keys and typing text.

use std::collections::{BTreeMap, HashMap};

use smithay::backend::input::{InputTime, KeyState};
use smithay::input::keyboard::{
    xkb, FilterResult, KeyboardHandle, KeyboardSource, Keycode, Keysym, Xkb,
};
use smithay::utils::SERIAL_COUNTER;

use crate::niri::{SavedKeyboardState, State};

/// Range of keycodes that xkb keymaps can hold.
const MIN_KEYCODE: u32 = 8;
const MAX_KEYCODE: u32 = 255;

/// The most different symbols to put into one temporary keymap.
///
/// Wine gives keys that it doesn't know the spare virtual key codes. After about 30 of them come
/// the function keys, which do things in apps.
const MAX_SYMS: usize = 24;

/// A key that types a character on the keyboard's own keymap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KeyPress {
    code: Keycode,
    /// The Shift key, if it needs to be held.
    shift: Option<Keycode>,
}

/// Part of a text to type.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TextRun {
    /// Symbols to type through a keymap made for them.
    Keymap(Vec<Keysym>),
    /// Characters that the keyboard's own keymap has.
    Keys(Vec<KeyPress>),
}

/// The keymap to go back to after typing through a temporary one.
pub(super) enum SavedKeymap {
    Agent(String),
    User(SavedKeyboardState),
}

impl State {
    /// The keyboard for an action, with its configured keymap.
    pub(super) fn agent_keyboard(&mut self, user: bool) -> KeyboardHandle<State> {
        let seat = if user {
            // A virtual keyboard may have left its own.
            self.restore_configured_keymap();
            self.niri.seat.clone()
        } else {
            self.agent_seat()
        };
        seat.get_keyboard().unwrap()
    }

    /// Splits a text by how to type it.
    ///
    /// Wayland apps get everything through temporary keymaps, which type any text on any layout.
    /// X11 apps can miss a keymap that's only there for a moment, so for them it's a last resort,
    /// for characters that the keyboard doesn't have.
    ///
    /// The user's X11 apps get everything that way after all, see [`past_input_method()`].
    pub(super) fn agent_text_runs(&mut self, user: bool, text: &str, x11: bool) -> Vec<TextRun> {
        if !x11 {
            return vec![TextRun::Keymap(text_syms(text).collect())];
        }
        if user {
            return vec![TextRun::Keymap(text_syms(text).collect())];
        }

        let keyboard = self.agent_keyboard(user);
        let shift = keyboard.keycode_for_keysym(Keysym::Shift_L);
        let keys = shift.map(|shift| {
            keyboard.with_xkb_state(self, |context| {
                let xkb = context.xkb().lock().unwrap();
                let layout = xkb.active_layout().0;
                // SAFETY: nothing here outlives xkb.
                let (keymap, state) = unsafe { (xkb.keymap(), xkb.state()) };
                let locked = state.serialize_mods(xkb::STATE_MODS_LOCKED);
                typing_keys(keymap, layout, locked, shift)
            })
        });
        split_text(text_syms(text), &keys.unwrap_or_default())
    }

    /// Presses or releases a key like on a real keyboard.
    pub(super) fn agent_key_event(&mut self, user: bool, code: Keycode, state: KeyState) {
        if user {
            self.agent_user_key_event(code, state);
        } else {
            self.agent_text_key(false, code, state);
        }
    }

    /// Sends a key straight to the focus.
    ///
    /// Text goes past niri's binds and the user's input method, so that it arrives as is.
    fn agent_text_key(&mut self, user: bool, code: Keycode, state: KeyState) {
        let serial = SERIAL_COUNTER.next_serial();
        let time = InputTime::now();
        if user {
            let keyboard = self.niri.seat.get_keyboard().unwrap();
            let source = KeyboardSource::MAIN;
            let result = keyboard.input_intercept(source, self, code, state, |_, _, _| ());
            if let Some(((), mods_changed)) = result {
                keyboard.input_forward_bypassing_grab(
                    self,
                    code,
                    state,
                    serial,
                    time,
                    mods_changed,
                );
            }
        } else {
            let keyboard = self.agent_seat().get_keyboard().unwrap();
            keyboard.input(self, code, state, serial, time, |_, _, _| {
                FilterResult::<()>::Forward
            });
        }
    }

    /// Types with keys of the current keymap.
    pub(super) fn agent_press(&mut self, user: bool, presses: &[KeyPress]) {
        for press in presses {
            if let Some(shift) = press.shift {
                self.agent_text_key(user, shift, KeyState::Pressed);
            }
            self.agent_text_key(user, press.code, KeyState::Pressed);
            self.agent_text_key(user, press.code, KeyState::Released);
            if let Some(shift) = press.shift {
                self.agent_text_key(user, shift, KeyState::Released);
            }
        }
    }

    /// Types any symbols through temporary keymaps, all at once.
    pub(super) fn agent_type(&mut self, user: bool, syms: &[Keysym]) {
        let mut rest = syms.to_vec();
        while !rest.is_empty() {
            match self.agent_swap_keymap(user, &rest, false) {
                Ok((saved, presses, tail)) => {
                    self.agent_press(user, &presses);
                    self.agent_restore_keymap(user, saved);
                    rest = tail;
                }
                Err(err) => {
                    warn!("error typing: {err}");
                    break;
                }
            }
        }
    }

    /// Presses a key that means nothing.
    ///
    /// Xlib only tells an app about a new keymap if the app has looked up a key since the last one.
    /// And with an input method in between, an app can leave its last key lying until another
    /// comes.
    pub(super) fn agent_press_nothing(&mut self, user: bool) {
        let keyboard = self.agent_keyboard(user);
        let code = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            let code = free_keycodes(&xkb).last();
            code
        });
        if let Some(code) = code {
            self.agent_press(user, &[KeyPress { code, shift: None }]);
        }
    }

    /// Switches to a temporary keymap that has as many of the symbols as fit.
    ///
    /// Returns the keymap to go back to, the keys that type the symbols, and the symbols that
    /// didn't fit.
    ///
    /// The symbols go on keycodes that the regular keymap leaves empty. GTK matches shortcuts by
    /// keycode against the regular layout too, so reusing ordinary keycodes would turn some letters
    /// into F1, F11 or Delete.
    ///
    /// For X11 apps, a keymap only has symbols that Wine can tell apart, see [`wine_char()`]. For
    /// those of the user, characters that the keyboard has also stay on their keys, in a form that
    /// input methods let through, see [`past_input_method()`].
    pub(super) fn agent_swap_keymap(
        &mut self,
        user: bool,
        syms: &[Keysym],
        x11: bool,
    ) -> Result<(SavedKeymap, Vec<KeyPress>, Vec<Keysym>), String> {
        let keyboard = self.agent_keyboard(user);
        let shift = keyboard
            .keycode_for_keysym(Keysym::Shift_L)
            .filter(|_| x11 && user);
        let (original, mut free, own) = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            let free: Vec<Keycode> = free_keycodes(&xkb).collect();
            let own = shift.map(|shift| {
                // SAFETY: nothing here outlives xkb.
                let keymap = unsafe { xkb.keymap() };
                let mut keys = typing_keys(keymap, xkb.active_layout().0, 0, shift);
                // Others would use up the virtual key codes that Wine has to spare.
                keys.retain(|sym, _| {
                    let is_char = sym.raw() >> 8 != 0xff && xkb::keysym_to_utf32(*sym) != 0;
                    is_char || matches!(*sym, Keysym::Return | Keysym::Tab)
                });
                keys
            });
            (xkb.keymap_as_string(), free, own.unwrap_or_default())
        });
        let nothing = if x11 && user { free.pop() } else { None };
        free.truncate(MAX_SYMS);
        if free.is_empty() {
            return Err(String::from(
                "the keyboard layout has no free keys to type with",
            ));
        }

        let (new, own, mut presses) = fit_keymap(syms, &free, &own, x11);
        let rest = syms[presses.len()..].to_vec();
        // As in agent_press_nothing(), on a key that has no meaning in either keymap.
        presses.extend(nothing.map(|code| KeyPress { code, shift: None }));

        let saved = if user {
            // Remember the configured keymap before it's replaced.
            self.configured_keymap();
            SavedKeymap::User(self.current_keyboard_state())
        } else {
            SavedKeymap::Agent(original)
        };
        let own = past_input_method(&own);
        keyboard
            .set_keymap_from_string(self, injection_keymap(&new, &free, &own, shift))
            .map_err(|err| format!("error setting the keymap to type with: {err:?}"))?;
        Ok((saved, presses, rest))
    }

    pub(super) fn agent_restore_keymap(&mut self, user: bool, saved: SavedKeymap) {
        let seat = if user {
            self.niri.seat.clone()
        } else {
            self.agent_seat()
        };
        let keyboard = seat.get_keyboard().unwrap();
        let result = match saved {
            SavedKeymap::Agent(keymap) => keyboard.set_keymap_from_string(self, keymap),
            SavedKeymap::User(state) => {
                let keymap = self.configured_keymap();
                let result = keyboard.set_keymap_from_keymap_file(self, keymap);
                self.restore_keyboard_state(state);
                result
            }
        };
        if let Err(err) = result {
            warn!("error restoring the keymap after typing: {err:?}");
        }
    }
}

/// The keycodes that a keymap leaves empty on all of its layouts.
fn free_keycodes(xkb: &Xkb) -> impl Iterator<Item = Keycode> + '_ {
    (MIN_KEYCODE..=MAX_KEYCODE)
        .map(Keycode::new)
        .filter(|code| {
            xkb.layouts()
                .all(|layout| xkb.raw_syms_for_key_in_layout(*code, layout).is_empty())
        })
}

/// Fits as much of a text as possible into one temporary keymap.
///
/// Returns the symbols to put on the free keycodes, the keyboard's `own` keys that can stay, and
/// the keys to press.
fn fit_keymap(
    syms: &[Keysym],
    free: &[Keycode],
    own: &HashMap<Keysym, KeyPress>,
    x11: bool,
) -> (Vec<Keysym>, HashMap<Keysym, KeyPress>, Vec<KeyPress>) {
    // What Wine takes keys for goes by their symbol without Shift.
    let own_chars: HashMap<Keycode, u8> = own
        .iter()
        .filter(|(_, press)| press.shift.is_none())
        .filter_map(|(sym, press)| Some((press.code, wine_char(*sym)?)))
        .collect();
    let mut taken: HashMap<u8, Keycode> = HashMap::new();

    let mut new: Vec<Keysym> = Vec::new();
    let mut presses = Vec::new();
    for sym in syms {
        let own_press = own.get(sym);
        let idx = new.iter().position(|s| s == sym);
        let press = match (own_press, idx) {
            (Some(press), _) => *press,
            (None, None) if new.len() == free.len() => break,
            (None, idx) => KeyPress {
                code: free[idx.unwrap_or(new.len())],
                shift: None,
            },
        };

        let char = match own_press {
            Some(press) => own_chars.get(&press.code).copied(),
            None => wine_char(*sym),
        };
        if let Some(char) = char.filter(|_| x11) {
            if *taken.entry(char).or_insert(press.code) != press.code {
                break;
            }
        }

        if own_press.is_none() && idx.is_none() {
            new.push(*sym);
        }
        presses.push(press);
    }

    let mut own = own.clone();
    own.retain(|_, press| {
        let char = own_chars.get(&press.code);
        let by = char.and_then(|char| taken.get(char));
        by.is_none_or(|code| *code == press.code)
    });
    (new, own, presses)
}

/// The character that Wine goes by to tell which key of a keyboard has this symbol.
///
/// Wine only looks at the last byte: it takes 来, U+6765, for the E key, as E is U+0065. Of two
/// such keys in a keymap, it only knows the first.
fn wine_char(sym: Keysym) -> Option<u8> {
    let raw = sym.raw();
    // Function keys have a table of their own.
    let char = (raw & 0xff) as u8;
    (raw >> 8 != 0xff && char > b' ').then_some(char)
}

/// Splits a text by whether the keyboard's own keymap has its characters.
///
/// Changing the keymap takes a while, so it happens once: characters between those that need it
/// are typed with it too.
fn split_text(
    syms: impl Iterator<Item = Keysym>,
    keys: &HashMap<Keysym, KeyPress>,
) -> Vec<TextRun> {
    let syms: Vec<_> = syms.collect();
    let missing = |sym: &Keysym| !keys.contains_key(sym);
    let start = syms.iter().position(missing).unwrap_or(syms.len());
    let end = syms
        .iter()
        .rposition(missing)
        .map_or(start, |last| last + 1);

    let own = |syms: &[Keysym]| TextRun::Keys(syms.iter().map(|sym| keys[sym]).collect());
    let mut runs = Vec::new();
    if start > 0 {
        runs.push(own(&syms[..start]));
    }
    if start < end {
        runs.push(TextRun::Keymap(syms[start..end].to_vec()));
    }
    if end < syms.len() {
        runs.push(own(&syms[end..]));
    }
    runs
}

fn text_syms(text: &str) -> impl Iterator<Item = Keysym> + '_ {
    text.chars()
        .map(|c| match c {
            '\n' => Keysym::Return,
            '\t' => Keysym::Tab,
            c => xkb::utf32_to_keysym(c as u32),
        })
        .filter(|sym| *sym != Keysym::NoSymbol)
}

/// The symbols on the keyboard's keys, with and without Shift, as X11 input methods let them
/// through.
///
/// An X11 app hands its keys to the input method by itself, so niri can't keep them from it like
/// for Wayland apps, and pinyin would turn English text into Chinese. But input methods only look
/// for the usual keysyms of letters and punctuation, while apps also know the Unicode ones.
///
/// The keys stay where they are because Wine doesn't always notice a new keymap in time. It then
/// can't make anything of keys that weren't there before.
fn past_input_method(keys: &HashMap<Keysym, KeyPress>) -> BTreeMap<Keycode, [Keysym; 2]> {
    let mut levels = BTreeMap::new();
    for (sym, press) in keys {
        let level = usize::from(press.shift.is_some());
        levels.entry(press.code).or_insert([Keysym::NoSymbol; 2])[level] = match sym.raw() {
            latin1 @ (0x20..=0x7e | 0xa0..=0xff) => Keysym::new(0x0100_0000 | latin1),
            _ => *sym,
        };
    }
    levels
}

/// The keys that type each symbol on a layout, with and without Shift.
fn typing_keys(
    keymap: &xkb::Keymap,
    layout: u32,
    locked_mods: xkb::ModMask,
    shift: Keycode,
) -> HashMap<Keysym, KeyPress> {
    // Locked modifiers like Caps Lock stay in effect while typing.
    let mut plain = xkb::State::new(keymap);
    plain.update_mask(0, 0, locked_mods, 0, 0, layout);
    let mut shifted = xkb::State::new(keymap);
    shifted.update_mask(0, 0, locked_mods, 0, 0, layout);
    shifted.update_key(shift, xkb::KeyDirection::Down);

    // The first key wins: the main keys come before special ones for the same symbol, like those
    // for parentheses, which apps may not know.
    let mut keys = HashMap::new();
    for code in (MIN_KEYCODE..=MAX_KEYCODE).map(Keycode::new) {
        for (state, shift) in [(&plain, None), (&shifted, Some(shift))] {
            let sym = state.key_get_one_sym(code);
            if sym != Keysym::NoSymbol {
                keys.entry(sym).or_insert(KeyPress { code, shift });
            }
        }
    }
    keys
}

/// Finds the keys for a combination like `ctrl+shift+t`, modifiers first.
pub(super) fn key_combination(
    keyboard: &KeyboardHandle<State>,
    keys: &str,
) -> Result<Vec<Keycode>, String> {
    parse_keys(keys)?
        .into_iter()
        .map(|sym| {
            keyboard.keycode_for_keysym(sym).ok_or_else(|| {
                let name = xkb::keysym_get_name(sym);
                format!("key {name} is not on the keyboard layout")
            })
        })
        .collect()
}

/// A keymap with each keysym on its own keycode at the base level, so no modifiers are needed.
///
/// X servers refuse keymaps that lack any of the standard key types or have no symbol
/// interpretations, and xkbcommon leaves out those that no key uses. So a few more keys use them,
/// with keypad symbols, which have an interpretation and aren't characters.
///
/// `own` are symbols to have on further keys without and with `shift`.
fn injection_keymap(
    syms: &[Keysym],
    codes: &[Keycode],
    own: &BTreeMap<Keycode, [Keysym; 2]>,
    shift: Option<Keycode>,
) -> String {
    let mut keycodes = String::new();
    let mut symbols = String::new();
    for (sym, code) in syms.iter().zip(codes) {
        let code = code.raw();
        keycodes.push_str(&format!("    <K{code}> = {code};\n"));
        symbols.push_str(&format!(
            "    key <K{code}> {{ [ {} ] }};\n",
            xkb::keysym_get_name(*sym)
        ));
    }
    for (code, levels) in own {
        let code = code.raw();
        let [plain, shifted] = levels.map(xkb::keysym_get_name);
        keycodes.push_str(&format!("    <K{code}> = {code};\n"));
        symbols.push_str(&format!(
            "    key <K{code}> {{ type = \"TWO_LEVEL\", [ {plain}, {shifted} ] }};\n"
        ));
    }
    if let Some(shift) = shift {
        let code = shift.raw();
        keycodes.push_str(&format!("    <K{code}> = {code};\n"));
        symbols.push_str(&format!(
            "    key <K{code}> {{ [ Shift_L ] }};\n    modifier_map Shift {{ <K{code}> }};\n"
        ));
    }
    let used = &codes[..syms.len().min(codes.len())];
    let other = (MIN_KEYCODE..MAX_KEYCODE).filter(|code| {
        let code = Keycode::new(*code);
        !used.contains(&code) && !own.contains_key(&code) && shift != Some(code)
    });
    for (code, ty) in other.zip(["TWO_LEVEL", "ALPHABETIC", "KEYPAD"]) {
        keycodes.push_str(&format!("    <K{code}> = {code};\n"));
        symbols.push_str(&format!(
            "    key <K{code}> {{ type = \"{ty}\", [ KP_Home, KP_End ] }};\n"
        ));
    }
    format!(
        "xkb_keymap {{\n\
         xkb_keycodes \"agent\" {{\n    minimum = {MIN_KEYCODE};\n    maximum = {MAX_KEYCODE};\n{keycodes}}};\n\
         xkb_types \"agent\" {{ include \"complete\" }};\n\
         xkb_compatibility \"agent\" {{ include \"complete\" }};\n\
         xkb_symbols \"agent\" {{\n{symbols}}};\n\
         }};\n"
    )
}

/// Parses a combination like `ctrl+shift+t` into keysyms, modifiers first.
fn parse_keys(keys: &str) -> Result<Vec<Keysym>, String> {
    let mut parts: Vec<&str> = keys.split('+').map(str::trim).collect();
    // Allow "ctrl+plus" style as well as a literal trailing "+": "ctrl++".
    if keys.ends_with("++") {
        parts.pop();
        parts.pop();
        parts.push("+");
    }
    let (key, mods) = parts
        .split_last()
        .filter(|(key, _)| !key.is_empty())
        .ok_or_else(|| format!("no key in {keys:?}"))?;

    let mut syms = Vec::new();
    for name in mods {
        let sym = match name.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Keysym::Control_L,
            "shift" => Keysym::Shift_L,
            "alt" => Keysym::Alt_L,
            "super" | "mod4" | "logo" | "win" => Keysym::Super_L,
            _ => return Err(format!("unknown modifier {name:?} in {keys:?}")),
        };
        syms.push(sym);
    }

    let mut sym = xkb::keysym_from_name(key, xkb::KEYSYM_NO_FLAGS);
    if sym == Keysym::NoSymbol {
        sym = xkb::keysym_from_name(key, xkb::KEYSYM_CASE_INSENSITIVE);
    }
    if sym == Keysym::NoSymbol {
        let mut chars = key.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            sym = xkb::utf32_to_keysym(c as u32);
        }
    }
    if sym == Keysym::NoSymbol {
        return Err(format!("unknown key {key:?} in {keys:?}"));
    }
    syms.push(sym);

    Ok(syms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_key_combinations() {
        assert_eq!(parse_keys("Return").unwrap(), [Keysym::Return]);
        assert_eq!(parse_keys("return").unwrap(), [Keysym::Return]);
        assert_eq!(
            parse_keys("ctrl+shift+t").unwrap(),
            [Keysym::Control_L, Keysym::Shift_L, Keysym::t]
        );
        assert_eq!(
            parse_keys("ctrl++").unwrap(),
            [Keysym::Control_L, Keysym::plus]
        );
        assert_eq!(parse_keys("alt+F4").unwrap(), [Keysym::Alt_L, Keysym::F4]);
        assert!(parse_keys("hyper+a").is_err());
        assert!(parse_keys("ctrl+").is_err());
    }

    #[test]
    fn keymaps_for_x11_apps_have_no_symbols_that_wine_mixes_up() {
        let free: Vec<_> = (8..12).map(Keycode::new).collect();
        let fit = |text: &str, own: &HashMap<_, _>, x11| {
            let syms: Vec<_> = text_syms(text).collect();
            let (new, own, presses) = fit_keymap(&syms, &free, own, x11);
            assert!(new.len() <= free.len());
            (presses.len(), new.len(), own.len())
        };
        let none = HashMap::new();
        // 来 ends in the byte of "e".
        assert_eq!(fit("e来", &none, false), (2, 2, 0));
        assert_eq!(fit("e来", &none, true), (1, 1, 0));
        assert_eq!(fit("来来你", &none, true), (3, 2, 0));
        assert_eq!(fit("abcde", &none, true), (4, 4, 0));

        let e = KeyPress {
            code: Keycode::new(26),
            shift: None,
        };
        let shift = Some(Keycode::new(50));
        let own = [(Keysym::e, e), (Keysym::E, KeyPress { shift, ..e })].into();
        assert_eq!(fit("eE你来", &own, true), (3, 1, 2));
        assert_eq!(fit("E来", &own, true), (1, 0, 2));
        assert_eq!(fit("来", &own, true), (1, 1, 0));
        assert_eq!(fit("你", &own, true), (1, 1, 2));
    }

    #[test]
    fn typing_past_input_methods_keeps_keys() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let us =
            xkb::Keymap::new_from_names(&context, "", "", "us", "", None, xkb::COMPILE_NO_FLAGS)
                .unwrap();
        let shift = Keycode::new(50);
        let keys = typing_keys(&us, 0, 0, shift);
        let you = [xkb::utf32_to_keysym('你' as u32)];
        let codes = [Keycode::new(8)];
        let keymap = xkb::Keymap::new_from_string(
            &context,
            injection_keymap(&you, &codes, &past_input_method(&keys), Some(shift)),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::COMPILE_NO_FLAGS,
        )
        .unwrap();
        assert_eq!(keymap.key_get_syms_by_level(codes[0], 0, 0), you);

        for c in ' '..='~' {
            let press = keys[&xkb::utf32_to_keysym(c as u32)];
            let mut state = xkb::State::new(&keymap);
            if let Some(shift) = press.shift {
                state.update_key(shift, xkb::KeyDirection::Down);
            }
            let sym = state.key_get_one_sym(press.code);
            assert_eq!(sym.raw(), 0x0100_0000 | c as u32, "{c:?}");
        }
        let press = keys[&Keysym::Return];
        assert_eq!(
            keymap.key_get_syms_by_level(press.code, 0, 0),
            [Keysym::Return]
        );
    }

    #[test]
    fn typing_keymap_keeps_types_that_x_servers_need() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let compile = |text: String| {
            let format = xkb::KEYMAP_FORMAT_TEXT_V1;
            xkb::Keymap::new_from_string(&context, text, format, xkb::COMPILE_NO_FLAGS).unwrap()
        };
        // The defaults, like "interpret.repeat", are always there.
        let has_interpretations = |text: &str| text.contains("interpret ");

        let syms: Vec<_> = text_syms("你é").collect();
        let codes = [Keycode::new(8), Keycode::new(97)];
        let source = injection_keymap(&syms, &codes, &BTreeMap::new(), None);
        let keymap = compile(source.clone());

        for (code, sym) in codes.iter().zip(&syms) {
            assert_eq!(keymap.key_get_syms_by_level(*code, 0, 0), [*sym]);
        }
        let text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        for ty in ["ONE_LEVEL", "TWO_LEVEL", "ALPHABETIC", "KEYPAD"] {
            assert!(text.contains(&format!("type \"{ty}\"")), "{ty} is missing");
        }
        assert!(has_interpretations(&text), "{text}");

        // Not any symbol will do for the keys that keep them.
        let other = compile(source.replace("KP_Home, KP_End", "F13, F14"));
        let text = other.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        assert!(!has_interpretations(&text), "{text}");
    }

    #[test]
    fn text_for_x11_apps_uses_own_keys_where_possible() {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap =
            xkb::Keymap::new_from_names(&context, "", "", "us", "", None, xkb::COMPILE_NO_FLAGS)
                .unwrap();
        // From evdev: KEY_LEFTSHIFT, KEY_A, KEY_1.
        let code = |evdev: u32| Keycode::new(evdev + 8);
        let (shift, a, one) = (code(42), code(30), code(2));
        let key = |code, shift| KeyPress { code, shift };

        let keys = typing_keys(&keymap, 0, 0, shift);
        assert_eq!(
            split_text(text_syms("aA!(中a文1"), &keys),
            [
                TextRun::Keys(vec![
                    key(a, None),
                    key(a, Some(shift)),
                    key(one, Some(shift)),
                    key(code(10), Some(shift)),
                ]),
                TextRun::Keymap(text_syms("中a文").collect()),
                TextRun::Keys(vec![key(one, None)]),
            ]
        );

        // Caps Lock swaps the letters, but not the digits.
        let caps = 1 << keymap.mod_get_index(xkb::MOD_NAME_CAPS);
        let keys = typing_keys(&keymap, 0, caps, shift);
        assert_eq!(
            split_text(text_syms("aA1"), &keys),
            [TextRun::Keys(vec![
                key(a, Some(shift)),
                key(a, None),
                key(one, None)
            ])]
        );
    }
}
