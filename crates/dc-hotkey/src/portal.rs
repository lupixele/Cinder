//! What the settings can say about keybinds that the desktop portal binds (Wayland): whether the desktop bound one, and
//! to which trigger. On X11, Windows and elsewhere no portal takes part and every function here says so.

use crate::matcher::{KEYBOARD_KEY, KEYBOARD_MODIFIER_KEY, Part};

/// What the desktop answered for one keybind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortalState {
    /// Whether the desktop bound the keybind.
    pub bound: bool,
    /// The trigger the desktop bound, in its own words (`Ctrl+Alt+M`, `Press <Control><Alt>m`), if it names one.
    pub trigger: Option<String>,
    /// Whether that is the recorded shortcut, where it can be told.
    pub matches: Option<bool>,
}

/// Whether the portal can be asked for the shortcut: keys only, exactly one of which is no modifier.
pub fn can_bind(shortcut: &[Part]) -> bool {
    let modifier = |code: u32| matches!(code, 16..=18 | 91 | 92 | 160..=165);
    shortcut
        .iter()
        .all(|part| matches!(part[0], KEYBOARD_KEY | KEYBOARD_MODIFIER_KEY))
        && shortcut.iter().filter(|part| !modifier(part[1])).count() == 1
}

/// A trigger as its modifiers (control, alt, shift, logo) and its key in lower case. `None` for words that are none of
/// the names desktops use in English, so a translated trigger is never taken for another one.
#[cfg(any(test, target_os = "linux"))]
fn parse_trigger(text: &str) -> Option<([bool; 4], String)> {
    let mut words: Vec<String> = text
        .split(|c: char| c.is_whitespace() || matches!(c, '+' | '<' | '>'))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    // GNOME writes "Press <Control>m".
    if words.len() > 1 && words[0] == "press" {
        words.remove(0);
    }
    let key = words.pop()?;
    let mut modifiers = [false; 4];
    for word in &words {
        let slot = match word.as_str() {
            "ctrl" | "control" | "primary" => 0,
            "alt" => 1,
            "shift" => 2,
            "logo" | "meta" | "super" => 3,
            _ => return None,
        };
        modifiers[slot] = true;
    }
    Some((modifiers, key))
}

/// Whether the environment is a Wayland session's. An app started for its X server may lack `WAYLAND_DISPLAY`.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn wayland_session(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    var("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
        || var("XDG_SESSION_TYPE").is_some_and(|value| value == "wayland")
}

/// The desktop entry of a copy no package installed, for the portal alone: no menu shows it. `None` for a path an entry
/// cannot hold.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn portable_entry(program: &str) -> Option<String> {
    if program.chars().any(char::is_control) {
        return None;
    }
    let mut quoted = String::with_capacity(program.len());
    for c in program.chars() {
        match c {
            // Escaped once for the quotes of `Exec`, and that backslash once more for the entry's own text.
            '"' | '`' | '$' => quoted.extend(["\\\\", c.encode_utf8(&mut [0; 4])]),
            '\\' => quoted.push_str("\\\\\\\\"),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    Some(format!(
        "[Desktop Entry]\nType=Application\nName=gravecord\nExec=\"{quoted}\"\nIcon=gravecord\nTerminal=false\n\
         NoDisplay=true\n"
    ))
}

/// Whether the trigger the desktop gives is the one it was asked for, `None` when that cannot be told: a key both write
/// the same way is the same, and only letters, digits and function keys are surely written in one way.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn same_trigger(asked: &str, given: &str) -> Option<bool> {
    let plain = |key: &str| {
        let mut chars = key.chars();
        match (chars.next(), chars.as_str()) {
            (Some(first), "") => first.is_ascii_alphanumeric(),
            (Some('f'), number) => number.parse::<u8>().is_ok(),
            _ => false,
        }
    };
    let (asked_modifiers, asked_key) = parse_trigger(asked)?;
    let (given_modifiers, given_key) = parse_trigger(given)?;
    if asked_key == given_key {
        return Some(asked_modifiers == given_modifiers);
    }
    (plain(&asked_key) && plain(&given_key)).then_some(false)
}

/// The keybinds a press of `id` is for. The desktop may keep the keys on a keybind of an earlier run, deleted and made
/// again since under another name; it then gives the new one none, and reports the old. Such a press is for the
/// keybind that has the same keys and no trigger of its own. `of` is a keybind's id and whether it has no trigger.
#[cfg(any(test, target_os = "linux"))]
pub(crate) fn pressed<'a, T>(
    id: &str,
    keybinds: &'a [T],
    of: impl Fn(&T) -> (String, bool),
) -> Vec<&'a T> {
    let own: Vec<&T> = keybinds.iter().filter(|bind| of(bind).0 == id).collect();
    if !own.is_empty() {
        return own;
    }
    let keys = |id: &str| id.split_once('.').map(|(_, keys)| keys.to_owned());
    let Some(wanted) = keys(id).filter(|keys| keys != "any") else {
        return Vec::new();
    };
    keybinds
        .iter()
        .filter(|bind| {
            let (id, without_trigger) = of(bind);
            without_trigger && keys(&id).as_deref() == Some(&*wanted)
        })
        .collect()
}

#[cfg(target_os = "linux")]
pub use crate::linux::{active, ask_again, missing, on_change, open_settings, settings_available};

/// Whether keybinds go through the desktop portal.
#[cfg(not(target_os = "linux"))]
pub fn active() -> bool {
    false
}

/// Whether the desktop has no portal to bind keybinds with.
#[cfg(not(target_os = "linux"))]
pub fn missing() -> bool {
    false
}

/// Asks for the portal again.
#[cfg(not(target_os = "linux"))]
pub fn ask_again() {}

/// Whether [`open_settings`] can open the desktop's own settings of the keybinds.
#[cfg(not(target_os = "linux"))]
pub fn settings_available() -> bool {
    false
}

/// Asks the desktop to show its settings of the keybinds.
#[cfg(not(target_os = "linux"))]
pub fn open_settings() {}

/// Calls `changed` whenever an answer of this module may have changed. The last caller stays.
#[cfg(not(target_os = "linux"))]
pub fn on_change(changed: impl Fn() + Send + Sync + 'static) {
    let _ = changed;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher::{GAMEPAD_BUTTON, MOUSE_BUTTON};

    #[test]
    fn the_portal_takes_one_key_with_any_modifiers() {
        let key = |code| [KEYBOARD_KEY, code, 1];
        assert!(can_bind(&[key(120)]));
        assert!(can_bind(&[
            key(162),
            [KEYBOARD_MODIFIER_KEY, 160, 1],
            key(77)
        ]));
        assert!(can_bind(&[key(93)]), "menu is a key of its own");
        assert!(!can_bind(&[key(165)]), "a lone modifier");
        assert!(!can_bind(&[key(65), key(66)]), "two keys");
        assert!(!can_bind(&[key(162), [MOUSE_BUTTON, 4, 1]]));
        assert!(!can_bind(&[[GAMEPAD_BUTTON, 1, 1]]));
        assert!(!can_bind(&[]));
    }

    #[test]
    fn a_press_under_an_older_name_reaches_the_keybind_with_its_keys() {
        let keybinds = [
            ("keybind-4.ALT+Insert".to_owned(), true),
            ("keybind-5.ALT+Home".to_owned(), false),
            ("keybind-6.any".to_owned(), true),
        ];
        let pressed = |id: &str| -> Vec<&str> {
            let found = pressed(id, &keybinds, Clone::clone);
            found.into_iter().map(|(id, _)| id.as_str()).collect()
        };
        assert_eq!(pressed("keybind-5.ALT+Home"), ["keybind-5.ALT+Home"]);
        assert_eq!(pressed("keybind-4.ALT+Insert"), ["keybind-4.ALT+Insert"]);
        assert_eq!(pressed("keybind-0.ALT+Insert"), ["keybind-4.ALT+Insert"]);
        assert!(pressed("keybind-0.ALT+Home").is_empty(), "it has its own");
        assert!(pressed("keybind-0.any").is_empty());
        assert!(pressed("keybind-0.CTRL+grave").is_empty());
        assert!(pressed("something").is_empty());
    }

    #[test]
    fn triggers_are_compared_as_desktops_write_them() {
        let asked = "CTRL+ALT+m";
        assert_eq!(same_trigger(asked, "Ctrl+Alt+M"), Some(true));
        assert_eq!(same_trigger(asked, "Alt+Ctrl+M"), Some(true));
        assert_eq!(same_trigger(asked, "Press <Control><Alt>m"), Some(true));
        assert_eq!(same_trigger(asked, "Ctrl+M"), Some(false));
        assert_eq!(same_trigger(asked, "Ctrl+Alt+N"), Some(false));
        assert_eq!(same_trigger(asked, "F9"), Some(false));
        assert_eq!(same_trigger("LOGO+space", "Meta+Space"), Some(true));
        assert_eq!(same_trigger("F9", "Press F9"), Some(true));
        // Names that differ between desktops, translations and several triggers say nothing.
        assert_eq!(same_trigger("grave", "`"), None);
        assert_eq!(same_trigger("KP_6", "Num+6"), None);
        assert_eq!(same_trigger(asked, "Strg+Alt+M"), None);
        assert_eq!(same_trigger(asked, "Ctrl+Alt+M, Ctrl+N"), None);
        assert_eq!(same_trigger(asked, "Ctrl++"), None);
        assert_eq!(same_trigger(asked, ""), None);
    }

    #[test]
    fn a_wayland_session_is_one_for_an_app_on_its_x_server_too() {
        let session = |set: &'static [(&str, &str)]| {
            wayland_session(|name| {
                let found = set.iter().find(|(known, _)| *known == name)?;
                Some(found.1.into())
            })
        };
        assert!(session(&[("WAYLAND_DISPLAY", "wayland-0")]));
        assert!(session(&[("DISPLAY", ":0"), ("XDG_SESSION_TYPE", "wayland")]));
        assert!(session(&[("WAYLAND_DISPLAY", ""), ("XDG_SESSION_TYPE", "wayland")]));
        assert!(!session(&[("DISPLAY", ":0"), ("XDG_SESSION_TYPE", "x11")]));
        assert!(!session(&[("DISPLAY", ":0")]));
    }

    #[test]
    fn a_portable_copy_gets_an_entry_no_menu_shows() {
        let entry = portable_entry("/home/a b/gravecord.AppImage").unwrap();
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.contains("\nExec=\"/home/a b/gravecord.AppImage\"\n"));
        assert!(entry.contains("\nNoDisplay=true\n"));
        let odd = portable_entry(r#"/a$b"c\d%e"#).unwrap();
        assert!(odd.contains(r#"Exec="/a\\$b\\"c\\\\d%%e""#), "{odd}");
        assert_eq!(portable_entry("/a\nb"), None);
    }
}
