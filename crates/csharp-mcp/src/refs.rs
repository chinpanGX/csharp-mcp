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
    name: String,
    headers: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct WorkerResult {
    symbol: WorkerSymbol,
    references: Vec<WorkerRef>,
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
    let target = tokio::task::spawn_blocking(move || resolve_target(&c, &q2))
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
    let params = serde_json::json!({
        "path": target.display,
        "line": target.line,
        "column": target.column,
        "kind": q.kind.as_str(),
    });
    let value = match worker
        .request("findReferences", params, REQUEST_TIMEOUT)
        .await
    {
        Ok(v) => v,
        Err(WorkerError::Remote(m)) => return Err(m),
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
        name,
        headers,
    })
}

/// バイト位置を、1 始まりの行と列（UTF-16 のコード単位）にする。
fn position_of(src: &[u8], byte: usize) -> (usize, usize) {
    let before = &src[..byte.min(src.len())];
    let line_start = before
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
    let column = String::from_utf8_lossy(&before[line_start..])
        .encode_utf16()
        .count()
        + 1;
    (line, column)
}

/// 1 始まりの行と列（UTF-16）を、バイト位置にする。
fn byte_of(src: &[u8], line: usize, column: usize) -> Result<usize, String> {
    let mut start = 0;
    for _ in 1..line.max(1) {
        match src[start..].iter().position(|&b| b == b'\n') {
            Some(i) => start += i + 1,
            None => return Err(format!("line {line} is out of range")),
        }
    }
    if line == 0 {
        return Err("line starts at 1".to_string());
    }
    let end = src[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(src.len(), |i| start + i);
    let text = std::str::from_utf8(&src[start..end])
        .map_err(|_| format!("line {line} is not valid UTF-8"))?;
    let mut units = 0;
    for (i, c) in text.char_indices() {
        if units + 1 >= column {
            return Ok(start + i);
        }
        units += c.len_utf16();
    }
    Err(format!("column {column} is out of range on line {line}"))
}

fn is_ident_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// `byte` の位置にある識別子（`@` は除く）。
fn identifier_at(src: &[u8], byte: usize) -> Option<String> {
    let line_start = src[..byte]
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |i| i + 1);
    let line_end = src[byte..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(src.len(), |i| byte + i);
    let text = std::str::from_utf8(&src[line_start..line_end]).ok()?;
    let at = byte - line_start;
    if !text[at..].chars().next().is_some_and(is_ident_char) {
        return None;
    }
    let start = text[..at]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_ident_char(c))
        .last()
        .map_or(at, |(i, _)| i);
    let end = text[at..]
        .char_indices()
        .find(|&(_, c)| !is_ident_char(c))
        .map_or(text.len(), |(i, _)| at + i);
    Some(text[start..end].to_string())
}

/// 第1層の近似: 識別子が単語として現れる行を返す。
async fn fallback(
    ctx: Arc<Context>,
    q: &RefQuery,
    target: Target,
    reason: &str,
) -> Result<String, String> {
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
    let path = ctx.guard.root().join(display);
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
    let sym = &result.symbol;
    if sym.unity_message {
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
    if sym.serialized_field {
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
    refs.sort_by(|a, b| {
        (search::path_key(&a.path), a.line, a.column).cmp(&(
            search::path_key(&b.path),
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
    res.render()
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
        let (client_read, mut worker_write) = tokio::io::duplex(1 << 16);
        let (worker_read, client_write) = tokio::io::duplex(1 << 16);
        let client = WorkerClient::connect(client_read, client_write, None);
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
                if msg.get("id").is_none() {
                    continue;
                }
                seen2.lock().unwrap().push(msg.clone());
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
        let (w, _) = fake_worker(ready(), |_| {
            json!({"error": {"code": -32001, "message": "Assets/Player.cs is not in any loaded project"}})
        })
        .await;
        ctx.worker = Some(w);
        let err = find_references(Arc::new(ctx), query("Move"))
            .await
            .unwrap_err();
        assert!(err.contains("not in any loaded project"), "{err}");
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
}
