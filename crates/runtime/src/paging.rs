//! Paging for sloppod's own MCP tools: a list that can grow answers a page of lines at a time, and says how to read
//! on, so one call never costs an agent the whole of it (#552).

use serde_json::{Value, json};

/// Which lines a call asks for: from `offset`, at most `limit` of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub offset: usize,
    pub limit: usize,
}

impl Window {
    /// The window a call's `offset` and `limit` ask for, `limit` defaulting to `default` and kept to at most `max`.
    pub fn of(arguments: &Value, default: usize, max: usize) -> Self {
        let number = |key: &str| arguments[key].as_u64().map(|n| n as usize);
        Window {
            offset: number("offset").unwrap_or(0),
            limit: number("limit").unwrap_or(default).clamp(1, max),
        }
    }

    /// The page of `lines` this window covers, one per line, ending with how to read on when there's more, or with
    /// `empty` when there's nothing at all.
    pub fn page(self, lines: &[String], empty: &str) -> String {
        let mut out = String::new();
        for line in &lines[self.range(lines.len())] {
            out.push_str(line);
            out.push('\n');
        }
        out + &self.footer(lines.len(), empty)
    }

    /// Which of `total` lines the window covers, for a list that builds only the lines it shows.
    pub fn range(self, total: usize) -> std::ops::Range<usize> {
        let start = self.offset.min(total);
        start..(start + self.limit).min(total)
    }

    /// What follows the window's lines of `total`: how to read on when there's more, `empty` when there's nothing.
    pub fn footer(self, total: usize, empty: &str) -> String {
        let next = self.range(total).end;
        if total == 0 {
            format!("{empty}\n")
        } else if self.offset >= total {
            format!("Nothing from offset {}: there are {total}.\n", self.offset)
        } else if next < total {
            format!("{} more; carry on with offset={next}.\n", total - next)
        } else {
            String::new()
        }
    }
}

/// A paged tool's input schema: `schema` with the `offset` and `limit` properties added.
pub fn schema(mut schema: Value, default: usize, max: usize) -> Value {
    schema["properties"]["offset"] = json!({
        "type": "integer",
        "description": "How many lines to skip: where an answer that says there's more says to carry on; default 0",
    });
    schema["properties"]["limit"] = json!({
        "type": "integer",
        "description": format!("How many lines; default {default}, at most {max}"),
    });
    schema
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("line {i}")).collect()
    }

    #[test]
    fn a_page_says_how_to_read_on_and_only_when_there_is_more() {
        let window = Window::of(&json!({}), 2, 10);
        assert_eq!(
            window,
            Window {
                offset: 0,
                limit: 2
            }
        );
        assert_eq!(
            window.page(&lines(3), "None."),
            "line 0\nline 1\n1 more; carry on with offset=2.\n"
        );
        let next = Window::of(&json!({"offset": 2}), 2, 10);
        assert_eq!(next.page(&lines(3), "None."), "line 2\n");
        assert_eq!(window.page(&[], "None."), "None.\n");
        assert_eq!(
            Window::of(&json!({"offset": 5}), 2, 10).page(&lines(3), "None."),
            "Nothing from offset 5: there are 3.\n"
        );
        assert_eq!(Window::of(&json!({"limit": 500}), 2, 10).limit, 10);
        assert_eq!(Window::of(&json!({"limit": 0}), 2, 10).limit, 1);
    }
}
