//! ワークスペース横断の検索（`search_symbols` / `search_pattern`）と、解析結果のキャッシュ。
//!
//! 検索のたびにルート以下を歩き、更新日時とサイズが変わったファイルだけを解析し直す。
//! ファイル監視をしないので、Unity やエディターで直した内容も次の検索から反映される。
//!
//! 走査の範囲はルート以下（Library などの生成物を除く）と `Library/PackageCache`。
//! キャッシュは全ファイル分を持つ（仕様 3.1 の LRU 上限は設けない）。検索のたびに全ファイルを
//! 解析し直さないためで、メモリはソースの約 2 倍が目安。

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use csharp_mcp_syntax::symbols::{FileSymbols, Symbol, SymbolKind};
use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};

use crate::format::{Response, escape, header, row};
use crate::tools::{Context, FileEntry, collect_files, declaration_text};

/// 検索で返せる件数の上限。
pub const MAX_LIMIT: usize = 200;
/// `search_pattern` の前後行の上限。
pub const MAX_CONTEXT: usize = 5;
/// `search_pattern` で 1 行に表示する最大文字数。
const MAX_LINE_CHARS: usize = 300;
/// search_pattern で読むファイルの最大サイズ。
pub const MAX_FILE_BYTES: u64 = if cfg!(test) { 4096 } else { 16 << 20 };
/// ルート直下からは除外されるが、検索には含めるパッケージのキャッシュ。
const PACKAGE_CACHE: &str = "Library/PackageCache";

/// 1 ファイル分のキャッシュ。更新日時とサイズが変わったら作り直す。
pub struct CachedFile {
    modified: Option<SystemTime>,
    /// 解析に使ったシンボルの世代。Workspace の世代が変わったら解析し直す。
    generation: u64,
    len: u64,
    pub display: String,
    pub symbols: FileSymbols,
}

/// 解析結果のキャッシュ。
#[derive(Default)]
pub struct FileCache {
    entries: Mutex<HashMap<PathBuf, Arc<CachedFile>>>,
    /// 起動時のキャッシュ作成中は保持される。search_symbols はこれを待ってから始める（同じファイルを二重に解析しないため）。
    warming: Mutex<()>,
}

impl FileCache {
    /// キャッシュから取り出す。なければ、または古ければ解析し直す。
    pub fn get(&self, ctx: &Context, path: &Path) -> Result<Arc<CachedFile>, String> {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("cannot read {}: {e}", ctx.guard.display(path)))?;
        self.get_with(ctx, path, meta.modified().ok(), meta.len())
    }

    /// 走査で得たサイズと更新日時を使う（ファイルを開かずに鮮度を判定できる）。
    fn get_entry(&self, ctx: &Context, e: &FileEntry) -> Result<Arc<CachedFile>, String> {
        self.get_with(ctx, &e.path, e.modified, e.len)
    }

    fn get_with(
        &self,
        ctx: &Context,
        path: &Path,
        modified: Option<SystemTime>,
        len: u64,
    ) -> Result<Arc<CachedFile>, String> {
        let generation = ctx.workspace().generation;
        if let Some(c) = self.lock().get(path)
            && c.modified == modified
            && c.len == len
            && modified.is_some()
            && c.generation == generation
        {
            return Ok(c.clone());
        }
        // 解析はロックの外で行う（並列に解析できるように）。
        let parsed = ctx.parse_file(path)?;
        let entry = Arc::new(CachedFile {
            generation: parsed.generation,
            modified,
            len,
            display: parsed.display,
            symbols: parsed.symbols,
        });
        self.lock().insert(path.to_path_buf(), entry.clone());
        Ok(entry)
    }

    /// 書き換えたファイルの項目を捨てる（更新日時の粒度に頼らない）。
    pub fn invalidate(&self, path: &Path) {
        self.lock().remove(path);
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
    fn retain(&self, files: &[FileEntry]) {
        let keep: HashSet<&PathBuf> = files.iter().map(|e| &e.path).collect();
        self.lock().retain(|p, _| keep.contains(p));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Arc<CachedFile>>> {
        // 解析中のパニックでロックが壊れても、中身（Arc の表）は整合しているので使い続ける。
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 検索対象のファイル（名前順）。ルート以下と、Unity では `Library/PackageCache` 以下。
fn walk(ctx: &Context, accept: &dyn Fn(&str) -> bool) -> Vec<FileEntry> {
    let unity = ctx.workspace().is_unity;
    let mut files = Vec::new();
    collect_files(ctx.guard.root(), unity, accept, &mut files);
    let cache = ctx.guard.root().join(PACKAGE_CACHE);
    if unity && cache.is_dir() {
        collect_files(&cache, unity, accept, &mut files);
    }
    files
}

fn is_cs(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".cs")
}

/// 起動直後に全 .cs をキャッシュに載せ、最初の検索を速くする。解析したファイル数を返す。
pub fn warm_up(ctx: &Context) -> usize {
    let _warming = ctx.cache.warming.lock().unwrap_or_else(|e| e.into_inner());
    let files = walk(ctx, &is_cs);
    par_map(&files, |f| ctx.cache.get_entry(ctx, f).is_ok())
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

/// 利用者が書きそうな形の glob を、ルートからの相対パス（`/` 区切り）向けにそろえる。
/// - `\` は `/` に、ルート配下の絶対パスは相対パスにする
/// - ワイルドカードのないフォルダ名は、その中のすべて（`dir/**`）にする
fn normalize_glob(ctx: &Context, raw: &str) -> String {
    let mut g = raw.trim().replace('\\', "/");
    if Path::new(raw.trim()).is_absolute()
        && let Ok(p) = ctx.guard.resolve_read(raw.trim())
    {
        g = ctx.guard.display(&p);
    }
    let g = g.trim_start_matches("./").trim_end_matches('/').to_string();
    let wild = g.contains(['*', '?', '[', '{']);
    if !wild && !g.is_empty() && ctx.guard.root().join(&g).is_dir() {
        format!("{g}/**")
    } else {
        g
    }
}

/// ルートからの相対パス（`/` 区切り）に対する glob。macOS と Windows では大文字小文字を区別しない。
fn compile_glob(glob: &str) -> Result<GlobMatcher, String> {
    GlobBuilder::new(glob)
        .literal_separator(true)
        .case_insensitive(cfg!(any(windows, target_os = "macos")))
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("invalid path_glob: {e}"))
}

/// glob で絞り込む。何も残らなければ、その旨の NOTE を足す。
fn filter_by_glob(
    ctx: &Context,
    files: &mut Vec<FileEntry>,
    raw: Option<&str>,
    default: Option<&str>,
    res: &mut Response,
) -> Result<(), String> {
    let Some(glob) = raw.or(default) else {
        return Ok(());
    };
    let m = compile_glob(&normalize_glob(ctx, glob))?;
    let before = files.len();
    files.retain(|f| m.is_match(ctx.guard.display(&f.path)));
    if let Some(r) = raw
        && files.is_empty()
        && before > 0
    {
        res.header(header(
            "NOTE",
            "NO_FILES_MATCHED",
            &[("path_glob", r.to_string())],
        ));
    }
    Ok(())
}

/// 並べ替えのキー: Unity は `Assets/` → `Packages/` → `Library/PackageCache/` → その他、次にパス（大文字小文字を区別しない）。
/// .NET はパスの順だけ。
pub(crate) fn path_key(unity: bool, display: &str) -> (u8, String) {
    let rank = match () {
        _ if !unity => 3,
        _ if display.starts_with("Assets/") => 0,
        _ if display.starts_with("Packages/") => 1,
        _ if display.starts_with("Library/PackageCache/") => 2,
        _ => 3,
    };
    (rank, display.to_lowercase())
}

fn no_matches(res: &mut Response) {
    res.header(header(
        "NOTE",
        "NO_MATCHES",
        &[(
            "note",
            "nothing matched; try a shorter query or another path_glob".to_string(),
        )],
    ));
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

/// `<...>` を取り除く（`Game.Pool<T>.Return` → `Game.Pool.Return`）。
fn strip_generics(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            c if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

/// 名前の照合。点を含む問い合わせは完全修飾名（引数と型引数を除く）と比べる。
enum Matcher {
    Wildcard(Regex),
    Text(String),
}

impl Matcher {
    fn new(query: &str) -> Result<Self, String> {
        // `Player.Move(int)` のようなアンカー風の指定は、引数を除いて照合する。
        let q = query.trim();
        let q = strip_generics(q.split('(').next().unwrap_or(q));
        let q = q.trim();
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
        let owned;
        let target: &str = if qualified {
            owned = strip_generics(s.fq_name.split('(').next().unwrap_or(&s.fq_name));
            &owned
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
    let limit = q.limit.clamp(1, MAX_LIMIT);
    let mut res = Response::with_limit(limit);

    ctx.cache.wait_for_warm_up();
    let mut files = walk(ctx, &is_cs);
    ctx.cache.retain(&files);
    filter_by_glob(ctx, &mut files, q.path_glob.as_deref(), None, &mut res)?;

    let parsed = par_map(&files, |f| ctx.cache.get_entry(ctx, f));
    let entries: Vec<Arc<CachedFile>> = parsed
        .into_iter()
        .filter_map(|r| {
            r.map_err(|e| res.header(header("WARN", "READ_FAILED", &[("note", e)])))
                .ok()
        })
        .collect();
    // 並べ替えは小さなキーで行い、出力行は上限内のぶんだけ作る。
    let unity = ctx.workspace().is_unity;
    let keys: Vec<(u8, String)> = entries
        .iter()
        .map(|e| path_key(unity, &e.display))
        .collect();
    let mut hits: Vec<(u8, usize, usize)> = Vec::new(); // (スコア, ファイル, シンボル)
    for (fi, entry) in entries.iter().enumerate() {
        for (si, s) in entry.symbols.symbols.iter().enumerate() {
            if q.kind.accepts(s.kind)
                && let Some(score) = matcher.score(s, qualified)
            {
                hits.push((score, fi, si));
            }
        }
    }
    hits.sort_by(|a, b| {
        let (sa, sb) = (
            &entries[a.1].symbols.symbols[a.2],
            &entries[b.1].symbols.symbols[b.2],
        );
        b.0.cmp(&a.0)
            .then_with(|| keys[a.1].cmp(&keys[b.1]))
            .then(sa.start_line.cmp(&sb.start_line))
    });
    if hits.is_empty() {
        no_matches(&mut res);
    }
    for &(_, fi, si) in hits.iter().take(limit) {
        let (entry, s) = (&entries[fi], &entries[fi].symbols.symbols[si]);
        ctx.file_symbols_header(&mut res, &entry.display, &entry.symbols);
        res.line(row(&[
            &format!("{}:{}", entry.display, s.start_line),
            &escape(&s.anchor()),
            &escape(&declaration_text(s, None)),
        ]));
    }
    res.add_omitted(hits.len().saturating_sub(limit));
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

/// 出力する 1 行。
struct OutLine {
    /// 0 始まりの行番号。
    line: usize,
    is_match: bool,
    /// この行が属する一致の番号（ファイル内で 0 から）。前の行は次の一致に、後ろの行は前の一致に属する。
    owner: usize,
    text: String,
}

enum Scan {
    NoMatch,
    TooLarge,
    Found {
        lines: Vec<OutLine>,
        match_count: usize,
    },
}

pub fn search_pattern(ctx: &Context, q: &PatternQuery) -> Result<String, String> {
    if q.pattern.is_empty() {
        return Err("pattern must not be empty".to_string());
    }
    let re = RegexBuilder::new(&q.pattern)
        .case_insensitive(!q.case_sensitive)
        .build()
        .map_err(|e| format!("invalid pattern: {e}"))?;
    let limit = q.limit.clamp(1, MAX_LIMIT);
    let context = q.context_lines.min(MAX_CONTEXT);
    let mut res = Response::default();

    let mut files = walk(ctx, &|_| true);
    filter_by_glob(
        ctx,
        &mut files,
        q.path_glob.as_deref(),
        Some("**/*.cs"),
        &mut res,
    )?;
    let unity = ctx.workspace().is_unity;
    files.sort_by_cached_key(|f| path_key(unity, &ctx.guard.display(&f.path)));

    let results = par_map(&files, |f| scan_file(f, &re, context, limit));

    let (mut shown, mut omitted, mut skipped) = (0, 0, 0);
    for (file, scan) in files.iter().zip(results) {
        let (lines, match_count) = match scan {
            Scan::NoMatch => continue,
            Scan::TooLarge => {
                skipped += 1;
                continue;
            }
            Scan::Found { lines, match_count } => (lines, match_count),
        };
        let budget = limit - shown.min(limit);
        if budget == 0 {
            omitted += match_count;
            continue;
        }
        let display = ctx.guard.display(&file.path);
        // 所属シンボルは、一致があった .cs ファイルだけ解析する（キャッシュがあればそれを使う）。
        let symbols = if is_cs(&display) {
            ctx.cache.get_entry(ctx, file).ok()
        } else {
            None
        };
        for l in lines.iter().filter(|l| l.owner < budget) {
            if l.is_match {
                let owner = symbols
                    .as_ref()
                    .and_then(|c| innermost(&c.symbols, l.line + 1))
                    .map_or("-".to_string(), |s| escape(&s.anchor()));
                res.line(row(&[
                    &format!("{display}:{}", l.line + 1),
                    &owner,
                    &l.text,
                ]));
            } else {
                res.line(row(&[&format!("{display}-{}", l.line + 1), "-", &l.text]));
            }
        }
        shown += match_count.min(budget);
        omitted += match_count.saturating_sub(budget);
    }
    if skipped > 0 {
        res.header(header(
            "NOTE",
            "FILES_SKIPPED",
            &[
                ("count", skipped.to_string()),
                ("note", format!("larger than {} bytes", MAX_FILE_BYTES)),
            ],
        ));
    }
    if shown == 0 {
        no_matches(&mut res);
    }
    res.add_omitted(omitted);
    Ok(res.render())
}

/// ファイルを 1 つ調べる。バイナリと UTF-16 は一致なしとして扱い、大きすぎるファイルは読まない。
/// 出力行を作るのは最初の `max_shown` 件の一致だけ（件数はすべて数える）。
fn scan_file(entry: &FileEntry, re: &Regex, context: usize, max_shown: usize) -> Scan {
    if entry.len > MAX_FILE_BYTES {
        return Scan::TooLarge;
    }
    let Ok(mut file) = std::fs::File::open(&entry.path) else {
        return Scan::NoMatch;
    };
    // 先頭だけ読んでバイナリを見分けてから、残りを読む。
    let mut bytes = Vec::with_capacity(entry.len as usize);
    if (&mut file).take(8192).read_to_end(&mut bytes).is_err() {
        return Scan::NoMatch;
    }
    if bytes.contains(&0) || bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return Scan::NoMatch;
    }
    if file.take(MAX_FILE_BYTES).read_to_end(&mut bytes).is_err() {
        return Scan::NoMatch;
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let all: Vec<&str> = text.lines().collect();
    let all_matched: Vec<usize> = (0..all.len()).filter(|&i| re.is_match(all[i])).collect();
    if all_matched.is_empty() {
        return Scan::NoMatch;
    }
    let matched = &all_matched[..all_matched.len().min(max_shown)];

    // 一致ごとに [m-c, m+c] を 1 回の走査でつなぐ。`next` はまだ出していない最初の行。
    let mut lines = Vec::new();
    let mut next = 0;
    let push = |lines: &mut Vec<OutLine>, i: usize, is_match: bool, owner: usize| {
        lines.push(OutLine {
            line: i,
            is_match,
            owner,
            text: snippet(all[i], re),
        });
    };
    for (k, &m) in matched.iter().enumerate() {
        // 前の一致の後ろの行
        if k > 0 {
            let prev = matched[k - 1];
            let to = (prev + context).min(m.saturating_sub(1));
            while next <= to && next < m {
                push(&mut lines, next, false, k - 1);
                next += 1;
            }
        }
        // この一致の前の行
        next = next.max(m.saturating_sub(context));
        while next < m {
            push(&mut lines, next, false, k);
            next += 1;
        }
        push(&mut lines, m, true, k);
        next = m + 1;
    }
    let last = *matched.last().expect("matched is not empty");
    let k = matched.len() - 1;
    while next <= (last + context).min(all.len() - 1) {
        push(&mut lines, next, false, k);
        next += 1;
    }
    Scan::Found {
        lines,
        match_count: all_matched.len(),
    }
}

/// 表示用の行。長い行は最初の一致を中心に切り出す。エスケープ済み。
fn snippet(line: &str, re: &Regex) -> String {
    let count = line.chars().count();
    if count <= MAX_LINE_CHARS {
        return escape(line);
    }
    let at = re
        .find(line)
        .map_or(0, |m| line[..m.start()].chars().count());
    let start = at
        .saturating_sub(MAX_LINE_CHARS / 2)
        .min(count - MAX_LINE_CHARS);
    let window: String = line.chars().skip(start).take(MAX_LINE_CHARS).collect();
    let mut out = String::new();
    if start > 0 {
        out.push_str("...");
    }
    out.push_str(&escape(&window));
    if start + MAX_LINE_CHARS < count {
        out.push_str("...");
    }
    out
}

/// 1 始まりの行を含む最も内側のシンボル。
pub(crate) fn innermost(f: &FileSymbols, line: usize) -> Option<&Symbol> {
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

    /// Unity でないルート(.NET)。
    fn dotnet_ctx(files: &[(&str, &str)]) -> (tempfile::TempDir, Context) {
        let d = tempfile::tempdir().unwrap();
        for (p, s) in files {
            let full = d.path().join(p);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, s).unwrap();
        }
        let guard = PathGuard::new(d.path(), &[PathBuf::from(".")], false)
            .unwrap()
            .dotnet();
        let workspace = Workspace::load(guard.root(), None);
        (d, Context::new(guard, workspace))
    }

    const NET8: &str = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>"#;

    #[test]
    fn dotnet_searches_the_root_in_path_order_without_the_dotnet_excluded_folders() {
        let (_d, ctx) = dotnet_ctx(&[
            ("App/App.csproj", NET8),
            ("Assets/Item.cs", "class Item { }"),
            ("App/Item.cs", "class Item { }"),
            ("Library/Item.cs", "class Item { }"),
            ("App/obj/Debug/Item.g.cs", "class Item { }"),
            ("App/bin/Item.cs", "class Item { }"),
            ("web/node_modules/x/Item.cs", "class Item { }"),
            ("Library/PackageCache/x/Item.cs", "class Item { }"),
            // 中にある Unity のプロジェクトには Unity の除外を当てる
            ("client/Assets/Item.cs", "class Item { }"),
            ("client/ProjectSettings/ProjectVersion.txt", ""),
            ("client/Library/PackageCache/y/Item.cs", "class Item { }"),
            ("client/Temp/Item.cs", "class Item { }"),
        ]);
        let out = search_symbols(&ctx, &sq("Item")).unwrap();
        let paths: Vec<&str> = body(&out)
            .iter()
            .map(|l| l.split(" | ").next().unwrap())
            .collect();
        // Assets/ を先にしない。Library は Unity の名前なので .NET では探す(PackageCache を 2 回出さない)
        assert_eq!(
            paths,
            [
                "App/Item.cs:1",
                "Assets/Item.cs:1",
                "client/Assets/Item.cs:1", // 大文字小文字を区別しない順
                "Library/Item.cs:1",
                "Library/PackageCache/x/Item.cs:1"
            ],
            "{out}"
        );
        let out = search_pattern(&ctx, &pq("class Item")).unwrap();
        assert_eq!(body(&out).len(), 5, "{out}");
    }

    #[test]
    fn dotnet_guessed_symbols_are_reported_for_files_with_conditions() {
        let (_d, ctx) = dotnet_ctx(&[
            ("App/App.csproj", NET8),
            (
                "App/A.cs",
                "class A {\n#if NET8_0\n void Eight() { }\n#else\n void Other() { }\n#endif\n}\n",
            ),
            ("App/B.cs", "class B { void Plain() { } }"),
        ]);
        let out = search_symbols(&ctx, &sq("Eight")).unwrap();
        assert!(out.contains("[WARN:SYMBOLS_GUESSED"), "{out}");
        assert_eq!(body(&out).len(), 1, "{out}"); // net8.0 のシンボルで評価した
        let out = search_symbols(&ctx, &sq("Plain")).unwrap();
        assert!(!out.contains("SYMBOLS_GUESSED"), "{out}");
    }

    #[test]
    fn unity_never_reports_guessed_symbols() {
        let (_d, ctx) = ctx_with(&[("Assets/Player.cs", PLAYER)]);
        let out = search_symbols(&ctx, &sq("RemoveDebug")).unwrap();
        assert!(!out.contains("SYMBOLS_GUESSED"), "{out}");
    }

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

    #[test]
    fn dotted_queries_match_generic_types_and_ignore_params() {
        let (_d, ctx) = ctx_with(&[(
            "Assets/Pool.cs",
            "namespace G { class Pool<T> { void Return(T item) { } } }",
        )]);
        let out = search_symbols(&ctx, &sq("Pool.Return")).unwrap();
        assert!(body(&out)[0].contains("M:G.Pool<T>.Return(T)#"), "{out}");
        let out = search_symbols(&ctx, &sq("Pool.Return(T)")).unwrap();
        assert_eq!(body(&out).len(), 1, "{out}");
    }

    #[test]
    fn globs_accept_backslashes_folders_and_absolute_paths() {
        let (_d, ctx) = ctx_with(&[
            ("Assets/Sub/Deep/A.cs", "class Alpha { }"),
            ("Assets/B.cs", "class AlphaB { }"),
        ]);
        let abs = ctx.guard.root().join("Assets").join("Sub");
        for glob in [
            "Assets\\Sub\\**",
            "Assets/Sub",
            "Assets/Sub/",
            abs.to_str().unwrap(),
        ] {
            let out = search_symbols(
                &ctx,
                &SymbolQuery {
                    path_glob: Some(glob.into()),
                    ..sq("Alpha")
                },
            )
            .unwrap();
            let lines = body(&out);
            assert_eq!(lines.len(), 1, "{glob}: {out}");
            assert!(
                lines[0].starts_with("Assets/Sub/Deep/A.cs:1 | T:Alpha#"),
                "{glob}: {out}"
            );
        }
        let out = search_symbols(
            &ctx,
            &SymbolQuery {
                path_glob: Some("Nope/**".into()),
                ..sq("Alpha")
            },
        )
        .unwrap();
        assert!(
            out.contains("[NOTE:NO_FILES_MATCHED path_glob=\"Nope/**\"]"),
            "{out}"
        );
    }

    #[test]
    fn empty_results_say_so() {
        let (_d, ctx) = ctx_with(&[("Assets/A.cs", "class A { }")]);
        assert!(
            search_symbols(&ctx, &sq("zzz"))
                .unwrap()
                .contains("[NOTE:NO_MATCHES")
        );
        assert!(
            search_pattern(&ctx, &pq("zzz"))
                .unwrap()
                .contains("[NOTE:NO_MATCHES")
        );
    }

    #[test]
    fn package_cache_is_searched_after_assets_and_packages() {
        let (_d, ctx) = ctx_with(&[
            (
                "Library/PackageCache/com.unity.x@1.0.0/Runtime/Thing.cs",
                "class Thing { }",
            ),
            ("Library/Other/Thing.cs", "class Thing { }"),
            ("Packages/com.local/Thing.cs", "class Thing { }"),
            ("Assets/Thing.cs", "class Thing { }"),
        ]);
        let out = search_symbols(&ctx, &sq("Thing")).unwrap();
        let paths: Vec<&str> = body(&out)
            .iter()
            .map(|l| l.split(':').next().unwrap())
            .collect();
        assert_eq!(
            paths,
            [
                "Assets/Thing.cs",
                "Packages/com.local/Thing.cs",
                "Library/PackageCache/com.unity.x@1.0.0/Runtime/Thing.cs"
            ],
            "{out}"
        );
        let out = search_pattern(&ctx, &pq("class Thing")).unwrap();
        assert_eq!(body(&out).len(), 3, "{out}");
    }

    #[test]
    fn overlapping_context_is_merged_in_order() {
        let src: String = (1..=12)
            .map(|i| {
                if i % 3 == 0 {
                    format!("hit {i}\n")
                } else {
                    format!("x {i}\n")
                }
            })
            .collect();
        let (_d, ctx) = ctx_with(&[("Assets/A.cs", &src)]);
        let out = search_pattern(
            &ctx,
            &PatternQuery {
                context_lines: 2,
                ..pq("hit")
            },
        )
        .unwrap();
        let marks: Vec<String> = body(&out)
            .iter()
            .map(|l| l.split(" | ").next().unwrap().replace("Assets/A.cs", ""))
            .collect();
        assert_eq!(
            marks,
            [
                "-1", "-2", ":3", "-4", "-5", ":6", "-7", "-8", ":9", "-10", "-11", ":12"
            ],
            "{out}"
        );

        // 上限に達しても、最後に出した一致の後ろの前後行は出す
        let out = search_pattern(
            &ctx,
            &PatternQuery {
                context_lines: 1,
                limit: 1,
                ..pq("hit")
            },
        )
        .unwrap();
        let marks: Vec<String> = body(&out)
            .iter()
            .map(|l| l.split(" | ").next().unwrap().replace("Assets/A.cs", ""))
            .collect();
        assert_eq!(
            marks,
            [
                "-2",
                ":3",
                "-4",
                "... (+3 more items omitted; refine filter or raise limit)"
            ],
            "{out}"
        );
    }

    #[test]
    fn large_and_binary_files_are_skipped() {
        let big = "// hit\n".repeat(MAX_FILE_BYTES as usize / 7 + 10);
        let (d, ctx) = ctx_with(&[("Assets/Big.cs", &big), ("Assets/Small.cs", "// hit\n")]);
        let mut bin = b"hit".to_vec();
        bin.extend_from_slice(&[0, 1, 2]);
        fs::write(d.path().join("Assets/Tex.png"), &bin).unwrap();
        let out = search_pattern(
            &ctx,
            &PatternQuery {
                path_glob: Some("**".into()),
                ..pq("hit")
            },
        )
        .unwrap();
        assert_eq!(body(&out), ["Assets/Small.cs:1 | - | // hit"], "{out}");
        assert!(out.contains("[NOTE:FILES_SKIPPED count=1"), "{out}");
    }

    #[test]
    fn long_lines_show_the_match() {
        let line = format!("{}needle{}", "a".repeat(1000), "b".repeat(1000));
        let (_d, ctx) = ctx_with(&[("Assets/A.cs", &line)]);
        let out = search_pattern(&ctx, &pq("needle")).unwrap();
        assert!(body(&out)[0].contains("needle"), "{out}");
        assert!(body(&out)[0].len() < 400, "{out}");
    }
}
