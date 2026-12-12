//! ツールの本体（MCP から独立した純粋な処理）。`server.rs` はここを呼ぶだけ。

use std::path::{Path, PathBuf};

use csharp_mcp_syntax::preprocessor::IssueKind;
use csharp_mcp_syntax::symbols::{self, FileSymbols, Symbol, SymbolKind, Visibility};

use crate::format::{Response, escape, header, row};
use crate::paths::PathGuard;
use crate::search::FileCache;
use crate::workspace::{Workspace, is_excluded_dir};

/// get_symbol_body で一度に指定できるアンカーの数。
pub const MAX_ANCHORS: usize = 10;

pub struct Context {
    pub guard: PathGuard,
    /// 差し替えられる(.NET でワーカーから `projects` が届いたとき)。`workspace()` で読む。
    workspace: std::sync::RwLock<std::sync::Arc<Workspace>>,
    /// 当てた `projects` の通し番号 + 1(0 はまだ当てていない)。
    applied_projects: std::sync::atomic::AtomicU64,
    /// `projects` を当てるのは 1 つずつ。
    apply_lock: std::sync::Mutex<()>,
    /// 読み込み(initialize / reload)を始めた時点の .cs。`projects` にないこれらのファイルを、外されたものとする。
    load_sources: std::sync::Mutex<Vec<PathBuf>>,
    /// .NET: 取りこぼしの安全網の基準(`watch::sweep`)。`mark_load_start` で作る。Unity では None。
    baseline: std::sync::Mutex<Option<crate::watch::Snapshot>>,
    pub cache: FileCache,
    /// 書き込みは 1 つずつ行う（読み込みから置き換えまでを直列にする。仕様 3.3 の単一ライター）。
    pub write_lock: std::sync::Mutex<()>,
    /// 第2層のワーカー。なければ第1層だけで答える。
    pub worker: Option<crate::worker::WorkerClient>,
    /// edit_symbol が書いたファイルと内容のハッシュ。直後の監視の通知（自分の書き込み）を無視するため。
    recent_writes: std::sync::Mutex<std::collections::HashMap<PathBuf, (u64, std::time::Instant)>>,
}

/// 自分の書き込みとみなす時間。
const OWN_WRITE_WINDOW: std::time::Duration = std::time::Duration::from_secs(5);

fn content_hash(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

impl Context {
    pub fn new(guard: PathGuard, workspace: Workspace) -> Self {
        Self {
            guard,
            workspace: std::sync::RwLock::new(std::sync::Arc::new(workspace)),
            applied_projects: Default::default(),
            apply_lock: Default::default(),
            load_sources: Default::default(),
            baseline: Default::default(),
            cache: FileCache::default(),
            write_lock: std::sync::Mutex::new(()),
            worker: None,
            recent_writes: Default::default(),
        }
    }

    /// 今の Workspace。ワーカーから新しい `projects` が届いていれば、先に当てる
    /// (読み取りのタスクが status より先に置くので、ready を見たあとの応答には必ず反映される)。
    pub fn workspace(&self) -> std::sync::Arc<Workspace> {
        use std::sync::atomic::Ordering;
        if let Some((seq, projects)) = self.worker.as_ref().and_then(|w| w.projects())
            && self.applied_projects.load(Ordering::Acquire) != seq + 1
        {
            let _one = self.apply_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.applied_projects.load(Ordering::Acquire) != seq + 1 {
                let current = self.read_workspace();
                if !current.is_unity {
                    // 読み込みの途中に作られたファイルは projects にまだないので、始めた時点の一覧で比べる
                    let sources = self
                        .load_sources
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    let next = current.with_projects(self.guard.root(), &projects, &sources);
                    *self.workspace.write().unwrap_or_else(|e| e.into_inner()) =
                        std::sync::Arc::new(next);
                }
                self.applied_projects.store(seq + 1, Ordering::Release);
            }
        }
        self.read_workspace()
    }

    /// .NET: 読み込みを始める直前に呼ぶ(ワーカーに initialize / reload を送る前)。
    /// 今ある .cs(外されたファイルを見分ける)と、取りこぼしの安全網の基準を覚える。
    pub fn mark_load_start(&self) {
        let now = crate::watch::snapshot(self);
        self.set_load_sources(&now);
        *self.baseline.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
    }

    pub(crate) fn set_load_sources(&self, now: &crate::watch::Snapshot) {
        let cs = now
            .files
            .keys()
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cs")))
            .cloned()
            .collect();
        *self.load_sources.lock().unwrap_or_else(|e| e.into_inner()) = cs;
    }

    pub(crate) fn has_baseline(&self) -> bool {
        self.baseline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// 基準を置き換え、前のものを返す(基準がなければ置かずに None)。
    pub(crate) fn replace_baseline(
        &self,
        now: crate::watch::Snapshot,
    ) -> Option<crate::watch::Snapshot> {
        let mut b = self.baseline.lock().unwrap_or_else(|e| e.into_inner());
        // 取った時刻は、読み込みを始めたとき(mark_load_start)のものを残す(project.assets.json を見分ける)
        b.as_mut().map(|old| {
            let taken = old.taken;
            std::mem::replace(old, crate::watch::Snapshot { taken, ..now })
        })
    }

    /// ワーカーに送ったファイルの、基準の大きさと更新日時を今のものにする(安全網で 2 回送らない)。
    pub fn refresh_baseline(&self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut b = self.baseline.lock().unwrap_or_else(|e| e.into_inner());
        let Some(b) = b.as_mut() else {
            return;
        };
        for p in paths {
            // 基準は snapshot と同じものだけを持つ(フォルダや .cs でないファイルを入れると、次の sweep で消えたとみなす)
            let keep = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(crate::watch::is_baseline_file);
            match std::fs::metadata(&p) {
                Ok(m) if keep && m.is_file() => {
                    b.files.insert(p, (m.len(), m.modified().ok()));
                }
                _ => {
                    b.files.remove(&p);
                }
            }
        }
    }

    fn read_workspace(&self) -> std::sync::Arc<Workspace> {
        self.workspace
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// edit_symbol が `path` に `bytes` を書いたことを覚える。
    pub fn record_write(&self, path: &Path, bytes: &[u8]) {
        let mut w = self.recent_writes.lock().unwrap_or_else(|e| e.into_inner());
        w.retain(|_, (_, at)| at.elapsed() < OWN_WRITE_WINDOW);
        w.insert(
            path.to_path_buf(),
            (content_hash(bytes), std::time::Instant::now()),
        );
    }

    /// `path` の今の内容が、直前に edit_symbol が書いたものと同じなら true（一度だけ）。
    pub fn is_own_write(&self, path: &Path) -> bool {
        let entry = self
            .recent_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
        let Some((hash, at)) = entry else {
            return false;
        };
        at.elapsed() < OWN_WRITE_WINDOW
            && std::fs::read(path).is_ok_and(|b| content_hash(&b) == hash)
    }
}

/// ファイルの文字コード（第1層は UTF-8 のみを正しく扱う）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    /// UTF-16 の BOM がある。解析しない。
    Utf16,
    /// UTF-8 として不正なバイトがある（Shift_JIS など）。本文の一部が置換文字になる。
    Other,
}

impl Encoding {
    pub fn detect(src: &[u8]) -> Self {
        if src.starts_with(&[0xFF, 0xFE]) || src.starts_with(&[0xFE, 0xFF]) {
            Self::Utf16
        } else if std::str::from_utf8(src).is_err() {
            Self::Other
        } else {
            Self::Utf8
        }
    }
}

/// 解析済みの 1 ファイル。
pub struct Parsed {
    pub display: String,
    /// 解析に使ったシンボルの世代(`Workspace::generation`)。
    pub generation: u64,
    pub source: Vec<u8>,
    pub encoding: Encoding,
    pub symbols: FileSymbols,
}

impl Context {
    pub fn parse_file(&self, path: &Path) -> Result<Parsed, String> {
        let source = std::fs::read(path)
            .map_err(|e| format!("cannot read {}: {e}", self.guard.display(path)))?;
        let encoding = Encoding::detect(&source);
        // シンボルと世代は同じ Workspace から取る(差し替えの途中で、古いシンボルに新しい世代が付かないように)
        let workspace = self.workspace();
        let defines = workspace.defines_for(path);
        let mut parser = csharp_mcp_syntax::new_parser();
        // UTF-16 はそのまま解析すると意味のない結果になるので、空として扱う。
        let symbols = if encoding == Encoding::Utf16 {
            symbols::extract(&mut parser, b"", &defines)
        } else {
            symbols::extract(&mut parser, &source, &defines)
        };
        Ok(Parsed {
            generation: workspace.generation,
            encoding,
            display: self.guard.display(path),
            source,
            symbols,
        })
    }

    /// .NET で `#if` を評価したファイルの注意(推測した、最初のターゲット、どのプロジェクトにもない)。同じ行は応答ごとに 1 回。
    pub fn file_symbols_header(&self, res: &mut Response, display: &str, f: &FileSymbols) {
        if f.has_conditions
            && let Some(h) = self.workspace().note_for(display)
        {
            res.header(h);
        }
    }

    /// ファイルごとの注意（文字コード・無効分岐・構文エラー・プリプロセッサの不整合）を見出しに足す。
    /// `summarize_inactive` のときは無効分岐の NOTE を出さない（呼び出し側でまとめる）。
    fn file_headers(&self, res: &mut Response, p: &Parsed, summarize_inactive: bool) {
        let f = &p.symbols;
        match p.encoding {
            Encoding::Utf8 => {}
            Encoding::Utf16 => res.header(header(
                "WARN",
                "ENCODING",
                &[
                    ("path", p.display.clone()),
                    ("encoding", "utf-16".to_string()),
                    ("note", "not analyzed; save the file as UTF-8".to_string()),
                ],
            )),
            Encoding::Other => res.header(header(
                "WARN",
                "ENCODING",
                &[
                    ("path", p.display.clone()),
                    ("encoding", "non-utf-8".to_string()),
                    (
                        "note",
                        "invalid UTF-8 bytes are shown as U+FFFD; save the file as UTF-8"
                            .to_string(),
                    ),
                ],
            )),
        }
        self.file_symbols_header(res, &p.display, f);
        if f.inactive_branches > 0 && !summarize_inactive {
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
    let target_is_dir = target.is_dir();
    let files = if target_is_dir {
        let mut v = Vec::new();
        collect_cs_files(&target, ctx.workspace().is_unity, &mut v);
        v
    } else if target.is_file() {
        vec![target]
    } else {
        return Err(format!("not found: {path}"));
    };

    let folder = target_is_dir;
    let mut res = Response::with_limit(opt.limit);
    if files.is_empty() {
        res.header(header("NOTE", "NO_FILES", &[("path", path.to_string())]));
    }
    let (mut inactive, mut inactive_files, mut not_read) = (0, 0, 0);
    for file in files {
        if res.is_full() {
            // 上限に達したら、残りのファイルは読まずに数だけ数える。
            not_read += 1;
            continue;
        }
        let p = match ctx.parse_file(&file) {
            Ok(p) => p,
            Err(e) => {
                res.header(header("WARN", "READ_FAILED", &[("note", e)]));
                continue;
            }
        };
        ctx.file_headers(&mut res, &p, folder);
        if p.symbols.inactive_branches > 0 {
            inactive += p.symbols.inactive_branches;
            inactive_files += 1;
        }
        res.line(format!(
            "# {} (file_hash={})",
            p.display, p.symbols.file_hash
        ));
        for s in visible_symbols(&p.symbols, opt) {
            res.line(outline_line(&p.symbols, s));
        }
    }
    if folder && inactive > 0 {
        res.header(header(
            "NOTE",
            "PREPROCESSOR",
            &[
                ("inactive_branches", inactive.to_string()),
                ("files", inactive_files.to_string()),
            ],
        ));
    }
    if not_read > 0 {
        res.header(header(
            "NOTE",
            "FILES_NOT_READ",
            &[
                ("count", not_read.to_string()),
                (
                    "note",
                    "limit reached; narrow path or raise limit".to_string(),
                ),
            ],
        ));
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

/// 表示用の宣言（重要な属性 + 1 行のシグネチャ + `[#if ...]`）。`hide_cond` と同じ条件は付けない。
pub(crate) fn declaration_text(s: &Symbol, hide_cond: Option<&String>) -> String {
    let mut decl = String::new();
    for a in &s.attributes {
        decl.push_str(a);
        decl.push(' ');
    }
    decl.push_str(&s.signature);
    if let Some(c) = &s.condition
        && Some(c) != hide_cond
    {
        decl.push_str(&format!(" [{c}]"));
    }
    decl
}

fn outline_line(f: &FileSymbols, s: &Symbol) -> String {
    // 親の型と同じ条件なら繰り返さない（`#if UNITY_EDITOR` で囲まれたエディター専用クラスなど）。
    let parent_cond = s.parent.and_then(|p| f.symbols[p].condition.as_ref());
    let decl = declaration_text(s, parent_cond);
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

fn collect_cs_files(dir: &Path, unity: bool, out: &mut Vec<PathBuf>) {
    let mut entries = Vec::new();
    collect_files(
        dir,
        unity,
        &|name| name.to_ascii_lowercase().ends_with(".cs"),
        &mut entries,
    );
    out.extend(entries.into_iter().map(|e| e.path));
}

/// 走査で見つけたファイル。サイズと更新日時は走査のついでに取る
/// （Windows ではディレクトリの列挙結果に含まれるので、ファイルを開かずに済む）。
pub(crate) struct FileEntry {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
}

/// `dir` 以下で `accept(ファイル名)` を満たすファイルを集める（名前順）。
/// 除外するフォルダ（`unity` かどうかで変わる。`is_excluded_dir`）は見ない。シンボリックリンクはたどらない。
pub(crate) fn collect_files(
    dir: &Path,
    unity: bool,
    accept: &dyn Fn(&str) -> bool,
    out: &mut Vec<FileEntry>,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    // .NET のルートの中にある Unity のプロジェクトには、その下で Unity の除外(Library、Temp など)を当てる。
    // 名前の一覧で絞ってから確かめるので、ふつうのフォルダでは余分にファイルを調べない
    let unity = unity
        || (["Assets", "ProjectSettings"]
            .iter()
            .all(|n| entries.iter().any(|e| e.file_name() == *n))
            && crate::workspace::is_unity_root(dir));
    for e in entries {
        let name = e.file_name();
        let name = name.to_string_lossy();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            // 隠しディレクトリと生成物は見ない。シンボリックリンクはたどらない。
            if !is_excluded_dir(unity, &name) {
                collect_files(&e.path(), unity, accept, out);
            }
        } else if ft.is_file() && accept(&name) {
            let meta = e.metadata().ok();
            out.push(FileEntry {
                path: e.path(),
                len: meta.as_ref().map_or(0, |m| m.len()),
                modified: meta.and_then(|m| m.modified().ok()),
            });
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
        index: usize,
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
                index: *i,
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
    // 型名は自分のコンストラクタ（`.ctor`）とも一致するので、型を優先する。
    let hits: Vec<usize> = if hits.iter().any(|&i| f.symbols[i].kind == SymbolKind::Type) {
        hits.into_iter()
            .filter(|&i| !is_ctor(&f.symbols[i]))
            .collect()
    } else {
        hits
    };
    match hits.as_slice() {
        [] => Resolved::NotFound,
        [i] => Resolved::Found(*i),
        _ => Resolved::Ambiguous(hits.iter().map(|&i| f.symbols[i].anchor()).collect()),
    }
}

fn is_ctor(s: &Symbol) -> bool {
    s.kind == SymbolKind::Method && (s.fq_name.contains(".ctor(") || s.fq_name.contains(".cctor("))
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
    ctx.file_headers(&mut res, &p, false);
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for a in anchors {
        match resolve_anchor(f, a) {
            Resolved::Found(i) => {
                if !found.contains(&i) {
                    found.push(i);
                }
            }
            Resolved::Stale { index, current } => {
                // 読み取りなので現在の本文を返し、アンカーが変わったことを警告する。
                if !found.contains(&index) {
                    found.push(index);
                }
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

/// 宣言の本文。前が空白だけならインデントを保つため行頭から切り出し、
/// 同じ行の前に別のコードがあれば宣言の先頭から切り出す。改行は LF にそろえる。
fn body_text(src: &[u8], s: &Symbol) -> String {
    let line_start = src[..s.byte_range.start]
        .iter()
        .rposition(|&b| b == b'\n' || b == b'\r')
        .map_or(0, |i| i + 1);
    let only_indent = src[line_start..s.byte_range.start]
        .iter()
        .all(|&b| b == b' ' || b == b'\t');
    let start = if only_indent {
        line_start
    } else {
        s.byte_range.start
    };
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
        (d, Context::new(guard, workspace))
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
    fn dotnet_outline_reports_guessed_symbols_and_skips_dotnet_excluded_folders() {
        let d = tempfile::tempdir().unwrap();
        for (p, s) in [
            (
                "App/App.csproj",
                r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>"#,
            ),
            (
                "App/A.cs",
                "class A {\n#if DEBUG\n void D() { }\n#endif\n}\n",
            ),
            ("App/obj/G.cs", "class G { }"),
            ("App/Temp/T.cs", "class T { }"),
        ] {
            let full = d.path().join(p);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, s).unwrap();
        }
        let guard = PathGuard::new(d.path(), &[PathBuf::from(".")], false)
            .unwrap()
            .dotnet();
        let workspace = Workspace::load(guard.root(), None);
        let ctx = Context::new(guard, workspace);
        let out = get_outline(&ctx, "App/A.cs", &opts()).unwrap();
        assert!(out.contains("[WARN:SYMBOLS_GUESSED"), "{out}");
        assert!(out.contains("M:A.D()#"), "{out}"); // DEBUG は推測で立つ
        let out = get_outline(&ctx, "App", &opts()).unwrap();
        assert!(out.contains("# App/Temp/T.cs"), "{out}"); // Temp は Unity の名前
        assert!(!out.contains("App/obj/G.cs"), "{out}");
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

        // 古いハッシュ: 現在の本文を返し、現在のアンカーを警告で教える
        let stale = format!("{}#000000", anchor.split('#').next().unwrap());
        let out = get_symbol_body(&ctx, "Assets/Player.cs", &[stale], false).unwrap();
        assert!(
            out.contains("[WARN:ANCHOR_STALE") && out.contains(&format!("current=\"{anchor}\"")),
            "{out}"
        );
        assert!(out.contains("public void Move(Vector2 dir)"), "{out}");

        // 型名はコンストラクタより型を優先する
        let (_d2, ctx2) = ctx_with(&[(
            "Assets/C.cs",
            "class C {\n    public C() { }\n    static C() { }\n}\n",
        )]);
        let out = get_symbol_body(&ctx2, "Assets/C.cs", &["C".into()], false).unwrap();
        assert!(out.contains("--- T:C#"), "{out}");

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

    #[test]
    fn body_of_a_one_line_member_excludes_preceding_code() {
        let src = "\u{feff}namespace N { public class Bom { public void A() {} int X { get; } int Y { get; } } }\n";
        let (_d, ctx) = ctx_with(&[("Assets/Bom.cs", src)]);
        let out = get_symbol_body(&ctx, "Assets/Bom.cs", &["A".into(), "Y".into()], false).unwrap();
        assert!(out.contains("---\npublic void A() {}\n"), "{out}");
        assert!(out.contains("---\nint Y { get; }\n"), "{out}");
        assert!(!out.contains('\u{feff}'));
        assert!(!out.contains("namespace N {"), "{out}");
    }

    #[test]
    fn editor_only_code_is_kept_without_csproj_and_labels_are_not_repeated() {
        let src = "#if UNITY_EDITOR\nclass EdOnly {\n    void Draw() { }\n#if ODIN\n    void Odin() { }\n#else\n    void Plain() { }\n#endif\n}\n#endif\n";
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("Assets")).unwrap();
        fs::create_dir_all(d.path().join("ProjectSettings")).unwrap();
        fs::write(
            d.path().join("ProjectSettings/ProjectVersion.txt"),
            "m_EditorVersion: 2022.3.10f1\n",
        )
        .unwrap();
        fs::write(d.path().join("Assets/EdOnly.cs"), src).unwrap();
        let guard = PathGuard::new(d.path(), &[PathBuf::from("Assets")], false).unwrap();
        let workspace = Workspace::load(guard.root(), None);
        let ctx = Context::new(guard, workspace);
        let out = get_outline(&ctx, "Assets/EdOnly.cs", &opts()).unwrap();
        assert!(out.contains("class EdOnly [#if UNITY_EDITOR]"), "{out}");
        assert!(out.contains("void Draw()\n"), "{out}");
        assert!(
            out.contains("void Plain() [#if UNITY_EDITOR && !ODIN]"),
            "{out}"
        );
        assert!(!out.contains("Odin()"), "{out}");
    }

    #[test]
    fn encodings_are_reported() {
        let mut sjis = b"class S { // ".to_vec();
        sjis.extend_from_slice(&[0x93, 0xfa, 0x96, 0x7b]); // 「日本」(Shift_JIS)
        sjis.extend_from_slice(b"\n void F() { } }\n");
        let utf16: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("class U { }".encode_utf16().flat_map(|u| u.to_le_bytes()))
            .collect();
        let (d, ctx) = ctx_with(&[]);
        fs::create_dir_all(d.path().join("Assets")).unwrap();
        fs::write(d.path().join("Assets/S.cs"), &sjis).unwrap();
        fs::write(d.path().join("Assets/U.cs"), &utf16).unwrap();
        let out = get_outline(&ctx, "Assets", &opts()).unwrap();
        assert!(
            out.contains("[WARN:ENCODING path=\"Assets/S.cs\" encoding=non-utf-8"),
            "{out}"
        );
        assert!(
            out.contains("[WARN:ENCODING path=\"Assets/U.cs\" encoding=utf-16"),
            "{out}"
        );
        assert!(out.contains("M:S.F()#"), "{out}");
    }

    #[test]
    fn folder_mode_summarizes_notes_and_skips_tilde_folders() {
        let (_d, ctx) = ctx_with(&[
            ("Assets/A.cs", "#if NOPE\nclass X {}\n#endif\nclass A {}\n"),
            ("Assets/B.cs", "#if NOPE\nclass Y {}\n#endif\nclass B {}\n"),
            ("Assets/Samples~/S.cs", "class S {}"),
        ]);
        let out = get_outline(&ctx, "Assets", &opts()).unwrap();
        assert!(
            out.contains("[NOTE:PREPROCESSOR inactive_branches=2 files=2]"),
            "{out}"
        );
        assert!(!out.contains("Samples~"), "{out}");
        let limited = get_outline(&ctx, "Assets", &OutlineOptions { limit: 1, ..opts() }).unwrap();
        assert!(
            limited.contains("[NOTE:FILES_NOT_READ count=1"),
            "{limited}"
        );
    }
}
