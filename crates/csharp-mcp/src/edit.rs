//! `edit_symbol`: シンボル単位の安全な書き換え（仕様 5 章ツール 4）。
//!
//! 1. 書き込み範囲のチェック（シンボリックリンク経由の書き込みは拒否）
//! 2. アンカーの解決と `expected_hash` による楽観ロック
//! 3. 元テキストの部分置換。改行コード（CRLF / LF）・BOM・インデントは元ファイルに合わせる
//! 4. 置換後をメモリ上で再パースし、構文エラーが増えたら書き込まない
//! 5. 同じフォルダの一時ファイルに書いてから置き換える

use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::Path;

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
    pub expected_hash: String,
    pub new_code: Option<String>,
}

/// 置換 1 回分の結果。
struct Change {
    range: Range<usize>,
    text: String,
    /// 編集後のファイルで、結果のシンボルが始まるバイト位置（削除・using 追加では None）。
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

    let parsed = ctx.parse_file(&path)?;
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

    let change = if action == EditAction::AddUsings {
        if req.expected_hash != f.file_hash {
            return Err(format!(
                "conflict: {} changed (expected file_hash {}, current {}). Re-read the file and retry",
                parsed.display, req.expected_hash, f.file_hash
            ));
        }
        add_usings(ctx, &path, text, &f.usings, code.unwrap_or_default(), nl)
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
        if s.hash != req.expected_hash {
            return Err(format!(
                "conflict: the declaration changed (expected hash {}, current {}); current anchor is {}. Re-read it with get_symbol_body and retry",
                req.expected_hash,
                s.hash,
                s.anchor()
            ));
        }
        let ind = Indent::of(text, s.byte_range.start);
        match action {
            EditAction::ReplaceMember => Change {
                range: s.byte_range.clone(),
                text: reindent(code.unwrap_or_default(), &ind.base, nl, false),
                focus: Some(s.byte_range.start),
                extra: vec![],
            },
            EditAction::ReplaceBody => {
                replace_body(ctx, &path, src, s, code.unwrap_or_default(), &ind, nl)?
            }
            EditAction::InsertAfter => {
                let pos = line_content_end(text, s.byte_range.end);
                let sep = if needs_blank(s, code) {
                    format!("{nl}{nl}")
                } else {
                    nl.to_string()
                };
                Change {
                    range: pos..pos,
                    text: format!(
                        "{sep}{}",
                        reindent(code.unwrap_or_default(), &ind.base, nl, true)
                    ),
                    focus: Some(pos + sep.len() + ind.base.len()),
                    extra: vec![],
                }
            }
            EditAction::InsertBefore => {
                let pos = doc_start(text, s.byte_range.start);
                let sep = if needs_blank(s, code) {
                    format!("{nl}{nl}")
                } else {
                    nl.to_string()
                };
                Change {
                    range: pos..pos,
                    text: format!(
                        "{}{sep}",
                        reindent(code.unwrap_or_default(), &ind.base, nl, true)
                    ),
                    focus: Some(pos + ind.base.len()),
                    extra: vec![],
                }
            }
            EditAction::DeleteMember => delete_member(text, s),
            EditAction::AddUsings => unreachable!("handled above"),
        }
    };

    let mut new_src = Vec::with_capacity(src.len() + change.text.len());
    new_src.extend_from_slice(&src[..change.range.start]);
    new_src.extend_from_slice(change.text.as_bytes());
    new_src.extend_from_slice(&src[change.range.end..]);

    if new_src != src {
        check_syntax(ctx, &path, src, &new_src)?;
        write_atomically(&path, &new_src)
            .map_err(|e| format!("failed to write {}: {e}", parsed.display))?;
        ctx.cache.invalidate(&path);
    }

    let after = ctx.parse_file(&path)?;
    let mut cols = vec![
        "OK".to_string(),
        "edit_symbol".to_string(),
        format!("action={}", action.name()),
        escape(&after.display),
    ];
    let focus = change.focus.and_then(|pos| {
        after
            .symbols
            .symbols
            .iter()
            .find(|s| s.byte_range.start == pos)
    });
    if let Some(s) = focus {
        cols.push(format!("new_anchor={}", escape(&s.anchor())));
    }
    cols.extend(change.extra);
    cols.push(format!("file_hash={}", after.symbols.file_hash));
    if let Some(s) = focus {
        cols.push(format!("lines=L{}-L{}", s.start_line, s.end_line));
    }
    let refs: Vec<&str> = cols.iter().map(String::as_str).collect();
    Ok(row(&refs) + "\n")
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

/// 宣言かコードのどちらかが複数行なら、空行で区切る。
fn needs_blank(s: &Symbol, code: Option<&str>) -> bool {
    s.start_line != s.end_line || code.is_some_and(|c| c.trim().lines().count() > 1)
}

/// コードの共通インデントを外し、`indent` を付け直して改行コードをそろえる。
/// `indent_first` が false なら 1 行目には付けない（元の行頭の空白をそのまま使う場合）。
fn reindent(code: &str, indent: &str, nl: &str, indent_first: bool) -> String {
    let normalized = code.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.trim_matches('\n').lines().collect();
    let common = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start_matches([' ', '\t']).len())
        .min()
        .unwrap_or(0);
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str(nl);
        }
        let body = if l.trim().is_empty() {
            ""
        } else {
            l.get(common..).unwrap_or(l.trim_start()).trim_end()
        };
        if !body.is_empty() && (i > 0 || indent_first) {
            out.push_str(indent);
        }
        out.push_str(body);
    }
    out
}

fn replace_body(
    ctx: &Context,
    path: &Path,
    src: &[u8],
    s: &Symbol,
    code: &str,
    ind: &Indent,
    nl: &str,
) -> Result<Change, String> {
    let defines = ctx.workspace.defines_for(path);
    let mut parser = csharp_mcp_syntax::new_parser();
    let (tree, _) = csharp_mcp_syntax::parse(&mut parser, src, &defines);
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
    let text = if trimmed.starts_with('{') && trimmed.ends_with('}') {
        reindent(code, &ind.base, nl, false)
    } else {
        let inner = reindent(code, &format!("{}{}", ind.base, ind.unit), nl, true);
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

fn delete_member(text: &str, s: &Symbol) -> Change {
    let r = &s.byte_range;
    let ls = line_start(text, r.start);
    let own_start = text[ls..r.start].trim().is_empty();
    let rest = &text[r.end..line_content_end(text, r.end)];
    let own_end = rest.trim().is_empty() || rest.trim_start().starts_with("//");
    let removed = format!("removed=L{}-L{}", s.start_line, s.end_line);
    if !(own_start && own_end) {
        return Change {
            range: r.clone(),
            text: String::new(),
            focus: None,
            extra: vec![removed],
        };
    }
    let mut start = doc_start(text, r.start);
    let mut end = next_line_start(text, r.end);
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
    Change {
        range: start..end,
        text: String::new(),
        focus: None,
        extra: vec![removed],
    }
}

fn add_usings(
    ctx: &Context,
    path: &Path,
    text: &str,
    existing: &[String],
    code: &str,
    nl: &str,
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
    let added = if wanted.is_empty() {
        "added=-".to_string()
    } else {
        format!("added={}", escape(&wanted.join(", ")))
    };
    if wanted.is_empty() {
        return Change {
            range: 0..0,
            text: String::new(),
            focus: None,
            extra: vec![added],
        };
    }
    let lines: String = wanted.iter().map(|w| format!("using {w};{nl}")).collect();

    // 最後のトップレベル using の次の行に入れる。なければファイルの先頭（BOM の後）に、空行を付けて入れる。
    let defines = ctx.workspace.defines_for(path);
    let mut parser = csharp_mcp_syntax::new_parser();
    let (tree, _) = csharp_mcp_syntax::parse(&mut parser, text.as_bytes(), &defines);
    let root = tree.root_node();
    let mut cursor = root.walk();
    let last_using = root
        .named_children(&mut cursor)
        .filter(|n| n.kind() == "using_directive")
        .last();
    let (pos, text_to_insert) = match last_using {
        Some(u) => (next_line_start(text, u.end_byte()), lines),
        None => {
            let bom = if text.starts_with('\u{feff}') { 3 } else { 0 };
            (bom, format!("{lines}{nl}"))
        }
    };
    // 最終行に改行がないファイルで、最後の using の後ろに足す場合
    let text_to_insert = if pos == text.len() && !text.ends_with('\n') {
        format!("{nl}{text_to_insert}")
    } else {
        text_to_insert
    };
    Change {
        range: pos..pos,
        text: text_to_insert,
        focus: None,
        extra: vec![added],
    }
}

/// ERROR / MISSING ノードの位置（1 始まりの行）。
fn syntax_errors(ctx: &Context, path: &Path, src: &[u8]) -> Vec<usize> {
    let defines = ctx.workspace.defines_for(path);
    let mut parser = csharp_mcp_syntax::new_parser();
    let (tree, _) = csharp_mcp_syntax::parse(&mut parser, src, &defines);
    let mut lines = Vec::new();
    let mut cursor = tree.walk();
    let mut descend = true;
    loop {
        let node = cursor.node();
        if descend {
            if node.is_error() || node.is_missing() {
                lines.push(node.start_position().row + 1);
            }
            if node.has_error() && cursor.goto_first_child() {
                continue;
            }
        }
        if cursor.goto_next_sibling() {
            descend = true;
        } else if cursor.goto_parent() {
            descend = false;
        } else {
            break;
        }
    }
    lines
}

/// 構文エラーが増えたら中断する（もともとあったエラーは問わない）。
fn check_syntax(ctx: &Context, path: &Path, old: &[u8], new: &[u8]) -> Result<(), String> {
    let before = syntax_errors(ctx, path, old).len();
    let after = syntax_errors(ctx, path, new);
    if after.len() > before {
        let near: Vec<String> = after.iter().take(3).map(|l| format!("L{l}")).collect();
        return Err(format!(
            "the edit would introduce a syntax error (near {}); the file was not changed",
            near.join(", ")
        ));
    }
    Ok(())
}

/// 同じフォルダの一時ファイルに書いてから、元のファイルと置き換える。
fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.csharp-mcp.tmp", std::process::id()));
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if let Ok(meta) = fs::metadata(path) {
            fs::set_permissions(&tmp, meta.permissions())?;
        }
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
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
            expected_hash: hash,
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
        assert!(out.starts_with("OK | edit_symbol | action=replace_body | Assets/Player.cs | new_anchor=M:Game.Player.Move(int)#"), "{out}");
        assert!(out.contains(" | lines=L10-L14"), "{out}");
        let (new_anchor, _) = sym(&ctx, "Assets/Player.cs", "Move");
        assert!(out.contains(&new_anchor), "{out}");
        assert!(
            out.contains(&format!(
                "file_hash={}",
                file_hash(&ctx, "Assets/Player.cs")
            )),
            "{out}"
        );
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
            out.starts_with("OK | edit_symbol | action=delete_member | Assets/Player.cs | "),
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
}
