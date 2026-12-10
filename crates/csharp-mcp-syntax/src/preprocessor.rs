//! C# プリプロセッサ（`#if` / `#elif` / `#else` / `#endif` / `#define` / `#undef`）の処理。
//!
//! tree-sitter-c-sharp は `#if` の全分岐を構文木に含めるため、分岐が式や宣言の途中を
//! 分断していると `ERROR` ノードになります（Phase 0 の検証で UniTask などで確認）。
//! そこで、パース前に「無効な分岐」と「ディレクティブ行」を空白で塗りつぶします。
//! 改行は残すので、行番号とバイトオフセットは元のソースと一致したままです。

use std::collections::HashSet;

/// 1 行分の判定結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineKind {
    /// 通常のコード行（有効な分岐）。
    Active,
    /// 無効な分岐の中の行。
    Inactive,
    /// `#if` などの条件ディレクティブ行、または `#define` / `#undef` 行。
    Directive,
}

/// 無効分岐の塗りつぶし結果。
#[derive(Debug, Clone)]
pub struct Masked {
    /// 塗りつぶし後のソース。長さ・改行位置は元と同じ。
    pub source: Vec<u8>,
    /// 行ごとの判定（0 始まり）。
    pub lines: Vec<LineKind>,
    /// 無効分岐が 1 行でもあれば true（`[NOTE:PREPROCESSOR inactive_branches=..]` 用）。
    pub inactive_branches: usize,
}

/// `defines` を有効シンボルとして、無効分岐とディレクティブ行を空白に置き換える。
pub fn mask_inactive(source: &[u8], defines: &HashSet<String>) -> Masked {
    let mut defines = defines.clone();
    let mut out = source.to_vec();
    let mut lines = Vec::new();
    let mut inactive_branches = 0;
    // (親が有効か, この分岐が有効か, すでにどれかの分岐を採用したか)
    let mut stack: Vec<(bool, bool, bool)> = Vec::new();

    let mut pos = 0;
    while pos < source.len() {
        let end = source[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(source.len(), |e| pos + e + 1);
        let line = String::from_utf8_lossy(&source[pos..end]);
        let text = line.trim_start_matches(|c: char| c == '\u{feff}' || c.is_whitespace());
        let active_before = stack.last().is_none_or(|s| s.0 && s.1);

        let kind = match directive(text) {
            Some(("if", rest)) => {
                let taken = active_before && evaluate(rest, &defines);
                stack.push((active_before, taken, taken));
                if !taken {
                    inactive_branches += 1;
                }
                LineKind::Directive
            }
            Some(("elif", rest)) => {
                if let Some(top) = stack.last_mut() {
                    let taken = top.0 && !top.2 && evaluate(rest, &defines);
                    top.1 = taken;
                    top.2 |= taken;
                    if !taken {
                        inactive_branches += 1;
                    }
                }
                LineKind::Directive
            }
            Some(("else", _)) => {
                if let Some(top) = stack.last_mut() {
                    let taken = top.0 && !top.2;
                    top.1 = taken;
                    top.2 = true;
                    if !taken {
                        inactive_branches += 1;
                    }
                }
                LineKind::Directive
            }
            Some(("endif", _)) => {
                stack.pop();
                LineKind::Directive
            }
            Some(("define", rest)) if active_before => {
                if let Some(sym) = first_identifier(rest) {
                    defines.insert(sym.to_string());
                }
                LineKind::Directive
            }
            Some(("undef", rest)) if active_before => {
                if let Some(sym) = first_identifier(rest) {
                    defines.remove(sym);
                }
                LineKind::Directive
            }
            _ if !active_before => LineKind::Inactive,
            _ => LineKind::Active,
        };

        if kind != LineKind::Active {
            for b in &mut out[pos..end] {
                if *b != b'\n' && *b != b'\r' {
                    *b = b' ';
                }
            }
        }
        lines.push(kind);
        pos = end;
    }

    Masked {
        source: out,
        lines,
        inactive_branches,
    }
}

/// `#if`, `# if` などを (名前, 残り) に分解する。対象外のディレクティブは None。
fn directive(text: &str) -> Option<(&'static str, &str)> {
    let rest = text.strip_prefix('#')?.trim_start();
    for name in ["if", "elif", "else", "endif", "define", "undef"] {
        if let Some(r) = rest.strip_prefix(name)
            && (r.is_empty() || !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        {
            return Some((name, r));
        }
    }
    None
}

fn first_identifier(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let end = s
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    (end > 0).then(|| &s[..end])
}

/// `#if` の条件式を評価する。対応: `||` `&&` `==` `!=` `!` `()` `true` `false` 識別子。
/// 行末の `//` コメントは無視する。
pub fn evaluate(expr: &str, defines: &HashSet<String>) -> bool {
    let tokens = tokenize(expr);
    let mut p = Parser {
        tokens: &tokens,
        pos: 0,
        defines,
    };
    p.or()
}

#[derive(Debug, PartialEq)]
enum Tok<'a> {
    Ident(&'a str),
    Not,
    And,
    Or,
    Eq,
    Ne,
    LParen,
    RParen,
}

fn tokenize(s: &str) -> Vec<Tok<'_>> {
    let mut v = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let two = b.get(i..i + 2);
        let op = match (b[i], two) {
            (_, Some(b"//")) => break,
            (_, Some(b"&&")) => Some((Tok::And, 2)),
            (_, Some(b"||")) => Some((Tok::Or, 2)),
            (_, Some(b"==")) => Some((Tok::Eq, 2)),
            (_, Some(b"!=")) => Some((Tok::Ne, 2)),
            (b'!', _) => Some((Tok::Not, 1)),
            (b'(', _) => Some((Tok::LParen, 1)),
            (b')', _) => Some((Tok::RParen, 1)),
            _ => None,
        };
        if let Some((tok, len)) = op {
            v.push(tok);
            i += len;
        } else if is_ident_byte(b[i]) {
            let start = i;
            while i < b.len() && is_ident_byte(b[i]) {
                i += 1;
            }
            v.push(Tok::Ident(&s[start..i]));
        } else {
            i += 1;
        }
    }
    v
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

struct Parser<'a, 'b> {
    tokens: &'b [Tok<'a>],
    pos: usize,
    defines: &'b HashSet<String>,
}

impl Parser<'_, '_> {
    fn peek(&self) -> Option<&Tok<'_>> {
        self.tokens.get(self.pos)
    }

    fn or(&mut self) -> bool {
        let mut v = self.and();
        while self.peek() == Some(&Tok::Or) {
            self.pos += 1;
            let r = self.and();
            v = v || r;
        }
        v
    }

    fn and(&mut self) -> bool {
        let mut v = self.equality();
        while self.peek() == Some(&Tok::And) {
            self.pos += 1;
            let r = self.equality();
            v = v && r;
        }
        v
    }

    fn equality(&mut self) -> bool {
        let mut v = self.unary();
        loop {
            match self.peek() {
                Some(Tok::Eq) => {
                    self.pos += 1;
                    v = v == self.unary();
                }
                Some(Tok::Ne) => {
                    self.pos += 1;
                    v = v != self.unary();
                }
                _ => return v,
            }
        }
    }

    fn unary(&mut self) -> bool {
        let Some(tok) = self.tokens.get(self.pos) else {
            return false;
        };
        self.pos += 1;
        match tok {
            Tok::Not => !self.unary(),
            Tok::LParen => {
                let v = self.or();
                if self.peek() == Some(&Tok::RParen) {
                    self.pos += 1;
                }
                v
            }
            Tok::Ident("true") => true,
            Tok::Ident("false") => false,
            Tok::Ident(name) => self.defines.contains(*name),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(xs: &[&str]) -> HashSet<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn evaluates_expressions() {
        let d = defs(&["UNITY_EDITOR", "UNITY_2022_3_OR_NEWER"]);
        assert!(evaluate(" UNITY_EDITOR", &d));
        assert!(!evaluate(" !UNITY_EDITOR", &d));
        assert!(evaluate(" UNITY_EDITOR && UNITY_2022_3_OR_NEWER", &d));
        assert!(evaluate(" UNITY_IOS || UNITY_EDITOR", &d));
        assert!(!evaluate(
            " UNITY_EDITOR && !(UNITY_2022_3_OR_NEWER || DEBUG)",
            &d
        ));
        assert!(evaluate(" UNITY_EDITOR == true // comment", &d));
        assert!(evaluate(" UNITY_IOS != UNITY_EDITOR", &d));
        assert!(!evaluate(" false", &d));
    }

    fn mask(src: &str, d: &[&str]) -> (String, Masked) {
        let m = mask_inactive(src.as_bytes(), &defs(d));
        (String::from_utf8(m.source.clone()).unwrap(), m)
    }

    #[test]
    fn keeps_offsets_and_line_count() {
        let src = "a\r\n#if X\r\nb\r\n#else\r\nc\r\n#endif\r\nd\r\n";
        let (out, m) = mask(src, &["X"]);
        assert_eq!(out.len(), src.len());
        assert_eq!(out.matches('\n').count(), src.matches('\n').count());
        assert_eq!(out, "a\r\n     \r\nb\r\n     \r\n \r\n      \r\nd\r\n");
        assert_eq!(m.inactive_branches, 1);
    }

    #[test]
    fn handles_elif_and_nesting() {
        let src = "#if A\na\n#elif B\nb\n#if C\nc\n#endif\n#else\nz\n#endif\n";
        let (out, _) = mask(src, &["B", "C"]);
        let kept: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(kept, ["b", "c"]);
    }

    #[test]
    fn nested_if_inside_inactive_branch_stays_inactive() {
        let src = "#if A\n#if B\nx\n#endif\n#else\ny\n#endif\n";
        let (out, _) = mask(src, &["B"]);
        let kept: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(kept, ["y"]);
    }

    #[test]
    fn handles_bom_before_directive() {
        let src = "\u{feff}#if R3_UGUI_SUPPORT\nclass A {}\n#endif\n";
        let (out, m) = mask(src, &[]);
        assert!(!out.contains("class"));
        assert_eq!(m.lines[0], LineKind::Directive);
    }

    #[test]
    fn honors_define_and_undef() {
        let src = "#define FOO\n#if FOO\na\n#endif\n#undef FOO\n#if FOO\nb\n#endif\n";
        let (out, _) = mask(src, &[]);
        let kept: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(kept, ["a"]);
    }

    #[test]
    fn does_not_treat_identifiers_as_directives() {
        assert_eq!(directive("#ifdef X"), None);
        assert_eq!(directive("#region Foo"), None);
        assert_eq!(directive("# if X"), Some(("if", " X")));
    }
}
