//! ワークスペース横断の検索（`search_symbols` / `search_pattern`）と、解析結果のキャッシュ。
//!
//! 検索のたびにルート以下を歩き、更新日時とサイズが変わったファイルだけを解析し直す。
//! ファイル監視をしないので、Unity やエディターで直した内容も次の検索から反映される。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use csharp_mcp_syntax::symbols::{FileSymbols, Symbol, SymbolKind};
use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};

use crate::format::{Response, escape, message, row};
use crate::tools::{Context, collect_files, declaration_text};

/// 検索で返せる件数の上限。
pub const MAX_LIMIT: usize = 200;
/// `search_pattern` の前後行の上限。
pub const MAX_CONTEXT: usize = 5;
/// `search_pattern` で 1 行に表示する最大文字数。
const MAX_LINE_CHARS: usize = 300;

/// 1 ファイル分のキャッシュ。更新日時とサイズが変わったら作り直す。
pub struct CachedFile {
    modified: Option<SystemTime>,
    len: u64,
    pub display: String,
    pub symbols: FileSymbols,
}

/// 解析結果のキャッシュ。
#[derive(Default)]
pub struct FileCache {
    entries: Mutex<HashMap<PathBuf, Arc<CachedFile>>>,
    /// 起動時のキャッシュ作成中は保持される。検索はこれを待ってから始める（同じファイルを二重に解析しないため）。
    warming: Mutex<()>,
}

impl FileCache {
    /// キャッシュから取り出す。なければ、または古ければ解析し直す。
    pub fn get(&self, ctx: &Context, path: &Path) -> Result<Arc<CachedFile>, String> {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("cannot read {}: {e}", ctx.guard.display(path)))?;
        let (modified, len) = (meta.modified().ok(), meta.len());
        if let Some(c) = self.lock().get(path)
            && c.modified == modified
            && c.len == len
            && modified.is_some()
        {
            return Ok(c.clone());
        }
        // 解析はロックの外で行う（並列に解析できるように）。
        let parsed = ctx.parse_file(path)?;
        let entry = Arc::new(CachedFile {
            modified,
            len,
            display: parsed.display,
            symbols: parsed.symbols,
        });
        self.lock().insert(path.to_path_buf(), entry.clone());
        Ok(entry)
    }

    /// 起動時のキャッシュ作成が終わるまで待つ。
    fn wait_for_warm_up(&self) {
        drop(self.warming.lock().unwrap_or_else(|e| e.into_inner()));
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// 今あるファイル以外の項目を捨てる。
    fn retain(&self, files: &[PathBuf]) {
        let keep: HashSet<&PathBuf> = files.iter().collect();
        self.lock().retain(|p, _| keep.contains(p));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Arc<CachedFile>>> {
        // 解析中のパニックでロックが壊れても、中身（Arc の表）は整合しているので使い続ける。
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// ルート以下の .cs ファイルを返す（名前順）。
fn all_cs_files(ctx: &Context) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_files(
        ctx.guard.root(),
        &|n| n.to_ascii_lowercase().ends_with(".cs"),
        &mut files,
    );
    files
}

/// 起動直後に全 .cs をキャッシュに載せ、最初の検索を速くする。解析したファイル数を返す。
pub fn warm_up(ctx: &Context) -> usize {
    let _warming = ctx.cache.warming.lock().unwrap_or_else(|e| e.into_inner());
    let files = all_cs_files(ctx);
    par_map(&files, |f| ctx.cache.get(ctx, f).is_ok())
        .into_iter()
        .filter(|ok| *ok)
        .count()
}

/// `items` を CPU 数ぶんのスレッドで処理する。結果の順番は `items` と同じ。
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(items.len().max(1));
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(i) else { break };
                        local.push((i, f(item)));
                    }
                    local
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("search worker panicked"))
            .collect()
    });
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

/// ルートからの相対パス（`/` 区切り）に対する glob。macOS と Windows では大文字小文字を区別しない。
fn compile_glob(glob: &str) -> Result<GlobMatcher, String> {
    GlobBuilder::new(glob.trim().trim_start_matches("./"))
        .literal_separator(true)
        .case_insensitive(cfg!(any(windows, target_os = "macos")))
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("invalid path_glob: {e}"))
}

/// 並べ替えのキー: `Assets/` を先に、次にパス（大文字小文字を区別しない）。
fn path_key(display: &str) -> (bool, String) {
    (!display.starts_with("Assets/"), display.to_lowercase())
}

// ---------------------------------------------------------------- search_symbols

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KindFilter {
    All,
    Type,
    Method,
    Property,
    Field,
    Event,
}

impl KindFilter {
    pub fn parse(s: Option<&str>) -> Result<Self, String> {
        match s.unwrap_or("all") {
            "all" => Ok(Self::All),
            "type" => Ok(Self::Type),
            "method" => Ok(Self::Method),
            "property" => Ok(Self::Property),
            "field" => Ok(Self::Field),
            "event" => Ok(Self::Event),
            other => Err(format!(
                "kind must be all, type, method, property, field or event (got {other})"
            )),
        }
    }

    fn accepts(self, k: SymbolKind) -> bool {
        match self {
            Self::All => true,
            Self::Type => k == SymbolKind::Type,
            Self::Method => k == SymbolKind::Method,
            Self::Property => k == SymbolKind::Property,
            Self::Field => k == SymbolKind::Field,
            Self::Event => k == SymbolKind::Event,
        }
    }
}

pub struct SymbolQuery {
    pub query: String,
    pub kind: KindFilter,
    pub path_glob: Option<String>,
    pub limit: usize,
}

/// 名前の照合。点を含む問い合わせは完全修飾名（引数を除く）と比べる。
enum Matcher {
    Wildcard(Regex),
    Text(String),
}

impl Matcher {
    fn new(query: &str) -> Result<Self, String> {
        let q = query.trim();
        if q.is_empty() {
            return Err("query must not be empty".to_string());
        }
        if q.contains(['*', '?']) {
            let mut re = String::from("(?i)^");
            for c in q.chars() {
                match c {
                    '*' => re.push_str(".*"),
                    '?' => re.push('.'),
                    c => re.push_str(&regex::escape(&c.to_string())),
                }
            }
            re.push('$');
            return Regex::new(&re)
                .map(Matcher::Wildcard)
                .map_err(|e| e.to_string());
        }
        Ok(Matcher::Text(q.to_lowercase()))
    }

    /// 3 = 完全一致、2 = 前方一致、1 = 部分一致。一致しなければ None。
    fn score(&self, s: &Symbol, qualified: bool) -> Option<u8> {
        let target = if qualified {
            s.fq_name.split('(').next().unwrap_or(&s.fq_name)
        } else {
            &s.name
        };
        match self {
            Matcher::Wildcard(re) => {
                let hit = re.is_match(target)
                    || (qualified && {
                        // 修飾名は末尾の区切りで合わせる（`Player.Mo*` が `Game.Player.Move` に当たるように）。
                        target
                            .match_indices('.')
                            .any(|(i, _)| re.is_match(&target[i + 1..]))
                    });
                hit.then_some(3)
            }
            Matcher::Text(q) => {
                let t = target.to_lowercase();
                if t == *q || (qualified && t.ends_with(&format!(".{q}"))) {
                    Some(3)
                } else if t.starts_with(q.as_str()) || (qualified && t.contains(&format!(".{q}"))) {
                    Some(2)
                } else if t.contains(q.as_str()) {
                    Some(1)
                } else {
                    None
                }
            }
        }
    }
}

pub fn search_symbols(ctx: &Context, q: &SymbolQuery) -> Result<String, String> {
    let matcher = Matcher::new(&q.query)?;
    let qualified = q.query.contains('.');
    let glob = q.path_glob.as_deref().map(compile_glob).transpose()?;
    let limit = q.limit.clamp(1, MAX_LIMIT);

    ctx.cache.wait_for_warm_up();
    let mut files = all_cs_files(ctx);
    ctx.cache.retain(&files);
    if let Some(g) = &glob {
        files.retain(|f| g.is_match(ctx.guard.display(f)));
    }

    let parsed = par_map(&files, |f| ctx.cache.get(ctx, f));
    let mut res = Response::with_limit(limit);
    // (スコア, パスのキー, 行, 出力行)
    let mut hits: Vec<(u8, (bool, String), usize, String)> = Vec::new();
    for entry in parsed {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                res.header(crate::format::header("WARN", "READ_FAILED", &[("note", e)]));
                continue;
            }
        };
        for s in &entry.symbols.symbols {
            if !q.kind.accepts(s.kind) {
                continue;
            }
            let Some(score) = matcher.score(s, qualified) else {
                continue;
            };
            let line = row(&[
                &format!("{}:{}", entry.display, s.start_line),
                &escape(&s.anchor()),
                &escape(&declaration_text(s, None)),
            ]);
            hits.push((score, path_key(&entry.display), s.start_line, line));
        }
    }
    hits.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
    });
    for (.., line) in hits {
        res.line(line);
    }
    Ok(res.render())
}

// ---------------------------------------------------------------- search_pattern

pub struct PatternQuery {
    pub pattern: String,
    pub path_glob: Option<String>,
    pub case_sensitive: bool,
    pub context_lines: usize,
    pub limit: usize,
}

/// 1 ファイル分の一致。
struct FileMatches {
    display: String,
    /// (0 始まりの行番号, 一致した行か)
    lines: Vec<(usize, bool)>,
    text: Vec<String>,
    match_count: usize,
}

pub fn search_pattern(ctx: &Context, q: &PatternQuery) -> Result<String, String> {
    if q.pattern.is_empty() {
        return Err("pattern must not be empty".to_string());
    }
    let re = RegexBuilder::new(&q.pattern)
        .case_insensitive(!q.case_sensitive)
        .build()
        .map_err(|e| format!("invalid pattern: {e}"))?;
    let glob = compile_glob(q.path_glob.as_deref().unwrap_or("**/*.cs"))?;
    let limit = q.limit.clamp(1, MAX_LIMIT);
    let context = q.context_lines.min(MAX_CONTEXT);

    let mut files = Vec::new();
    collect_files(ctx.guard.root(), &|_| true, &mut files);
    files.retain(|f| glob.is_match(ctx.guard.display(f)));
    files.sort_by_cached_key(|f| path_key(&ctx.guard.display(f)));

    ctx.cache.wait_for_warm_up();
    let results = par_map(&files, |f| scan_file(ctx, f, &re, context));

    let mut res = Response::default();
    let mut shown = 0;
    for (file, found) in files.iter().zip(results) {
        let Some(m) = found else { continue };
        if shown >= limit {
            res.add_omitted(m.match_count);
            continue;
        }
        // 所属シンボルの解決は、一致があったファイルだけ（.cs のみ）。
        let symbols = if m.display.to_ascii_lowercase().ends_with(".cs") {
            ctx.cache.get(ctx, file).ok()
        } else {
            None
        };
        for (line_no, is_match) in &m.lines {
            if *is_match && shown >= limit {
                res.add_omitted(1);
                continue;
            }
            if shown >= limit {
                continue;
            }
            let text = message(&m.text[*line_no], MAX_LINE_CHARS);
            if *is_match {
                shown += 1;
                let owner = symbols
                    .as_ref()
                    .and_then(|c| innermost(&c.symbols, line_no + 1))
                    .map_or("-".to_string(), |s| escape(&s.anchor()));
                res.line(row(&[
                    &format!("{}:{}", m.display, line_no + 1),
                    &owner,
                    &text,
                ]));
            } else {
                res.line(row(&[
                    &format!("{}-{}", m.display, line_no + 1),
                    "-",
                    &text,
                ]));
            }
        }
    }
    Ok(res.render())
}

/// ファイルを 1 つ調べる。一致がなければ None。バイナリと UTF-16 は飛ばす。
fn scan_file(ctx: &Context, path: &Path, re: &Regex, context: usize) -> Option<FileMatches> {
    let bytes = std::fs::read(path).ok()?;
    let head = &bytes[..bytes.len().min(8192)];
    if head.contains(&0) || head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let all: Vec<&str> = text.lines().collect();
    let matched: Vec<usize> = (0..all.len()).filter(|&i| re.is_match(all[i])).collect();
    if matched.is_empty() {
        return None;
    }
    let mut lines: Vec<(usize, bool)> = Vec::new();
    for &m in &matched {
        let from = m.saturating_sub(context);
        let to = (m + context).min(all.len() - 1);
        for i in from..=to {
            match lines.last_mut() {
                Some((last, flag)) if *last == i => *flag |= i == m,
                Some((last, _)) if *last > i => {
                    if let Some(e) = lines.iter_mut().find(|(l, _)| *l == i) {
                        e.1 |= i == m;
                    }
                }
                _ => lines.push((i, i == m)),
            }
        }
    }
    Some(FileMatches {
        display: ctx.guard.display(path),
        lines,
        text: all.iter().map(|s| s.to_string()).collect(),
        match_count: matched.len(),
    })
}

/// 1 始まりの行を含む最も内側のシンボル。
fn innermost(f: &FileSymbols, line: usize) -> Option<&Symbol> {
    f.symbols
        .iter()
        .filter(|s| s.start_line <= line && line <= s.end_line)
        .max_by_key(|s| (s.depth, s.start_line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::PathGuard;
    use crate::workspace::Workspace;
    use std::fs;

    fn ctx_with(files: &[(&str, &str)]) -> (tempfile::TempDir, Context) {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("Assets")).unwrap();
        // Unity プロジェクトにする（csproj がないので UNITY_EDITOR が立つ）
        fs::create_dir_all(d.path().join("ProjectSettings")).unwrap();
        fs::write(
            d.path().join("ProjectSettings/ProjectVersion.txt"),
            "m_EditorVersion: 2022.3.0f1\n",
        )
        .unwrap();
        for (p, s) in files {
            let full = d.path().join(p);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, s).unwrap();
        }
        let guard = PathGuard::new(d.path(), &[PathBuf::from("Assets")], false).unwrap();
        let workspace = Workspace::load(guard.root(), None);
        (d, Context::new(guard, workspace))
    }

    fn sq(query: &str) -> SymbolQuery {
        SymbolQuery {
            query: query.to_string(),
            kind: KindFilter::All,
            path_glob: None,
            limit: 50,
        }
    }

    fn pq(pattern: &str) -> PatternQuery {
        PatternQuery {
            pattern: pattern.to_string(),
            path_glob: None,
            case_sensitive: false,
            context_lines: 0,
            limit: 50,
        }
    }

    /// 応答の本文行（見出し行を除く）。
    fn body(out: &str) -> Vec<&str> {
        out.lines().filter(|l| !l.starts_with('[')).collect()
    }

    const PLAYER: &str = "\
namespace Game
{
    public class Player
    {
        public void Move(int x) { }
        public void MoveFast() { }
        public int Speed { get; set; }
#if UNITY_EDITOR
        void RemoveDebug() { }
#endif
    }
}
";

    #[test]
    fn ranks_exact_then_prefix_then_substring() {
        let (_d, ctx) = ctx_with(&[("Assets/Player.cs", PLAYER)]);
        let out = search_symbols(&ctx, &sq("move")).unwrap();
        let lines = body(&out);
        assert_eq!(lines.len(), 3, "{out}");
        assert!(
            lines[0].starts_with("Assets/Player.cs:5 | M:Game.Player.Move(int)#"),
            "{out}"
        );
        assert!(lines[0].ends_with(" | public void Move(int x)"), "{out}");
        assert!(lines[1].contains("MoveFast()"), "{out}");
        assert!(
            lines[2].ends_with("void RemoveDebug() [#if UNITY_EDITOR]"),
            "{out}"
        );
    }

    #[test]
    fn prefers_assets_then_path_then_line() {
        let (_d, ctx) = ctx_with(&[
            ("Packages/com.x/Runtime/A.cs", "class Item { }"),
            ("Assets/Z.cs", "class Item { }"),
            ("Assets/B.cs", "class Other { }\nclass Item { }"),
        ]);
        let out = search_symbols(&ctx, &sq("Item")).unwrap();
        let paths: Vec<&str> = body(&out)
            .iter()
            .map(|l| l.split(" | ").next().unwrap())
            .collect();
        assert_eq!(
            paths,
            [
                "Assets/B.cs:2",
                "Assets/Z.cs:1",
                "Packages/com.x/Runtime/A.cs:1"
            ],
            "{out}"
        );
    }

    #[test]
    fn filters_by_kind_and_glob() {
        let (_d, ctx) = ctx_with(&[
            ("Assets/Player.cs", PLAYER),
            ("Assets/Sub/Speedy.cs", "class Speedy { }"),
        ]);
        let out = search_symbols(
            &ctx,
            &SymbolQuery {
                kind: KindFilter::Property,
                ..sq("speed")
            },
        )
        .unwrap();
        assert_eq!(body(&out).len(), 1, "{out}");
        assert!(out.contains("P:Game.Player.Speed#"), "{out}");

        let out = search_symbols(
            &ctx,
            &SymbolQuery {
                path_glob: Some("Assets/Sub/**".into()),
                ..sq("speed")
            },
        )
        .unwrap();
        assert_eq!(body(&out).len(), 1, "{out}");
        assert!(out.contains("T:Speedy#"), "{out}");
    }

    #[test]
    fn supports_wildcards_and_qualified_names() {
        let (_d, ctx) = ctx_with(&[("Assets/Player.cs", PLAYER)]);
        let out = search_symbols(&ctx, &sq("Mo*st")).unwrap();
        assert_eq!(body(&out).len(), 1, "{out}");
        assert!(out.contains("MoveFast()"), "{out}");

        let out = search_symbols(&ctx, &sq("Player.Move")).unwrap();
        assert!(body(&out)[0].contains("M:Game.Player.Move(int)#"), "{out}");
    }

    #[test]
    fn limits_and_validates() {
        let (_d, ctx) = ctx_with(&[("Assets/Player.cs", PLAYER)]);
        let out = search_symbols(
            &ctx,
            &SymbolQuery {
                limit: 1,
                ..sq("move")
            },
        )
        .unwrap();
        assert_eq!(body(&out).len(), 2, "{out}");
        assert_eq!(
            out.lines().last().unwrap(),
            "... (+2 more items omitted; refine filter or raise limit)"
        );
        assert!(search_symbols(&ctx, &sq("  ")).is_err());
        assert!(
            search_symbols(
                &ctx,
                &SymbolQuery {
                    path_glob: Some("[".into()),
                    ..sq("a")
                }
            )
            .is_err()
        );
        assert!(KindFilter::parse(Some("bogus")).is_err());
        assert_eq!(KindFilter::parse(None).unwrap(), KindFilter::All);
    }

    #[test]
    fn sees_file_changes() {
        let (d, ctx) = ctx_with(&[("Assets/A.cs", "class Alpha { }")]);
        assert_eq!(body(&search_symbols(&ctx, &sq("Beta")).unwrap()).len(), 0);
        // サイズが変わる書き換え（更新日時の粒度に依存しない）
        fs::write(
            d.path().join("Assets/A.cs"),
            "class Alpha { }\nclass Beta { }",
        )
        .unwrap();
        fs::write(d.path().join("Assets/New.cs"), "class BetaToo { }").unwrap();
        assert_eq!(body(&search_symbols(&ctx, &sq("Beta")).unwrap()).len(), 2);
        fs::remove_file(d.path().join("Assets/New.cs")).unwrap();
        assert_eq!(body(&search_symbols(&ctx, &sq("Beta")).unwrap()).len(), 1);
    }

    #[test]
    fn cache_returns_same_entry_until_file_changes() {
        let (d, ctx) = ctx_with(&[("Assets/A.cs", "class A { }")]);
        let p = ctx.guard.root().join("Assets/A.cs");
        let a = ctx.cache.get(&ctx, &p).unwrap();
        let b = ctx.cache.get(&ctx, &p).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        fs::write(d.path().join("Assets/A.cs"), "class A { void F() { } }").unwrap();
        let c = ctx.cache.get(&ctx, &p).unwrap();
        assert!(!Arc::ptr_eq(&a, &c));
        assert_eq!(c.symbols.symbols.len(), 2);
    }

    #[test]
    fn warm_up_fills_the_cache_for_every_cs_file() {
        let (_d, ctx) = ctx_with(&[
            ("Assets/A.cs", "class A { }"),
            ("Assets/B.cs", "class B { }"),
            ("Library/C.cs", "class C { }"),
        ]);
        assert_eq!(ctx.cache.len(), 0);
        assert_eq!(warm_up(&ctx), 2);
        assert_eq!(ctx.cache.len(), 2);
    }

    const PATTERN_SRC: &str = "\
class Enemy
{
    void Update()
    {
        // TODO: attack
        Attack();
    }
}
// todo at end
";

    #[test]
    fn pattern_reports_line_and_containing_symbol() {
        let (_d, ctx) = ctx_with(&[("Assets/Enemy.cs", PATTERN_SRC)]);
        let out = search_pattern(&ctx, &pq(r"todo")).unwrap();
        let lines = body(&out);
        assert_eq!(lines.len(), 2, "{out}");
        assert!(
            lines[0].starts_with("Assets/Enemy.cs:5 | M:Enemy.Update()#"),
            "{out}"
        );
        assert!(lines[0].ends_with(" | // TODO: attack"), "{out}");
        assert_eq!(lines[1], "Assets/Enemy.cs:9 | - | // todo at end");

        let out = search_pattern(
            &ctx,
            &PatternQuery {
                case_sensitive: true,
                ..pq("TODO")
            },
        )
        .unwrap();
        assert_eq!(body(&out).len(), 1, "{out}");
    }

    #[test]
    fn pattern_context_lines_and_escaping() {
        let (_d, ctx) = ctx_with(&[("Assets/Enemy.cs", PATTERN_SRC)]);
        let out = search_pattern(
            &ctx,
            &PatternQuery {
                context_lines: 1,
                ..pq(r"Attack\(\)")
            },
        )
        .unwrap();
        let lines = body(&out);
        assert_eq!(lines.len(), 3, "{out}");
        assert!(lines[0].starts_with("Assets/Enemy.cs-5 | "), "{out}");
        assert!(
            lines[1].starts_with("Assets/Enemy.cs:6 | M:Enemy.Update()#"),
            "{out}"
        );
        assert!(lines[2].starts_with("Assets/Enemy.cs-7 | "), "{out}");

        let (_d, ctx) = ctx_with(&[("Assets/P.cs", "class P { int Or(int a, int b) => a | b; }")]);
        let out = search_pattern(&ctx, &pq("a \\| b")).unwrap();
        assert!(out.contains("=> a \\| b;"), "{out}");
    }

    #[test]
    fn pattern_glob_limit_and_errors() {
        let (_d, ctx) = ctx_with(&[
            ("Assets/A.cs", "// hit\n// hit\n// hit\n"),
            ("Assets/Game.asmdef", "{ \"name\": \"hit\" }"),
        ]);
        // 既定では .cs だけ
        assert_eq!(body(&search_pattern(&ctx, &pq("hit")).unwrap()).len(), 3);
        let out = search_pattern(
            &ctx,
            &PatternQuery {
                path_glob: Some("**/*.asmdef".into()),
                ..pq("hit")
            },
        )
        .unwrap();
        assert_eq!(
            body(&out),
            ["Assets/Game.asmdef:1 | - | { \"name\": \"hit\" }"],
            "{out}"
        );

        let out = search_pattern(
            &ctx,
            &PatternQuery {
                limit: 2,
                ..pq("hit")
            },
        )
        .unwrap();
        assert_eq!(body(&out).len(), 3, "{out}");
        assert!(
            out.ends_with("... (+1 more items omitted; refine filter or raise limit)\n"),
            "{out}"
        );

        assert!(search_pattern(&ctx, &pq("(")).is_err());
        assert!(search_pattern(&ctx, &pq("")).is_err());
    }
}
