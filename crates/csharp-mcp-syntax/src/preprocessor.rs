//! C# プリプロセッサ（`#if` / `#elif` / `#else` / `#endif` / `#define` / `#undef`）の処理。
//!
//! tree-sitter-c-sharp は `#if` の全分岐を構文木に含めるため、分岐が式や宣言の途中を
//! 分断していると `ERROR` ノードになります（Phase 0 の検証で UniTask などで確認）。
//! そこで、パース前に「無効な分岐」と「ディレクティブ行」を空白で塗りつぶします。
//! 改行は残すので、行番号とバイトオフセットは元のソースと一致したままです。
//!
//! 有効な分岐の中では、ブロックコメント・逐語的文字列（`@"..."`）・生文字列（`"""..."""`）の
//! 状態を行をまたいで追跡し、その中にある `#if` のような行はディレクティブとして扱いません。
//! 無効な分岐の中は C# の仕様どおり字句解析せず、行頭の `#` だけを見ます。

use std::collections::HashSet;

/// 1 行分の判定結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// 通常のコード行（有効な分岐）。
    Active,
    /// 無効な分岐の中の行。
    Inactive,
    /// `#if` などの条件ディレクティブ行、または `#define` / `#undef` 行。
    Directive,
}

/// ディレクティブの対応が取れていない箇所。サーバーはこれを `[WARN]` として返せる。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    /// 対応する `#if` がない `#elif` / `#else` / `#endif`。
    Unmatched,
    /// `#else` の後に `#elif` / `#else` が来た。
    AfterElse,
    /// ファイル末尾まで閉じられていない `#if`（以降はすべて無効扱いになりうる）。
    Unclosed,
}

/// プリプロセッサの問題 1 件。`line` は 0 始まり。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Issue {
    pub line: usize,
    pub kind: IssueKind,
}

/// 無効分岐の塗りつぶし結果。
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Masked {
    /// 塗りつぶし後のソース。長さ・改行位置は元と同じ。
    pub source: Vec<u8>,
    /// 行ごとの判定（0 始まり）。
    pub lines: Vec<LineKind>,
    /// 採用されなかった分岐の数（`[NOTE:PREPROCESSOR inactive_branches=..]` 用）。
    /// 無効な親の中にある分岐も数える。
    pub inactive_branches: usize,
    /// 対応の取れていないディレクティブ。
    pub issues: Vec<Issue>,
    /// 採用された条件分岐の範囲（シンボルへの `[#if ...]` 注記用）。
    pub regions: Vec<Region>,
}

/// 採用された条件分岐 1 つ分の範囲。行は 0 始まりで、`start..end`（ディレクティブ行を含まない）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub start: usize,
    pub end: usize,
    /// この分岐が採用される条件式。例: `UNITY_EDITOR`、`!DEBUG && UNITY_IOS`（`#else` は前の条件の否定）
    pub label: String,
}

impl Masked {
    /// 指定行（0 始まり）を囲む採用分岐の条件を、外側から `&&` でつないだ注記（例: `#if UNITY_EDITOR && ODIN`）。
    pub fn condition_at(&self, line: usize) -> Option<String> {
        let mut enclosing: Vec<&Region> = self
            .regions
            .iter()
            .filter(|r| r.start <= line && line < r.end)
            .collect();
        if enclosing.is_empty() {
            return None;
        }
        // 外側（範囲が広い）から順に並べる。
        enclosing.sort_by_key(|r| (r.start, std::cmp::Reverse(r.end)));
        let conds: Vec<&str> = enclosing.iter().map(|r| r.label.as_str()).collect();
        Some(format!("#if {}", conds.join(" && ")))
    }
}

/// `#if` の入れ子 1 段分の状態。
struct Frame {
    parent_active: bool,
    branch_active: bool,
    any_taken: bool,
    seen_else: bool,
    line: usize,
    /// 採用中の分岐の (開始行, 条件式)。
    open: Option<(usize, String)>,
    /// これまでの分岐の条件（`#elif` / `#else` の注記で否定して使う）。
    prev: Vec<String>,
}

/// 有効な分岐の中で、行をまたいで続く字句の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lex {
    Code,
    BlockComment,
    Verbatim,
    /// 生文字列。値は開始時の `"` の数。
    Raw(usize),
}

/// `defines` を有効シンボルとして、無効分岐とディレクティブ行を空白に置き換える。
pub fn mask_inactive(source: &[u8], defines: &HashSet<String>) -> Masked {
    let mut defines = defines.clone();
    let mut out = source.to_vec();
    let mut lines = Vec::new();
    let mut issues = Vec::new();
    let mut inactive_branches = 0;
    let mut stack: Vec<Frame> = Vec::new();
    let mut lex = Lex::Code;
    let mut regions = Vec::new();

    let mut pos = 0;
    while pos < source.len() {
        let end = line_end(source, pos);
        let line_no = lines.len();
        let bytes = &source[pos..end];
        let active_before = stack
            .last()
            .is_none_or(|f| f.parent_active && f.branch_active);

        // 有効な分岐でコメントや文字列の途中にいる行は、ディレクティブになりえない。
        let found = if active_before && lex != Lex::Code {
            None
        } else {
            directive(bytes)
        };

        let kind = match found {
            Some((Directive::If, rest)) => {
                let taken = active_before && evaluate(&rest, &defines);
                stack.push(Frame {
                    parent_active: active_before,
                    branch_active: taken,
                    any_taken: taken,
                    seen_else: false,
                    line: line_no,
                    open: taken.then(|| (line_no + 1, cond_text(&rest))),
                    prev: vec![cond_text(&rest)],
                });
                if !taken {
                    inactive_branches += 1;
                }
                LineKind::Directive
            }
            Some((d @ (Directive::Elif | Directive::Else), rest)) => {
                match stack.last_mut() {
                    None => issues.push(Issue {
                        line: line_no,
                        kind: IssueKind::Unmatched,
                    }),
                    Some(top) => {
                        if let Some((start, label)) = top.open.take() {
                            regions.push(Region {
                                start,
                                end: line_no,
                                label,
                            });
                        }
                        if top.seen_else {
                            issues.push(Issue {
                                line: line_no,
                                kind: IssueKind::AfterElse,
                            });
                        }
                        let taken = top.parent_active
                            && !top.any_taken
                            && (d == Directive::Else || evaluate(&rest, &defines));
                        top.branch_active = taken;
                        top.any_taken |= taken;
                        top.seen_else |= d == Directive::Else;
                        let mut parts: Vec<String> = top.prev.iter().map(|c| negate(c)).collect();
                        if d == Directive::Elif {
                            parts.push(group(&cond_text(&rest)));
                            top.prev.push(cond_text(&rest));
                        }
                        if taken {
                            top.open = Some((line_no + 1, parts.join(" && ")));
                        }
                        if !taken {
                            inactive_branches += 1;
                        }
                    }
                }
                LineKind::Directive
            }
            Some((Directive::Endif, _)) => {
                match stack.pop() {
                    None => issues.push(Issue {
                        line: line_no,
                        kind: IssueKind::Unmatched,
                    }),
                    Some(top) => {
                        if let Some((start, label)) = top.open {
                            regions.push(Region {
                                start,
                                end: line_no,
                                label,
                            });
                        }
                    }
                }
                LineKind::Directive
            }
            Some((Directive::Define, rest)) => {
                if active_before && let Some(sym) = first_identifier(&rest) {
                    defines.insert(sym.to_string());
                }
                LineKind::Directive
            }
            Some((Directive::Undef, rest)) => {
                if active_before && let Some(sym) = first_identifier(&rest) {
                    defines.remove(sym);
                }
                LineKind::Directive
            }
            None if !active_before => LineKind::Inactive,
            None => {
                lex = scan_line(lex, bytes);
                LineKind::Active
            }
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

    issues.extend(stack.iter().map(|f| Issue {
        line: f.line,
        kind: IssueKind::Unclosed,
    }));
    // 閉じられていない分岐はファイル末尾までとする。
    for f in stack {
        if let Some((start, label)) = f.open {
            regions.push(Region {
                start,
                end: lines.len(),
                label,
            });
        }
    }

    Masked {
        source: out,
        lines,
        inactive_branches,
        issues,
        regions,
    }
}

/// 注記用の条件式。後ろの `//` コメントを落とし、空白を 1 つにまとめる。
fn cond_text(rest: &str) -> String {
    let cond = rest.split("//").next().unwrap_or("");
    cond.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 単独の識別子（`!` 付きを含む）か。
fn is_atom(c: &str) -> bool {
    let c = c.strip_prefix('!').unwrap_or(c);
    !c.is_empty() && c.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
}

/// `&&` でつなぐときに必要ならかっこで囲む。
fn group(c: &str) -> String {
    if is_atom(c) {
        c.to_string()
    } else {
        format!("({c})")
    }
}

fn negate(c: &str) -> String {
    if let Some(inner) = c.strip_prefix('!').filter(|i| is_atom(i)) {
        inner.to_string()
    } else if is_atom(c) {
        format!("!{c}")
    } else {
        format!("!({c})")
    }
}

/// `pos` から始まる行の終端（改行文字を含む）を返す。`\r\n`・`\n`・単独の `\r` を行末とみなす。
fn line_end(source: &[u8], pos: usize) -> usize {
    let mut i = pos;
    while i < source.len() {
        match source[i] {
            b'\n' => return i + 1,
            b'\r' if source.get(i + 1) == Some(&b'\n') => return i + 2,
            b'\r' => return i + 1,
            _ => i += 1,
        }
    }
    source.len()
}

/// 有効な行を走査して、行末時点の字句状態を返す。区切り文字はすべて ASCII なのでバイト単位で安全に扱える。
fn scan_line(mut state: Lex, b: &[u8]) -> Lex {
    let mut i = 0;
    while i < b.len() {
        match state {
            Lex::BlockComment => match b[i..].windows(2).position(|w| w == b"*/") {
                Some(p) => {
                    i += p + 2;
                    state = Lex::Code;
                }
                None => return state,
            },
            Lex::Verbatim => match b[i..].iter().position(|&c| c == b'"') {
                Some(p) if b.get(i + p + 1) == Some(&b'"') => i += p + 2, // "" はエスケープ
                Some(p) => {
                    i += p + 1;
                    state = Lex::Code;
                }
                None => return state,
            },
            Lex::Raw(n) => match b[i..].iter().position(|&c| c == b'"') {
                Some(p) => {
                    let run = quote_run(b, i + p);
                    i += p + run;
                    if run >= n {
                        state = Lex::Code;
                    }
                }
                None => return state,
            },
            Lex::Code => match b[i] {
                b'/' if b.get(i + 1) == Some(&b'/') => return state,
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    state = Lex::BlockComment;
                    i += 2;
                }
                b'"' => {
                    let run = quote_run(b, i);
                    if run >= 3 {
                        state = Lex::Raw(run);
                        i += run;
                    } else if run == 2 {
                        i += 2; // 空文字列 ""
                    } else {
                        i = skip_regular_literal(b, i + 1, b'"');
                    }
                }
                b'\'' => i = skip_regular_literal(b, i + 1, b'\''),
                b'@' | b'$' => {
                    // @"..."、$@"..."、@$"..." は逐語的文字列。$"""...""" などは次の周で生文字列として扱う。
                    let mut j = i;
                    while j < b.len() && (b[j] == b'@' || b[j] == b'$') {
                        j += 1;
                    }
                    let has_at = b[i..j].contains(&b'@');
                    if has_at && b.get(j) == Some(&b'"') {
                        state = Lex::Verbatim;
                        i = j + 1;
                    } else {
                        i = j;
                    }
                }
                _ => i += 1,
            },
        }
    }
    state
}

fn quote_run(b: &[u8], start: usize) -> usize {
    b[start..].iter().take_while(|&&c| c == b'"').count()
}

/// 通常の文字列・文字リテラルを読み飛ばす。閉じなければ行末まで（通常のリテラルは行をまたがない）。
fn skip_regular_literal(b: &[u8], mut i: usize, close: u8) -> usize {
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            c if c == close => return i + 1,
            _ => i += 1,
        }
    }
    b.len()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Directive {
    If,
    Elif,
    Else,
    Endif,
    Define,
    Undef,
}

/// 行頭の `#if` などを (種類, 残り) に分解する。対象外のディレクティブは None。
fn directive(line: &[u8]) -> Option<(Directive, String)> {
    let text = String::from_utf8_lossy(line);
    let text = text.trim_start_matches(|c: char| c == '\u{feff}' || c.is_whitespace());
    let rest = text.strip_prefix('#')?.trim_start();
    for (name, d) in [
        ("if", Directive::If),
        ("elif", Directive::Elif),
        ("else", Directive::Else),
        ("endif", Directive::Endif),
        ("define", Directive::Define),
        ("undef", Directive::Undef),
    ] {
        if let Some(r) = rest.strip_prefix(name)
            && !r.starts_with(is_ident_char)
        {
            return Some((d, r.to_string()));
        }
    }
    None
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn first_identifier(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let end = s.find(|c: char| !is_ident_char(c)).unwrap_or(s.len());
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
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        let op = match (c, next) {
            ('/', Some('/')) => break,
            ('&', Some('&')) => Some(Tok::And),
            ('|', Some('|')) => Some(Tok::Or),
            ('=', Some('=')) => Some(Tok::Eq),
            ('!', Some('=')) => Some(Tok::Ne),
            _ => None,
        };
        if let Some(tok) = op {
            chars.next();
            v.push(tok);
            continue;
        }
        match c {
            '!' => v.push(Tok::Not),
            '(' => v.push(Tok::LParen),
            ')' => v.push(Tok::RParen),
            c if is_ident_char(c) => {
                let mut end = i + c.len_utf8();
                while let Some(&(j, n)) = chars.peek() {
                    if !is_ident_char(n) {
                        break;
                    }
                    end = j + n.len_utf8();
                    chars.next();
                }
                v.push(Tok::Ident(&s[i..end]));
            }
            _ => {} // 空白（全角スペースを含む）など
        }
    }
    v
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

    fn mask(src: &str, d: &[&str]) -> (String, Masked) {
        let m = mask_inactive(src.as_bytes(), &defs(d));
        (String::from_utf8(m.source.clone()).unwrap(), m)
    }

    fn kept(src: &str, d: &[&str]) -> Vec<String> {
        let (out, _) = mask(src, d);
        out.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect()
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

    #[test]
    fn full_width_space_is_whitespace() {
        assert!(evaluate(
            " UNITY_EDITOR\u{3000}// c",
            &defs(&["UNITY_EDITOR"])
        ));
    }

    #[test]
    fn keeps_offsets_and_line_count() {
        let src = "a\r\n#if X\r\nb\r\n#else\r\nc\r\n#endif\r\nd\r\n";
        let (out, m) = mask(src, &["X"]);
        assert_eq!(out.len(), src.len());
        assert_eq!(out, "a\r\n     \r\nb\r\n     \r\n \r\n      \r\nd\r\n");
        assert_eq!(m.lines.len(), 7);
        assert_eq!(m.inactive_branches, 1);
        assert!(m.issues.is_empty());
    }

    #[test]
    fn keeps_offsets_for_multibyte_text_and_missing_final_newline() {
        let src = "#if X\n// あい\n#endif\nclass A {}";
        let (out, m) = mask(src, &[]);
        assert_eq!(out.len(), src.len());
        let nl = |s: &str| s.match_indices('\n').map(|(i, _)| i).collect::<Vec<_>>();
        assert_eq!(nl(&out), nl(src));
        assert!(out.ends_with("class A {}"));
        assert_eq!(m.lines.len(), 4);
    }

    #[test]
    fn lone_carriage_returns_end_lines() {
        let src = "#if X\ra\r#endif\rb\r";
        let (out, m) = mask(src, &[]);
        assert_eq!(m.lines.len(), 4);
        assert!(out.contains('b') && !out.contains('a'));
    }

    #[test]
    fn handles_elif_and_nesting() {
        let src = "#if A\na\n#elif B\nb\n#if C\nc\n#endif\n#else\nz\n#endif\n";
        assert_eq!(kept(src, &["B", "C"]), ["b", "c"]);
    }

    #[test]
    fn elif_after_taken_if_is_inactive_even_when_true() {
        assert_eq!(kept("#if A\na\n#elif B\nb\n#endif\n", &["A", "B"]), ["a"]);
    }

    #[test]
    fn nested_if_inside_inactive_branch_stays_inactive() {
        let src = "#if A\n#if B\nx\n#endif\n#else\ny\n#endif\n";
        assert_eq!(kept(src, &["B"]), ["y"]);
    }

    #[test]
    fn handles_bom_and_indented_directives() {
        let src = "\u{feff}#if R3_UGUI_SUPPORT\nclass A {}\n    #endif\nclass B {}\n";
        let (out, m) = mask(src, &[]);
        assert!(!out.contains("class A"));
        assert!(out.contains("class B"));
        assert_eq!(m.lines[0], LineKind::Directive);
        assert_eq!(m.lines[2], LineKind::Directive);
    }

    #[test]
    fn honors_define_and_undef_only_in_active_code() {
        let src = "#define FOO\n#if FOO\na\n#endif\n#undef FOO\n#if FOO\nb\n#endif\n";
        assert_eq!(kept(src, &[]), ["a"]);
        let src = "#if NEVER\n#define BAR\n#endif\n#if BAR\nb\n#endif\n";
        assert!(kept(src, &[]).is_empty());
    }

    #[test]
    fn does_not_treat_identifiers_as_directives() {
        assert_eq!(directive(b"#ifdef X"), None);
        assert_eq!(directive(b"#region Foo"), None);
        assert_eq!(
            directive(b"# if X"),
            Some((Directive::If, " X".to_string()))
        );
    }

    #[test]
    fn ignores_directive_lines_inside_verbatim_strings() {
        let src = "class A { string s = @\"\n#if FOO\n\"; int x; }\nclass B {}\n";
        let (out, m) = mask(src, &[]);
        assert_eq!(out, src);
        assert_eq!(m.lines[1], LineKind::Active);
    }

    #[test]
    fn verbatim_string_escaped_quotes_do_not_end_it() {
        let src = "var s = $@\"a \"\"\n#endif\n\";\nclass B {}\n";
        let (out, m) = mask(src, &[]);
        assert_eq!(out, src);
        assert!(m.issues.is_empty());
    }

    #[test]
    fn ignores_directive_lines_inside_block_comments() {
        let src = "/*\n#if FOO\n*/\nclass B {}\n";
        let (out, m) = mask(src, &[]);
        assert_eq!(out, src);
        assert!(m.issues.is_empty());
    }

    #[test]
    fn ignores_directive_lines_inside_raw_strings() {
        let src =
            "#if A\nvar s = $\"\"\"\n#endif\n\"\" still inside\n\"\"\";\n#endif\nclass B {}\n";
        let (out, m) = mask(src, &["A"]);
        assert!(m.issues.is_empty());
        assert_eq!(m.lines[2], LineKind::Active);
        assert_eq!(m.lines[5], LineKind::Directive);
        assert!(out.contains("class B"));
    }

    #[test]
    fn single_line_literals_and_comments_do_not_leak_state() {
        let src = "var a = \"/*\"; var b = '\"'; var c = \"\"; // /*\n#if X\nx\n#endif\n";
        assert_eq!(
            kept(src, &[]),
            ["var a = \"/*\"; var b = '\"'; var c = \"\"; // /*"]
        );
    }

    #[test]
    fn inactive_branches_are_not_lexed() {
        // 無効分岐の中の開きっぱなしのコメントや文字列は、後続の判定に影響しない（C# の仕様どおり）。
        let src = "#if X\n/* @\"\n#endif\nclass B {}\n";
        let (out, m) = mask(src, &[]);
        assert!(out.contains("class B"));
        assert!(m.issues.is_empty());
    }

    #[test]
    fn records_taken_regions_for_annotations() {
        let src = "a\n#if UNITY_EDITOR // editor only\nb\n#if X\nc\n#else\nd\n#endif\n#endif\ne\n";
        let (_, m) = mask(src, &["UNITY_EDITOR"]);
        assert_eq!(m.condition_at(0), None);
        assert_eq!(m.condition_at(2).as_deref(), Some("#if UNITY_EDITOR"));
        assert_eq!(m.condition_at(4).as_deref(), Some("#if UNITY_EDITOR"));
        assert_eq!(m.condition_at(6).as_deref(), Some("#if UNITY_EDITOR && !X"));
        assert_eq!(m.condition_at(9), None);

        // #elif は前の条件の否定とつなぐ。式はかっこで囲む。
        let src = "#if A || B\nx\n#elif C\ny\n#else\nz\n#endif\n";
        let (_, m) = mask(src, &["C"]);
        assert_eq!(m.condition_at(3).as_deref(), Some("#if !(A || B) && C"));
        let (_, m) = mask(src, &[]);
        assert_eq!(m.condition_at(5).as_deref(), Some("#if !(A || B) && !C"));

        // 閉じられていない #if はファイル末尾まで
        let (_, m) = mask("#if A\nx\n", &["A"]);
        assert_eq!(m.condition_at(1).as_deref(), Some("#if A"));
    }

    #[test]
    fn reports_unbalanced_directives() {
        let (_, m) = mask("#endif\n#if A\n#else\n#else\n", &[]);
        assert_eq!(
            m.issues,
            [
                Issue {
                    line: 0,
                    kind: IssueKind::Unmatched
                },
                Issue {
                    line: 3,
                    kind: IssueKind::AfterElse
                },
                Issue {
                    line: 1,
                    kind: IssueKind::Unclosed
                },
            ]
        );
    }
}
