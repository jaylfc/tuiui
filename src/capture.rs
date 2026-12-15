//! Pure helpers for `tuiui capture`: which lines to request and how to trim.

/// `(from, count)` for a `ReadText` that wants the last `n` of `total` lines,
/// clamped to `max` per request.
pub fn tail_window(total: u32, n: u32, max: u32) -> (u32, u32) {
    let count = n.min(max).min(total);
    (total - count, count)
}

/// Drop trailing blank (whitespace-only) lines.
pub fn trim_trailing_blank(mut lines: Vec<String>) -> Vec<String> {
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
    lines
}

/// Keep only the last `n` lines.
pub fn keep_last(mut lines: Vec<String>, n: usize) -> Vec<String> {
    let extra = lines.len().saturating_sub(n);
    lines.drain(..extra);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_is_the_tail() {
        assert_eq!(tail_window(100, 5, 5000), (95, 5));
    }

    #[test]
    fn window_with_fewer_lines_than_asked() {
        assert_eq!(tail_window(3, 10, 5000), (0, 3));
    }

    #[test]
    fn window_of_nothing() {
        assert_eq!(tail_window(0, 10, 5000), (0, 0));
    }

    #[test]
    fn window_clamps_to_max() {
        assert_eq!(tail_window(10_000, 9_000, 5000), (5000, 5000));
    }

    #[test]
    fn keep_last_takes_the_tail() {
        let v: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        assert_eq!(keep_last(v.clone(), 2), vec!["b", "c"]);
        assert_eq!(keep_last(v, 9).len(), 3);
    }

    #[test]
    fn trim_drops_only_trailing_blanks() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(trim_trailing_blank(v(&["a", "", "b", "", "  ", ""])), v(&["a", "", "b"]));
        assert_eq!(trim_trailing_blank(v(&["", ""])), Vec::<String>::new());
        assert_eq!(trim_trailing_blank(v(&[])), Vec::<String>::new());
    }
}
