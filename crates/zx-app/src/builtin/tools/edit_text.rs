//! `edit_file` 的确切文本替换，带宽松的回退（pi: coding-agent/src/core/tools/edit-diff.ts）。

use serde::Deserialize;

/// 模型要求的一处替换。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Edit {
    pub old_text: String,
    pub new_text: String,
}

/// 字节顺序标记，模型从来不写它：匹配时先把它放在一边。
const BOM: char = '\u{feff}';

/// 去掉开头字节顺序标记的 `text`，以及那个标记（如果有）。
pub(super) fn split_bom(text: &str) -> (&str, &str) {
    match text.strip_prefix(BOM) {
        Some(rest) => (&text[..BOM.len_utf8()], rest),
        None => ("", text),
    }
}

/// 把每个 `\r\n` 换成 `\n` 后的 `text`。单独的 `\r` 不是行尾，保持不变，这样结果的各行与 `text`
/// 的各行一一对应。
pub(super) fn lf_endings(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// 两段文本不能精确匹配时用来比较的形式：去掉每行末尾的空白，把排版用的引号、破折号与空格换成 ASCII
/// 形式。与 pi 不同，不做 Unicode NFKC 规范化：标准库没有这个功能。行数保持不变。
fn tolerant(text: &str) -> String {
    let trimmed: Vec<&str> = text.split('\n').map(str::trim_end).collect();
    trimmed
        .join("\n")
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => '\'',
            '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{00a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            other => other,
        })
        .collect()
}

/// 一处匹配到的替换：被匹配文本中从 `start` 开始的 `len` 个字节。
struct Replacement<'a> {
    edit: usize,
    start: usize,
    len: usize,
    new_text: &'a str,
}

/// `old` 在 `content` 中的位置：精确匹配，否则按其宽松形式 `tolerant_old` 匹配，这时 `content`
/// 必须已经是宽松形式。
fn find(content: &str, old: &str, tolerant_old: &str) -> Option<(usize, usize)> {
    if let Some(start) = content.find(old) {
        return Some((start, old.len()));
    }
    content.find(tolerant_old).map(|start| (start, tolerant_old.len()))
}

/// 在错误中称呼一个编辑：只有一个编辑时用 `single`，例如 pi 的 "the text"，否则用它在 `edits`
/// 中的位置。
fn which(index: usize, total: usize, single: &str) -> String {
    if total == 1 {
        single.to_string()
    } else {
        format!("edits[{index}]")
    }
}

/// 不带编辑的 edit_file 调用所报的错误。
pub(super) const NO_EDITS: &str = "edits must contain at least one replacement";

/// 把 `edits` 应用到不含字节顺序标记的 `text`；以 `\r\n` 结尾的行按以 `\n` 结尾来匹配，
/// 并保留原来的行尾。每个编辑都对照原始内容匹配，必须恰好匹配一次，且不能与其他编辑重叠（pi:
/// `applyEditsToNormalizedContent`）。只要有一个编辑只能按宽松形式匹配，所有编辑都按宽松形式匹配；
/// 这时替换涉及的行按宽松形式写出，其他每一行保留原始字节。错误会告诉模型如何修正调用。
pub(super) fn apply_edits(text: &str, edits: &[Edit], path: &str) -> Result<String, String> {
    if edits.is_empty() {
        return Err(NO_EDITS.into());
    }
    // 按 `\n` 行尾匹配，与模型的写法一致；写回时用每行原有的行尾。
    let content = lf_endings(text);
    let content = content.as_str();
    let edits: Vec<Edit> = edits
        .iter()
        .map(|edit| Edit {
            old_text: lf_endings(&edit.old_text),
            new_text: lf_endings(&edit.new_text),
        })
        .collect();
    let total = edits.len();
    let tolerant_old: Vec<String> = edits.iter().map(|edit| tolerant(&edit.old_text)).collect();
    for (index, (edit, tolerant_old)) in edits.iter().zip(&tolerant_old).enumerate() {
        if edit.old_text.is_empty() {
            return Err(format!(
                "{} has an empty oldText in {path}",
                which(index, total, "the edit")
            ));
        }
        // 在用于比较的形式下为空：它会处处匹配，又哪里都不算匹配。
        if tolerant_old.is_empty() {
            return Err(format!(
                "{} has an oldText of only spaces in {path}; include the text beside them, which says where to edit",
                which(index, total, "the edit")
            ));
        }
    }
    let tolerant_content = tolerant(content);
    let needs_tolerance = edits.iter().zip(&tolerant_old).any(|(edit, tolerant_old)| {
        !content.contains(&edit.old_text) && tolerant_content.contains(tolerant_old.as_str())
    });
    let base = if needs_tolerance {
        tolerant_content.as_str()
    } else {
        content
    };
    let replacements = locate(&edits, &tolerant_old, base, path)?;
    check_overlaps(&replacements, path)?;
    let changed = replace_touched_lines(text, base, &replacements);
    if changed == text {
        return Err(format!(
            "no changes made to {path}: the replacement produced identical content"
        ));
    }
    Ok(changed)
}

/// `edits` 中每一个在 `base` 中匹配的位置，按位置排序；`tolerant_old` 存放每个 oldText 的宽松形式。
/// 错误指出没有找到的编辑，或找到不止一次的编辑。
fn locate<'a>(
    edits: &'a [Edit],
    tolerant_old: &[String],
    base: &str,
    path: &str,
) -> Result<Vec<Replacement<'a>>, String> {
    let total = edits.len();
    let mut replacements = Vec::with_capacity(total);
    for (index, (edit, tolerant_old)) in edits.iter().zip(tolerant_old).enumerate() {
        let Some((start, len)) = find(base, &edit.old_text, tolerant_old) else {
            return Err(format!(
                "could not find {} in {path}; oldText must match the file exactly, including whitespace and line breaks",
                which(index, total, "the text")
            ));
        };
        let occurrences = occurrences(base, &base[start..start + len]);
        if occurrences > 1 {
            return Err(format!(
                "found {occurrences} occurrences of {} in {path}; oldText must be unique, so include more of the surrounding text",
                which(index, total, "the text")
            ));
        }
        replacements.push(Replacement {
            edit: index,
            start,
            len,
            new_text: &edit.new_text,
        });
    }
    replacements.sort_by_key(|replacement| replacement.start);
    Ok(replacements)
}

/// `needle` 在 `haystack` 中出现的次数，相互重叠的出现也计入：`str::matches` 会跳过它们，
/// 而这样找到两次的编辑并不唯一。
fn occurrences(haystack: &str, needle: &str) -> usize {
    let mut count = 0;
    let mut from = 0;
    while let Some(found) = haystack.get(from..).and_then(|rest| rest.find(needle)) {
        count += 1;
        let start = from + found;
        from = start + haystack[start..].chars().next().map_or(1, char::len_utf8);
    }
    count
}

/// 检查按位置排序的 `replacements` 中没有两个涉及相同的字节。
fn check_overlaps(replacements: &[Replacement<'_>], path: &str) -> Result<(), String> {
    for pair in replacements.windows(2) {
        if pair[0].start + pair[0].len > pair[1].start {
            return Err(format!(
                "edits[{}] and edits[{}] overlap in {path}; merge them into one edit or target separate regions",
                pair[0].edit, pair[1].edit
            ));
        }
    }
    Ok(())
}

/// 把 `original` 中 `replacements`（在 `base` 中匹配）涉及的行按 `base` 改写后的结果；
/// 其他每一行保留原始字节，包括行尾。`base` 是行尾换成 `\n` 的 `original`，或者它的宽松形式，
/// 两者的行相同（pi: `applyReplacementsPreservingUnchangedLines`）。
fn replace_touched_lines(original: &str, base: &str, replacements: &[Replacement<'_>]) -> String {
    // 宽松形式可能丢掉只有空白的最后一行，用空行补上。
    let base_lines = base.split_inclusive('\n').chain(std::iter::repeat(""));
    let mut lines = original.split_inclusive('\n').zip(base_lines);
    let mut pending = replacements.iter().peekable();
    let mut result = String::with_capacity(original.len());
    // 已经走过的 base 行在哪里结束。
    let mut end = 0;
    while let Some((kept, line)) = lines.next() {
        let mut cursor = end;
        end += line.len();
        if pending.peek().is_none_or(|next| next.start >= end) {
            result.push_str(kept);
            continue;
        }
        let mut rewritten = String::new();
        while let Some(next) = pending.next_if(|next| next.start < end) {
            rewritten.push_str(&base[cursor..next.start]);
            rewritten.push_str(next.new_text);
            cursor = next.start + next.len;
            // 替换跨过的行与它开始的那一行一起改写。
            while end < cursor
                && let Some((_, line)) = lines.next()
            {
                end += line.len();
            }
        }
        rewritten.push_str(&base[cursor..end]);
        // 改写后的行按其中第一行原来的行尾结束；若那一行是文件的最后一行且没有行尾，
        // 则按它前一行的行尾。
        let ended = if kept.ends_with('\n') {
            kept
        } else {
            &original[..original.len() - kept.len()]
        };
        if ended.ends_with("\r\n") {
            rewritten = rewritten.replace('\n', "\r\n");
        }
        result.push_str(&rewritten);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str) -> Edit {
        Edit {
            old_text: old.into(),
            new_text: new.into(),
        }
    }

    #[test]
    fn an_exact_match_is_unique_even_when_other_text_only_resembles_it() {
        for (text, edit, expected) in [
            (
                "x = 'a'\ny = \u{2018}a\u{2019}\n",
                edit("'a'", "'b'"),
                "x = 'b'\ny = \u{2018}a\u{2019}\n",
            ),
            (
                "let foo = 1;\nlet foobar = 2;\n",
                edit("foo ", "bar "),
                "let bar = 1;\nlet foobar = 2;\n",
            ),
        ] {
            assert_eq!(apply_edits(text, &[edit], "f").unwrap(), expected);
        }
    }

    #[test]
    fn exact_replacements_are_matched_against_the_original() {
        let content = "alpha\nbeta\ngamma\n";
        let changed = apply_edits(content, &[edit("gamma", "GAMMA"), edit("alpha", "beta")], "f").unwrap();
        // 第二个编辑的新文本等于已有的某一行；匹配仍对照原始内容。
        assert_eq!(changed, "beta\nbeta\nGAMMA\n");
    }

    #[test]
    fn missing_duplicate_empty_and_overlapping_edits_are_refused() {
        let content = "one\ntwo\ntwo\nthree\n";
        let cases = [
            (vec![edit("four", "x")], "could not find the text in f"),
            (vec![edit("two", "x")], "found 2 occurrences of the text in f"),
            (vec![edit("one", "x"), edit("", "y")], "edits[1] has an empty oldText"),
            (
                vec![edit("one\ntwo\ntwo", "x"), edit("two\nthree", "y")],
                "edits[0] and edits[1] overlap",
            ),
            (vec![edit("one", "one")], "no changes made to f"),
            (vec![], "at least one replacement"),
        ];
        for (edits, expected) in cases {
            let error = apply_edits(content, &edits, "f").unwrap_err();
            assert!(error.contains(expected), "{expected:?}: {error}");
        }
    }

    #[test]
    fn occurrences_that_overlap_each_other_are_counted() {
        let content = "foo();\nfoo();\nfoo();\n";
        let error = apply_edits(content, &[edit("foo();\nfoo();\n", "foo();\nbar();\n")], "f").unwrap_err();
        assert!(error.contains("found 2 occurrences"), "{error}");
    }

    #[test]
    fn an_old_text_of_spaces_alone_is_refused() {
        // 在用于比较的形式下它为空，处处匹配又哪里都不算匹配，在空文件里也是如此。
        for content in ["", "  ", "one\ntwo\n"] {
            let error = apply_edits(content, &[edit(" \t", "x")], "f").unwrap_err();
            assert!(error.contains("only spaces"), "{content:?}: {error}");
        }
    }

    #[test]
    fn tolerant_matching_rewrites_only_the_lines_it_touches() {
        // 文件里有行尾空格和排版用的引号，编辑里是普通的。
        let content = "keep  \nsay \u{201c}hi\u{201d}   \nalso keep\u{a0}\n";
        let changed = apply_edits(content, &[edit("say \"hi\"", "say \"bye\"")], "f").unwrap();
        assert_eq!(changed, "keep  \nsay \"bye\"\nalso keep\u{a0}\n");
    }

    #[test]
    fn duplicates_are_counted_in_the_tolerant_form() {
        let content = "x = 1  \nx = 1\n";
        let error = apply_edits(content, &[edit("x = 1", "x = 2")], "f").unwrap_err();
        assert!(error.contains("found 2 occurrences"), "{error}");
    }

    #[test]
    fn edits_with_crlf_match_lf_content() {
        let changed = apply_edits("a\nb\n", &[edit("a\r\nb", "c\r\nd")], "f").unwrap();
        assert_eq!(changed, "c\nd\n");
    }

    #[test]
    fn line_endings_and_byte_order_marks_round_trip() {
        let raw = "\u{feff}one\r\ntwo\r\n";
        let (bom, text) = split_bom(raw);
        assert_eq!(bom, "\u{feff}");
        let changed = apply_edits(text, &[edit("two", "2")], "f").unwrap();
        assert_eq!(format!("{bom}{changed}"), "\u{feff}one\r\n2\r\n");
        assert_eq!(split_bom("plain"), ("", "plain"));
    }

    #[test]
    fn lines_added_after_the_unended_last_line_of_a_crlf_file_end_as_the_others() {
        let changed = apply_edits("one\r\ntwo", &[edit("two", "two\nthree")], "f").unwrap();
        assert_eq!(changed, "one\r\ntwo\r\nthree");
    }

    #[test]
    fn multibyte_text_is_replaced_at_character_boundaries() {
        let changed = apply_edits("名字：旧\n下一行\n", &[edit("旧", "新")], "f").unwrap();
        assert_eq!(changed, "名字：新\n下一行\n");
    }

    proptest::proptest! {
        /// 文本开始的每一处都计入，相互重叠的也算。
        #[test]
        fn occurrences_count_every_place_the_text_starts(haystack in "[ab界]{0,24}", needle in "[ab界]{1,3}") {
            let starts = haystack
                .char_indices()
                .filter(|(at, _)| haystack[*at..].starts_with(needle.as_str()))
                .count();
            proptest::prop_assert_eq!(occurrences(&haystack, &needle), starts);
        }
    }
}
