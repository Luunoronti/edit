//! Chords: Shortcuts that consist of two keys pressed in sequence, e.g. Ctrl+K followed by Ctrl+D.
//!
//! Pressing the first key makes the editor wait for the second one (see `draw_handle_chord`).
//! To add a chord, add its action to [`ChordAction`] and its keys to [`chords`].

use edit::input::{InputKey, kbmod, vk};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ChordAction {
    FormatDocument,
}

struct Chord {
    keys: [InputKey; 2],
    /// How to show the first key to the user while we wait for the second one.
    prefix_label: &'static str,
    action: ChordAction,
}

fn chords() -> [Chord; 1] {
    [Chord {
        keys: [kbmod::CTRL | vk::K, kbmod::CTRL | vk::D],
        prefix_label: "Ctrl+K",
        action: ChordAction::FormatDocument,
    }]
}

/// Whether `key` is the first key of any chord.
pub fn is_chord_prefix(key: InputKey) -> bool {
    chords().iter().any(|chord| chord.keys[0] == key)
}

/// How to show the first key of a chord to the user.
pub fn chord_prefix_label(prefix: InputKey) -> &'static str {
    chords().iter().find(|chord| chord.keys[0] == prefix).map_or("", |chord| chord.prefix_label)
}

/// The action of the chord that consists of `prefix` followed by `key`, if there is one.
pub fn chord_action(prefix: InputKey, key: InputKey) -> Option<ChordAction> {
    chords().iter().find(|chord| chord.keys == [prefix, key]).map(|chord| chord.action)
}

/// The keys of the chord that triggers `action`, for showing them in menus.
pub fn chord_keys(action: ChordAction) -> [InputKey; 2] {
    chords().iter().find(|chord| chord.action == action).map(|chord| chord.keys).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chords() {
        let ctrl_k = kbmod::CTRL | vk::K;
        let ctrl_d = kbmod::CTRL | vk::D;

        assert!(is_chord_prefix(ctrl_k));
        assert!(!is_chord_prefix(ctrl_d));
        assert!(!is_chord_prefix(vk::K));

        assert!(chord_action(ctrl_k, ctrl_d) == Some(ChordAction::FormatDocument));
        // The modifiers of the second key matter, and so does the order.
        assert!(chord_action(ctrl_k, vk::D).is_none());
        assert!(chord_action(ctrl_d, ctrl_k).is_none());

        assert!(chord_keys(ChordAction::FormatDocument) == [ctrl_k, ctrl_d]);
        assert_eq!(chord_prefix_label(ctrl_k), "Ctrl+K");
    }
}
