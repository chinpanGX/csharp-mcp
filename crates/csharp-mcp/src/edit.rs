//! `edit_symbol`: シンボル単位の安全な書き換え（仕様 5 章ツール 4）。
//!
//! 1. 書き込み範囲のチェック（シンボリックリンク経由・読み取り専用ファイルへの書き込みは拒否）
//! 2. アンカーの解決と `expected_hash` による楽観ロック
//! 3. `new_code` 単体を構文チェックし（`#if` の対応も見る）、元テキストを部分置換する。
//!    改行コード（CRLF / LF）・BOM・インデントは元ファイルに合わせ、複数行の文字列リテラルの中身は変えない
//! 4. 置換後のファイルを再パースし、構文エラーや `#if` の不整合が増えたら書き込まない
//! 5. 書き込みは 1 つずつ。直前にファイルが変わっていないか確かめ、同じフォルダの一時ファイルから置き換える

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use csharp_mcp_syntax::symbols::Symbol;

use crate::format::{escape, row};
use crate::tools::{Context, Encoding, Resolved, resolve_anchor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditAction {
    ReplaceBody,
    ReplaceMember,
    InsertAfter,
    InsertBefore,
    DeleteMember,
    AddUsings,
}

impl EditAction {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "replace_body" => Ok(Self::ReplaceBody),
            "replace_member" => Ok(Self::ReplaceMember),
            "insert_after" => Ok(Self::InsertAfter),
            "insert_before" => Ok(Self::InsertBefore),
            "delete_member" => Ok(Self::DeleteMember),
            "add_usings" => Ok(Self::AddUsings),
            other => Err(format!(
                "action must be replace_body, replace_member, insert_after, insert_before, delete_member or add_usings (got {other})"
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::ReplaceBody => "replace_body",
            Self::ReplaceMember => "replace_member",
            Self::InsertAfter => "insert_after",
            Self::InsertBefore => "insert_before",
            Self::DeleteMember => "delete_member",
            Self::AddUsings => "add_usings",
        }
    }
}

pub struct EditRequest {
    pub path: String,
    pub action: EditAction,
    pub anchor: Option<String>,
    /// 省くと、アンカーの末尾の `#hash` を使う。
    pub expected_hash: Option<String>,
    pub new_code: Option<String>,
}

/// 置換 1 回分の結果。
struct Change {
    range: Range<usize>,
    text: String,
    /// 結果のシンボルを探す位置（編集後のファイルで、ここから `text` の長さの範囲で最初に始まるシンボル）。
    focus: Option<usize>,
    /// 出力の補足（`added=...`、削除した行範囲など）。
    extra: Vec<String>,
}

pub fn edit_symbol(ctx: &Context, req: &EditRequest) -> Result<String, String> {
    let action = req.action;
    let code = req.new_code.as_deref().filter(|c| !c.trim().is_empty());
    if code.is_none() && action != EditAction::DeleteMember {
        return Err(format!("new_code is required for {}", action.name()));
    }
    if req.anchor.is_none() && action != EditAction::AddUsings {
        return Err(format!("anchor is required for {}", action.name()));
    }

    let path = ctx
        .guard
        .resolve_write(&req.path)
        .map_err(|e| e.to_string())?;
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!(
            "refusing to write through a symbolic link: {}",
            req.path
        ));
    }
    if !path.is_file() {
        return Err(format!("not found: {}", req.path));
    }
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("cs"))
    {
        return Err(format!("edit_symbol only edits .cs files: {}", req.path));
    }
    // 大文字小文字だけ違うパスで置き換えるとファイル名が変わるので、ディスク上の実際の名前を使う。
    let real = dunce::canonicalize(&path).map_err(|e| format!("cannot open {}: {e}", req.path))?;

    let _writer = ctx.write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let before = Stamp::of(&real).map_err(|e| format!("cannot open {}: {e}", req.path))?;
    if before.readonly {
        return Err(format!(
            "{} is read-only (not checked out in version control?); the file was not changed",
            req.path
        ));
    }

    let parsed = ctx.parse_file(&real)?;
    if parsed.encoding != Encoding::Utf8 {
        return Err(format!(
            "{} is not valid UTF-8; edit_symbol only writes UTF-8 files (save it as UTF-8 first)",
            parsed.display
        ));
    }
    let src = parsed.source.as_slice();
    let text = std::str::from_utf8(src).expect("checked as UTF-8 above");
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let f = &parsed.symbols;
    let defines = ctx.workspace().defines_for(&real);
    let code_lf = code.map(normalize_code).unwrap_or_default();

    // 省ける項目に空文字を送るクライアントがあるので、空文字は省いたものとして扱う。
    let expected = match req
        .expected_hash
        .as_deref()
        .filter(|h| !h.trim().is_empty())
    {
        Some(h) => h,
        None if action != EditAction::AddUsings => req
            .anchor
            .as_deref()
            .and_then(|a| a.trim().split_once('#'))
            .map(|(_, h)| h)
            .ok_or("expected_hash is required unless the anchor ends with its #hash")?,
        None => {
            return Err(
                "expected_hash (the file_hash from get_outline) is required for add_usings".into(),
            );
        }
    };
    // 書き換えた宣言の名前と引数が変わらなければ、新しいハッシュだけを返す(アンカーは AI が知っている)。
    let mut target_key = None;
    let change = if action == EditAction::AddUsings {
        if expected != f.file_hash {
            return Err(format!(
                "conflict: {} changed (expected file_hash {}, current {}). Re-read the file and retry",
                parsed.display, expected, f.file_hash
            ));
        }
        add_usings(text, &f.usings, &code_lf, nl, &defines)
    } else {
        let anchor = req.anchor.as_deref().unwrap_or_default();
        let index = match resolve_anchor(f, anchor) {
            Resolved::Found(i) | Resolved::Stale { index: i, .. } => i,
            Resolved::Ambiguous(c) => {
                return Err(format!(
                    "anchor {anchor} is ambiguous; candidates: {}",
                    c.join(", ")
                ));
            }
            Resolved::NotFound => {
                return Err(format!(
                    "anchor {anchor} not found in {}. Use get_outline to list anchors",
                    parsed.display
                ));
            }
        };
        let s = &f.symbols[index];
        if s.hash != expected {
            return Err(format!(
                "conflict: the declaration changed (expected hash {}, current {}); current anchor is {}. Re-read it with get_symbol_body and retry",
                expected,
                s.hash,
                s.anchor()
            ));
        }
        // `int a, b;` は名前ごとにシンボルがあるが、宣言は 1 つ。
        let siblings: Vec<&Symbol> = f
            .symbols
            .iter()
            .filter(|o| o.byte_range == s.byte_range && o.name != s.name)
            .collect();
        let several = |what: &str| {
            format!(
                "{} is declared together with {} in one statement (several names in one declaration); {what}",
                s.name,
                siblings
                    .iter()
                    .map(|o| o.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        if !siblings.is_empty() && action == EditAction::DeleteMember {
            return Err(several(
                "use replace_member with code that keeps the other names",
            ));
        }
        if !siblings.is_empty()
            && action == EditAction::ReplaceMember
            && !siblings.iter().all(|o| mentions(&code_lf, &o.name))
        {
            return Err(several(
                "new_code must keep the other names, or they would be lost",
            ));
        }

        if matches!(action, EditAction::ReplaceBody | EditAction::ReplaceMember) {
            target_key = Some(s.anchor_key());
        }
        let ind = Indent::of(text, s.byte_range.start);
        let member_wrap = if s.depth == 0 {
            Wrap::TopLevel
        } else {
            Wrap::Members
        };
        match action {
            EditAction::ReplaceMember => {
                // 本体の中で閉じている #if は問題ないが、属性だけを囲む #if は宣言の外に #if が残る。
                if directive_depth(&text[s.byte_range.clone()]) != (0, 0) {
                    return Err(format!(
                        "{} contains #if/#endif lines (e.g. an attribute wrapped in #if UNITY_EDITOR); use replace_body, or delete_member and insert the new code",
                        s.anchor()
                    ));
                }
                let strings = validate_code(&code_lf, member_wrap, &defines)?;
                // 新しいコードがドキュメントコメントから始まるなら、古いドキュメントコメントも置き換える。
                let with_doc = code_lf.trim_start().starts_with("///");
                let start = if with_doc {
                    doc_start(text, s.byte_range.start)
                } else {
                    s.byte_range.start
                };
                Change {
                    range: start..s.byte_range.end,
                    text: reindent(&code_lf, &ind, nl, with_doc, &strings),
                    focus: Some(start),
                    extra: vec![],
                }
            }
            EditAction::ReplaceBody => replace_body(src, s, &code_lf, &ind, nl, &defines)?,
            EditAction::InsertAfter => {
                let strings = validate_code(&code_lf, member_wrap, &defines)?;
                let pos = line_content_end(text, s.byte_range.end);
                let sep = separator(s, &code_lf, nl);
                Change {
                    range: pos..pos,
                    text: format!("{sep}{}", reindent(&code_lf, &ind, nl, true, &strings)),
                    focus: Some(pos + sep.len()),
                    extra: vec![],
                }
            }
            EditAction::InsertBefore => {
                let strings = validate_code(&code_lf, member_wrap, &defines)?;
                let pos = attached_start(text, &s.byte_range)?;
                let sep = separator(s, &code_lf, nl);
                Change {
                    range: pos..pos,
                    text: format!("{}{sep}", reindent(&code_lf, &ind, nl, true, &strings)),
                    focus: Some(pos),
                    extra: vec![],
                }
            }
            EditAction::DeleteMember => delete_member(text, s)?,
            EditAction::AddUsings => unreachable!("handled above"),
        }
    };

    let mut new_src = Vec::with_capacity(src.len() + change.text.len());
    new_src.extend_from_slice(&src[..change.range.start]);
    new_src.extend_from_slice(change.text.as_bytes());
    new_src.extend_from_slice(&src[change.range.end..]);

    if new_src != src {
        check_file(src, &new_src, &defines)?;
        // 読み込んでから今までの間に、エディターや Unity が保存していないか。
        if Stamp::of(&real).ok().as_ref() != Some(&before) {
            return Err(format!(
                "conflict: {} was modified while editing; the file was not changed. Re-read it and retry",
                parsed.display
            ));
        }
        write_atomically(&real, &new_src)
            .map_err(|e| format!("failed to write {}: {e}", parsed.display))?;
        ctx.cache.invalidate(&real);
        ctx.cache.invalidate(&path);
        ctx.record_write(&real, &new_src);
    }

    let after = ctx.parse_file(&real)?;
    let mut cols = vec!["OK".to_string()];
    let focus = change.focus.and_then(|pos| {
        let end = pos + change.text.len().max(1);
        after
            .symbols
            .symbols
            .iter()
            .find(|s| s.byte_range.start >= pos && s.byte_range.start < end)
    });
    match focus {
        Some(s) if target_key.as_ref() == Some(&s.anchor_key()) => {
            cols.push(format!("hash={}", s.hash));
        }
        Some(s) => cols.push(format!("new_anchor={}", escape(&s.anchor()))),
        None => {}
    }
    cols.extend(change.extra);
    cols.push(format!("file_hash={}", after.symbols.file_hash));
    if let Some(s) = focus {
        cols.push(format!("lines=L{}-L{}", s.start_line, s.end_line));
    }
    let refs: Vec<&str> = cols.iter().map(String::as_str).collect();
    Ok(row(&refs) + "\n")
}

/// 書き込み直前の変更検出に使う、ファイルの状態。
#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    readonly: bool,
}

impl Stamp {
    fn of(path: &Path) -> std::io::Result<Self> {
        let m = fs::metadata(path)?;
        Ok(Stamp {
            len: m.len(),
            modified: m.modified().ok(),
            readonly: m.permissions().readonly(),
        })
    }
}

/// `name` が識別子として `code` に現れるか。
fn mentions(code: &str, name: &str) -> bool {
    code.match_indices(name).any(|(i, _)| {
        let ok = |c: Option<char>| !c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        ok(code[..i].chars().next_back()) && ok(code[i + name.len()..].chars().next())
    })
}

fn has_directive(text: &str) -> bool {
    text.lines().any(|l| l.trim_start().starts_with('#'))
}

/// 改行を LF にそろえ、前後の空行を落とす。
fn normalize_code(code: &str) -> String {
    let lf = code.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = lf.lines().collect();
    let first = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(0);
    let last = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(0, |i| i + 1);
    lines[first..last.max(first)].join("\n")
}

/// 宣言のインデント。
struct Indent {
    /// 宣言の行頭の空白。
    base: String,
    /// 1 段分（タブを使うファイルならタブ）。
    unit: String,
}

impl Indent {
    fn of(text: &str, decl_start: usize) -> Self {
        let ls = line_start(text, decl_start);
        let base: String = text[ls..]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let tabs =
            base.contains('\t') || (base.is_empty() && text.lines().any(|l| l.starts_with('\t')));
        Indent {
            base,
            unit: if tabs { "\t".into() } else { "    ".into() },
        }
    }

    fn deeper(&self) -> Indent {
        Indent {
            base: format!("{}{}", self.base, self.unit),
            unit: self.unit.clone(),
        }
    }

    fn tabs(&self) -> bool {
        self.unit == "\t"
    }
}

fn line_start(text: &str, pos: usize) -> usize {
    text[..pos].rfind('\n').map_or(0, |i| i + 1)
}

/// `pos` を含む行の内容の終わり（改行文字の直前）。
fn line_content_end(text: &str, pos: usize) -> usize {
    let end = text[pos..].find('\n').map_or(text.len(), |i| pos + i);
    if end > 0 && text.as_bytes()[end - 1] == b'\r' {
        end - 1
    } else {
        end
    }
}

/// `pos` を含む行の次の行の先頭。
fn next_line_start(text: &str, pos: usize) -> usize {
    text[pos..].find('\n').map_or(text.len(), |i| pos + i + 1)
}

/// 宣言の直前に続く `///` コメントを含めた、宣言の行頭。
fn doc_start(text: &str, decl_start: usize) -> usize {
    let mut start = line_start(text, decl_start);
    while start > 0 {
        let prev = line_start(text, start - 1);
        if text[prev..start].trim_start().starts_with("///") {
            start = prev;
        } else {
            break;
        }
    }
    start
}

/// `#if` / `#endif` の深さの変化と、途中の最小値（行頭の `#` だけを見る）。
fn directive_depth(text: &str) -> (i32, i32) {
    let (mut depth, mut min) = (0, 0);
    for l in text.lines() {
        let t = l.trim_start();
        if let Some(rest) = t.strip_prefix('#') {
            let word = rest.trim_start();
            if word.starts_with("if") && !word.starts_with("ifdef") {
                depth += 1;
            } else if word.starts_with("endif") {
                depth -= 1;
                min = min.min(depth);
            }
        }
    }
    (depth, min)
}

/// 宣言に付いているもの（`///` コメントと、属性だけを囲む `#if`）を含めた開始位置。
/// 宣言の範囲に対応する `#if` のない `#endif` があれば（`#if UNITY_EDITOR` で囲んだ属性）、
/// 上にさかのぼってその `#if` の行から始める。
fn attached_start(text: &str, decl: &Range<usize>) -> Result<usize, String> {
    let start = doc_start(text, decl.start);
    let mut need = -directive_depth(&text[start..decl.end]).1;
    let mut s = start;
    while need > 0 {
        if s == 0 {
            return Err(
                "unbalanced #if/#endif around the declaration; edit the file manually".to_string(),
            );
        }
        let prev = line_start(text, s - 1);
        if let Some(rest) = text[prev..s].trim_start().strip_prefix('#') {
            let word = rest.trim_start();
            if word.starts_with("endif") {
                need += 1;
            } else if word.starts_with("if") {
                need -= 1;
            }
        }
        s = prev;
    }
    Ok(if s == start {
        start
    } else {
        doc_start(text, s)
    })
}

/// 宣言かコードのどちらかが複数行なら、空行で区切る。
fn separator(s: &Symbol, code: &str, nl: &str) -> String {
    if s.start_line != s.end_line || code.lines().count() > 1 {
        format!("{nl}{nl}")
    } else {
        nl.to_string()
    }
}

/// コードの共通インデントを外し、`ind` を付け直して改行コードをそろえる。
/// - `indent_first` が false なら 1 行目には付けない（元の行頭の空白をそのまま使う場合）
/// - `strings` の行（複数行の文字列リテラルの 2 行目以降）はそのまま残す
/// - タブのファイルでは、相対インデントの空白 4 つをタブ 1 つにする
fn reindent(
    code: &str,
    ind: &Indent,
    nl: &str,
    indent_first: bool,
    strings: &HashSet<usize>,
) -> String {
    let lines: Vec<&str> = code.lines().collect();
    let common = lines
        .iter()
        .enumerate()
        .filter(|(i, l)| !strings.contains(i) && !l.trim().is_empty())
        .map(|(_, l)| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str(nl);
        }
        if strings.contains(&i) {
            out.push_str(l);
            continue;
        }
        if l.trim().is_empty() {
            continue;
        }
        let rel = l.get(common..).unwrap_or(l.trim_start()).trim_end();
        let body = rel.trim_start_matches([' ', '\t']);
        let lead = &rel[..rel.len() - body.len()];
        if i > 0 || indent_first {
            out.push_str(&ind.base);
        }
        if ind.tabs() {
            let spaces: usize = lead.chars().map(|c| if c == '\t' { 4 } else { 1 }).sum();
            out.push_str(&"\t".repeat(spaces / 4));
            out.push_str(&" ".repeat(spaces % 4));
        } else {
            out.push_str(lead);
        }
        out.push_str(body);
    }
    out
}

/// `new_code` を単体で構文チェックするときの包み方。
#[derive(Clone, Copy)]
enum Wrap {
    /// ファイルのトップレベル（名前空間・型）
    TopLevel,
    /// 型のメンバー
    Members,
    /// メソッド本体の文
    Statements,
    /// `{ ... }` を含むメソッド本体
    Block,
    /// `{ ... }` を含む型の本体
    TypeBody,
    /// enum のメンバー
    EnumMembers,
    /// `{ ... }` を含む enum の本体
    EnumBody,
}

/// `new_code` を単体でパースし、構文エラーと `#if` の不整合を調べる。
/// 戻り値は、複数行の文字列リテラルの 2 行目以降にあたる行番号（0 始まり、インデントを変えない行）。
fn validate_code(
    code: &str,
    wrap: Wrap,
    defines: &HashSet<String>,
) -> Result<HashSet<usize>, String> {
    let (prefix, suffix) = match wrap {
        Wrap::TopLevel => ("", ""),
        Wrap::Members => ("class __Edit {\n", "\n}"),
        Wrap::Statements => ("class __Edit { void __M() {\n", "\n} }"),
        Wrap::Block => ("class __Edit { void __M()\n", "\n}"),
        Wrap::TypeBody => ("class __Edit\n", ""),
        Wrap::EnumMembers => ("enum __Edit {\n", "\n}"),
        Wrap::EnumBody => ("enum __Edit\n", ""),
    };
    let offset = prefix.lines().count();
    let wrapped = format!("{prefix}{code}{suffix}");
    let masked = csharp_mcp_syntax::preprocessor::mask_inactive(wrapped.as_bytes(), defines);
    if !masked.issues.is_empty() {
        return Err(
            "new_code has unbalanced #if/#endif directives; the file was not changed".to_string(),
        );
    }
    let mut parser = csharp_mcp_syntax::new_parser();
    let (tree, _) = csharp_mcp_syntax::parse(&mut parser, wrapped.as_bytes(), defines);
    if let Some(&(row, _)) = error_locations(&tree).first() {
        let line = row.saturating_sub(offset);
        let excerpt = code.lines().nth(line).unwrap_or("").trim();
        return Err(format!(
            "new_code has a syntax error (line {} of new_code: `{}`); the file was not changed",
            line + 1,
            excerpt.chars().take(80).collect::<String>()
        ));
    }
    let mut strings = HashSet::new();
    let mut cursor = tree.walk();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let multi_line_string = matches!(
            node.kind(),
            "verbatim_string_literal" | "raw_string_literal" | "interpolated_string_expression"
        ) && node.end_position().row > node.start_position().row;
        if multi_line_string {
            for r in node.start_position().row + 1..=node.end_position().row {
                if r >= offset {
                    strings.insert(r - offset);
                }
            }
            continue;
        }
        stack.extend(node.children(&mut cursor));
    }
    Ok(strings)
}

/// 構文エラーの位置（0 始まりの行, バイト位置）。tree-sitter は MISSING を隠しノードに入れることがあるので、
/// 「エラーを含むが、子にはエラーを含まないノード」もエラーの位置として数える。
fn error_locations(tree: &tree_sitter::Tree) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if !tree.root_node().has_error() {
        return out;
    }
    let mut cursor = tree.walk();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if !node.has_error() {
            continue;
        }
        let children: Vec<_> = node.children(&mut cursor).collect();
        let child_has_error = children.iter().any(|c| c.has_error());
        if node.is_error() || node.is_missing() || !child_has_error {
            out.push((node.start_position().row, node.start_byte()));
        }
        if !node.is_error() {
            stack.extend(children.into_iter().filter(|c| c.has_error()));
        }
    }
    out.sort();
    out
}

fn replace_body(
    src: &[u8],
    s: &Symbol,
    code: &str,
    ind: &Indent,
    nl: &str,
    defines: &HashSet<String>,
) -> Result<Change, String> {
    let mut parser = csharp_mcp_syntax::new_parser();
    let (tree, _) = csharp_mcp_syntax::parse(&mut parser, src, defines);
    let node = find_node(tree.root_node(), &s.byte_range)
        .ok_or_else(|| format!("cannot locate {} in the syntax tree", s.anchor()))?;
    let body = node
        .child_by_field_name("body")
        .filter(|b| {
            matches!(
                b.kind(),
                "block" | "declaration_list" | "enum_member_declaration_list"
            )
        })
        .ok_or_else(|| {
            format!(
                "{} has no block body (e.g. an expression body or auto-property); use replace_member",
                s.anchor()
            )
        })?;
    let trimmed = code.trim();
    let braced = trimmed.starts_with('{') && trimmed.ends_with('}');
    let wrap = match (body.kind(), braced) {
        ("block", false) => Wrap::Statements,
        ("block", true) => Wrap::Block,
        ("declaration_list", false) => Wrap::Members,
        ("declaration_list", true) => Wrap::TypeBody,
        (_, false) => Wrap::EnumMembers,
        (_, true) => Wrap::EnumBody,
    };
    let strings = validate_code(code, wrap, defines)?;
    let text = if braced {
        reindent(code, ind, nl, false, &strings)
    } else {
        let inner = reindent(code, &ind.deeper(), nl, true, &strings);
        format!("{{{nl}{inner}{nl}{}}}", ind.base)
    };
    Ok(Change {
        range: body.byte_range(),
        text,
        focus: Some(s.byte_range.start),
        extra: vec![],
    })
}

fn find_node<'t>(
    root: tree_sitter::Node<'t>,
    range: &Range<usize>,
) -> Option<tree_sitter::Node<'t>> {
    let mut node = root.descendant_for_byte_range(range.start, range.end)?;
    loop {
        if node.byte_range() == *range {
            return Some(node);
        }
        if node.start_byte() < range.start || node.end_byte() > range.end {
            return None;
        }
        node = node.parent()?;
    }
}

fn delete_member(text: &str, s: &Symbol) -> Result<Change, String> {
    let r = &s.byte_range;
    let ls = line_start(text, r.start);
    let own_start = text[ls..r.start].trim().is_empty();
    let rest = &text[r.end..line_content_end(text, r.end)];
    let own_end = rest.trim().is_empty() || rest.trim_start().starts_with("//");
    let removed = format!("removed=L{}-L{}", s.start_line, s.end_line);
    if !(own_start && own_end) {
        if has_directive(&text[r.clone()]) {
            return Err("the declaration shares lines with other code and contains #if/#endif; edit the file manually".to_string());
        }
        return Ok(Change {
            range: r.clone(),
            text: String::new(),
            focus: None,
            extra: vec![removed],
        });
    }
    // 属性だけを囲む #if ... #endif も一緒に消す。
    let mut start = attached_start(text, r)?;
    let mut end = next_line_start(text, r.end);
    if directive_depth(&text[start..end]).0 != 0 {
        return Err("unbalanced #if/#endif in the declaration; edit the file manually".to_string());
    }
    // 空行が二重にならないよう、前後どちらかの空行を 1 つ消す。
    let blank = |a: usize, b: usize| text[a..b].trim().is_empty();
    let prev_start = if start > 0 {
        Some(line_start(text, start - 1))
    } else {
        None
    };
    let next_end = next_line_start(text, end.min(text.len()));
    let prev_blank = prev_start.is_some_and(|p| blank(p, start));
    let next_blank = end < text.len() && blank(end, next_end);
    let prev_text = prev_start.map_or("", |p| text[p..start].trim());
    let next_text = if end < text.len() {
        text[end..next_end].trim()
    } else {
        ""
    };
    if prev_blank && (next_blank || next_text.starts_with('}')) {
        start = prev_start.unwrap_or(start);
    } else if next_blank && (prev_text.ends_with('{') || prev_start.is_none()) {
        end = next_end;
    }
    Ok(Change {
        range: start..end,
        text: String::new(),
        focus: None,
        extra: vec![removed],
    })
}

fn add_usings(
    text: &str,
    existing: &[String],
    code: &str,
    nl: &str,
    defines: &HashSet<String>,
) -> Change {
    let mut wanted: Vec<String> = Vec::new();
    for part in code.split([',', ';', '\n']) {
        let mut name = part.trim();
        if let Some(rest) = name.strip_prefix("using")
            && rest.starts_with(char::is_whitespace)
        {
            name = rest.trim();
        }
        if !name.is_empty()
            && !existing.iter().any(|e| e == name)
            && !wanted.iter().any(|w| w == name)
        {
            wanted.push(name.to_string());
        }
    }
    if wanted.is_empty() {
        return Change {
            range: 0..0,
            text: String::new(),
            focus: None,
            extra: vec!["added=-".to_string()],
        };
    }
    let added = format!("added={}", escape(&wanted.join(", ")));
    let lines: String = wanted.iter().map(|w| format!("using {w};{nl}")).collect();

    // `#if` の外にある最後のトップレベル using の次の行に入れる。
    // なければファイルの先頭（BOM の後）に、空行を付けて入れる。
    let mut parser = csharp_mcp_syntax::new_parser();
    let (tree, masked) = csharp_mcp_syntax::parse(&mut parser, text.as_bytes(), defines);
    let root = tree.root_node();
    let mut cursor = root.walk();
    let last_using = root
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "using_directive")
        .filter(|n| masked.condition_at(n.start_position().row).is_none())
        .last();
    let (pos, insert) = match last_using {
        Some(u) => (next_line_start(text, u.end_byte()), lines),
        None => {
            let bom = if text.starts_with('\u{feff}') { 3 } else { 0 };
            (bom, format!("{lines}{nl}"))
        }
    };
    // 最終行に改行がないファイルで、最後の using の後ろに足す場合
    let insert = if pos == text.len() && !text.is_empty() && !text.ends_with('\n') {
        format!("{nl}{insert}")
    } else {
        insert
    };
    Change {
        range: pos..pos,
        text: insert,
        focus: None,
        extra: vec![added],
    }
}

/// 置換後のファイル全体を確かめる（新しいコード単体のチェックに加えて）。
/// 構文エラーの数や `#if` の不整合が増えたら中断する。もともとあったエラーは問わない。
fn check_file(old: &[u8], new: &[u8], defines: &HashSet<String>) -> Result<(), String> {
    let issues = |src: &[u8]| {
        csharp_mcp_syntax::preprocessor::mask_inactive(src, defines)
            .issues
            .len()
    };
    if issues(new) > issues(old) {
        return Err(
            "the edit would unbalance #if/#endif directives; the file was not changed".to_string(),
        );
    }
    let mut parser = csharp_mcp_syntax::new_parser();
    let (old_tree, _) = csharp_mcp_syntax::parse(&mut parser, old, defines);
    let (new_tree, _) = csharp_mcp_syntax::parse(&mut parser, new, defines);
    let before = error_locations(&old_tree);
    let after = error_locations(&new_tree);
    if after.len() > before.len() || (before.is_empty() && !after.is_empty()) {
        let near: Vec<String> = after
            .iter()
            .take(3)
            .map(|(r, _)| format!("L{}", r + 1))
            .collect();
        return Err(format!(
            "the edit would introduce a syntax error (near {}); the file was not changed",
            near.join(", ")
        ));
    }
    Ok(())
}

/// 同じフォルダの一時ファイルに書いてから、元のファイルと置き換える。
fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let tmp: PathBuf = dir.join(format!(
        ".{name}.{}-{}-{nanos}.csharp-mcp.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| {
        // create_new: 既存のファイル（置かれたシンボリックリンクを含む）には書かない。
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if let Ok(meta) = fs::metadata(path) {
            fs::set_permissions(&tmp, meta.permissions())?;
        }
        rename_with_retry(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Windows ではウイルス対策やインデクサーが一瞬ファイルを開いていて置き換えに失敗することがあるので、少し待って再試行する。
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let tries = if cfg!(windows) { 5 } else { 1 };
    let mut last = None;
    for i in 0..tries {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        if i + 1 < tries {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    Err(last.expect("at least one try"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::PathGuard;
    use crate::tools::{Resolved, resolve_anchor};
    use crate::workspace::Workspace;
    use std::fs;
    use std::path::PathBuf;

    const PLAYER: &str = "\u{feff}using UnityEngine;

namespace Game
{
    public class Player : MonoBehaviour
    {
        /// <summary>Speed.</summary>
        [SerializeField] private float speed;

        public void Move(int x)
        {
            transform.position += Vector3.right * x;
        }

        public int Hp => 10;
    }
}
";

    fn crlf(s: &str) -> String {
        s.replace('\n', "\r\n")
    }

    fn setup(files: &[(&str, &str)], read_only: bool) -> (tempfile::TempDir, Context) {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("Assets")).unwrap();
        fs::create_dir_all(d.path().join("Library")).unwrap();
        // Unity のプロジェクトにする
        fs::create_dir_all(d.path().join("ProjectSettings")).unwrap();
        fs::write(d.path().join("ProjectSettings/ProjectVersion.txt"), "").unwrap();
        for (p, s) in files {
            let full = d.path().join(p);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, s).unwrap();
        }
        let guard = PathGuard::new(d.path(), &[PathBuf::from("Assets")], read_only).unwrap();
        let workspace = Workspace::load(guard.root(), None);
        (d, Context::new(guard, workspace))
    }

    fn read(d: &tempfile::TempDir, p: &str) -> String {
        String::from_utf8(fs::read(d.path().join(p)).unwrap()).unwrap()
    }

    /// (アンカー, ハッシュ)
    fn sym(ctx: &Context, path: &str, name: &str) -> (String, String) {
        let p = ctx.parse_file(&ctx.guard.root().join(path)).unwrap();
        match resolve_anchor(&p.symbols, name) {
            Resolved::Found(i) => (
                p.symbols.symbols[i].anchor(),
                p.symbols.symbols[i].hash.clone(),
            ),
            other => panic!("{name}: {other:?}"),
        }
    }

    fn file_hash(ctx: &Context, path: &str) -> String {
        ctx.parse_file(&ctx.guard.root().join(path))
            .unwrap()
            .symbols
            .file_hash
    }

    fn req(
        action: EditAction,
        anchor: Option<String>,
        hash: String,
        code: Option<&str>,
    ) -> EditRequest {
        EditRequest {
            path: "Assets/Player.cs".into(),
            action,
            anchor,
            expected_hash: Some(hash),
            new_code: code.map(str::to_string),
        }
    }

    fn edit(
        ctx: &Context,
        action: EditAction,
        name: &str,
        code: Option<&str>,
    ) -> Result<String, String> {
        let (anchor, hash) = sym(ctx, "Assets/Player.cs", name);
        edit_symbol(ctx, &req(action, Some(anchor), hash, code))
    }

    #[test]
    fn parses_actions() {
        assert_eq!(
            EditAction::parse("replace_body").unwrap(),
            EditAction::ReplaceBody
        );
        assert_eq!(
            EditAction::parse("insert_before").unwrap(),
            EditAction::InsertBefore
        );
        assert!(EditAction::parse("rename").is_err());
    }

    #[test]
    fn replace_body_keeps_crlf_bom_and_indentation() {
        let (d, ctx) = setup(&[("Assets/Player.cs", &crlf(PLAYER))], false);
        let out = edit(
            &ctx,
            EditAction::ReplaceBody,
            "Move",
            Some("var d = x * 2;\ntransform.position += Vector3.right * d;"),
        )
        .unwrap();
        let text = read(&d, "Assets/Player.cs");
        assert!(text.starts_with('\u{feff}'));
        assert!(
            !text.replace("\r\n", "").contains('\n'),
            "LF only line found: {text:?}"
        );
        assert!(
            text.contains(&crlf(
                "        public void Move(int x)\n        {\n            var d = x * 2;\n            transform.position += Vector3.right * d;\n        }\n"
            )),
            "{text}"
        );
        // 宣言の名前と引数が変わらないので、新しいハッシュだけを返す(アンカーは AI が知っている)
        let (_, new_hash) = sym(&ctx, "Assets/Player.cs", "Move");
        assert!(
            out.starts_with(&format!("OK | hash={new_hash} | ")),
            "{out}"
        );
        assert!(!out.contains("new_anchor"), "{out}");
        assert!(out.contains(" | lines=L10-L14"), "{out}");
        assert!(
            out.contains(&format!(
                "file_hash={}",
                file_hash(&ctx, "Assets/Player.cs")
            )),
            "{out}"
        );
    }

    #[test]
    fn expected_hash_can_be_left_out_when_the_anchor_ends_with_it() {
        let (d, ctx) = setup(&[("Assets/Player.cs", PLAYER)], false);
        let (anchor, _) = sym(&ctx, "Assets/Player.cs", "Move");
        let mut r = req(
            EditAction::ReplaceBody,
            Some(anchor.clone()),
            String::new(),
            Some("Debug.Log(1);"),
        );
        r.expected_hash = None;
        edit_symbol(&ctx, &r).unwrap();
        assert!(read(&d, "Assets/Player.cs").contains("Debug.Log(1);"));

        // 古いアンカーのハッシュは楽観ロックに使う(書き換えたので、もう古い)
        let before = read(&d, "Assets/Player.cs");
        let mut r = req(
            EditAction::ReplaceBody,
            Some(anchor),
            String::new(),
            Some("Debug.Log(2);"),
        );
        r.expected_hash = None;
        let err = edit_symbol(&ctx, &r).unwrap_err();
        assert!(err.starts_with("conflict:"), "{err}");
        assert_eq!(read(&d, "Assets/Player.cs"), before);

        // ハッシュのない名前では省けない
        let mut r = req(
            EditAction::ReplaceBody,
            Some("Move".into()),
            String::new(),
            Some("Debug.Log(3);"),
        );
        r.expected_hash = None;
        let err = edit_symbol(&ctx, &r).unwrap_err();
        assert!(err.contains("expected_hash"), "{err}");
        assert_eq!(read(&d, "Assets/Player.cs"), before);

        // 空文字は省いたのと同じ(アンカーの末尾のハッシュを使う)
        let (anchor, _) = sym(&ctx, "Assets/Player.cs", "Move");
        let r = req(
            EditAction::ReplaceBody,
            Some(anchor),
            String::new(),
            Some("Debug.Log(4);"),
        );
        edit_symbol(&ctx, &r).unwrap();
        assert!(read(&d, "Assets/Player.cs").contains("Debug.Log(4);"));
    }

    #[test]
    fn replace_body_accepts_a_full_block_and_rejects_expression_bodies() {
        let (d, ctx) = setup(&[("Assets/Player.cs", PLAYER)], false);
        edit(
            &ctx,
            EditAction::ReplaceBody,
            "Move",
            Some("{\n    Debug.Log(x);\n}"),
        )
        .unwrap();
        assert!(read(&d, "Assets/Player.cs").contains(
            "        public void Move(int x)\n        {\n            Debug.Log(x);\n        }\n"
        ));
        let err = edit(&ctx, EditAction::ReplaceBody, "Hp", Some("return 1;")).unwrap_err();
        assert!(err.contains("replace_member"), "{err}");
    }

    #[test]
    fn replace_member_reindents_multi_line_code() {
        let (d, ctx) = setup(&[("Assets/Player.cs", PLAYER)], false);
        let out = edit(
            &ctx,
            EditAction::ReplaceMember,
            "Move",
            Some("    public void Move(int x, int y)\n    {\n        transform.position += new Vector3(x, y);\n    }\n"),
        )
        .unwrap();
        assert!(
            read(&d, "Assets/Player.cs").contains(
                "\n        public void Move(int x, int y)\n        {\n            transform.position += new Vector3(x, y);\n        }\n\n        public int Hp"
            ),
            "{}",
            read(&d, "Assets/Player.cs")
        );
        assert!(
            out.contains("new_anchor=M:Game.Player.Move(int,int)#"),
            "{out}"
        );
    }

    #[test]
    fn insert_after_and_before() {
        let (d, ctx) = setup(&[("Assets/Player.cs", PLAYER)], false);
        let out = edit(
            &ctx,
            EditAction::InsertAfter,
            "Move",
            Some("public void Stop() { }"),
        )
        .unwrap();
        assert!(out.contains("new_anchor=M:Game.Player.Stop()#"), "{out}");
        assert!(read(&d, "Assets/Player.cs").contains(
            "        }\n\n        public void Stop() { }\n\n        public int Hp => 10;\n"
        ));

        // 1 行どうしは空行を挟まない
        edit(
            &ctx,
            EditAction::InsertBefore,
            "Hp",
            Some("public int Mp => 5;"),
        )
        .unwrap();
        assert!(
            read(&d, "Assets/Player.cs")
                .contains("        public int Mp => 5;\n        public int Hp => 10;\n")
        );

        // ドキュメントコメントの前に入れる
        edit(
            &ctx,
            EditAction::InsertBefore,
            "speed",
            Some("private int hp;"),
        )
        .unwrap();
        assert!(read(&d, "Assets/Player.cs").contains(
            "    {\n        private int hp;\n        /// <summary>Speed.</summary>\n        [SerializeField] private float speed;\n"
        ), "{}", read(&d, "Assets/Player.cs"));
    }

    #[test]
    fn delete_member_removes_doc_comment_and_extra_blank_line() {
        let (d, ctx) = setup(&[("Assets/Player.cs", PLAYER)], false);
        let out = edit(&ctx, EditAction::DeleteMember, "speed", None).unwrap();
        assert!(
            out.starts_with("OK | ")
                && !out.contains("edit_symbol")
                && !out.contains("Assets/Player.cs"),
            "{out}"
        );
        assert!(!out.contains("new_anchor"), "{out}");
        assert!(
            read(&d, "Assets/Player.cs").contains("    {\n        public void Move(int x)\n"),
            "{}",
            read(&d, "Assets/Player.cs")
        );

        edit(&ctx, EditAction::DeleteMember, "Hp", None).unwrap();
        assert!(
            read(&d, "Assets/Player.cs").contains("        }\n    }\n}\n"),
            "{}",
            read(&d, "Assets/Player.cs")
        );
    }

    #[test]
    fn add_usings_skips_existing_and_checks_file_hash() {
        let (d, ctx) = setup(&[("Assets/Player.cs", &crlf(PLAYER))], false);
        let fh = file_hash(&ctx, "Assets/Player.cs");
        let out = edit_symbol(
            &ctx,
            &req(
                EditAction::AddUsings,
                None,
                fh.clone(),
                Some("System.Collections; using System.Linq;\nUnityEngine"),
            ),
        )
        .unwrap();
        assert!(
            out.contains("added=System.Collections, System.Linq"),
            "{out}"
        );
        assert!(read(&d, "Assets/Player.cs").starts_with(&crlf(
            "\u{feff}using UnityEngine;\nusing System.Collections;\nusing System.Linq;\n\nnamespace Game"
        )));
        // 古い file_hash は競合
        let err = edit_symbol(
            &ctx,
            &req(EditAction::AddUsings, None, fh, Some("System.IO")),
        )
        .unwrap_err();
        assert!(err.contains("conflict"), "{err}");

        // using がないファイルは先頭に足す
        let (d, ctx) = setup(&[("Assets/Player.cs", "class A { }\n")], false);
        let fh = file_hash(&ctx, "Assets/Player.cs");
        edit_symbol(
            &ctx,
            &req(EditAction::AddUsings, None, fh, Some("UnityEngine")),
        )
        .unwrap();
        assert_eq!(
            read(&d, "Assets/Player.cs"),
            "using UnityEngine;\n\nclass A { }\n"
        );
    }

    #[test]
    fn conflicts_and_syntax_errors_leave_the_file_untouched() {
        let original = crlf(PLAYER);
        let (d, ctx) = setup(&[("Assets/Player.cs", &original)], false);
        let (anchor, _) = sym(&ctx, "Assets/Player.cs", "Move");
        let err = edit_symbol(
            &ctx,
            &req(
                EditAction::ReplaceBody,
                Some(anchor),
                "000000".into(),
                Some("return;"),
            ),
        )
        .unwrap_err();
        assert!(
            err.contains("conflict") && err.contains("M:Game.Player.Move(int)#"),
            "{err}"
        );

        let err = edit(&ctx, EditAction::ReplaceBody, "Move", Some("if (x > 0 {")).unwrap_err();
        assert!(err.contains("syntax error"), "{err}");
        assert_eq!(read(&d, "Assets/Player.cs"), original);
    }

    #[test]
    fn existing_syntax_errors_elsewhere_do_not_block_edits() {
        let src = "class A\n{\n    void Ok() { }\n    void Broken( { }\n}\n";
        let (d, ctx) = setup(&[("Assets/Player.cs", src)], false);
        edit(&ctx, EditAction::ReplaceBody, "Ok", Some("return;")).unwrap();
        assert!(read(&d, "Assets/Player.cs").contains("    void Ok()"));
    }

    #[test]
    fn uses_tabs_when_the_file_does() {
        let src = "class A\n{\n\tvoid F()\n\t{\n\t}\n}\n";
        let (d, ctx) = setup(&[("Assets/Player.cs", src)], false);
        edit(
            &ctx,
            EditAction::ReplaceBody,
            "F",
            Some("int a = 1;\nint b = 2;"),
        )
        .unwrap();
        assert_eq!(
            read(&d, "Assets/Player.cs"),
            "class A\n{\n\tvoid F()\n\t{\n\t\tint a = 1;\n\t\tint b = 2;\n\t}\n}\n"
        );
    }

    #[test]
    fn rejects_writes_outside_the_write_area_and_bad_requests() {
        let (_d, ctx) = setup(
            &[
                ("Library/X.cs", "class X { void F() { } }"),
                ("Assets/Player.cs", PLAYER),
            ],
            false,
        );
        let p = ctx
            .parse_file(&ctx.guard.root().join("Library/X.cs"))
            .unwrap();
        let f = &p.symbols.symbols[1];
        let mut r = req(
            EditAction::ReplaceBody,
            Some(f.anchor()),
            f.hash.clone(),
            Some("return;"),
        );
        r.path = "Library/X.cs".into();
        assert!(
            edit_symbol(&ctx, &r)
                .unwrap_err()
                .contains("not in a writable area")
        );

        // 曖昧なアンカー・new_code なし・anchor なし
        let (_, hash) = sym(&ctx, "Assets/Player.cs", "Hp");
        let err = edit_symbol(
            &ctx,
            &req(
                EditAction::ReplaceMember,
                Some("Player".into()),
                hash.clone(),
                None,
            ),
        )
        .unwrap_err();
        assert!(err.contains("new_code"), "{err}");
        let err = edit_symbol(&ctx, &req(EditAction::DeleteMember, None, hash, None)).unwrap_err();
        assert!(err.contains("anchor"), "{err}");

        let (_d, ctx) = setup(&[("Assets/Player.cs", PLAYER)], true);
        let err = edit(&ctx, EditAction::DeleteMember, "Hp", None).unwrap_err();
        assert!(err.contains("read-only"), "{err}");
    }

    #[test]
    fn rejects_non_utf8_files() {
        let (d, ctx) = setup(&[("Assets/Player.cs", "class A { void F() { } }\n")], false);
        let mut bytes = fs::read(d.path().join("Assets/Player.cs")).unwrap();
        bytes.extend_from_slice(b"// \x93\xfa\n");
        fs::write(d.path().join("Assets/Player.cs"), &bytes).unwrap();
        let err = edit(&ctx, EditAction::ReplaceBody, "F", Some("return;")).unwrap_err();
        assert!(err.contains("UTF-8"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_files() {
        let (d, ctx) = setup(&[("Assets/Real.cs", "class A { void F() { } }\n")], false);
        std::os::unix::fs::symlink(
            d.path().join("Assets/Real.cs"),
            d.path().join("Assets/Player.cs"),
        )
        .unwrap();
        let err = edit(&ctx, EditAction::ReplaceBody, "F", Some("return;")).unwrap_err();
        assert!(err.contains("symbolic link"), "{err}");
    }

    fn setup_src(src: &str) -> (tempfile::TempDir, Context) {
        // Unity プロジェクト扱いにして UNITY_EDITOR を立てる
        let (d, _) = setup(&[("Assets/Player.cs", src)], false);
        fs::create_dir_all(d.path().join("ProjectSettings")).unwrap();
        fs::write(
            d.path().join("ProjectSettings/ProjectVersion.txt"),
            "m_EditorVersion: 2022.3.0f1\n",
        )
        .unwrap();
        let guard = PathGuard::new(d.path(), &[PathBuf::from("Assets")], false).unwrap();
        let workspace = Workspace::load(guard.root(), None);
        (d, Context::new(guard, workspace))
    }

    const EDITOR_ATTR: &str = "class A
{
#if UNITY_EDITOR
    [MenuItem(\"X\")]
#endif
    static void F() { }

    void H() { }
}
";

    #[test]
    fn delete_takes_the_if_wrapper_of_an_attribute_with_it() {
        let (d, ctx) = setup_src(EDITOR_ATTR);
        edit(&ctx, EditAction::DeleteMember, "F", None).unwrap();
        assert_eq!(
            read(&d, "Assets/Player.cs"),
            "class A\n{\n    void H() { }\n}\n"
        );
    }

    #[test]
    fn directive_breaking_edits_are_refused() {
        let (d, ctx) = setup_src(EDITOR_ATTR);
        let err = edit(
            &ctx,
            EditAction::ReplaceMember,
            "F",
            Some("static void F() { }"),
        )
        .unwrap_err();
        assert!(err.contains("#if"), "{err}");
        let err = edit(&ctx, EditAction::ReplaceBody, "H", Some("#endif\nreturn;")).unwrap_err();
        assert!(err.contains("#if"), "{err}");
        let err = edit(
            &ctx,
            EditAction::InsertAfter,
            "H",
            Some("#if X\nvoid Q() { }"),
        )
        .unwrap_err();
        assert!(err.contains("#if"), "{err}");
        assert_eq!(read(&d, "Assets/Player.cs"), EDITOR_ATTR);
    }

    #[test]
    fn hidden_missing_tokens_count_as_syntax_errors() {
        let src = "class A\n{\n    void F() { }\n}\n";
        let (d, ctx) = setup(&[("Assets/Player.cs", src)], false);
        for bad in ["x = ;", "return x +;", "a(); {", "}"] {
            let err = edit(&ctx, EditAction::ReplaceBody, "F", Some(bad)).unwrap_err();
            assert!(err.contains("syntax error"), "{bad}: {err}");
        }
        assert_eq!(read(&d, "Assets/Player.cs"), src);
    }

    #[test]
    fn brace_imbalance_is_refused_even_when_the_file_already_has_errors() {
        // 末尾に余計な } があるファイル
        let src = "class A\n{\n    void F() { }\n}\n}\n";
        let (d, ctx) = setup(&[("Assets/Player.cs", src)], false);
        for bad in ["a(); {", "try {", "switch (x) { case 1:"] {
            let err = edit(&ctx, EditAction::ReplaceBody, "F", Some(bad)).unwrap_err();
            assert!(err.contains("syntax error"), "{bad}: {err}");
        }
        let err = edit(&ctx, EditAction::InsertAfter, "F", Some("void Q() {")).unwrap_err();
        assert!(err.contains("syntax error"), "{err}");
        assert_eq!(read(&d, "Assets/Player.cs"), src);
    }

    #[test]
    fn multi_name_fields_cannot_be_deleted_or_replaced_by_one_name() {
        let src = "class A\n{\n    int a, b;\n}\n";
        let (d, ctx) = setup(&[("Assets/Player.cs", src)], false);
        let err = edit(&ctx, EditAction::DeleteMember, "a", None).unwrap_err();
        assert!(err.contains("several"), "{err}");
        let err = edit(&ctx, EditAction::ReplaceMember, "b", Some("int b = 3;")).unwrap_err();
        assert!(err.contains("several"), "{err}");
        assert_eq!(read(&d, "Assets/Player.cs"), src);
    }

    #[test]
    fn concurrent_edits_to_one_file_are_all_kept() {
        let methods: String = (0..8).map(|i| format!("    void M{i}() {{ }}\n")).collect();
        let src = format!("class A\n{{\n{methods}}}\n");
        let (d, ctx) = setup(&[("Assets/Player.cs", &src)], false);
        let targets: Vec<(String, String)> = (0..8)
            .map(|i| sym(&ctx, "Assets/Player.cs", &format!("M{i}")))
            .collect();
        std::thread::scope(|scope| {
            for (i, (anchor, hash)) in targets.iter().enumerate() {
                let ctx = &ctx;
                scope.spawn(move || {
                    let code = format!("Call{i}();");
                    edit_symbol(
                        ctx,
                        &req(
                            EditAction::ReplaceBody,
                            Some(anchor.clone()),
                            hash.clone(),
                            Some(&code),
                        ),
                    )
                    .unwrap();
                });
            }
        });
        let text = read(&d, "Assets/Player.cs");
        for i in 0..8 {
            assert!(text.contains(&format!("Call{i}();")), "{text}");
        }
        let leftovers: Vec<_> = fs::read_dir(d.path().join("Assets"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn add_usings_goes_after_unconditional_usings() {
        let src =
            "using UnityEngine;\n#if UNITY_EDITOR\nusing UnityEditor;\n#endif\n\nclass A { }\n";
        let (d, ctx) = setup_src(src);
        let fh = file_hash(&ctx, "Assets/Player.cs");
        edit_symbol(
            &ctx,
            &req(EditAction::AddUsings, None, fh, Some("System.Linq")),
        )
        .unwrap();
        assert_eq!(
            read(&d, "Assets/Player.cs"),
            "using UnityEngine;\nusing System.Linq;\n#if UNITY_EDITOR\nusing UnityEditor;\n#endif\n\nclass A { }\n"
        );
    }

    #[test]
    fn multi_line_strings_are_not_reindented() {
        let src = "class A\n{\n    void F() { }\n}\n";
        let (d, ctx) = setup(&[("Assets/Player.cs", src)], false);
        edit(
            &ctx,
            EditAction::ReplaceBody,
            "F",
            Some("var s = @\"line1\n  line2  \nline3\";\nUse(s);"),
        )
        .unwrap();
        assert!(
            read(&d, "Assets/Player.cs")
                .contains("        var s = @\"line1\n  line2  \nline3\";\n        Use(s);\n"),
            "{}",
            read(&d, "Assets/Player.cs")
        );
    }

    #[test]
    fn read_only_files_are_refused() {
        let (d, ctx) = setup(&[("Assets/Player.cs", "class A { void F() { } }\n")], false);
        let p = d.path().join("Assets/Player.cs");
        let mut perm = fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&p, perm).unwrap();
        let err = edit(&ctx, EditAction::ReplaceBody, "F", Some("return;")).unwrap_err();
        assert!(err.contains("read-only"), "{err}");
        let mut perm = fs::metadata(&p).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        fs::set_permissions(&p, perm).unwrap();
    }

    #[test]
    fn tabs_for_relative_indentation_and_doc_comments_in_new_code() {
        let src = "class A\n{\n\tvoid F()\n\t{\n\t}\n}\n";
        let (d, ctx) = setup(&[("Assets/Player.cs", src)], false);
        edit(&ctx, EditAction::ReplaceBody, "F", Some("if (a)\n    b();")).unwrap();
        assert!(
            read(&d, "Assets/Player.cs").contains("\t\tif (a)\n\t\t\tb();\n"),
            "{:?}",
            read(&d, "Assets/Player.cs")
        );

        let src = "class A\n{\n    /// <summary>Old.</summary>\n    void F() { }\n}\n";
        let (d, ctx) = setup(&[("Assets/Player.cs", src)], false);
        let out = edit(
            &ctx,
            EditAction::ReplaceMember,
            "F",
            Some("/// <summary>New.</summary>\n[Obsolete]\nvoid F() { }"),
        )
        .unwrap();
        assert_eq!(
            read(&d, "Assets/Player.cs"),
            "class A\n{\n    /// <summary>New.</summary>\n    [Obsolete]\n    void F() { }\n}\n"
        );
        let (_, new_hash) = sym(&ctx, "Assets/Player.cs", "F");
        assert!(
            out.starts_with(&format!("OK | hash={new_hash} | ")),
            "{out}"
        );
    }

    #[test]
    fn replace_member_allows_balanced_if_inside_the_body() {
        let src =
            "class A\n{\n    void F()\n    {\n#if UNITY_EDITOR\n        a();\n#endif\n    }\n}\n";
        let (d, ctx) = setup_src(src);
        edit(
            &ctx,
            EditAction::ReplaceMember,
            "F",
            Some("void F() { b(); }"),
        )
        .unwrap();
        assert_eq!(
            read(&d, "Assets/Player.cs"),
            "class A\n{\n    void F() { b(); }\n}\n"
        );
    }
}
