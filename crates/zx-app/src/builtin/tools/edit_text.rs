//! `edit_file` 的确切文本替换（带宽松的回退），以及改动的统一格式补丁（pi:
//! coding-agent/src/core/tools/edit-diff.ts）。

use serde::Deserialize;
use serde_json::{Map, Value, json};
use zx_core::tools::MAX_DETAILS_BYTES;

use super::PATCH_DETAIL;
use crate::builtin::text::prefix_noted;

/// 模型要求的一处替换。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Edit {
    pub old_text: String,
    pub new_text: String,
}

/// 字节顺序标记，模型从来不写它：匹配时先把它放在一边。
const BOM: char = '\u{feff}';

/// 补丁中每处改动前后的上下文行数，与 `diff -u` 的输出一致。
const CONTEXT_LINES: usize = 3;

/// 补丁搜索最多寻找的行插入与删除次数。超过这个数，改动区域整块显示为删除再添加：
/// 搜索花费的时间与内存随这个数的平方增长。
const MAX_DIFF_EDITS: usize = 500;

/// 结果详情中补丁的最大字节数：超过循环上限的详情会被整个丢弃，所以长补丁要截短，
/// 给其他字段留出空间。
const MAX_PATCH_BYTES: usize = MAX_DETAILS_BYTES - 4 * 1024;

/// 去掉开头字节顺序标记的 `text`，以及那个标记（如果有）。
pub(super) fn split_bom(text: &str) -> (&str, &str) {
    match text.strip_prefix(BOM) {
        Some(rest) => (&text[..BOM.len_utf8()], rest),
        None => ("", text),
    }
}

/// 把每个 `\r\n` 换成 `\n` 后的 `text`。单独的 `\r` 不是行尾，保持不变，这样结果的各行与 `text`
/// 的各行一一对应。
fn lf_endings(text: &str) -> String {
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
    let original_lines: Vec<&str> = original.split_inclusive('\n').collect();
    let mut spans = Vec::new();
    let mut offset = 0;
    for line in base.split_inclusive('\n') {
        spans.push((offset, offset + line.len()));
        offset += line.len();
    }
    // 由完整的 base 行组成的组，每组带着落在其中的替换。
    let mut groups: Vec<(usize, usize, Vec<&Replacement<'_>>)> = Vec::new();
    for replacement in replacements {
        let end = replacement.start + replacement.len;
        let first = spans
            .iter()
            .position(|&(start, stop)| replacement.start >= start && replacement.start < stop)
            .expect("a match is not empty, so it starts before the end of the text, in a line");
        let last = first
            + 1
            + spans[first..]
                .iter()
                .position(|&(_, stop)| stop >= end)
                .expect("a match ends at the end of the text at the latest, which ends a line");
        match groups.last_mut() {
            Some(group) if first < group.1 => {
                group.1 = group.1.max(last);
                group.2.push(replacement);
            }
            _ => groups.push((first, last, vec![replacement])),
        }
    }
    let mut result = String::with_capacity(original.len());
    let mut next_line = 0;
    // 一组从上一组结束的那一行或其后开始。
    for (first, last, group) in groups {
        for line in &original_lines[next_line..first] {
            result.push_str(line);
        }
        let (group_start, group_end) = (spans[first].0, spans[last - 1].1);
        let mut rewritten = String::new();
        let mut cursor = group_start;
        for replacement in group {
            rewritten.push_str(&base[cursor..replacement.start]);
            rewritten.push_str(replacement.new_text);
            cursor = replacement.start + replacement.len;
        }
        rewritten.push_str(&base[cursor..group_end]);
        // 改写后的行按其中第一行原来的行尾结束；若那一行是文件的最后一行且没有行尾，
        // 则按它前一行的行尾。
        let ended = if original_lines[first].ends_with('\n') || first == 0 {
            original_lines[first]
        } else {
            original_lines[first - 1]
        };
        if ended.ends_with("\r\n") {
            rewritten = rewritten.replace('\n', "\r\n");
        }
        result.push_str(&rewritten);
        next_line = last;
    }
    for line in original_lines.iter().skip(next_line) {
        result.push_str(line);
    }
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Equal,
    Delete,
    Insert,
}

/// 从 `old` 到 `new` 的逐行编辑脚本，带有每个操作所涉及的行。
fn line_diff<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<(Op, &'a str)> {
    let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[prefix..old.len() - suffix], &new[prefix..new.len() - suffix]);
    let middle = myers(a, b).unwrap_or_else(|| {
        a.iter()
            .map(|line| (Op::Delete, *line))
            .chain(b.iter().map(|line| (Op::Insert, *line)))
            .collect()
    });
    old[..prefix]
        .iter()
        .map(|line| (Op::Equal, *line))
        .chain(middle)
        .chain(old[old.len() - suffix..].iter().map(|line| (Op::Equal, *line)))
        .collect()
}

/// `n` 作为有符号索引。切片最多有 `isize::MAX` 个元素，
/// 所以输入的长度以及指向它们的每个索引都放得下。
fn signed(n: usize) -> isize {
    isize::try_from(n).expect("a slice length fits in isize")
}

/// `n` 作为索引；对角线的范围保证它不小于零。
fn unsigned(n: isize) -> usize {
    usize::try_from(n).expect("the diagonal bounds keep indices at or above zero")
}

/// 用 Myers 的贪心算法求出的最短编辑脚本；需要的插入与删除超过 [`MAX_DIFF_EDITS`] 次时为 `None`。
fn myers<'a>(a: &[&'a str], b: &[&'a str]) -> Option<Vec<(Op, &'a str)>> {
    let (n, m) = (a.len(), b.len());
    let limit = MAX_DIFF_EDITS.min(n + m);
    // 对角线 k = x - y 落在 [-limit - 1, limit + 1] 之间；从零开始给它编号。
    let offset = limit + 1;
    let index = |k: isize| -> usize {
        // k 从不小于 -(limit + 1)，所以和永远不为负。
        unsigned(k + signed(offset))
    };
    let mut v = vec![0usize; 2 * limit + 3];
    let mut trace = Vec::new();
    for d in 0..=limit {
        trace.push(v.clone());
        let d = signed(d);
        let mut k = -d;
        while k <= d {
            let mut x = if k == -d || (k != d && v[index(k - 1)] < v[index(k + 1)]) {
                v[index(k + 1)]
            } else {
                v[index(k - 1)] + 1
            };
            // 在对角线 k 上 y = x - k，上面的范围保证它在 0..=m 之内。
            let mut y = unsigned(signed(x) - k);
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[index(k)] = x;
            if x >= n && y >= m {
                return Some(backtrack(a, b, &trace, index));
            }
            k += 2;
        }
    }
    None
}

/// 从终点沿 `trace` 回溯到起点，收集各个操作。
fn backtrack<'a>(
    a: &[&'a str],
    b: &[&'a str],
    trace: &[Vec<usize>],
    index: impl Fn(isize) -> usize,
) -> Vec<(Op, &'a str)> {
    let (mut x, mut y) = (a.len(), b.len());
    let mut ops = Vec::new();
    for (d, v) in trace.iter().enumerate().rev() {
        let d = signed(d);
        let k = signed(x) - signed(y);
        let previous_k = if k == -d || (k != d && v[index(k - 1)] < v[index(k + 1)]) {
            k + 1
        } else {
            k - 1
        };
        let previous_x = v[index(previous_k)];
        let previous_y = signed(previous_x) - previous_k;
        while x > previous_x && signed(y) > previous_y {
            ops.push((Op::Equal, a[x - 1]));
            x -= 1;
            y -= 1;
        }
        if d > 0 {
            if x == previous_x {
                ops.push((Op::Insert, b[y - 1]));
            } else {
                ops.push((Op::Delete, a[x - 1]));
            }
        }
        x = previous_x;
        y = unsigned(previous_y.max(0));
    }
    ops.reverse();
    ops
}

/// 把文件 `path` 从 `old` 到 `new` 的改动加进结果的 `details`：补丁中的行按模型读到的样子（`\n`
/// 行尾），且不超过 [`MAX_PATCH_BYTES`]，并把第一个改动的行记为 `firstChangedLine`。
/// 没有改动时什么也不加。
pub(super) fn add_patch(details: &mut Map<String, Value>, path: &str, old: &str, new: &str) {
    if let Some((patch, first_changed_line)) = unified_patch(path, &lf_endings(old), &lf_endings(new)) {
        details.insert(PATCH_DETAIL.into(), json!(bounded_patch(&patch)));
        details.insert("firstChangedLine".into(), json!(first_changed_line));
    }
}

/// 不超过 [`MAX_PATCH_BYTES`] 的 `patch`，截短时附上说明。
fn bounded_patch(patch: &str) -> String {
    prefix_noted(patch, MAX_PATCH_BYTES, |kept, total| {
        format!("\n[patch truncated at {kept} of {total} bytes]\n")
    })
}

/// 从 `old` 到 `new`、带 [`CONTEXT_LINES`] 行上下文、以 `path` 为标题的统一格式补丁，以及 `new`
/// 中第一个改动的行（从 1 开始）。没有改动时为 `None`。
fn unified_patch(path: &str, old: &str, new: &str) -> Option<(String, usize)> {
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    let ops = line_diff(&old_lines, &new_lines);
    let changes: Vec<usize> = (0..ops.len()).filter(|&i| ops[i].0 != Op::Equal).collect();
    let (&first_change, _) = changes.split_first()?;
    // 每个操作之前两侧各自的行数。
    let mut positions = Vec::with_capacity(ops.len() + 1);
    let (mut old_line, mut new_line) = (0, 0);
    for (op, _) in &ops {
        positions.push((old_line, new_line));
        match op {
            Op::Equal => {
                old_line += 1;
                new_line += 1;
            }
            Op::Delete => old_line += 1,
            Op::Insert => new_line += 1,
        }
    }
    positions.push((old_line, new_line));

    let mut patch = format!("--- {path}\n+++ {path}\n");
    let mut cluster_start = 0;
    for i in 0..changes.len() {
        let last = i + 1 == changes.len();
        if !last && changes[i + 1] - changes[i] <= 2 * CONTEXT_LINES + 1 {
            continue;
        }
        let start = changes[cluster_start].saturating_sub(CONTEXT_LINES);
        let end = (changes[i] + CONTEXT_LINES + 1).min(ops.len());
        let hunk = &ops[start..end];
        let old_count = hunk.iter().filter(|(op, _)| *op != Op::Insert).count();
        let new_count = hunk.iter().filter(|(op, _)| *op != Op::Delete).count();
        // 空的一侧指它之前的那一行，与 `diff -u` 的做法一样。
        let old_start = positions[start].0 + usize::from(old_count > 0);
        let new_start = positions[start].1 + usize::from(new_count > 0);
        patch.push_str(&format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"));
        for (op, line) in hunk {
            patch.push(match op {
                Op::Equal => ' ',
                Op::Delete => '-',
                Op::Insert => '+',
            });
            patch.push_str(line);
            if !line.ends_with('\n') {
                patch.push_str("\n\\ No newline at end of file\n");
            }
        }
        cluster_start = i + 1;
    }
    Some((patch, positions[first_change].1 + 1))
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

    #[test]
    fn a_patch_shows_each_change_with_context_and_the_first_changed_line() {
        let old: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let new = old.replace("line 5\n", "line five\n").replace("line 18\n", "");
        let (patch, first) = unified_patch("src/a.rs", &old, &new).unwrap();
        assert_eq!(first, 5);
        assert_eq!(
            patch,
            "--- src/a.rs\n+++ src/a.rs\n\
             @@ -2,7 +2,7 @@\n line 2\n line 3\n line 4\n-line 5\n+line five\n line 6\n line 7\n line 8\n\
             @@ -15,6 +15,5 @@\n line 15\n line 16\n line 17\n-line 18\n line 19\n line 20\n"
        );
    }

    #[test]
    fn nearby_changes_share_a_hunk_and_a_missing_final_newline_is_marked() {
        let (patch, first) = unified_patch("f", "a\nb\nc\nd", "A\nb\nc\nD").unwrap();
        assert_eq!(first, 1);
        assert_eq!(
            patch,
            "--- f\n+++ f\n@@ -1,4 +1,4 @@\n-a\n+A\n b\n c\n-d\n\\ No newline at end of file\n+D\n\\ No newline at end of file\n"
        );
        assert!(unified_patch("f", "same\n", "same\n").is_none());
    }

    #[test]
    fn an_added_file_and_a_cleared_file_name_the_line_before_the_empty_side() {
        let (patch, _) = unified_patch("f", "", "new\n").unwrap();
        assert!(patch.contains("@@ -0,0 +1,1 @@\n+new\n"), "{patch}");
        let (patch, _) = unified_patch("f", "old\n", "").unwrap();
        assert!(patch.contains("@@ -1,1 +0,0 @@\n-old\n"), "{patch}");
    }

    #[test]
    fn a_change_too_large_to_search_is_shown_removed_and_added_whole() {
        let old: String = (0..MAX_DIFF_EDITS).map(|i| format!("old {i}\n")).collect();
        let new: String = (0..MAX_DIFF_EDITS).map(|i| format!("new {i}\n")).collect();
        let (patch, first) = unified_patch("f", &old, &new).unwrap();
        assert_eq!(first, 1);
        assert_eq!(patch.matches("\n-old").count(), MAX_DIFF_EDITS);
        assert_eq!(patch.matches("\n+new").count(), MAX_DIFF_EDITS);
    }

    /// 最长公共子序列的长度，用教科书上的表格法求出。
    fn lcs(a: &[&str], b: &[&str]) -> usize {
        let mut table = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in 1..=a.len() {
            for j in 1..=b.len() {
                table[i][j] = if a[i - 1] == b[j - 1] {
                    table[i - 1][j - 1] + 1
                } else {
                    table[i - 1][j].max(table[i][j - 1])
                };
            }
        }
        table[a.len()][b.len()]
    }

    #[test]
    fn the_diff_is_minimal_and_rebuilds_both_sides_for_many_inputs() {
        // 固定的线性同余序列：每次运行都是相同的用例。
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |bound: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % bound
        };
        let alphabet = ["a\n", "b\n", "c\n", "d"];
        for _ in 0..2000 {
            let old: Vec<&str> = (0..next(9))
                .map(|_| alphabet[usize::try_from(next(4)).unwrap()])
                .collect();
            let new: Vec<&str> = (0..next(9))
                .map(|_| alphabet[usize::try_from(next(4)).unwrap()])
                .collect();
            let ops = line_diff(&old, &new);
            let side = |skip: Op| -> Vec<&str> { ops.iter().filter(|(op, _)| *op != skip).map(|(_, l)| *l).collect() };
            assert_eq!(side(Op::Insert), old, "{old:?} -> {new:?}");
            assert_eq!(side(Op::Delete), new, "{old:?} -> {new:?}");
            let edits = ops.iter().filter(|(op, _)| *op != Op::Equal).count();
            assert_eq!(edits, old.len() + new.len() - 2 * lcs(&old, &new), "{old:?} -> {new:?}");
        }
    }

    #[test]
    fn the_diff_finds_the_shortest_script() {
        let old = ["a\n", "b\n", "c\n", "a\n", "b\n", "b\n", "a\n"];
        let new = ["c\n", "b\n", "a\n", "b\n", "a\n", "c\n"];
        let ops = line_diff(&old, &new);
        let edits = ops.iter().filter(|(op, _)| *op != Op::Equal).count();
        // Myers 论文中的经典例子：五次插入与删除。
        assert_eq!(edits, 5);
        let rebuilt: Vec<&str> = ops
            .iter()
            .filter(|(op, _)| *op != Op::Delete)
            .map(|(_, l)| *l)
            .collect();
        assert_eq!(rebuilt, new);
        let original: Vec<&str> = ops
            .iter()
            .filter(|(op, _)| *op != Op::Insert)
            .map(|(_, l)| *l)
            .collect();
        assert_eq!(original, old);
    }

    #[test]
    fn a_long_patch_is_cut_at_a_character_boundary_with_a_note() {
        // 上限落在一个字符中间；保留的部分是 String，所以在这个字符之前结束。
        let text = format!("x{}", "界".repeat(MAX_PATCH_BYTES / 3 + 10));
        let cut = bounded_patch(&text);
        let (kept, note) = cut
            .split_once("\n[patch truncated at ")
            .expect("the patch is truncated");
        assert!(
            text.starts_with(kept) && kept.len() <= MAX_PATCH_BYTES,
            "{} bytes kept",
            kept.len()
        );
        assert_eq!(note, format!("{} of {} bytes]\n", kept.len(), text.len()));
        assert_eq!(bounded_patch("short"), "short");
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
