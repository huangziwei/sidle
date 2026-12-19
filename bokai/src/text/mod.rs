//! Text services below the style and document layers: rules about characters and
//! words.

pub mod hyphenation;

use unicode_properties::{EmojiStatus, GeneralCategory, UnicodeEmoji, UnicodeGeneralCategory};

/// Whether `c` has no glyph of its own: a control character, a format
/// character (joiners, bidi controls, tag characters, …) or a variation
/// selector.
pub fn draws_nothing(c: char) -> bool {
    c.is_control()
        || matches!(c as u32, 0x180B..=0x180F | 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
        || c.general_category() == GeneralCategory::Format
}

/// Whether the grapheme cluster `cluster` is an emoji in emoji presentation:
/// a character whose default presentation is emoji, or a sequence that only
/// exists as emoji — VS16, a skin-tone modifier, a keycap, a ZWJ sequence, tag
/// characters. VS15 asks for text presentation and wins.
pub fn is_emoji_presentation(cluster: &str) -> bool {
    let Some(first) = cluster.chars().next() else {
        return false;
    };
    if cluster.contains('\u{FE0E}') {
        return false;
    }
    let sequence = cluster.chars().any(|c| {
        matches!(
            c as u32,
            0xFE0F | 0x20E3 | 0x1F3FB..=0x1F3FF | 0xE0020..=0xE007F
        )
    }) || (cluster.contains('\u{200D}') && first.is_emoji_char());
    sequence
        || matches!(
            first.emoji_status(),
            EmojiStatus::EmojiPresentation
                | EmojiStatus::EmojiPresentationAndModifierBase
                | EmojiStatus::EmojiPresentationAndEmojiComponent
                | EmojiStatus::EmojiPresentationAndModifierAndEmojiComponent
        )
}

/// Whether the grapheme cluster `cluster` is an emoji: in emoji presentation,
/// or holding an emoji character at U+1F000 or above, the planes of
/// pictographs.
pub fn is_emoji(cluster: &str) -> bool {
    is_emoji_presentation(cluster)
        || cluster
            .chars()
            .any(|c| c as u32 >= 0x1F000 && c.is_emoji_char())
}

/// Whether `c` is in a CJK ideograph, kana or Hangul block, or is a full/halfwidth
/// form.
pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF |
        0x3400..=0x4DBF |
        0x4E00..=0x9FFF |
        0xF900..=0xFAFF |
        0xFF00..=0xFFEF |
        0xAC00..=0xD7AF |
        0x20000..=0x2FA1F
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joiners_selectors_and_controls_draw_nothing() {
        for c in [
            '\u{200D}',
            '\u{200C}',
            '\u{FE0F}',
            '\u{E0067}',
            '\u{200B}',
            '\n',
        ] {
            assert!(draws_nothing(c), "{c:?}");
        }
        for c in ['a', ' ', '\u{0301}', '😀'] {
            assert!(!draws_nothing(c), "{c:?}");
        }
    }

    #[test]
    fn emoji_presentation_follows_selectors_and_sequences() {
        for cluster in [
            "😀",
            "✈\u{FE0F}",
            "👋🏽",
            "🏳\u{200D}🌈",
            "1\u{FE0F}\u{20E3}",
            "🇯🇵",
        ] {
            assert!(is_emoji_presentation(cluster), "{cluster:?}");
        }
        for cluster in ["✈", "♀", "1", "😀\u{FE0E}", "a", ""] {
            assert!(!is_emoji_presentation(cluster), "{cluster:?}");
        }
        assert!(is_emoji("🏳") && !is_emoji_presentation("🏳"));
        assert!(!is_emoji("✈") && !is_emoji("\u{1121C}"));
    }
}
