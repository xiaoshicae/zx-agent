//! 改动的统一格式补丁：`edit_file` 与 `write_file` 放进结果详情，供前端显示改了什么（pi:
//! coding-agent/src/core/tools/edit-diff.ts）。

use serde_json::{Map, Value, json};
use zx_core::tools::MAX_DETAILS_BYTES;
use zx_util::text::prefix_noted;

use super::PATCH_DETAIL;
use super::edit_text::lf_endings;

/// 补丁中每处改动前后的上下文行数，与 `diff -u` 的输出一致。
const CONTEXT_LINES: usize = 3;

/// 补丁搜索最多寻找的行插入与删除次数。超过这个数，改动区域整块显示为删除再添加：
/// 搜索花费的时间与内存随这个数的平方增长。
const MAX_DIFF_EDITS: usize = 500;

/// 结果详情中补丁按 JSON 计的最大字节数，与循环对详情的上限一样计：超过那个上限的详情会被整个丢弃，
/// 所以长补丁要截短，给其他字段留出空间。
const MAX_PATCH_BYTES: usize = MAX_DETAILS_BYTES - 4 * 1024;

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

/// 用 Myers 的贪心算法求出的最短编辑脚本；需要的插入与删除超过 [`MAX_DIFF_EDITS`] 次时为 `None`。
fn myers<'a>(a: &[&'a str], b: &[&'a str]) -> Option<Vec<(Op, &'a str)>> {
    let (n, m) = (a.len(), b.len());
    let limit = MAX_DIFF_EDITS.min(n + m);
    // 对角线 x - y = d 存在下标 zero + d 处，所以下标从不为负。
    let zero = limit + 1;
    let mut v = vec![0usize; 2 * limit + 3];
    let mut trace = Vec::new();
    for d in 0..=limit {
        trace.push(v.clone());
        for k in (zero - d..=zero + d).step_by(2) {
            let from = previous(&v, k, zero - d, zero + d);
            let mut x = if from > k { v[from] } else { v[from] + 1 };
            let mut y = x + zero - k;
            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[k] = x;
            if x >= n && y >= m {
                return Some(backtrack(a, b, &trace, zero));
            }
        }
    }
    None
}

/// 到对角线 `k` 走得最远的一步从相邻的哪条对角线来：`k + 1`（插入）或 `k - 1`（删除）。
/// 这一轮的对角线是 `lowest..=highest`。
fn previous(v: &[usize], k: usize, lowest: usize, highest: usize) -> usize {
    if k == lowest || (k != highest && v[k - 1] < v[k + 1]) {
        k + 1
    } else {
        k - 1
    }
}

/// 从终点沿 `trace` 回溯到起点，收集各个操作。
fn backtrack<'a>(a: &[&'a str], b: &[&'a str], trace: &[Vec<usize>], zero: usize) -> Vec<(Op, &'a str)> {
    let (mut x, mut y) = (a.len(), b.len());
    let mut ops = Vec::new();
    for (d, v) in trace.iter().enumerate().rev() {
        let from = previous(v, x + zero - y, zero - d, zero + d);
        let previous_x = v[from];
        // 起点之前没有行：那里算出的位置为负，取零。
        let previous_y = (previous_x + zero).saturating_sub(from);
        while x > previous_x && y > previous_y {
            x -= 1;
            y -= 1;
            ops.push((Op::Equal, a[x]));
        }
        if d > 0 {
            ops.push(if x == previous_x {
                (Op::Insert, b[y - 1])
            } else {
                (Op::Delete, a[x - 1])
            });
        }
        (x, y) = (previous_x, previous_y);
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
    let mut json_bytes = 0;
    let over = patch.char_indices().find(|(_, character)| {
        json_bytes += json_len(*character);
        json_bytes > MAX_PATCH_BYTES
    });
    let fits = over.map_or(patch.len(), |(at, _)| at);
    prefix_noted(patch, fits, |kept, total| {
        format!("\n[patch truncated at {kept} of {total} bytes]\n")
    })
}

/// `character` 在 JSON 字符串里占多少字节：引号、反斜杠与控制字符要转义。
fn json_len(character: char) -> usize {
    match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => r"\n".len(),
        control if control < ' ' => r"\u0000".len(),
        other => other.len_utf8(),
    }
}

/// 从 `old` 到 `new`、带 [`CONTEXT_LINES`] 行上下文、以 `path` 为标题的统一格式补丁，以及 `new`
/// 中第一个改动的行（从 1 开始）。没有改动时为 `None`。
fn unified_patch(path: &str, old: &str, new: &str) -> Option<(String, usize)> {
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    let ops = line_diff(&old_lines, &new_lines);
    let mut changes = (0..ops.len()).filter(|&i| ops[i].0 != Op::Equal).peekable();
    let first_changed_line = changes.peek()? + 1;
    let mut patch = format!("--- {path}\n+++ {path}\n");
    // 上一块结束于哪个操作，以及到那里为止两侧各有多少行。
    let (mut done, mut old_line, mut new_line) = (0, 0, 0);
    while let Some(first) = changes.next() {
        let mut last = first;
        while let Some(next) = changes.next_if(|next| next - last <= 2 * CONTEXT_LINES + 1) {
            last = next;
        }
        let start = first.saturating_sub(CONTEXT_LINES);
        let end = (last + CONTEXT_LINES + 1).min(ops.len());
        let hunk = &ops[start..end];
        let old_count = hunk.iter().filter(|(op, _)| *op != Op::Insert).count();
        let new_count = hunk.iter().filter(|(op, _)| *op != Op::Delete).count();
        // 两块之间的行在两侧相同。
        old_line += start - done;
        new_line += start - done;
        // 空的一侧指它之前的那一行，与 `diff -u` 的做法一样。
        let old_start = old_line + usize::from(old_count > 0);
        let new_start = new_line + usize::from(new_count > 0);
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
        (done, old_line, new_line) = (end, old_line + old_count, new_line + new_count);
    }
    Some((patch, first_changed_line))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_patch_full_of_escaped_characters_leaves_the_details_within_their_limit() {
        for cell in ["\"1\",\t\\\n", "\u{1}\n"] {
            let mut details = Map::new();
            add_patch(&mut details, "f.csv", "", &cell.repeat(MAX_DETAILS_BYTES));
            let json = Value::Object(details).to_string();
            assert!(json.contains("[patch truncated at "), "{cell:?}");
            assert!(json.len() <= MAX_DETAILS_BYTES, "{cell:?}: {} bytes", json.len());
        }
        // 每个字符都按它在 JSON 里的长度计。
        for character in ('\0'..='\u{a0}').chain(['界', '🙂']) {
            let quoted = Value::String(character.to_string()).to_string();
            assert_eq!(json_len(character), quoted.len() - 2, "{character:?}");
        }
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
}
