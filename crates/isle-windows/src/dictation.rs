// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian

//! Dictation, as LocalFlow does it: hold a key, speak, let go, and the words are typed where the cursor is; the key
//! with Space keeps listening hands-free until pressed again. Speech is turned into text on this computer (NVIDIA's
//! Parakeet through sherpa-onnx, win/dictation.rs); nothing leaves it. Here: which keys, and the words tidied.

use std::sync::LazyLock;

use regex::Regex;

/// The keys that start dictation, each group any of its keys (virtual-key codes): Ctrl + Windows (the default),
/// Right Ctrl or Right Alt.
pub fn hold_keys(key: &str) -> Vec<Vec<u16>> {
    match key {
        "right-ctrl" => vec![vec![0xA3]],
        "right-alt" => vec![vec![0xA5]],
        _ => vec![vec![0x11], vec![0x5B, 0x5C]],
    }
}

/// The hold keys with Space: hands-free.
pub fn toggle_keys(key: &str) -> Vec<Vec<u16>> {
    let mut keys = hold_keys(key);
    keys.push(vec![0x20]);
    keys
}

/// Left and right modifiers also light up their generic code (Right Ctrl, Ctrl).
const GENERIC: [(u16, u16); 6] = [
    (0xA0, 0x10),
    (0xA1, 0x10),
    (0xA2, 0x11),
    (0xA3, 0x11),
    (0xA4, 0x12),
    (0xA5, 0x12),
];

/// The keys of the combos: any other held means a shortcut, not dictation. Each side's code comes with its
/// generic one and a generic one (Ctrl) with both sides' (Left Ctrl, Right Ctrl), as Windows sets both; Right Alt
/// with Left Ctrl, which Windows presses with it where Right Alt is AltGr.
pub fn allowed(combos: &[&[Vec<u16>]]) -> Vec<u16> {
    let mut allowed = Vec::new();
    for groups in combos {
        for &vk in groups.iter().flatten() {
            allowed.push(vk);
            for &(specific, generic) in &GENERIC {
                if specific == vk {
                    allowed.push(generic);
                }
                if generic == vk {
                    allowed.push(specific);
                }
            }
            if vk == 0xA5 {
                allowed.extend([0xA2, 0x11]);
            }
        }
    }
    allowed
}

/// Whether the hold keys take the Windows key (which opens Start when let go alone).
pub fn has_windows_key(groups: &[Vec<u16>]) -> bool {
    groups.iter().flatten().any(|&vk| vk == 0x5B)
}

/// Spoken commands, written.
const REPLACEMENTS: [(&str, &str); 2] = [("new paragraph", "\n\n"), ("new line", "\n")];

/// Raw speech to typed text (LocalFlow's cleanup.py rules): fillers out, spoken commands written, spaces tidied,
/// each sentence capitalised.
pub fn clean(text: &str, fillers: bool) -> String {
    static FILLERS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(^|[^\w'])(?:um+|uh+|erm+|uhm+|hmm+)\b[,.]?\s*").unwrap()
    });
    // Parakeet sometimes writes a spoken "uh" as a lone "U" mid-sentence ("on Friday U after lunch").
    static LONE_U: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(\w),?\s+[Uu],?(\s+[a-z])").unwrap());
    static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").unwrap());
    static SPACE_AT_BREAK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[ \t]*\n[ \t]*").unwrap());
    static SENTENCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(^|\n|[.!?]\s+)([a-z])").unwrap());
    static ABBREVIATION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:\b\w\.|\b(?:Dr|Mr|Mrs|Ms|vs|etc|approx)\.)$").unwrap());

    let mut text = text.to_owned();
    if fillers {
        text = FILLERS.replace_all(&text, "$1").into_owned();
        text = LONE_U.replace_all(&text, "$1$2").into_owned();
    }
    for (spoken, written) in REPLACEMENTS {
        // Commands often come with punctuation around them ("New line."): it goes too.
        let pattern = Regex::new(&format!(
            r"(?i)[,.]?\s*\b{}\b[,.]?\s*",
            regex::escape(spoken)
        ))
        .unwrap();
        text = pattern
            .replace_all(&text, regex::NoExpand(written))
            .into_owned();
    }
    text = SPACES.replace_all(&text, " ").into_owned();
    text = SPACE_AT_BREAK.replace_all(&text, "\n").into_owned();
    let text = text.trim().to_owned();
    SENTENCE
        .replace_all(&text, |caps: &regex::Captures| {
            let whole = caps.get(0).unwrap();
            let before = text[..whole.start() + caps[1].len().min(1)].trim_end();
            if !caps[1].is_empty() && ABBREVIATION.is_match(before) {
                return whole.as_str().to_owned();
            }
            format!("{}{}", &caps[1], caps[2].to_uppercase())
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::{allowed, clean, has_windows_key, hold_keys, toggle_keys};

    #[test]
    fn each_side_of_a_held_key_is_part_of_it() {
        let both = |key: &str| allowed(&[&hold_keys(key), &toggle_keys(key)]);
        // Ctrl + Windows held with either Ctrl.
        for vk in [0x11, 0xA2, 0xA3, 0x5B, 0x5C, 0x20] {
            assert!(both("ctrl-win").contains(&vk), "{vk:#x}");
        }
        // Right Alt as AltGr, with the Left Ctrl Windows adds.
        assert!(both("right-alt").contains(&0xA2));
        // Shift is still another key.
        assert!(!both("ctrl-win").contains(&0xA0));
        assert!(has_windows_key(&hold_keys("ctrl-win")));
        assert!(!has_windows_key(&hold_keys("right-ctrl")));
    }

    #[test]
    fn fillers_and_commands_are_cleaned() {
        assert_eq!(
            clean("um, so I think uh we should go", true),
            "So I think we should go"
        );
        assert_eq!(
            clean("first point. new line. second point", true),
            "First point\nSecond point"
        );
        assert_eq!(clean("hello new paragraph world", true), "Hello\n\nWorld");
        assert_eq!(
            clean("on Friday U after lunch", true),
            "On Friday after lunch"
        );
        assert_eq!(
            clean("we met Dr. smith. then left", true),
            "We met Dr. smith. Then left"
        );
        assert_eq!(
            clean("I live in the U.S. now", true),
            "I live in the U.S. now"
        );
        assert_eq!(clean("hmm", true), "");
        // What Parakeet heard in LocalFlow's sample recording.
        assert_eq!(
            clean(
                "Um, hey team, the build is green New line Let us ship the release on Friday U after lunch",
                true
            ),
            "Hey team, the build is green\nLet us ship the release on Friday after lunch"
        );
    }
}
