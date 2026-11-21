//! X11-keysym-style key chord parsing, mapped to Windows virtual-key codes.
//!
//! The accepted alias set mirrors the table observed in
//! `codex-computer-use.exe` (CONTROL/CTRL_L/…, KP_*/NUMPAD_*, F1–F20, …).
//! Unknown names are rejected instead of being silently ignored.

use windows::Win32::UI::Input::KeyboardAndMouse::{
    VK_ADD, VK_APPS, VK_BACK, VK_CANCEL, VK_CAPITAL, VK_CLEAR, VK_CONTROL, VK_DECIMAL, VK_DELETE,
    VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_EXECUTE, VK_F1, VK_F10, VK_F11, VK_F12, VK_F13,
    VK_F14, VK_F15, VK_F16, VK_F17, VK_F18, VK_F19, VK_F2, VK_F20, VK_F3, VK_F4, VK_F5, VK_F6,
    VK_F7, VK_F8, VK_F9, VK_HELP, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_MULTIPLY,
    VK_NEXT, VK_NUMLOCK, VK_OEM_1, VK_OEM_2, VK_OEM_3, VK_OEM_4, VK_OEM_5, VK_OEM_6, VK_OEM_7,
    VK_OEM_COMMA, VK_OEM_MINUS, VK_OEM_PERIOD, VK_OEM_PLUS, VK_PAUSE, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_RWIN, VK_SCROLL, VK_SELECT, VK_SEPARATOR, VK_SHIFT, VK_SNAPSHOT,
    VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
};

/// A parsed key chord: modifier and key codes in press order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub keys: Vec<u16>,
}

impl Chord {
    #[allow(dead_code)]
    pub fn single(vk: u16) -> Self {
        Self { keys: vec![vk] }
    }
}

fn named(name: &str) -> Option<u16> {
    let vk = match name {
        // Modifiers
        "CONTROL" | "CTRL" | "CONTROL_L" | "CTRL_L" => VK_CONTROL,
        "CONTROL_R" | "CTRL_R" => VK_CONTROL,
        "SHIFT" | "SHIFT_L" => VK_SHIFT,
        "SHIFT_R" => VK_SHIFT,
        "ALT" | "OPTION" | "ALT_L" | "OPTION_L" => VK_MENU,
        "ALT_R" | "OPTION_R" => VK_MENU,
        "WIN" | "WINDOWS" | "META" | "COMMAND" | "CMD" | "SUPER" | "OS" | "WIN_L"
        | "WINDOWS_L" | "META_L" | "COMMAND_L" | "CMD_L" | "SUPER_L" | "OS_L" => VK_LWIN,
        "WIN_R" | "WINDOWS_R" | "META_R" | "COMMAND_R" | "CMD_R" | "SUPER_R" | "OS_R" => VK_RWIN,
        // Editing / navigation
        "ENTER" | "RETURN" | "LINEFEED" => VK_RETURN,
        "KP_ENTER" | "NUMPAD_ENTER" | "NUMPADENTER" | "NUM_ENTER" | "NUMENTER" => VK_RETURN,
        "TAB" => VK_TAB,
        "CLEAR" => VK_CLEAR,
        "SPACE" => VK_SPACE,
        "ESC" | "ESCAPE" => VK_ESCAPE,
        "BACKSPACE" => VK_BACK,
        "DELETE" | "DEL" => VK_DELETE,
        "INSERT" | "INS" => VK_INSERT,
        "HOME" => VK_HOME,
        "BEGIN" => VK_HOME,
        "END" => VK_END,
        "PRIOR" | "PAGE_UP" | "PAGEUP" => VK_PRIOR,
        "NEXT" | "PAGEDOWN" | "PAGE_DOWN" => VK_NEXT,
        "UP" | "ARROWUP" => VK_UP,
        "DOWN" | "ARROWDOWN" => VK_DOWN,
        "LEFT" | "ARROWLEFT" => VK_LEFT,
        "RIGHT" | "ARROWRIGHT" => VK_RIGHT,
        "MENU" => VK_APPS,
        "HELP" => VK_HELP,
        "SELECT" => VK_SELECT,
        "PRINT" | "SYS_REQ" => VK_SNAPSHOT,
        "EXECUTE" => VK_EXECUTE,
        "CANCEL" | "BREAK" => VK_CANCEL,
        "MODE_SWITCH" | "SCRIPT_SWITCH" => VK_PAUSE,
        "PAUSE" => VK_PAUSE,
        "SCROLL_LOCK" => VK_SCROLL,
        "NUM_LOCK" => VK_NUMLOCK,
        "CAPS_LOCK" => VK_CAPITAL,
        "SHIFT_LOCK" => VK_CAPITAL,
        // Numpad
        "KP_DELETE" | "NUMPAD_DELETE" | "NUMPADDELETE" | "NUM_DELETE" | "NUMDELETE" => VK_DELETE,
        "KP_INSERT" | "NUMPAD_INSERT" => VK_INSERT,
        "PLUS" | "KP_ADD" | "KP_PLUS" | "NUMPAD_ADD" | "NUMPADADD" | "NUMPAD_PLUS"
        | "NUMPADPLUS" | "NUM_ADD" | "NUMADD" => VK_ADD,
        "EQUAL" | "EQUALS" | "KP_EQUAL" | "NUMPAD_EQUAL" | "NUMPADEQUAL" | "NUM_EQUAL"
        | "NUMEQUAL" => VK_OEM_PLUS,
        "MINUS" | "HYPHEN" | "KP_SUBTRACT" | "KP_MINUS" | "NUMPAD_SUBTRACT" | "NUMPADSUBTRACT"
        | "NUMPAD_MINUS" | "NUMPADMINUS" | "NUM_SUBTRACT" | "NUMSUBTRACT" => VK_SUBTRACT,
        "KP_MULTIPLY" | "KP_STAR" | "NUMPAD_MULTIPLY" | "NUMPADMULTIPLY" | "NUMPAD_STAR"
        | "NUMPADSTAR" | "NUM_MULTIPLY" | "NUMMULTIPLY" => VK_MULTIPLY,
        "KP_DIVIDE" | "KP_SLASH" | "NUMPAD_DIVIDE" | "NUMPADDIVIDE" | "NUMPAD_SLASH"
        | "NUMPADSLASH" | "NUM_DIVIDE" | "NUMDIVIDE" => VK_DIVIDE,
        "KP_DECIMAL" | "KP_PERIOD" | "KP_DOT" | "NUMPAD_DECIMAL" | "NUMPADDECIMAL"
        | "NUMPAD_PERIOD" | "NUMPADPERIOD" | "NUMPAD_DOT" | "NUMPADDOT" => VK_DECIMAL,
        "KP_SEPARATOR" | "NUMPAD_SEPARATOR" | "NUMPADSEPARATOR" => VK_SEPARATOR,
        "UNDERSCORE" => VK_OEM_MINUS,
        "COMMA" | "LESS" => VK_OEM_COMMA,
        "PERIOD" | "DOT" | "FULL_STOP" | "GREATER" => VK_OEM_PERIOD,
        "SLASH" | "FORWARD_SLASH" | "QUESTION" => VK_OEM_2,
        "SEMICOLON" | "COLON" => VK_OEM_1,
        "APOSTROPHE" | "QUOTE" | "SINGLE_QUOTE" | "DOUBLE_QUOTE" => VK_OEM_7,
        "GRAVE" | "BACKTICK" | "TILDE" => VK_OEM_3,
        "BRACKETLEFT" | "BRACKET_LEFT" | "LEFTBRACKET" | "LEFT_BRACKET" | "BRACELEFT"
        | "BRACE_LEFT" | "LEFTBRACE" | "LEFT_BRACE" => VK_OEM_4,
        "BRACKETRIGHT" | "BRACKET_RIGHT" | "RIGHTBRACKET" | "RIGHT_BRACKET" | "BRACERIGHT"
        | "BRACE_RIGHT" | "RIGHTBRACE" | "RIGHT_BRACE" => VK_OEM_6,
        "BACKSLASH" | "BACK_SLASH" | "BAR" | "PIPE" => VK_OEM_5,
        _ => {
            if let Some(rest) = name.strip_prefix("KP_").or_else(|| name.strip_prefix("NUMPAD_"))
                .or_else(|| name.strip_prefix("NUM_"))
            {
                if rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit() {
                    return Some(b'0' as u16 + (rest.as_bytes()[0] - b'0') as u16);
                }
            }
            if let Some(rest) = name.strip_prefix("NUMPAD") {
                if rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit() {
                    return Some(b'0' as u16 + (rest.as_bytes()[0] - b'0') as u16);
                }
            }
            if let Some(rest) = name.strip_prefix("NUM") {
                if rest.len() == 1 && rest.as_bytes()[0].is_ascii_digit() {
                    return Some(b'0' as u16 + (rest.as_bytes()[0] - b'0') as u16);
                }
            }
            let fkey = match name {
                "F1" => Some(VK_F1),
                "F2" => Some(VK_F2),
                "F3" => Some(VK_F3),
                "F4" => Some(VK_F4),
                "F5" => Some(VK_F5),
                "F6" => Some(VK_F6),
                "F7" => Some(VK_F7),
                "F8" => Some(VK_F8),
                "F9" => Some(VK_F9),
                "F10" => Some(VK_F10),
                "F11" => Some(VK_F11),
                "F12" => Some(VK_F12),
                "F13" => Some(VK_F13),
                "F14" => Some(VK_F14),
                "F15" => Some(VK_F15),
                "F16" => Some(VK_F16),
                "F17" => Some(VK_F17),
                "F18" => Some(VK_F18),
                "F19" => Some(VK_F19),
                "F20" => Some(VK_F20),
                _ => None,
            };
            return fkey.map(|v| v.0);
        }
    };
    Some(vk.0)
}

fn char_key(token: &str) -> Option<u16> {
    let mut chars = token.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match ch {
        'a'..='z' => Some((ch as u16) - (b'a' as u16) + b'A' as u16),
        'A'..='Z' => Some(ch as u16),
        '0'..='9' => Some(ch as u16),
        ';' => Some(VK_OEM_1.0),
        '/' => Some(VK_OEM_2.0),
        '`' => Some(VK_OEM_3.0),
        '[' => Some(VK_OEM_4.0),
        '\\' => Some(VK_OEM_5.0),
        ']' => Some(VK_OEM_6.0),
        '\'' => Some(VK_OEM_7.0),
        ',' => Some(VK_OEM_COMMA.0),
        '.' => Some(VK_OEM_PERIOD.0),
        '-' => Some(VK_OEM_MINUS.0),
        '=' => Some(VK_OEM_PLUS.0),
        ' ' => Some(VK_SPACE.0),
        _ => None,
    }
}

fn lookup(token: &str) -> Option<u16> {
    let upper = token.trim().to_uppercase();
    if upper.is_empty() {
        return None;
    }
    if let Some(vk) = named(&upper) {
        return Some(vk);
    }
    if let Some(rest) = upper.strip_prefix('_') {
        if let Some(vk) = named(rest) {
            return Some(vk);
        }
    }
    char_key(token.trim())
}

/// Parse `Control_L+Shift_L+period` style chords.
pub fn parse_chord(input: &str) -> Result<Chord, String> {
    let mut keys = Vec::new();
    for part in input.split('+') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match lookup(part) {
            Some(vk) => keys.push(vk),
            None => return Err(format!("unsupported key: {part}")),
        }
    }
    if keys.is_empty() {
        return Err("key is required".to_string());
    }
    Ok(Chord { keys })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chords() {
        let c = parse_chord("Control_L+Shift_L+period").unwrap();
        assert_eq!(c.keys, vec![VK_CONTROL.0, VK_SHIFT.0, VK_OEM_PERIOD.0]);
        let c = parse_chord("ctrl+a").unwrap();
        assert_eq!(c.keys, vec![VK_CONTROL.0, b'A' as u16]);
    }

    #[test]
    fn parses_numpad_and_aliases() {
        assert_eq!(parse_chord("KP_0").unwrap().keys, vec![b'0' as u16]);
        assert_eq!(parse_chord("Numpad_0").unwrap().keys, vec![b'0' as u16]);
        assert_eq!(parse_chord("Return").unwrap().keys, vec![VK_RETURN.0]);
        assert_eq!(parse_chord("greater").unwrap().keys, vec![VK_OEM_PERIOD.0]);
        assert_eq!(parse_chord("ArrowDown").unwrap().keys, vec![VK_DOWN.0]);
        assert_eq!(parse_chord("Down").unwrap().keys, vec![VK_DOWN.0]);
    }
}
