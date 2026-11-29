//! Shared slug helper used for camera ids and control ids.
//!
//! Three modules used to carry near-identical copies of this logic with subtly
//! different fallbacks and length limits; keeping one implementation avoids
//! ids that drift between the config file, the dashboard and the tray.

/// Longest slug produced by [`slugify`] when the caller has no specific limit.
pub const DEFAULT_MAX_LEN: usize = 64;

/// Lowercases ASCII letters, collapses every other run of characters into a
/// single dash, trims dashes and truncates the result to `max_len` bytes.
///
/// `fallback` is returned when the input contains no usable character. Only
/// ASCII alphanumerics survive, so truncation can never split a character.
#[must_use]
pub fn slugify_limited(value: &str, max_len: usize, fallback: &str) -> String {
    let mut slug = String::with_capacity(value.len().min(max_len));
    let mut last_was_dash = false;

    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            if slug.len() >= max_len {
                break;
            }
            slug.push(character.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash && !slug.is_empty() {
            if slug.len() >= max_len {
                break;
            }
            slug.push('-');
            last_was_dash = true;
        }
    }

    while slug.ends_with('-') {
        slug.pop();
    }

    if slug.is_empty() {
        // The fallback is trusted internal text (never device-provided), but
        // keep it inside the requested limit anyway.
        fallback.chars().take(max_len).collect()
    } else {
        slug
    }
}

/// Slug with [`DEFAULT_MAX_LEN`] and an empty fallback.
#[must_use]
pub fn slugify(value: &str) -> String {
    slugify_limited(value, DEFAULT_MAX_LEN, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_ascii_and_collapses_separators() {
        assert_eq!(
            slugify("White Balance Temperature"),
            "white-balance-temperature"
        );
        assert_eq!(slugify("LED1 Mode"), "led1-mode");
        assert_eq!(slugify("a---b"), "a-b");
    }

    #[test]
    fn non_ascii_is_treated_as_a_separator() {
        assert_eq!(slugify("Câmera USB (frontal)"), "c-mera-usb-frontal");
    }

    #[test]
    fn respects_the_limit() {
        assert_eq!(slugify_limited("abcdefghij", 4, "x"), "abcd");
        // The cut never leaves a trailing dash.
        assert_eq!(slugify_limited("abc def", 3, "x"), "abc");
    }

    #[test]
    fn falls_back_when_empty() {
        assert_eq!(slugify(""), "");
        assert_eq!(slugify_limited("!!!", 8, "control"), "control");
    }
}
