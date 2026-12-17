//! Key names of `keypress` and pointer `keys` mapped to CDP key events.
//!
//! Names are matched case-insensitively. The table follows the names the computer tool's models use (`ctrl`, `cmd`,
//! `esc`, `arrowdown`, `space`, ...) and the DOM `key` values; a single character is itself.

/// One key as `Input.dispatchKeyEvent` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DomKey {
    /// The DOM `key` value.
    pub(crate) key: String,
    /// The DOM `code` value; empty when the key has no fixed position.
    pub(crate) code: String,
    pub(crate) key_code: u32,
    /// The text the key inserts, when it inserts any.
    pub(crate) text: Option<String>,
    /// The modifier bit this key holds (Alt 1, Ctrl 2, Meta 4, Shift 8), or 0.
    pub(crate) modifier: u32,
}

pub(crate) const ALT: u32 = 1;
pub(crate) const CTRL: u32 = 2;
pub(crate) const META: u32 = 4;
pub(crate) const SHIFT: u32 = 8;

impl DomKey {
    /// The key as typed with Shift held: an ASCII letter becomes its capital.
    pub(crate) fn shift(&mut self) {
        if self.key.len() == 1 && self.key.chars().all(|ch| ch.is_ascii_lowercase()) {
            self.key.make_ascii_uppercase();
            if let Some(text) = &mut self.text {
                text.make_ascii_uppercase();
            }
        }
    }
}

/// The key a name denotes, or `None` for a name this table does not know.
pub(crate) fn resolve(name: &str) -> Option<DomKey> {
    let mut chars = name.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Some(character(ch));
    }
    let lower = name.to_ascii_lowercase();
    let named = |key: &str, code: &str, key_code: u32, text: Option<&str>, modifier: u32| DomKey {
        key: key.to_owned(),
        code: code.to_owned(),
        key_code,
        text: text.map(str::to_owned),
        modifier,
    };
    Some(match lower.as_str() {
        "enter" | "return" => named("Enter", "Enter", 13, Some("\r"), 0),
        "tab" => named("Tab", "Tab", 9, None, 0),
        "backspace" => named("Backspace", "Backspace", 8, None, 0),
        "esc" | "escape" => named("Escape", "Escape", 27, None, 0),
        "delete" | "del" => named("Delete", "Delete", 46, None, 0),
        "insert" => named("Insert", "Insert", 45, None, 0),
        "space" | "spacebar" => named(" ", "Space", 32, Some(" "), 0),
        "home" => named("Home", "Home", 36, None, 0),
        "end" => named("End", "End", 35, None, 0),
        "pageup" => named("PageUp", "PageUp", 33, None, 0),
        "pagedown" => named("PageDown", "PageDown", 34, None, 0),
        "arrowleft" | "left" => named("ArrowLeft", "ArrowLeft", 37, None, 0),
        "arrowup" | "up" => named("ArrowUp", "ArrowUp", 38, None, 0),
        "arrowright" | "right" => named("ArrowRight", "ArrowRight", 39, None, 0),
        "arrowdown" | "down" => named("ArrowDown", "ArrowDown", 40, None, 0),
        "capslock" => named("CapsLock", "CapsLock", 20, None, 0),
        "shift" => named("Shift", "ShiftLeft", 16, None, SHIFT),
        "ctrl" | "control" => named("Control", "ControlLeft", 17, None, CTRL),
        "alt" | "option" => named("Alt", "AltLeft", 18, None, ALT),
        "meta" | "cmd" | "command" | "super" | "win" => named("Meta", "MetaLeft", 91, None, META),
        function if function.len() <= 3 && function.starts_with('f') => {
            let number: u32 = function[1..].parse().ok().filter(|number| (1..=12).contains(number))?;
            let key = format!("F{number}");
            DomKey {
                code: key.clone(),
                key,
                key_code: 111 + number,
                text: None,
                modifier: 0,
            }
        }
        _ => return None,
    })
}

fn character(ch: char) -> DomKey {
    let (code, key_code) = if ch.is_ascii_alphabetic() {
        let upper = ch.to_ascii_uppercase();
        (format!("Key{upper}"), u32::from(upper))
    } else if ch.is_ascii_digit() {
        (format!("Digit{ch}"), u32::from(ch))
    } else if ch == ' ' {
        ("Space".to_owned(), 32)
    } else {
        (String::new(), 0)
    };
    DomKey {
        key: ch.to_string(),
        code,
        key_code,
        text: Some(ch.to_string()),
        modifier: 0,
    }
}

/// The modifier bits held by pointer `keys`; unknown and non-modifier names are reported.
///
/// # Errors
/// The first name that is not a modifier key.
pub(crate) fn modifiers(keys: Option<&[String]>) -> Result<u32, String> {
    keys.unwrap_or_default()
        .iter()
        .try_fold(0, |held, name| match resolve(name) {
            Some(key) if key.modifier != 0 => Ok(held | key.modifier),
            _ => Err(name.clone()),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_resolve_case_insensitively_to_dom_keys() {
        assert_eq!(resolve("ENTER").unwrap().key_code, 13);
        assert_eq!(resolve("Ctrl").unwrap().modifier, CTRL);
        assert_eq!(resolve("cmd").unwrap().key, "Meta");
        assert_eq!(resolve("esc").unwrap().key, "Escape");
        assert_eq!(resolve("ArrowDown").unwrap().key_code, 40);
        assert_eq!(resolve("f5").unwrap().key, "F5");
        assert!(resolve("f13").is_none());
        assert!(resolve("hyper").is_none());
        let a = resolve("a").unwrap();
        assert_eq!(
            (a.code.as_str(), a.key_code, a.text.as_deref()),
            ("KeyA", 65, Some("a"))
        );
        assert_eq!(resolve("7").unwrap().code, "Digit7");
        assert_eq!(resolve("/").unwrap().text.as_deref(), Some("/"));
    }

    #[test]
    fn shift_capitalizes_a_letter() {
        let mut key = resolve("a").unwrap();
        key.shift();
        assert_eq!(
            (key.key.as_str(), key.text.as_deref(), key.code.as_str()),
            ("A", Some("A"), "KeyA")
        );
        let mut slash = resolve("/").unwrap();
        slash.shift();
        assert_eq!(slash.key, "/");
    }

    #[test]
    fn pointer_keys_must_be_modifiers() {
        assert_eq!(modifiers(None), Ok(0));
        assert_eq!(
            modifiers(Some(&["shift".to_owned(), "CTRL".to_owned()])),
            Ok(SHIFT | CTRL)
        );
        assert_eq!(modifiers(Some(&["a".to_owned()])), Err("a".to_owned()));
    }
}
