//! 用于报错、消息与终端输出的文本：按字符或字节限长，以及无论多小都保留首几位有效数字的金额。

/// `text` 的前 `max_chars` 个字符，有内容被省略时后面加 "..."。
pub fn clip(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((index, _)) => format!("{}...", &text[..index]),
        None => text.to_string(),
    }
}

/// `text` 在 `max_bytes` 以内、结束于字符边界的最长前缀。
pub fn prefix_within(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// `text` 不超过 `max_bytes` 时原样返回，否则取不超过它、结束于字符边界的最长前缀，后面加上 `note`
/// 根据保留的字节数与总字节数给出的说明。
pub fn prefix_noted(text: &str, max_bytes: usize, note: impl FnOnce(usize, usize) -> String) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let kept = prefix_within(text, max_bytes);
    format!("{kept}{}", note(kept.len(), text.len()))
}

/// 保留四位小数的 `value`；小于千分之一的值再多保留几位，直到显示出前两位有效数字，最多八位。
/// 成本就是一例：向低价模型发一次请求约花万分之一美元，四位小数会显示为零。
pub fn amount(value: f64) -> String {
    let mut decimals = 4;
    // 以显示的最后一位小数为单位的值。
    let mut shown = value * 10_000.0;
    while value > 0.0 && shown < 10.0 && decimals < MAX_AMOUNT_DECIMALS {
        shown *= 10.0;
        decimals += 1;
    }
    format!("{value:.decimals$}")
}

/// [`amount`] 最多显示的小数位数。
const MAX_AMOUNT_DECIMALS: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_counts_characters_and_marks_what_it_leaves_out() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("界面ab", 2), "界面...");
    }

    #[test]
    fn a_prefix_never_splits_a_character() {
        assert_eq!(prefix_within("abc", 10), "abc");
        // "界" 占三个字节：四个字节只放得下一个，而不是一个加三分之一。
        assert_eq!(prefix_within("界界", 4), "界");
        assert_eq!(prefix_within("界", 2), "");
    }

    #[test]
    fn a_noted_prefix_keeps_short_text_whole_and_notes_a_cut_with_its_counts() {
        let note = |kept: usize, total: usize| format!(" [cut at {kept} of {total} bytes]");
        assert_eq!(prefix_noted("short", 10, note), "short");
        assert_eq!(prefix_noted("ab中cd", 3, note), "ab [cut at 2 of 7 bytes]");
    }

    #[test]
    fn an_amount_below_a_thousandth_keeps_its_first_two_digits() {
        // 按每百万输入 token 0.10 美元计价，向模型发的一次请求。
        assert_eq!(amount(0.000_101_1), "0.00010");
        assert_eq!(amount(0.000_059_6), "0.000060");
        assert_eq!(amount(0.000_000_000_001), "0.00000000");
        assert_eq!(amount(0.0), "0.0000");
        // 千分之一及以上：四位小数。
        assert_eq!(amount(0.001), "0.0010");
        assert_eq!(amount(0.0123), "0.0123");
        assert_eq!(amount(1.5), "1.5000");
    }
}
