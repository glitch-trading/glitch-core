use glitch_num::Dec;

pub(crate) fn plain_decimal(text: &str, max_digits: usize, signed: bool) -> Option<Dec> {
    let magnitude = if signed {
        text.strip_prefix('-').unwrap_or(text)
    } else {
        text
    };
    let (whole, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
    if whole.is_empty()
        || whole.len() > max_digits
        || fraction.len() > max_digits
        || magnitude.ends_with('.')
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Dec::parse(text).ok()
}

#[cfg(test)]
#[path = "plain_decimal_test.rs"]
mod tests;
