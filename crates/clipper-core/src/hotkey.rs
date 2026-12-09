use crate::error::{ClipperError, Result};

/// Modifier keys for a global hotkey.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HotkeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

/// Primary trigger key supported in global hotkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyCode {
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    Letter(char),
    Digit(u8),
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Pause,
    ScrollLock,
    PrintScreen,
}

/// Parsed representation of a hotkey string such as `"Alt+F10"` or `"Ctrl+Shift+S"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub modifiers: HotkeyModifiers,
    pub code: HotkeyCode,
}

impl ParsedHotkey {
    /// Parses a `+`-separated hotkey string case-insensitively.
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(ClipperError::ConfigValidation {
                field: "hotkey",
                message: "hotkey cannot be empty".to_string(),
            });
        }

        let mut modifiers = HotkeyModifiers::default();
        let mut code: Option<HotkeyCode> = None;

        for raw_token in trimmed.split('+') {
            let token = raw_token.trim();
            if token.is_empty() {
                return Err(ClipperError::ConfigValidation {
                    field: "hotkey",
                    message: format!("empty token in hotkey `{input}`"),
                });
            }

            let upper = token.to_ascii_uppercase();
            match upper.as_str() {
                "CTRL" | "CONTROL" => modifiers.ctrl = true,
                "ALT" => modifiers.alt = true,
                "SHIFT" => modifiers.shift = true,
                "WIN" | "SUPER" | "META" | "CMD" => modifiers.meta = true,
                _ => {
                    if code.is_some() {
                        return Err(ClipperError::ConfigValidation {
                            field: "hotkey",
                            message: format!("multiple primary keys in hotkey `{input}`"),
                        });
                    }
                    code = Some(parse_key_code(&upper).ok_or_else(|| {
                        ClipperError::ConfigValidation {
                            field: "hotkey",
                            message: format!("unsupported key `{token}` in hotkey `{input}`"),
                        }
                    })?);
                }
            }
        }

        let code = code.ok_or_else(|| ClipperError::ConfigValidation {
            field: "hotkey",
            message: format!("missing primary key in hotkey `{input}`"),
        })?;

        Ok(Self { modifiers, code })
    }

    /// Formats the parsed hotkey into a canonical `+`-separated string (e.g. `"Ctrl+Shift+S"`, `"F10"`).
    pub fn to_display_string(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.modifiers.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.modifiers.alt {
            parts.push("Alt".to_string());
        }
        if self.modifiers.shift {
            parts.push("Shift".to_string());
        }
        if self.modifiers.meta {
            parts.push("Win".to_string());
        }
        let key_str = match self.code {
            HotkeyCode::F1 => "F1".to_string(),
            HotkeyCode::F2 => "F2".to_string(),
            HotkeyCode::F3 => "F3".to_string(),
            HotkeyCode::F4 => "F4".to_string(),
            HotkeyCode::F5 => "F5".to_string(),
            HotkeyCode::F6 => "F6".to_string(),
            HotkeyCode::F7 => "F7".to_string(),
            HotkeyCode::F8 => "F8".to_string(),
            HotkeyCode::F9 => "F9".to_string(),
            HotkeyCode::F10 => "F10".to_string(),
            HotkeyCode::F11 => "F11".to_string(),
            HotkeyCode::F12 => "F12".to_string(),
            HotkeyCode::Letter(c) => c.to_ascii_uppercase().to_string(),
            HotkeyCode::Digit(d) => d.to_string(),
            HotkeyCode::Insert => "Insert".to_string(),
            HotkeyCode::Home => "Home".to_string(),
            HotkeyCode::End => "End".to_string(),
            HotkeyCode::PageUp => "PageUp".to_string(),
            HotkeyCode::PageDown => "PageDown".to_string(),
            HotkeyCode::Pause => "Pause".to_string(),
            HotkeyCode::ScrollLock => "ScrollLock".to_string(),
            HotkeyCode::PrintScreen => "PrintScreen".to_string(),
        };
        parts.push(key_str);
        parts.join("+")
    }
}

impl std::fmt::Display for ParsedHotkey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_display_string())
    }
}

fn parse_key_code(upper: &str) -> Option<HotkeyCode> {
    match upper {
        "F1" => Some(HotkeyCode::F1),
        "F2" => Some(HotkeyCode::F2),
        "F3" => Some(HotkeyCode::F3),
        "F4" => Some(HotkeyCode::F4),
        "F5" => Some(HotkeyCode::F5),
        "F6" => Some(HotkeyCode::F6),
        "F7" => Some(HotkeyCode::F7),
        "F8" => Some(HotkeyCode::F8),
        "F9" => Some(HotkeyCode::F9),
        "F10" => Some(HotkeyCode::F10),
        "F11" => Some(HotkeyCode::F11),
        "F12" => Some(HotkeyCode::F12),
        "INSERT" | "INS" => Some(HotkeyCode::Insert),
        "HOME" => Some(HotkeyCode::Home),
        "END" => Some(HotkeyCode::End),
        "PAGEUP" | "PGUP" => Some(HotkeyCode::PageUp),
        "PAGEDOWN" | "PGDN" => Some(HotkeyCode::PageDown),
        "PAUSE" => Some(HotkeyCode::Pause),
        "SCROLLLOCK" => Some(HotkeyCode::ScrollLock),
        "PRINTSCREEN" | "PRTSC" => Some(HotkeyCode::PrintScreen),
        _ if upper.len() == 1 => {
            let ch = upper.chars().next()?;
            if ch.is_ascii_uppercase() {
                Some(HotkeyCode::Letter(ch))
            } else if ch.is_ascii_digit() {
                Some(HotkeyCode::Digit(ch as u8 - b'0'))
            } else {
                None
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_hotkeys_case_insensitively() {
        let alt_f10 = ParsedHotkey::parse("Alt+F10").expect("Alt+F10");
        assert!(alt_f10.modifiers.alt);
        assert!(!alt_f10.modifiers.ctrl);
        assert_eq!(alt_f10.code, HotkeyCode::F10);

        let ctrl_shift_s = ParsedHotkey::parse(" ctrl + shift + s ").expect("Ctrl+Shift+S");
        assert!(ctrl_shift_s.modifiers.ctrl);
        assert!(ctrl_shift_s.modifiers.shift);
        assert_eq!(ctrl_shift_s.code, HotkeyCode::Letter('S'));

        let f9 = ParsedHotkey::parse("f9").expect("F9");
        assert_eq!(f9.modifiers, HotkeyModifiers::default());
        assert_eq!(f9.code, HotkeyCode::F9);

        let digit = ParsedHotkey::parse("Ctrl+Alt+1").expect("Ctrl+Alt+1");
        assert!(digit.modifiers.ctrl && digit.modifiers.alt);
        assert_eq!(digit.code, HotkeyCode::Digit(1));
    }

    #[test]
    fn rejects_invalid_hotkey_strings() {
        assert!(ParsedHotkey::parse("").is_err());
        assert!(ParsedHotkey::parse("Ctrl+Alt").is_err());
        assert!(ParsedHotkey::parse("Alt+F10+F11").is_err());
        assert!(ParsedHotkey::parse("Alt+UnknownKey").is_err());
        assert!(ParsedHotkey::parse("Alt+").is_err());
    }

    #[test]
    fn formats_canonical_display_string_and_round_trips() {
        for (raw, expected) in [
            ("f10", "F10"),
            ("alt+f10", "Alt+F10"),
            (" ctrl + shift + s ", "Ctrl+Shift+S"),
            ("shift+ctrl+alt+1", "Ctrl+Alt+Shift+1"),
            ("win+prtsc", "Win+PrintScreen"),
            ("pgdn", "PageDown"),
        ] {
            let parsed = ParsedHotkey::parse(raw).expect(raw);
            let formatted = parsed.to_display_string();
            assert_eq!(formatted, expected);
            assert_eq!(ParsedHotkey::parse(&formatted).expect("round-trip"), parsed);
        }
    }
}
