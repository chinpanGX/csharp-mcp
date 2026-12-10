//! ツールの本体（MCP から独立した純粋な処理）。`server.rs` はここを呼ぶだけ。

use std::path::{Path, PathBuf};

use csharp_mcp_syntax::preprocessor::IssueKind;
use csharp_mcp_syntax::symbols::{self, FileSymbols, Symbol, SymbolKind, Visibility};

use crate::format::{Response, escape, header, row};
use crate::paths::PathGuard;
use crate::workspace::{EXCLUDED_DIRS, Workspace};

/// get_symbol_body で一度に指定できるアンカーの数。
pub const MAX_ANCHORS: usize = 10;

pub struct Context {
    pub guard: PathGuard,
    pub workspace: Workspace,
}

/// 解析済みの 1 ファイル。
pub struct Parsed {
    pub display: String,
    pub source: Vec<u8>,
    pub symbols: FileSymbols,
}

impl Context {
    pub fn parse_file(&self, path: &Path) -> Result<Parsed, String> {
        let source = std::fs::read(path)
            .map_err(|e| format!("cannot read {}: {e}", self.guard.display(path)))?;
        let defines = self.workspace.defines_for(path);
        let mut parser = csharp_mcp_syntax::new_parser();
        let symbols = symbols::extract(&mut parser, &source, &defines);
        Ok(Parsed {
            display: self.guard.display(path),
            source,
            symbols,
        })
    }

    /// ファイルごとの注意（無効分岐・構文エラー・プリプロセッサの不整合）を見出しに足す。
    fn file_headers(&self, res: &mut Response, p: &Parsed) {
        let f = &p.symbols;
        if f.inactive_branches > 0 {
            res.header(header(
                "NOTE",
                "PREPROCESSOR",
                &[
                    ("inactive_branches", f.inactive_branches.to_string()),
                    ("path", p.display.clone()),
                ],
            ));
        }
        for issue in &f.preprocessor_issues {
            let kind = match issue.kind {
                IssueKind::Unmatched => "unmatched",
                IssueKind::AfterElse => "after_else",
                IssueKind::Unclosed => "unclosed",
            };
            res.header(header(
                "WARN",
                "PREPROCESSOR_UNBALANCED",
                &[
                    ("path", p.display.clone()),
                    ("line", (issue.line + 1).to_string()),
                    ("kind", kind.to_string()),
                ],
            ));
        }
        if f.has_syntax_errors {
            res.header(header(
                "WARN",
                "SYNTAX_ERRORS",
                &[
                    ("path", p.display.clone()),
                    (
                        "note",
                        "outline may be incomplete around the error".to_string(),
                    ),
                ],
            ));
        }
    }
}

// ---------------------------------------------------------------- get_outline

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisibilityFilter {
    All,
    Public,
    NonPrivate,
}

impl VisibilityFilter {
    pub fn parse(s: Option<&str>) -> Result<Self, String> {
        match s.unwrap_or("all") {
            "all" => Ok(Self::All),
            "public" => Ok(Self::Public),
            "non_private" => Ok(Self::NonPrivate),
            other => Err(format!(
                "visibility must be all, public or non_private (got {other})"
            )),
        }
    }

    fn accepts(self, v: Visibility) -> bool {
        match self {
            Self::All => true,
            Self::Public => v == Visibility::Public,
            Self::NonPrivate => v != Visibility::Private,
        }
    }
}

pub struct OutlineOptions {
    pub include_fields: bool,
    pub visibility: VisibilityFilter,
    pub max_depth: usize,
    pub limit: usize,
}

pub fn get_outline(ctx: &Context, path: &str, opt: &OutlineOptions) -> Result<String, String> {
    let target = ctx.guard.resolve_read(path).map_err(|e| e.to_string())?;
    let files = if target.is_dir() {
        let mut v = Vec::new();
        collect_cs_files(&target, &mut v);
        v
    } else if target.is_file() {
        vec![target]
    } else {
        return Err(format!("not found: {path}"));
    };

    let mut res = Response::with_limit(opt.limit);
    if files.is_empty() {
        res.header(header("NOTE", "NO_FILES", &[("path", path.to_string())]));
    }
    for file in files {
        if res.is_full() {
            // 上限に達したら、残りは数えるだけにする（読み込みもしない）。
            res.add_omitted(1);
            continue;
        }
        let p = match ctx.parse_file(&file) {
            Ok(p) => p,
            Err(e) => {
                res.header(header("WARN", "READ_FAILED", &[("note", e)]));
                continue;
            }
        };
        ctx.file_headers(&mut res, &p);
        res.line(format!(
            "# {} (file_hash={})",
            p.display, p.symbols.file_hash
        ));
        for s in visible_symbols(&p.symbols, opt) {
            res.line(outline_line(s));
        }
    }
    Ok(res.render())
}

/// 表示対象のシンボル。親が非表示なら子も出さない。
fn visible_symbols<'a>(f: &'a FileSymbols, opt: &OutlineOptions) -> Vec<&'a Symbol> {
    let mut shown = vec![false; f.symbols.len()];
    let mut out = Vec::new();
    for (i, s) in f.symbols.iter().enumerate() {
        let parent_ok = s.parent.is_none_or(|p| shown[p]);
        let ok = parent_ok
            && s.depth < opt.max_depth.max(1)
            && opt.visibility.accepts(s.visibility)
            && (opt.include_fields || s.kind != SymbolKind::Field);
        shown[i] = ok;
        if ok {
            out.push(s);
        }
    }
    out
}

fn outline_line(s: &Symbol) -> String {
    let mut decl = String::new();
    for a in &s.attributes {
        decl.push_str(a);
        decl.push(' ');
    }
    decl.push_str(&s.signature);
    if let Some(c) = &s.condition {
        decl.push_str(&format!(" [{c}]"));
    }
    format!(
        "{}{}",
        "  ".repeat(s.depth),
        row(&[
            &format!("L{}-L{}", s.start_line, s.end_line),
            &escape(&s.anchor()),
            &escape(&decl),
        ])
    )
}

fn collect_cs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            // 隠しディレクトリと Unity の生成物は見ない。シンボリックリンクはたどらない。
            if !name.starts_with('.') && !EXCLUDED_DIRS.contains(&name.as_ref()) {
                collect_cs_files(&e.path(), out);
            }
        } else if ft.is_file() && name.to_ascii_lowercase().ends_with(".cs") {
            out.push(e.path());
        }
    }
}

// ---------------------------------------------------------------- get_symbol_body

/// アンカーの解決結果。
#[derive(Debug, PartialEq, Eq)]
pub enum Resolved {
    Found(usize),
    /// 同じ名前のシンボルはあるが、ハッシュが違う（宣言が変わった）。
    Stale {
        current: String,
    },
    Ambiguous(Vec<String>),
    NotFound,
}

/// アンカー（またはハッシュなしのアンカー、単純名）を 1 つのシンボルに解決する。
pub fn resolve_anchor(f: &FileSymbols, input: &str) -> Resolved {
    let input = input.trim();
    if let Some(i) = f.symbols.iter().position(|s| s.anchor() == input) {
        return Resolved::Found(i);
    }
    let key = input.split_once('#').map_or(input, |(k, _)| k);
    let by_key: Vec<usize> = (0..f.symbols.len())
        .filter(|&i| f.symbols[i].anchor_key() == key)
        .collect();
    match (input.contains('#'), by_key.as_slice()) {
        (true, [i]) => {
            return Resolved::Stale {
                current: f.symbols[*i].anchor(),
            };
        }
        (false, [i]) => return Resolved::Found(*i),
        (_, [_, _, ..]) => {
            return Resolved::Ambiguous(by_key.iter().map(|&i| f.symbols[i].anchor()).collect());
        }
        _ => {}
    }
    if input.contains(':') {
        return Resolved::NotFound;
    }
    // 単純名・修飾名（`Player.Move`）・引数付き（`Move(int)`）を受け付ける。
    let hits: Vec<usize> = (0..f.symbols.len())
        .filter(|&i| name_matches(&f.symbols[i], input))
        .collect();
    match hits.as_slice() {
        [] => Resolved::NotFound,
        [i] => Resolved::Found(*i),
        _ => Resolved::Ambiguous(hits.iter().map(|&i| f.symbols[i].anchor()).collect()),
    }
}

fn name_matches(s: &Symbol, input: &str) -> bool {
    if s.name == input || s.fq_name == input {
        return true;
    }
    let without_params = s.fq_name.split('(').next().unwrap_or(&s.fq_name);
    let ends =
        |full: &str| full.ends_with(input) && full[..full.len() - input.len()].ends_with('.');
    ends(&s.fq_name) || ends(without_params)
}

pub fn get_symbol_body(
    ctx: &Context,
    path: &str,
    anchors: &[String],
    include_context: bool,
) -> Result<String, String> {
    if anchors.is_empty() {
        return Err("anchors must not be empty".to_string());
    }
    if anchors.len() > MAX_ANCHORS {
        return Err(format!(
            "at most {MAX_ANCHORS} anchors per call (got {})",
            anchors.len()
        ));
    }
    let target = ctx.guard.resolve_read(path).map_err(|e| e.to_string())?;
    if !target.is_file() {
        return Err(format!("not a file: {path}"));
    }
    let p = ctx.parse_file(&target)?;
    let f = &p.symbols;

    let mut res = Response::default();
    ctx.file_headers(&mut res, &p);
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for a in anchors {
        match resolve_anchor(f, a) {
            Resolved::Found(i) => {
                if !found.contains(&i) {
                    found.push(i);
                }
            }
            Resolved::Stale { current } => {
                problems.push(format!(
                    "{a}: anchor is stale (declaration changed); current anchor is {current}"
                ));
                res.header(header(
                    "WARN",
                    "ANCHOR_STALE",
                    &[("anchor", a.clone()), ("current", current)],
                ));
            }
            Resolved::Ambiguous(c) => {
                problems.push(format!("{a}: ambiguous; candidates: {}", c.join(", ")));
                res.header(header(
                    "WARN",
                    "ANCHOR_AMBIGUOUS",
                    &[("anchor", a.clone()), ("candidates", c.join(", "))],
                ));
            }
            Resolved::NotFound => {
                problems.push(format!("{a}: not found in {}", p.display));
                res.header(header("WARN", "ANCHOR_NOT_FOUND", &[("anchor", a.clone())]));
            }
        }
    }
    if found.is_empty() {
        return Err(format!(
            "no anchor resolved. {}. Use get_outline to list anchors.",
            problems.join("; ")
        ));
    }

    res.line(format!("# {} (file_hash={})", p.display, f.file_hash));
    if include_context {
        if !f.usings.is_empty() {
            res.line(format!("[CONTEXT:USINGS] {}", escape(&f.usings.join(", "))));
        }
        // 対象を含む型のフィールド（型そのものが対象なら、その型のフィールド）。
        let mut owners: Vec<usize> = Vec::new();
        for &i in &found {
            let owner = if f.symbols[i].kind == SymbolKind::Type {
                Some(i)
            } else {
                f.symbols[i].parent
            };
            if let Some(o) = owner
                && !owners.contains(&o)
            {
                owners.push(o);
            }
        }
        let fields: Vec<String> = f
            .symbols
            .iter()
            .filter(|s| {
                s.kind == SymbolKind::Field && s.parent.is_some_and(|p| owners.contains(&p))
            })
            .map(|s| {
                let mut d = s.attributes.join(" ");
                if !d.is_empty() {
                    d.push(' ');
                }
                d.push_str(&s.signature);
                d
            })
            .collect();
        if !fields.is_empty() {
            res.line(format!("[CONTEXT:FIELDS] {}", escape(&fields.join("; "))));
        }
    }
    for i in found {
        let s = &f.symbols[i];
        res.line(format!(
            "--- {} [L{}-L{}] (hash={}) ---",
            s.anchor(),
            s.start_line,
            s.end_line,
            s.hash
        ));
        res.line(body_text(&p.source, s));
    }
    Ok(res.render())
}

/// 宣言の本文。インデントを保つため、開始行の行頭から切り出す。改行は LF にそろえる。
fn body_text(src: &[u8], s: &Symbol) -> String {
    let start = src[..s.byte_range.start]
        .iter()
        .rposition(|&b| b == b'\n' || b == b'\r')
        .map_or(0, |i| i + 1);
    String::from_utf8_lossy(&src[start..s.byte_range.end])
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const PLAYER: &str = "\
using UnityEngine;
using System.Collections;

namespace Game
{
    [RequireComponent(typeof(Rigidbody))]
    public class Player : MonoBehaviour
    {
        [SerializeField] private float speed = 3f;
        private int hp;

        public void Move(Vector2 dir) { transform.position += (Vector3)dir * speed; }
        public void Move(Vector3 dir) { }

#if UNITY_EDITOR
        private void OnValidate() { }
#endif
#if FEATURE_OFF
        private void Off() { }
#endif
        private class Inner { public void Run() { } }
    }
}
";

    fn ctx_with(files: &[(&str, &str)]) -> (tempfile::TempDir, Context) {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("ProjectSettings")).unwrap();
        fs::write(d.path().join("ProjectSettings/ProjectVersion.txt"), "").unwrap();
        fs::write(
            d.path().join("Assembly-CSharp.csproj"),
            "<Project><PropertyGroup><DefineConstants>UNITY_EDITOR;DEBUG</DefineConstants></PropertyGroup></Project>",
        )
        .unwrap();
        for (p, s) in files {
            let full = d.path().join(p);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, s).unwrap();
        }
        let guard = PathGuard::new(d.path(), &[PathBuf::from("Assets")], false).unwrap();
        let workspace = Workspace::load(guard.root(), None);
        (d, Context { guard, workspace })
    }

    fn opts() -> OutlineOptions {
        OutlineOptions {
            include_fields: true,
            visibility: VisibilityFilter::All,
            max_depth: 3,
            limit: 200,
        }
    }

    #[test]
    fn outline_of_a_file() {
        let (_d, ctx) = ctx_with(&[("Assets/Player.cs", PLAYER)]);
        let out = get_outline(&ctx, "Assets/Player.cs", &opts()).unwrap();
        assert!(
            out.contains("[NOTE:PREPROCESSOR inactive_branches=1 path=\"Assets/Player.cs\"]"),
            "{out}"
        );
        assert!(out.contains("# Assets/Player.cs (file_hash="), "{out}");
        assert!(out.contains("| T:Game.Player#"), "{out}");
        assert!(
            out.contains(
                "[RequireComponent(typeof(Rigidbody))] public class Player : MonoBehaviour"
            )
        );
        assert!(out.contains("  L9-L9 | F:Game.Player.speed#"), "{out}");
        assert!(
            out.contains("[SerializeField] private float speed\n") && !out.contains("Off()"),
            "{out}"
        );
        assert!(
            out.contains("private void OnValidate() [#if UNITY_EDITOR]"),
            "{out}"
        );
        assert!(
            out.contains("    L21-L21 | M:Game.Player.Inner.Run()#"),
            "{out}"
        );
        // 1 エントリ 1 行（行頭は `[`, `#`, 空白, `L` のいずれか）
        for line in out.lines() {
            assert!(line.starts_with(['[', '#', ' ', 'L']), "{line}");
        }
    }

    #[test]
    fn outline_filters_and_limit() {
        let (_d, ctx) = ctx_with(&[
            ("Assets/Player.cs", PLAYER),
            ("Assets/Sub/B.cs", "class B { }"),
            ("Library/X.cs", "class X {}"),
        ]);
        let o = OutlineOptions {
            include_fields: false,
            visibility: VisibilityFilter::Public,
            max_depth: 2,
            ..opts()
        };
        let out = get_outline(&ctx, "Assets", &o).unwrap();
        assert!(!out.contains("F:"), "{out}");
        assert!(!out.contains("OnValidate"), "{out}");
        assert!(!out.contains("Inner"), "{out}");
        assert!(out.contains("Move(Vector3)"), "{out}");
        // 既定の可視性（internal）の B は public フィルタで出ない
        assert!(out.contains("# Assets/Sub/B.cs"), "{out}");
        assert!(!out.contains("T:B#"), "{out}");

        let all = get_outline(&ctx, ".", &OutlineOptions { limit: 3, ..opts() }).unwrap();
        assert!(!all.contains("Library"), "{all}");
        assert!(all.lines().last().unwrap().starts_with("... (+"), "{all}");
    }

    #[test]
    fn outline_rejects_outside_root() {
        let (_d, ctx) = ctx_with(&[]);
        assert!(get_outline(&ctx, "../", &opts()).is_err());
        assert!(get_outline(&ctx, "Assets/None.cs", &opts()).is_err());
    }

    #[test]
    fn body_by_anchor_name_and_stale() {
        let (_d, ctx) = ctx_with(&[("Assets/Player.cs", PLAYER)]);
        let outline = get_outline(&ctx, "Assets/Player.cs", &opts()).unwrap();
        let anchor = outline
            .lines()
            .find_map(|l| {
                l.split(" | ")
                    .nth(1)
                    .filter(|a| a.starts_with("M:Game.Player.Move(Vector2)"))
            })
            .unwrap()
            .to_string();

        let out = get_symbol_body(
            &ctx,
            "Assets/Player.cs",
            std::slice::from_ref(&anchor),
            true,
        )
        .unwrap();
        assert!(out.contains(&format!("--- {anchor} [L12-L12]")), "{out}");
        assert!(
            out.contains("        public void Move(Vector2 dir) {"),
            "{out}"
        );
        assert!(
            out.contains("[CONTEXT:USINGS] UnityEngine, System.Collections"),
            "{out}"
        );
        assert!(
            out.contains("[CONTEXT:FIELDS] [SerializeField] private float speed; private int hp"),
            "{out}"
        );

        // 単純名: 一意なら受け付け、重複なら候補を返す
        let ok = get_symbol_body(&ctx, "Assets/Player.cs", &["OnValidate".into()], false).unwrap();
        assert!(ok.contains("private void OnValidate() { }"), "{ok}");
        let amb = get_symbol_body(&ctx, "Assets/Player.cs", &["Move".into()], false).unwrap_err();
        assert!(
            amb.contains("ambiguous") && amb.contains("Move(Vector3)"),
            "{amb}"
        );

        // 古いハッシュ: 現在のアンカーを教える
        let stale = format!("{}#000000", anchor.split('#').next().unwrap());
        let err = get_symbol_body(&ctx, "Assets/Player.cs", &[stale], false).unwrap_err();
        assert!(err.contains("stale") && err.contains(&anchor), "{err}");

        // 一部だけ解決できれば、本文と警告を両方返す
        let mixed = get_symbol_body(
            &ctx,
            "Assets/Player.cs",
            &[anchor.clone(), "Nope".into()],
            false,
        )
        .unwrap();
        assert!(
            mixed.starts_with("[NOTE:PREPROCESSOR")
                || mixed.contains("[WARN:ANCHOR_NOT_FOUND anchor=Nope]"),
            "{mixed}"
        );
        assert!(
            mixed.contains("[WARN:ANCHOR_NOT_FOUND anchor=Nope]"),
            "{mixed}"
        );

        let too_many: Vec<String> = (0..11).map(|i| format!("A{i}")).collect();
        assert!(get_symbol_body(&ctx, "Assets/Player.cs", &too_many, false).is_err());
    }

    #[test]
    fn body_keeps_text_and_normalizes_crlf() {
        let crlf = PLAYER.replace('\n', "\r\n");
        let (_d, ctx) = ctx_with(&[("Assets/Player.cs", &crlf)]);
        let out = get_symbol_body(&ctx, "Assets/Player.cs", &["Inner".into()], false).unwrap();
        assert!(!out.contains('\r'));
        assert!(
            out.contains("        private class Inner { public void Run() { } }"),
            "{out}"
        );
    }
}
