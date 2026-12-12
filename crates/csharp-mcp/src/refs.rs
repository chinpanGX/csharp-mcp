//! find_references（第2層）。アンカーを位置に直してワーカーに聞き、結果を 1 行 1 件に整える。
//! ワーカーがない・読み込み中・落ちたときは、第1層の識別子の一致で近似する（`[STATUS:LOADING_FALLBACK]`）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::format::{Response, escape, header, row};
use crate::search::{self, MAX_LIMIT, PatternQuery};
use crate::tools::{Context, Resolved, resolve_anchor};
use crate::worker::{WorkerError, WorkerState};

/// ワーカーの応答を待つ時間（読み込み完了後の参照検索）。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// `wait_for_ready_ms` の上限。
pub const MAX_WAIT_FOR_READY_MS: u64 = 30_000;
/// 1 行に表示する最大文字数。
const MAX_LINE_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    All,
    Implementations,
    Calls,
    Writes,
}

impl RefKind {
    pub fn parse(s: Option<&str>) -> Result<Self, String> {
        match s.unwrap_or("all") {
            "all" => Ok(Self::All),
            "implementations" => Ok(Self::Implementations),
            "calls" => Ok(Self::Calls),
            "writes" => Ok(Self::Writes),
            other => Err(format!(
                "unknown kind: {other} (use all, implementations, calls or writes)"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Implementations => "implementations",
            Self::Calls => "calls",
            Self::Writes => "writes",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RefQuery {
    pub path: String,
    pub anchor: Option<String>,
    /// 1 始まり。
    pub line: Option<usize>,
    /// 1 始まり（UTF-16 のコード単位）。
    pub column: Option<usize>,
    pub kind: RefKind,
    pub limit: usize,
    pub wait_for_ready: Duration,
}

/// 検索の対象。ワーカーに渡す位置と、近似検索に使う名前。
#[derive(Debug)]
struct Target {
    display: String,
    line: usize,
    column: usize,
    /// ファイル先頭からのバイト位置(.NET でワーカーに渡す。Shift_JIS でも列がずれない)。
    byte: usize,
    /// .NET のルート(ブロックしてよい場所で決める)。
    dotnet: bool,
    name: String,
    headers: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerResult {
    symbol: WorkerSymbol,
    references: Vec<WorkerRef>,
    /// .NET: 捨てた、ルートの外の参照の数。
    #[serde(default)]
    outside_root: u64,
    /// .NET: 外した、obj/ の下の生成ファイルの参照の数。
    #[serde(default)]
    generated_excluded: u64,
    /// .NET: 探していない種類(generators、xaml、razor、cshtml)。
    #[serde(default)]
    not_searched: Vec<String>,
    /// .NET: 読み直しの組み立て中なので、前の中身で答えた。
    #[serde(default)]
    reloading: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkerSymbol {
    display: String,
    #[serde(default)]
    unity_message: bool,
    #[serde(default)]
    serialized_field: bool,
}

#[derive(Debug, Deserialize)]
struct WorkerRef {
    path: String,
    line: usize,
    column: usize,
    kind: String,
}

pub async fn find_references(ctx: Arc<Context>, q: RefQuery) -> Result<String, String> {
    let c = ctx.clone();
    let q2 = q.clone();
    let target = tokio::task::spawn_blocking(move || {
        // .NET: 監視の取りこぼしを、聞く前に送る(Unity では何もしない)
        crate::watch::sweep(&c);
        resolve_target(&c, &q2)
    })
    .await
    .map_err(|e| e.to_string())??;

    let Some(worker) = ctx.worker.clone() else {
        return fallback(ctx, &q, target, "no C# worker is running").await;
    };
    let state = worker.wait_ready(q.wait_for_ready).await;
    let degraded = match &state {
        WorkerState::Ready(_) => None,
        WorkerState::Degraded(s) => Some(s.unresolved_references),
        WorkerState::Starting | WorkerState::Loading => {
            return fallback(ctx, &q, target, "semantic layer is still loading").await;
        }
        WorkerState::Failed(m) => {
            return fallback(
                ctx,
                &q,
                target,
                &format!("semantic layer failed to load: {m}"),
            )
            .await;
        }
        WorkerState::Exited(m) => {
            return fallback(ctx, &q, target, &format!("C# worker exited: {m}")).await;
        }
    };
    let dotnet = target.dotnet;
    let mut params = serde_json::json!({
        "path": target.display,
        "line": target.line,
        "column": target.column,
        "kind": q.kind.as_str(),
    });
    if dotnet {
        params["byteOffset"] = target.byte.into();
    }
    let mut reply = worker
        .request("findReferences", params.clone(), REQUEST_TIMEOUT)
        .await;
    if dotnet
        && matches!(&reply, Err(WorkerError::RequestFailed(m)) if m.contains("changed on disk"))
    {
        // 保存した直後で、ワーカーがまだ読んでいない。変わったことを知らせてから聞き直す
        // (ワーカーは届いた変更を当ててから答える)。1 回だけ
        worker.notify(
            "filesChanged",
            serde_json::json!({ "paths": [target.display] }),
        );
        reply = worker
            .request("findReferences", params, REQUEST_TIMEOUT)
            .await;
    }
    let value = match reply {
        Ok(v) => v,
        Err(WorkerError::Remote(m)) => return Err(format!("C# worker: {m}")),
        Err(WorkerError::RequestFailed(m)) => {
            // 例: Unity が csproj に入れないパッケージのファイル、ワーカーと #if の判定が違う位置
            return fallback(
                ctx,
                &q,
                target,
                &format!("semantic layer cannot answer: {m}"),
            )
            .await;
        }
        Err(WorkerError::NotReady) => {
            return fallback(ctx, &q, target, "semantic layer is still loading").await;
        }
        Err(WorkerError::Timeout) => {
            return fallback(ctx, &q, target, "C# worker did not answer in time").await;
        }
        Err(WorkerError::Exited(m)) => {
            return fallback(ctx, &q, target, &format!("C# worker exited: {m}")).await;
        }
    };
    let result: WorkerResult = serde_json::from_value(value)
        .map_err(|e| format!("unexpected reply from the C# worker: {e}"))?;
    tokio::task::spawn_blocking(move || format_result(&ctx, &q, target, degraded, result))
        .await
        .map_err(|e| e.to_string())
}

/// アンカー、または行と列から、ワーカーに渡す位置と名前を決める。
fn resolve_target(ctx: &Context, q: &RefQuery) -> Result<Target, String> {
    let path = ctx.guard.resolve_read(&q.path).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("not a file: {}", q.path));
    }
    let p = ctx.parse_file(&path)?;
    let src = &p.source;
    let mut headers = Vec::new();
    let (byte, line, column) = match (&q.anchor, q.line, q.column) {
        (Some(a), _, _) => {
            let i = match resolve_anchor(&p.symbols, a) {
                Resolved::Found(i) => i,
                Resolved::Stale { index, current } => {
                    headers.push(header(
                        "WARN",
                        "ANCHOR_STALE",
                        &[("anchor", a.clone()), ("current", current)],
                    ));
                    index
                }
                Resolved::Ambiguous(c) => {
                    return Err(format!(
                        "anchor {a} is ambiguous; candidates: {}",
                        c.join(", ")
                    ));
                }
                Resolved::NotFound => {
                    return Err(format!("anchor {a} not found in {}", p.display));
                }
            };
            let s = &p.symbols.symbols[i];
            let byte = s.name_byte.ok_or_else(|| {
                format!(
                    "{} has no name to search for (operator or conversion); pass line and column instead",
                    s.anchor()
                )
            })?;
            let (line, column) = position_of(src, byte);
            (byte, line, column)
        }
        (None, Some(line), Some(column)) => (byte_of(src, line, column)?, line, column),
        _ => return Err("give an anchor, or both line and column".to_string()),
    };
    let name = identifier_at(src, byte)
        .ok_or_else(|| format!("no identifier at {}:{line}:{column}", p.display))?;
    Ok(Target {
        display: p.display,
        line,
        column,
        byte,
        dotnet: !ctx.workspace().is_unity,
        name,
        headers,
    })
}

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// 行の先頭バイト。1 行目の BOM は列に数えない（Roslyn は BOM を取り除いて読む）。
fn content_start(src: &[u8], line_start: usize) -> usize {
    if line_start == 0 && src.starts_with(BOM) {
        BOM.len()
    } else {
        line_start
    }
}

/// UTF-16 のコード単位で数えた長さ。UTF-8 として不正なバイトは 1 単位（置換文字）と数える。
fn utf16_len(bytes: &[u8]) -> usize {
    bytes
        .utf8_chunks()
        .map(|c| c.valid().encode_utf16().count() + c.invalid().len())
        .sum()
}

/// バイト位置を、1 始まりの行と列（UTF-16 のコード単位）にする。
fn position_of(src: &[u8], byte: usize) -> (usize, usize) {
    let before = &src[..byte.min(src.len())];
    let line_start = before
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
    let start = content_start(src, line_start).min(before.len());
    (line, utf16_len(&before[start..]) + 1)
}

/// 1 始まりの行と列（UTF-16）を、バイト位置にする。行末（最後の文字の直後）も受け付ける。
fn byte_of(src: &[u8], line: usize, column: usize) -> Result<usize, String> {
    if line == 0 || column == 0 {
        return Err("line and column start at 1".to_string());
    }
    let mut start = 0;
    for _ in 1..line {
        match src[start..].iter().position(|&b| b == b'\n') {
            Some(i) => start += i + 1,
            None => return Err(format!("line {line} is out of range")),
        }
    }
    let end = src[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(src.len(), |i| start + i);
    let mut pos = content_start(src, start);
    let mut units = 1;
    for chunk in src[pos.min(end)..end].utf8_chunks() {
        for c in chunk.valid().chars() {
            if units >= column {
                return Ok(pos);
            }
            units += c.len_utf16();
            pos += c.len_utf8();
        }
        for _ in chunk.invalid() {
            if units >= column {
                return Ok(pos);
            }
            units += 1;
            pos += 1;
        }
    }
    let line_end = if end > start && src[end - 1] == b'\r' {
        end - 1
    } else {
        end
    };
    if units == column && pos <= line_end {
        return Ok(pos);
    }
    Err(format!("column {column} is out of range on line {line}"))
}

/// 識別子に使えるバイト。UTF-8 の多バイト文字（日本語の識別子など）も含める。
fn is_ident_byte(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric() || (b >= 0x80 && b != 0xEF)
}

/// `byte` の位置（または直前）にある識別子。先頭の `@` は除く。
/// 同じ行に UTF-8 として不正なバイト（Shift_JIS のコメントなど）があってもよい。
fn identifier_at(src: &[u8], byte: usize) -> Option<String> {
    let byte = byte.min(src.len());
    let mut at = byte;
    if src.get(at) == Some(&b'@') {
        at += 1;
    }
    if !src.get(at).copied().is_some_and(is_ident_byte) {
        // 識別子の直後（エディターのカーソル位置）
        if at > 0 && is_ident_byte(src[at - 1]) {
            at -= 1;
        } else {
            return None;
        }
    }
    let start = src[..at]
        .iter()
        .rposition(|&b| !is_ident_byte(b))
        .map_or(0, |i| i + 1);
    let end = src[at..]
        .iter()
        .position(|&b| !is_ident_byte(b))
        .map_or(src.len(), |i| at + i);
    let name = std::str::from_utf8(&src[start..end]).ok()?;
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    Some(name.to_string())
}

/// 第1層の近似: 識別子が単語として現れる行を返す。
async fn fallback(
    ctx: Arc<Context>,
    q: &RefQuery,
    target: Target,
    reason: &str,
) -> Result<String, String> {
    if target.name == "this" {
        return Err(format!(
            "references to an indexer cannot be approximated without the semantic layer ({reason})"
        ));
    }
    let pq = PatternQuery {
        pattern: format!(r"\b{}\b", regex::escape(&target.name)),
        path_glob: None,
        case_sensitive: true,
        context_lines: 0,
        limit: q.limit,
    };
    let body = tokio::task::spawn_blocking(move || search::search_pattern(&ctx, &pq))
        .await
        .map_err(|e| e.to_string())??;
    let mut out = header(
        "STATUS",
        "LOADING_FALLBACK",
        &[
            ("layer", "1".to_string()),
            ("reason", reason.to_string()),
            (
                "note",
                format!(
                    "approximate: lines containing the identifier {}, not semantic references",
                    target.name
                ),
            ),
        ],
    );
    out.push('\n');
    for h in &target.headers {
        out.push_str(h);
        out.push('\n');
    }
    out.push_str(&body);
    Ok(out)
}

/// 開いたファイルの行と、行を含むシンボルを引くための情報。
struct FileView {
    lines: Vec<String>,
    symbols: Option<Arc<search::CachedFile>>,
}

fn load_view(ctx: &Context, display: &str) -> Option<FileView> {
    // ワーカーが返したパスも、ルートの外は読まない
    let path = ctx.guard.resolve_read(display).ok()?;
    let src = std::fs::read(&path).ok()?;
    let text = String::from_utf8_lossy(&src);
    let lines = text
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();
    Some(FileView {
        lines,
        symbols: ctx.cache.get(ctx, &path).ok(),
    })
}

fn format_result(
    ctx: &Context,
    q: &RefQuery,
    target: Target,
    degraded: Option<u64>,
    result: WorkerResult,
) -> String {
    let mut res = Response::with_limit(q.limit.clamp(1, MAX_LIMIT));
    if let Some(n) = degraded {
        res.header(header(
            "WARN",
            "DEGRADED",
            &[
                ("unresolved_refs", n.to_string()),
                ("note", "results may be incomplete".to_string()),
            ],
        ));
    }
    for h in target.headers {
        res.header(h);
    }
    let dotnet = target.dotnet;
    if dotnet {
        dotnet_headers(&mut res, &result);
    }
    let sym = &result.symbol;
    // Unity のメッセージやシリアライズは Unity のプロジェクトだけ
    if sym.unity_message && ctx.workspace().is_unity {
        res.header(header(
            "NOTE",
            "UNITY_IMPLICIT_REF",
            &[
                ("symbol", sym.display.clone()),
                (
                    "reason",
                    "Unity calls this message method by reflection; it may have no callers in code"
                        .to_string(),
                ),
            ],
        ));
    }
    if sym.serialized_field && ctx.workspace().is_unity {
        res.header(header(
            "NOTE",
            "UNITY_IMPLICIT_REF",
            &[
                ("symbol", sym.display.clone()),
                (
                    "reason",
                    "serialized field; its value may come from scenes, prefabs or assets"
                        .to_string(),
                ),
            ],
        ));
    }

    let mut refs = result.references;
    let unity = !dotnet;
    refs.sort_by(|a, b| {
        (search::path_key(unity, &a.path), a.line, a.column).cmp(&(
            search::path_key(unity, &b.path),
            b.line,
            b.column,
        ))
    });
    if refs.is_empty() {
        res.header(header(
            "NOTE",
            "NO_MATCHES",
            &[("note", format!("no references to {}", sym.display))],
        ));
    }
    let mut views: HashMap<String, Option<FileView>> = HashMap::new();
    for r in &refs {
        if res.is_full() {
            res.add_omitted(1);
            continue;
        }
        let view = views
            .entry(r.path.clone())
            .or_insert_with(|| load_view(ctx, &r.path));
        let (owner, text) = match view {
            Some(v) => (
                v.symbols
                    .as_ref()
                    .and_then(|c| search::innermost(&c.symbols, r.line))
                    .map_or("-".to_string(), |s| s.anchor()),
                v.lines
                    .get(r.line.wrapping_sub(1))
                    .map_or(String::new(), |l| truncate(l.trim())),
            ),
            None => ("-".to_string(), String::new()),
        };
        res.line(format!(
            "[{}] {}",
            r.kind.to_uppercase(),
            row(&[
                &format!("{}:{}", escape(&r.path), r.line),
                &escape(&owner),
                &escape(&text),
            ])
        ));
    }
    if dotnet {
        // 読み込む構成は Debug だけ。無効な #if の分岐の中の参照は返らないので、表示したファイルにあれば知らせる
        let (branches, files) = views
            .values()
            .flatten()
            .filter_map(|v| v.symbols.as_ref())
            .map(|c| c.symbols.inactive_branches)
            .filter(|&n| n > 0)
            .fold((0, 0), |(b, f), n| (b + n, f + 1));
        if files > 0 {
            res.header(header(
                "NOTE",
                "PREPROCESSOR",
                &[
                    ("inactive_branches", branches.to_string()),
                    ("files", files.to_string()),
                    (
                        "note",
                        "references inside #if branches that are inactive here (Debug configuration, first target) may not be returned".to_string(),
                    ),
                ],
            ));
        }
    }
    res.render()
}

/// .NET の結果の注意: 古いかもしれない、探していない種類、捨てた・外した参照。
fn dotnet_headers(res: &mut Response, r: &WorkerResult) {
    if r.reloading {
        res.header(header(
            "NOTE",
            "RELOADING",
            &[(
                "note",
                "the projects are being reloaded; answered from the previous load (file edits are applied)".to_string(),
            )],
        ));
    }
    if !r.not_searched.is_empty() {
        res.header(header(
            "NOTE",
            "NOT_SEARCHED",
            &[
                ("kinds", r.not_searched.join(",")),
                (
                    "note",
                    "references from source generator output and from XAML/Razor files are not returned".to_string(),
                ),
            ],
        ));
    }
    if r.outside_root > 0 {
        res.header(header(
            "WARN",
            "OUTSIDE_ROOT",
            &[
                ("count", r.outside_root.to_string()),
                (
                    "note",
                    "references in files outside the root are not shown".to_string(),
                ),
            ],
        ));
    }
    if r.generated_excluded > 0 {
        res.header(header(
            "NOTE",
            "GENERATED_EXCLUDED",
            &[
                ("count", r.generated_excluded.to_string()),
                (
                    "note",
                    "references in generated files under obj/ are not shown".to_string(),
                ),
            ],
        ));
    }
}

fn truncate(s: &str) -> String {
    if s.chars().count() <= MAX_LINE_CHARS {
        return s.to_string();
    }
    let mut out: String = s.chars().take(MAX_LINE_CHARS).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::PathGuard;
    use crate::worker::WorkerClient;
    use crate::workspace::Workspace;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const PLAYER: &str = "using UnityEngine;\n/* 日本語 */ public class Player : MonoBehaviour\n{\n    public int speed;\n    void Update()\n    {\n        speed++;\n        Move(speed);\n    }\n    void Move(int s) {}\n}\n";
    const OTHER: &str = "class Other\n{\n    void Run(Player p) { p.Move(1); }\n}\n";

    fn ctx_with(files: &[(&str, &str)]) -> (tempfile::TempDir, Context) {
        let d = tempfile::tempdir().unwrap();
        // Unity のプロジェクトにする(Unity のメッセージの注意は Unity だけで出す)
        fs::create_dir_all(d.path().join("Assets")).unwrap();
        fs::create_dir_all(d.path().join("ProjectSettings")).unwrap();
        fs::write(d.path().join("ProjectSettings/ProjectVersion.txt"), "").unwrap();
        for (p, s) in files {
            let full = d.path().join(p);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, s).unwrap();
        }
        let guard = PathGuard::new(d.path(), &[PathBuf::from("Assets")], false).unwrap();
        let workspace = Workspace::load(guard.root(), None);
        (d, Context::new(guard, workspace))
    }

    fn sample() -> (tempfile::TempDir, Context) {
        ctx_with(&[("Assets/Player.cs", PLAYER), ("Assets/Other.cs", OTHER)])
    }

    /// 偽のワーカー。状態を通知し、要求を記録して `reply` の結果を返す。
    async fn fake_worker(
        status: serde_json::Value,
        reply: impl Fn(&serde_json::Value) -> serde_json::Value + Send + 'static,
    ) -> (WorkerClient, Arc<Mutex<Vec<serde_json::Value>>>) {
        fake_worker_with(&[], status, reply).await
    }

    /// `pre`(通知の params。`method` を入れる)を status より先に送る偽のワーカー。通知も記録する。
    async fn fake_worker_with(
        pre: &[serde_json::Value],
        status: serde_json::Value,
        reply: impl Fn(&serde_json::Value) -> serde_json::Value + Send + 'static,
    ) -> (WorkerClient, Arc<Mutex<Vec<serde_json::Value>>>) {
        let (client_read, mut worker_write) = tokio::io::duplex(1 << 16);
        let (worker_read, client_write) = tokio::io::duplex(1 << 16);
        let client = WorkerClient::connect(client_read, client_write, None);
        for p in pre {
            worker_write
                .write_all(format!("{p}\n").as_bytes())
                .await
                .unwrap();
        }
        let status = json!({"jsonrpc": "2.0", "method": "status", "params": status});
        worker_write
            .write_all(format!("{status}\n").as_bytes())
            .await
            .unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(worker_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
                seen2.lock().unwrap().push(msg.clone());
                if msg.get("id").is_none() {
                    continue;
                }
                let mut resp = reply(&msg);
                resp["jsonrpc"] = "2.0".into();
                resp["id"] = msg["id"].clone();
                worker_write
                    .write_all(format!("{resp}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        (client, seen)
    }

    fn ready() -> serde_json::Value {
        json!({"state": "ready", "projects": 1, "documents": 2})
    }

    fn move_result(unity_message: bool) -> serde_json::Value {
        json!({"result": {
            "symbol": {"name": "Move", "kind": "Method", "display": "Player.Move(int)",
                       "unityMessage": unity_message, "serializedField": false},
            "references": [
                {"path": "Assets/Player.cs", "line": 10, "column": 10, "kind": "def"},
                {"path": "Assets/Player.cs", "line": 8, "column": 9, "kind": "call"},
                {"path": "Assets/Other.cs", "line": 3, "column": 28, "kind": "call"}
            ]
        }})
    }

    fn query(anchor: &str) -> RefQuery {
        RefQuery {
            path: "Assets/Player.cs".to_string(),
            anchor: Some(anchor.to_string()),
            line: None,
            column: None,
            kind: RefKind::All,
            limit: 50,
            wait_for_ready: Duration::from_secs(5),
        }
    }

    /// 参照の行（見出しと切り詰めの行を除く）。
    fn body(out: &str) -> Vec<&str> {
        out.lines()
            .filter(|l| {
                !(l.starts_with("[WARN:") || l.starts_with("[NOTE:") || l.starts_with("[STATUS:"))
                    && !l.starts_with("...")
            })
            .collect()
    }

    #[test]
    fn anchor_resolves_to_a_utf16_position_of_the_name() {
        let (_d, ctx) = sample();
        let t = resolve_target(&ctx, &query("Player")).unwrap();
        // `/* 日本語 */ public class ` は 23 文字（UTF-16）。バイトでは 29。
        assert_eq!((t.line, t.column, t.name.as_str()), (2, 24, "Player"));
        let t = resolve_target(&ctx, &query("Move")).unwrap();
        assert_eq!((t.line, t.column), (10, 10));
    }

    #[test]
    fn line_and_column_give_the_identifier_under_the_cursor() {
        let (_d, ctx) = sample();
        let mut q = query("x");
        q.anchor = None;
        q.line = Some(7);
        q.column = Some(11); // `speed++;` の途中
        let t = resolve_target(&ctx, &q).unwrap();
        assert_eq!((t.line, t.column, t.name.as_str()), (7, 11, "speed"));
    }

    #[test]
    fn target_errors() {
        let (_d, ctx) = sample();
        let mut q = query("x");
        q.anchor = None;
        assert!(resolve_target(&ctx, &q).unwrap_err().contains("anchor"));
        assert!(resolve_target(&ctx, &query("M:Nope.Nothing()")).is_err());
        let mut q = query("x");
        q.anchor = None;
        q.line = Some(3);
        q.column = Some(1); // `{` の行
        assert!(resolve_target(&ctx, &q).unwrap_err().contains("identifier"));
    }

    #[tokio::test]
    async fn formats_worker_results_sorted_with_owner_and_text() {
        let (_d, mut ctx) = sample();
        let (w, seen) = fake_worker(ready(), |_| move_result(false)).await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();

        let lines = body(&out);
        assert_eq!(lines.len(), 3, "{out}");
        assert!(
            lines[0].starts_with("[CALL] Assets/Other.cs:3 | M:Other.Run(Player)#"),
            "{out}"
        );
        assert!(
            lines[0].ends_with(" | void Run(Player p) { p.Move(1); }"),
            "{out}"
        );
        assert!(
            lines[1].starts_with("[CALL] Assets/Player.cs:8 | M:Player.Update()#"),
            "{out}"
        );
        assert!(lines[1].ends_with(" | Move(speed);"), "{out}");
        assert!(
            lines[2].starts_with("[DEF] Assets/Player.cs:10 | M:Player.Move(int)#"),
            "{out}"
        );
        assert!(!out.contains("UNITY_IMPLICIT_REF"), "{out}");

        let req = &seen.lock().unwrap()[0];
        assert_eq!(req["method"], "findReferences");
        assert_eq!(req["params"]["path"], "Assets/Player.cs");
        assert_eq!(req["params"]["line"], 10);
        assert_eq!(req["params"]["column"], 10);
        assert_eq!(req["params"]["kind"], "all");
    }

    #[tokio::test]
    async fn limit_truncates_and_kind_is_passed_through() {
        let (_d, mut ctx) = sample();
        let (w, seen) = fake_worker(ready(), |_| move_result(false)).await;
        ctx.worker = Some(w);
        let mut q = query("Move");
        q.limit = 1;
        q.kind = RefKind::Calls;
        let out = find_references(Arc::new(ctx), q).await.unwrap();
        assert_eq!(body(&out).len(), 1, "{out}");
        assert!(out.contains("(+2 more items omitted"), "{out}");
        assert_eq!(seen.lock().unwrap()[0]["params"]["kind"], "calls");
    }

    #[tokio::test]
    async fn notes_unity_implicit_references_and_degraded_loads() {
        let (_d, mut ctx) = sample();
        let status = json!({"state": "degraded", "projects": 1, "unresolvedReferences": 3, "warnings": ["missing reference: X.dll"]});
        let (w, _) = fake_worker(status, |_| move_result(true)).await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();
        assert!(out.contains("[WARN:DEGRADED unresolved_refs=3"), "{out}");
        assert!(out.contains("[NOTE:UNITY_IMPLICIT_REF"), "{out}");
    }

    /// .NET のルート(Player.cs と Other.cs を App/ に置く)。
    fn dotnet_sample() -> (tempfile::TempDir, Context) {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("App")).unwrap();
        fs::write(d.path().join("App/Player.cs"), PLAYER).unwrap();
        fs::write(d.path().join("App/Other.cs"), OTHER).unwrap();
        let guard = PathGuard::new(d.path(), &[PathBuf::from(".")], false)
            .unwrap()
            .dotnet();
        let workspace = Workspace::load(guard.root(), None);
        (d, Context::new(guard, workspace))
    }

    fn dotnet_query() -> RefQuery {
        let mut q = query("Move");
        q.path = "App/Player.cs".to_string();
        q
    }

    fn dotnet_result(extra: serde_json::Value) -> serde_json::Value {
        let mut r = json!({"result": {
            "symbol": {"name": "Move", "kind": "Method", "display": "Player.Move(int)"},
            "references": [
                {"path": "App/Player.cs", "line": 10, "column": 10, "kind": "def"},
                {"path": "App/Other.cs", "line": 3, "column": 28, "kind": "call"}
            ]
        }});
        for (k, v) in extra.as_object().unwrap() {
            r["result"][k] = v.clone();
        }
        r
    }

    #[tokio::test]
    async fn dotnet_reports_what_the_worker_could_not_search_and_sends_the_byte_offset() {
        let (_d, mut ctx) = dotnet_sample();
        let (w, seen) = fake_worker(ready(), |_| {
            dotnet_result(json!({"outsideRoot": 2, "generatedExcluded": 3,
                                 "notSearched": ["generators", "xaml"], "reloading": true}))
        })
        .await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), dotnet_query())
            .await
            .unwrap();
        for h in [
            "[NOTE:RELOADING",
            "[WARN:OUTSIDE_ROOT count=2",
            "[NOTE:GENERATED_EXCLUDED count=3",
            "[NOTE:NOT_SEARCHED kinds=\"generators,xaml\"",
        ] {
            assert!(out.contains(h), "{h}: {out}");
        }
        assert_eq!(body(&out).len(), 2, "{out}");
        let req = seen.lock().unwrap()[0].clone();
        // Move の名前の位置(バイト)。Shift_JIS のファイルでもずれないよう、.NET ではバイト位置も渡す
        let byte = PLAYER.find("Move(int s)").unwrap();
        assert_eq!(req["params"]["byteOffset"], byte, "{req}");
    }

    #[tokio::test]
    async fn dotnet_notes_inactive_branches_in_the_files_of_the_results() {
        let (d, mut ctx) = dotnet_sample();
        fs::write(
            d.path().join("App/Other.cs"),
            "class Other\n{\n    void Run(Player p) { p.Move(1); }\n#if RELEASE_ONLY\n    void R(Player p) { p.Move(2); }\n#endif\n}\n",
        )
        .unwrap();
        let (w, _) = fake_worker(ready(), |_| dotnet_result(json!({}))).await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), dotnet_query())
            .await
            .unwrap();
        // 読み込む構成は Debug だけなので、無効な分岐の中の参照は返らない
        assert!(
            out.contains("[NOTE:PREPROCESSOR inactive_branches=1 files=1"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn unity_has_no_dotnet_headers_and_no_byte_offset() {
        let (_d, mut ctx) = sample();
        let (w, seen) = fake_worker(ready(), |_| {
            let mut r = move_result(false);
            r["result"]["outsideRoot"] = 2.into();
            r["result"]["reloading"] = true.into();
            r
        })
        .await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();
        assert!(
            !out.contains("OUTSIDE_ROOT") && !out.contains("RELOADING"),
            "{out}"
        );
        assert!(
            seen.lock().unwrap()[0]["params"]
                .get("byteOffset")
                .is_none()
        );
    }

    #[tokio::test]
    async fn dotnet_reads_the_file_again_when_it_changed_after_the_worker_read_it() {
        let (_d, mut ctx) = dotnet_sample();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let asked2 = asked.clone();
        let (w, seen) = fake_worker(ready(), move |_| {
            if asked2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                json!({"error": {"code": -32001, "message": "App/Player.cs changed on disk after it was read; retry when the change has been read"}})
            } else {
                dotnet_result(json!({}))
            }
        })
        .await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), dotnet_query())
            .await
            .unwrap();
        assert!(!out.contains("LOADING_FALLBACK"), "{out}");
        assert_eq!(body(&out).len(), 2, "{out}");
        // 聞き直す前に、変わったファイルを知らせる(ワーカーは変更を当ててから答える)
        let seen = seen.lock().unwrap();
        let methods: Vec<&str> = seen.iter().map(|m| m["method"].as_str().unwrap()).collect();
        assert_eq!(
            methods,
            ["findReferences", "filesChanged", "findReferences"]
        );
        assert_eq!(seen[1]["params"]["paths"], json!(["App/Player.cs"]));
    }

    #[tokio::test]
    async fn only_files_that_existed_when_the_load_started_count_as_removed() {
        let (d, mut ctx) = dotnet_sample();
        fs::create_dir_all(d.path().join("App/Removed")).unwrap();
        fs::write(d.path().join("App/Removed/R.cs"), "class R {}").unwrap();
        ctx.mark_load_start();
        // 読み込みの途中に作られたファイルは、ワーカーの projects にはまだない
        fs::write(d.path().join("App/Late.cs"), "class Late {}").unwrap();
        let projects = json!({"jsonrpc":"2.0","method":"projects","params":{"projects":[
            {"name":"App","csproj":"App/App.csproj","targetOrder":0,"symbols":["X"],
             "documents":["App/Player.cs","App/Other.cs"]}]}});
        let (w, _) = fake_worker_with(&[projects], ready(), |_| move_result(false)).await;
        w.wait_ready(Duration::from_secs(5)).await;
        ctx.worker = Some(w);
        let ws = ctx.workspace();
        assert!(
            ws.note_for("App/Removed/R.cs")
                .unwrap()
                .starts_with("[NOTE:NOT_IN_PROJECT")
        );
        // ルートは正規化したもの(CI の一時フォルダは /private/var や短い名前のことがある)
        assert!(
            ws.defines_for(&ctx.guard.root().join("App/Late.cs"))
                .contains("X")
        );
        assert_eq!(ws.note_for("App/Late.cs"), None);
    }

    #[tokio::test]
    async fn dotnet_sends_missed_changes_before_asking() {
        let (d, mut ctx) = dotnet_sample();
        let (w, seen) = fake_worker(ready(), |_| dotnet_result(json!({}))).await;
        ctx.worker = Some(w);
        ctx.mark_load_start();
        // 監視が取りこぼした変更
        fs::write(d.path().join("App/Other.cs"), "class Other { }\n").unwrap();
        find_references(Arc::new(ctx), dotnet_query())
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        let methods: Vec<&str> = seen.iter().map(|m| m["method"].as_str().unwrap()).collect();
        assert_eq!(methods, ["filesChanged", "findReferences"]);
        assert_eq!(seen[0]["params"]["paths"], json!(["App/Other.cs"]));
    }

    #[tokio::test]
    async fn assets_known_only_after_the_load_do_not_trigger_a_reload_until_they_change() {
        let (d, mut ctx) = dotnet_sample();
        let assets = d.path().join("App/obj/project.assets.json");
        fs::create_dir_all(assets.parent().unwrap()).unwrap();
        fs::write(&assets, "{}").unwrap();
        // 基準を取る時点では、ワーカーからまだ project.assets.json のパスを受け取っていない
        ctx.mark_load_start();
        let projects = json!({"jsonrpc":"2.0","method":"projects","params":{"projects":[
            {"name":"App","csproj":"App/App.csproj","targetOrder":0,"symbols":[],
             "documents":["App/Player.cs","App/Other.cs"],"assets":"App/obj/project.assets.json"}]}});
        let (w, seen) = fake_worker_with(&[projects], ready(), |_| dotnet_result(json!({}))).await;
        w.wait_ready(Duration::from_secs(5)).await;
        ctx.worker = Some(w);
        let ctx = Arc::new(ctx);
        find_references(ctx.clone(), dotnet_query()).await.unwrap();
        // restore が書き直したら読み直す
        fs::write(&assets, "{\"version\": 3}").unwrap();
        find_references(ctx.clone(), dotnet_query()).await.unwrap();
        let methods: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|m| m["method"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(methods, ["findReferences", "reload", "findReferences"]);
    }

    #[tokio::test]
    async fn dotnet_falls_back_when_the_retry_also_fails() {
        let (_d, mut ctx) = dotnet_sample();
        let (w, seen) = fake_worker(ready(), |_| {
            json!({"error": {"code": -32001, "message": "App/Player.cs changed on disk after it was read; retry when the change has been read"}})
        })
        .await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), dotnet_query())
            .await
            .unwrap();
        assert!(out.starts_with("[STATUS:LOADING_FALLBACK"), "{out}");
        let requests = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["method"] == "findReferences")
            .count();
        assert_eq!(requests, 2); // 聞き直しは 1 回だけ
    }

    #[tokio::test]
    async fn dotnet_projects_replace_the_guessed_symbols() {
        let (d, mut ctx) = dotnet_sample();
        fs::write(
            d.path().join("App/Cond.cs"),
            "class Cond {\n#if FROM_PROPS\n void Props() { }\n#endif\n}\n",
        )
        .unwrap();
        let projects = json!({"jsonrpc":"2.0","method":"projects","params":{"projects":[
            {"name":"App","csproj":"App/App.csproj","targetOrder":0,"symbols":["FROM_PROPS"],
             "documents":["App/Player.cs","App/Other.cs","App/Cond.cs"]}]}});
        let q = crate::search::SymbolQuery {
            query: "Props".to_string(),
            kind: crate::search::KindFilter::All,
            path_glob: None,
            limit: 50,
        };
        // 推測の段階では FROM_PROPS が立たない(キャッシュにも載る)
        let out = crate::search::search_symbols(&ctx, &q).unwrap();
        assert!(!out.contains("M:Cond.Props()#"), "{out}");
        let (w, _) = fake_worker_with(&[projects], ready(), |_| move_result(false)).await;
        w.wait_ready(Duration::from_secs(5)).await;
        ctx.worker = Some(w);
        // 世代が変わったので、ファイルが変わっていなくても解析し直す
        let out = crate::search::search_symbols(&ctx, &q).unwrap();
        // Directory.Build.props の FROM_PROPS は推測では立たないが、projects で立つ
        assert!(out.contains("M:Cond.Props()#"), "{out}");
        assert!(!out.contains("SYMBOLS_GUESSED"), "{out}");
    }

    #[tokio::test]
    async fn dotnet_has_no_unity_implicit_reference_notes() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("Player.cs"), PLAYER).unwrap();
        let guard = PathGuard::new(d.path(), &[PathBuf::from(".")], false)
            .unwrap()
            .dotnet();
        let workspace = Workspace::load(guard.root(), None);
        let mut ctx = Context::new(guard, workspace);
        let (w, _) = fake_worker(json!({"state": "ready", "projects": 1}), |_| {
            move_result(true)
        })
        .await;
        ctx.worker = Some(w);
        let mut q = query("Move");
        q.path = "Player.cs".to_string();
        let out = find_references(Arc::new(ctx), q).await.unwrap();
        assert!(!out.contains("UNITY_IMPLICIT_REF"), "{out}");
    }

    #[tokio::test]
    async fn without_a_worker_falls_back_to_identifier_matches() {
        let (_d, ctx) = sample();
        let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();
        assert!(out.starts_with("[STATUS:LOADING_FALLBACK layer=1"), "{out}");
        assert!(out.contains("worker"), "{out}");
        let matches: Vec<&str> = out.lines().filter(|l| !l.starts_with('[')).collect();
        // Player.cs の呼び出しと宣言、Other.cs の呼び出し
        assert_eq!(matches.len(), 3, "{out}");
        assert!(matches.iter().all(|l| l.contains("Move")), "{out}");
    }

    #[tokio::test]
    async fn while_loading_falls_back_after_waiting() {
        let (_d, mut ctx) = sample();
        let (w, seen) = fake_worker(json!({"state": "loading"}), |_| move_result(false)).await;
        ctx.worker = Some(w);
        let mut q = query("Move");
        q.wait_for_ready = Duration::from_millis(50);
        let out = find_references(Arc::new(ctx), q).await.unwrap();
        assert!(out.contains("LOADING_FALLBACK"), "{out}");
        assert!(out.contains("loading"), "{out}");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn not_ready_reply_falls_back() {
        let (_d, mut ctx) = sample();
        let (w, _) = fake_worker(
            ready(),
            |_| json!({"error": {"code": -32002, "message": "the workspace is not loaded yet"}}),
        )
        .await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();
        assert!(out.contains("LOADING_FALLBACK"), "{out}");
    }

    #[tokio::test]
    async fn worker_error_is_returned() {
        let (_d, mut ctx) = sample();
        let (w, _) = fake_worker(
            ready(),
            |_| json!({"error": {"code": -32603, "message": "NullReferenceException: boom"}}),
        )
        .await;
        ctx.worker = Some(w);
        let err = find_references(Arc::new(ctx), query("Move"))
            .await
            .unwrap_err();
        assert!(
            err.contains("C# worker: NullReferenceException: boom"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn stale_anchor_still_searches_with_a_warning() {
        let (_d, mut ctx) = sample();
        let (w, _) = fake_worker(ready(), |_| move_result(false)).await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), query("M:Player.Move(int)#000000"))
            .await
            .unwrap();
        assert!(out.contains("[WARN:ANCHOR_STALE"), "{out}");
        assert_eq!(body(&out).len(), 3, "{out}");
    }

    #[test]
    fn positions_ignore_the_bom_and_count_utf16_units() {
        let src = "\u{feff}public class A\r\n{\r\n    /* 体力😀 */ int hp;\r\n}\r\n".as_bytes();
        let a = src.iter().position(|&b| b == b'A').unwrap();
        assert_eq!(position_of(src, a), (1, 14));
        assert_eq!(byte_of(src, 1, 14).unwrap(), a);
        // 😀 は UTF-16 で 2 単位。`    /* 体力😀 */ int ` は 19 単位
        let hp = src.windows(2).position(|w| w == b"hp").unwrap();
        assert_eq!(position_of(src, hp), (3, 20));
        assert_eq!(byte_of(src, 3, 20).unwrap(), hp);
        assert_eq!(identifier_at(src, hp).as_deref(), Some("hp"));
        assert!(byte_of(src, 0, 1).is_err());
        assert!(byte_of(src, 1, 0).is_err());
        assert!(byte_of(src, 99, 1).is_err());
    }

    #[test]
    fn identifiers_tolerate_invalid_utf8_verbatim_names_and_end_positions() {
        // Shift_JIS のコメント（UTF-8 として不正）がある行
        let mut src = b"    public int hp; // ".to_vec();
        src.extend_from_slice(&[0x91, 0xcc, 0x97, 0xcd]);
        src.extend_from_slice(b"\n");
        let hp = 15;
        assert_eq!(identifier_at(&src, hp).as_deref(), Some("hp"));
        assert_eq!(byte_of(&src, 1, 16).unwrap(), hp);
        // @ 付きの名前は @ を除く
        let v = b"class @event {}";
        assert_eq!(identifier_at(v, 6).as_deref(), Some("event"));
        // 識別子の直後（エディターのカーソル位置）
        let c = b"class Foo {}";
        assert_eq!(identifier_at(c, 9).as_deref(), Some("Foo"));
        let end = b"class Foo";
        assert_eq!(byte_of(end, 1, 10).unwrap(), 9);
        assert_eq!(identifier_at(end, 9).as_deref(), Some("Foo"));
        assert_eq!(identifier_at(b"a + b", 2), None);
    }

    #[tokio::test]
    async fn file_outside_the_loaded_projects_falls_back() {
        let (_d, mut ctx) = sample();
        let (w, _) = fake_worker(ready(), |_| {
            json!({"error": {"code": -32001, "message": "Assets/Player.cs is not in any loaded project"}})
        })
        .await;
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();
        assert!(out.contains("LOADING_FALLBACK"), "{out}");
        assert!(out.contains("not in any loaded project"), "{out}");
    }

    #[tokio::test]
    async fn failed_or_exited_workers_fall_back() {
        for status in [json!({"state": "failed", "message": "boom"})] {
            let (_d, mut ctx) = sample();
            let (w, _) = fake_worker(status, |_| move_result(false)).await;
            ctx.worker = Some(w);
            let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();
            assert!(
                out.contains("LOADING_FALLBACK") && out.contains("boom"),
                "{out}"
            );
        }
        let (_d, mut ctx) = sample();
        let (client_read, worker_write) = tokio::io::duplex(1024);
        let (_worker_read, client_write) = tokio::io::duplex(1024);
        drop(worker_write);
        ctx.worker = Some(WorkerClient::connect(client_read, client_write, None));
        let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();
        assert!(
            out.contains("LOADING_FALLBACK") && out.contains("exited"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn worker_paths_outside_the_root_are_not_read() {
        let (d, mut ctx) = sample();
        let secret = d.path().parent().unwrap().join("csharp-mcp-secret.txt");
        let (w, _) = fake_worker(ready(), move |_| {
            json!({"result": {
                "symbol": {"name": "Move", "kind": "Method", "display": "Player.Move(int)"},
                "references": [{"path": "../csharp-mcp-secret.txt", "line": 1, "column": 1, "kind": "call"}]
            }})
        })
        .await;
        let _ = std::fs::write(&secret, "TOP SECRET");
        ctx.worker = Some(w);
        let out = find_references(Arc::new(ctx), query("Move")).await.unwrap();
        let _ = std::fs::remove_file(&secret);
        assert!(!out.contains("TOP SECRET"), "{out}");
    }

    #[tokio::test]
    async fn indexers_cannot_be_approximated() {
        let (_d, ctx) = ctx_with(&[(
            "Assets/Grid.cs",
            "class Grid\n{\n    public int this[int i] => i;\n}\n",
        )]);
        let mut q = query("this[int]");
        q.path = "Assets/Grid.cs".to_string();
        let err = find_references(Arc::new(ctx), q).await.unwrap_err();
        assert!(err.contains("indexer"), "{err}");
    }
}
