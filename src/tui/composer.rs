//! Composer geometry shared by rendering and vertical cursor movement.

use super::display_clusters;
use std::ops::Range;

#[derive(Clone, Copy)]
struct Row {
    start: usize,
    end: usize,
    hard_end: bool,
}

fn layout(input: &str, cursor: usize, cols: usize, mut visit: impl FnMut(Row)) -> (usize, usize) {
    let cols = cols.max(1);
    let mut start = 0;
    let mut row = 0;
    let mut col = 0;
    let mut position = None;
    for cluster in display_clusters(input) {
        let offset = cluster.byte_start;
        let newline = input.as_bytes()[offset] == b'\n';
        if newline || col > 0 && col + cluster.width > cols {
            if newline && cursor <= offset && position.is_none() {
                position = Some((row, col));
            }
            visit(Row {
                start,
                end: offset,
                hard_end: newline,
            });
            start = if newline { offset + 1 } else { offset };
            row += 1;
            col = 0;
            if newline {
                continue;
            }
        }
        if cursor <= offset && position.is_none() {
            position = Some((row, col));
        }
        col += cluster.width;
    }
    visit(Row {
        start,
        end: input.len(),
        hard_end: true,
    });
    position.unwrap_or((row, col))
}

pub(super) fn wrap_input_visual(
    input: &str,
    cursor: usize,
    cols: usize,
) -> (Vec<String>, usize, usize) {
    let mut lines = Vec::new();
    let (row, col) = layout(input, cursor, cols, |row| {
        lines.push(input[row.start..row.end].to_owned())
    });
    (lines, row, col)
}

// Some(target), including the current cursor at an edge, keeps history recall
// from replacing a multiline draft. None delegates single-row keys to history.
pub(super) fn vertical_cursor(
    input: &str,
    cursor: usize,
    cols: usize,
    down: bool,
) -> Option<usize> {
    let mut rows = Vec::new();
    let (row, col) = layout(input, cursor, cols, |row| rows.push(row));
    if rows.len() == 1 {
        return None;
    }
    let target = if down {
        row.checked_add(1)
    } else {
        row.checked_sub(1)
    };
    let Some(target) = target.and_then(|index| rows.get(index)) else {
        return Some(cursor);
    };
    let mut boundary = target.start;
    let mut column = 0;
    for cluster in display_clusters(&input[target.start..target.end]) {
        if column + cluster.width > col {
            return Some(boundary);
        }
        column += cluster.width;
        let end = target.start + cluster.byte_start + cluster.byte_len;
        // At a soft wrap the shared byte offset displays on the next row.
        if end == target.end && !target.hard_end {
            break;
        }
        boundary = end;
    }
    Some(boundary)
}

fn line(input: &str, cursor: usize) -> Range<usize> {
    let start = input[..cursor].rfind('\n').map_or(0, |pos| pos + 1);
    let end = input[cursor..]
        .find('\n')
        .map_or(input.len(), |pos| cursor + pos);
    start..end
}

pub(super) fn line_start(input: &str, cursor: usize) -> usize {
    line(input, cursor).start
}

pub(super) fn line_end(input: &str, cursor: usize) -> usize {
    line(input, cursor).end
}

pub(super) fn previous_word(input: &str, cursor: usize) -> usize {
    let prefix = input[..cursor].trim_end_matches(char::is_whitespace);
    prefix.rfind(char::is_whitespace).map_or(0, |pos| {
        pos + prefix[pos..].chars().next().unwrap().len_utf8()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigates_hard_and_soft_rows_without_splitting_unicode() {
        let input = "ab界z\nxy\n";
        assert_eq!(vertical_cursor(input, 2, 4, true), Some(6));
        assert_eq!(vertical_cursor(input, 5, 4, true), Some(7));
        assert_eq!(vertical_cursor(input, 7, 4, true), Some(input.len()));
        assert_eq!(
            vertical_cursor(input, input.len(), 4, true),
            Some(input.len())
        );
        assert_eq!(vertical_cursor("short", 3, 10, false), None);
        assert_eq!(
            previous_word("left\u{2003}îtem  ", "left\u{2003}îtem  ".len()),
            "left\u{2003}".len()
        );
    }
}
