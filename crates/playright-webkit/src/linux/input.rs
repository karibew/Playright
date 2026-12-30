//! Playwright WebKit Inspector input helpers (`Input.dispatchMouseEvent`,
//! `Input.dispatchKeyEvent`, `Input.dispatchWheelEvent`, `Input.dispatchTapEvent`,
//! `Page.insertText`) matching `wkInput.js` bitmasks and US keyboard layout descriptors.

use playright_protocol::MouseButton;

/// Held pointer & modifier state tracked per page.
#[derive(Debug, Default)]
pub(crate) struct WkInputState {
    pub(crate) x: f64,
    pub(crate) y: f64,
    /// Held mouse buttons bitmask matching `wkInput.js`: Left=1, Right=2, Middle=4.
    pub(crate) buttons: u32,
    /// Held modifier keys bitmask matching `wkInput.js`: Shift=1, Control=2, Alt=4, Meta=8.
    pub(crate) modifiers: u32,
}

impl WkInputState {
    pub(crate) fn held_modifier_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.modifiers & WK_MOD_ALT != 0 {
            out.push("Alt".to_string());
        }
        if self.modifiers & WK_MOD_CONTROL != 0 {
            out.push("Control".to_string());
        }
        if self.modifiers & WK_MOD_META != 0 {
            out.push("Meta".to_string());
        }
        if self.modifiers & WK_MOD_SHIFT != 0 {
            out.push("Shift".to_string());
        }
        out
    }
}

/// WebKit modifier bitmask from `wkInput.js` (`toModifiersMask`).
/// NOTE: WebKit differs from CDP (`Alt=1, Control=2, Meta=4, Shift=8`)!
pub(crate) const WK_MOD_SHIFT: u32 = 1;
pub(crate) const WK_MOD_CONTROL: u32 = 2;
pub(crate) const WK_MOD_ALT: u32 = 4;
pub(crate) const WK_MOD_META: u32 = 8;

/// WebKit mouse buttons bitmask from `wkInput.js` (`toButtonsMask`).
pub(crate) const WK_BTN_LEFT: u32 = 1;
pub(crate) const WK_BTN_RIGHT: u32 = 2;
pub(crate) const WK_BTN_MIDDLE: u32 = 4;

pub(crate) fn wk_mouse_button_str(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

pub(crate) fn wk_mouse_button_bit(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => WK_BTN_LEFT,
        MouseButton::Right => WK_BTN_RIGHT,
        MouseButton::Middle => WK_BTN_MIDDLE,
    }
}

/// Converts a `playright_engine::parse_key_chord` (CDP-ordered: Alt=1, Control=2, Meta=4, Shift=8)
/// bitmask into WebKit's modifier bitmask (`Shift=1, Control=2, Alt=4, Meta=8`).
pub(crate) fn cdp_mods_to_wk_mods(cdp_mods: u32) -> u32 {
    let mut wk = 0u32;
    if cdp_mods & 8 != 0 {
        wk |= WK_MOD_SHIFT;
    }
    if cdp_mods & 2 != 0 {
        wk |= WK_MOD_CONTROL;
    }
    if cdp_mods & 1 != 0 {
        wk |= WK_MOD_ALT;
    }
    if cdp_mods & 4 != 0 {
        wk |= WK_MOD_META;
    }
    wk
}

/// Returns the WebKit modifier bit for a single modifier key token (`Shift`, `Control`, `Alt`,
/// `Meta`, `ControlOrMeta`, etc.), or `0` if the token is not a modifier.
pub(crate) fn wk_modifier_bit_for_token(token: &str) -> u32 {
    cdp_mods_to_wk_mods(playright_engine::modifier_bit_for_token(token))
}

#[derive(Debug, Clone)]
pub(crate) struct WkKeyDescriptor {
    pub(crate) key: String,
    pub(crate) code: String,
    pub(crate) key_code: u32,
    pub(crate) text: Option<String>,
    pub(crate) is_keypad: bool,
}

/// Maps a Playwright key name or single character to its WebKit `Input.dispatchKeyEvent` descriptor.
pub(crate) fn map_wk_key_descriptor(token: &str) -> WkKeyDescriptor {
    let make = |key: &str, code: &str, key_code: u32, text: Option<&str>, is_keypad: bool| {
        WkKeyDescriptor {
            key: key.to_string(),
            code: code.to_string(),
            key_code,
            text: text.map(ToString::to_string),
            is_keypad,
        }
    };

    match token {
        "Shift" | "ShiftLeft" => make("Shift", "ShiftLeft", 16, None, false),
        "ShiftRight" => make("Shift", "ShiftRight", 16, None, false),
        "Control" | "ControlLeft" | "ControlOrMeta" => make("Control", "ControlLeft", 17, None, false),
        "ControlRight" => make("Control", "ControlRight", 17, None, false),
        "Alt" | "AltLeft" => make("Alt", "AltLeft", 18, None, false),
        "AltRight" => make("Alt", "AltRight", 18, None, false),
        "Meta" | "MetaLeft" => make("Meta", "MetaLeft", 91, None, false),
        "MetaRight" => make("Meta", "MetaRight", 93, None, false),
        "Enter" => make("Enter", "Enter", 13, Some("\r"), false),
        "NumpadEnter" => make("Enter", "NumpadEnter", 13, Some("\r"), true),
        "Tab" => make("Tab", "Tab", 9, None, false),
        "Escape" | "Esc" => make("Escape", "Escape", 27, None, false),
        "Backspace" => make("Backspace", "Backspace", 8, None, false),
        "Delete" => make("Delete", "Delete", 46, None, false),
        "Insert" => make("Insert", "Insert", 45, None, false),
        "Space" | " " => make(" ", "Space", 32, Some(" "), false),
        "ArrowUp" => make("ArrowUp", "ArrowUp", 38, None, false),
        "ArrowDown" => make("ArrowDown", "ArrowDown", 40, None, false),
        "ArrowLeft" => make("ArrowLeft", "ArrowLeft", 37, None, false),
        "ArrowRight" => make("ArrowRight", "ArrowRight", 39, None, false),
        "Home" => make("Home", "Home", 36, None, false),
        "End" => make("End", "End", 35, None, false),
        "PageUp" => make("PageUp", "PageUp", 33, None, false),
        "PageDown" => make("PageDown", "PageDown", 34, None, false),
        "CapsLock" => make("CapsLock", "CapsLock", 20, None, false),
        "ContextMenu" => make("ContextMenu", "ContextMenu", 93, None, false),
        other => {
            if let Some(vk) = function_key_vk(other) {
                return make(other, other, vk, None, false);
            }
            if let Some(digit) = other.strip_prefix("Digit") {
                if digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit() {
                    let ch = digit.as_bytes()[0] as char;
                    return make(digit, other, ch as u32, Some(digit), false);
                }
            }
            if let Some(letter) = other.strip_prefix("Key") {
                if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() {
                    let lower = letter.to_ascii_lowercase();
                    let up = letter.as_bytes()[0].to_ascii_uppercase();
                    return make(&lower, other, up as u32, Some(&lower), false);
                }
            }
            if other.chars().count() == 1 {
                let ch = other.chars().next().unwrap();
                let (code, vk) = us_layout_char_code_vk(ch);
                WkKeyDescriptor {
                    key: other.to_string(),
                    code,
                    key_code: vk,
                    text: Some(other.to_string()),
                    is_keypad: false,
                }
            } else {
                make(other, other, 0, None, false)
            }
        }
    }
}

fn function_key_vk(token: &str) -> Option<u32> {
    let digits = token.strip_prefix('F').filter(|d| !d.starts_with('0'))?;
    match digits.parse::<u32>() {
        Ok(n @ 1..=24) => Some(111 + n),
        _ => None,
    }
}

fn us_layout_char_code_vk(ch: char) -> (String, u32) {
    if ch.is_ascii_alphabetic() {
        let up = ch.to_ascii_uppercase();
        return (format!("Key{up}"), up as u32);
    }
    if ch.is_ascii_digit() {
        return (format!("Digit{ch}"), ch as u32);
    }
    let mapped = match ch {
        '!' => ("Digit1", 49),
        '@' => ("Digit2", 50),
        '#' => ("Digit3", 51),
        '$' => ("Digit4", 52),
        '%' => ("Digit5", 53),
        '^' => ("Digit6", 54),
        '&' => ("Digit7", 55),
        '*' => ("Digit8", 56),
        '(' => ("Digit9", 57),
        ')' => ("Digit0", 48),
        '-' | '_' => ("Minus", 189),
        '=' | '+' => ("Equal", 187),
        '[' | '{' => ("BracketLeft", 219),
        ']' | '}' => ("BracketRight", 221),
        '\\' | '|' => ("Backslash", 220),
        ';' | ':' => ("Semicolon", 186),
        '\'' | '"' => ("Quote", 222),
        '`' | '~' => ("Backquote", 192),
        ',' | '<' => ("Comma", 188),
        '.' | '>' => ("Period", 190),
        '/' | '?' => ("Slash", 191),
        _ => return (String::new(), 0),
    };
    (mapped.0.to_string(), mapped.1)
}
