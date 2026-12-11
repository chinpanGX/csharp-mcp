//! 1 行 1 エントリの出力形式（仕様 4.2 / 4.3）。
//!
//! - 列の区切りは ` | `
//! - 改行は `\n`（2 文字）、タブは空白 1 つ、`|` は `\|` に置き換えて、1 エントリを必ず 1 行にする
//! - 異常や注意があるときだけ、先頭に `[STATUS:...]` / `[WARN:...]` / `[NOTE:...]` の行を出す
//! - 上限を超えたら末尾に `... (+N more items omitted; refine filter or raise limit)` を 1 行だけ出す

/// 1 つの列の値をエスケープする。
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.trim().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            '\t' => out.push(' '),
            '|' => out.push_str("\\|"),
            _ => out.push(c),
        }
    }
    out
}

/// 診断メッセージなどを最大 `max` 文字に切り詰める（超えたら末尾に `...`）。エスケープも行う。
pub fn message(s: &str, max: usize) -> String {
    let escaped = escape(s);
    if escaped.chars().count() <= max {
        return escaped;
    }
    let mut cut: String = escaped.chars().take(max).collect();
    // `\|` や `\n` の途中で切らない。
    if cut.ends_with('\\') {
        cut.pop();
    }
    cut.push_str("...");
    cut
}

/// 見出し行（`[KIND:CODE key=value ...]`）を組み立てる。
pub fn header(kind: &str, code: &str, fields: &[(&str, String)]) -> String {
    let mut s = format!("[{kind}:{code}");
    for (k, v) in fields {
        s.push(' ');
        s.push_str(k);
        s.push('=');
        if v.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
            && !v.is_empty()
        {
            s.push_str(v);
        } else {
            s.push('"');
            s.push_str(&escape(v).replace('"', "\\\""));
            s.push('"');
        }
    }
    s.push(']');
    s
}

/// 応答を組み立てる。見出し行は上限に数えない。
#[derive(Debug, Default)]
pub struct Response {
    headers: Vec<String>,
    lines: Vec<String>,
    omitted: usize,
    limit: Option<usize>,
}

impl Response {
    pub fn with_limit(limit: usize) -> Self {
        Self {
            limit: Some(limit),
            ..Self::default()
        }
    }

    pub fn header(&mut self, line: String) {
        if !self.headers.contains(&line) {
            self.headers.push(line);
        }
    }

    /// 上限内なら追加して true、超えていたら数えるだけで false を返す。
    pub fn line(&mut self, line: String) -> bool {
        if self.limit.is_some_and(|l| self.lines.len() >= l) {
            self.omitted += 1;
            false
        } else {
            self.lines.push(line);
            true
        }
    }

    pub fn is_full(&self) -> bool {
        self.limit.is_some_and(|l| self.lines.len() >= l)
    }

    /// 上限超過で出さなかった件数を足す（数えるだけで本文は作らない場合）。
    pub fn add_omitted(&mut self, n: usize) {
        self.omitted += n;
    }

    pub fn render(self) -> String {
        let mut out = String::new();
        for h in self.headers.iter().chain(self.lines.iter()) {
            out.push_str(h);
            out.push('\n');
        }
        if self.omitted > 0 {
            out.push_str(&format!(
                "... (+{} more items omitted; refine filter or raise limit)\n",
                self.omitted
            ));
        }
        out
    }
}

/// 列を ` | ` でつなぐ。各列はエスケープ済みであること。
pub fn row(cols: &[&str]) -> String {
    cols.join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_to_a_single_line() {
        assert_eq!(escape("  a\r\nb\nc\rd\te|f  "), "a\\nb\\nc\\nd e\\|f");
    }

    #[test]
    fn truncates_messages_at_200_chars() {
        let long = "あ".repeat(250);
        let m = message(&long, 200);
        assert_eq!(m.chars().count(), 203);
        assert!(m.ends_with("..."));
        assert_eq!(message("short", 200), "short");
        // エスケープの途中では切らない
        let tricky = format!("{}|tail", "x".repeat(199));
        assert_eq!(message(&tricky, 200), format!("{}...", "x".repeat(199)));
    }

    #[test]
    fn builds_headers() {
        assert_eq!(
            header(
                "NOTE",
                "PREPROCESSOR",
                &[
                    ("inactive_branches", "1".into()),
                    ("path", "Assets/A B.cs".into())
                ]
            ),
            "[NOTE:PREPROCESSOR inactive_branches=1 path=\"Assets/A B.cs\"]"
        );
    }

    #[test]
    fn response_truncates_with_one_trailing_line() {
        let mut r = Response::with_limit(2);
        r.header("[WARN:X]".into());
        r.header("[WARN:X]".into());
        for i in 0..5 {
            r.line(format!("line{i}"));
        }
        assert_eq!(
            r.render(),
            "[WARN:X]\nline0\nline1\n... (+3 more items omitted; refine filter or raise limit)\n"
        );
    }
}
