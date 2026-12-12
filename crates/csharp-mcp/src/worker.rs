//! 第2層（C# ワーカー）との通信。1 行に 1 つの JSON-RPC 2.0 メッセージを標準入出力でやり取りする。
//! 形式は docs/phase2-plan.md の「ワーカーとの通信」を参照。

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

/// 本体と同じフォルダで探すワーカーのファイル名。
pub const WORKER_FILE_NAME: &str = if cfg!(windows) {
    "csharp-mcp-worker.exe"
} else {
    "csharp-mcp-worker"
};

/// `projects` 通知の 1 件(.NET。Roslyn のプロジェクト 1 つ)。パスはルートからの相対(区切りは /)か絶対パス。
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerProject {
    pub name: String,
    #[serde(default)]
    pub csproj: Option<String>,
    /// ターゲットが 1 つの csproj では None。
    #[serde(default)]
    pub target: Option<String>,
    /// 同じ csproj の中での順番(csproj の `TargetFrameworks` に書かれた順)。
    #[serde(default)]
    pub target_order: u32,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default)]
    pub documents: Vec<String>,
    #[serde(default)]
    pub assets: Option<String>,
}

/// `initialize` の params。.NET なら `entries`(ルートからの相対パス)を渡す。
pub fn initialize_params(root: &Path, entries: Option<&[String]>) -> Value {
    let mut p = serde_json::json!({ "root": root.to_string_lossy(), "clientVersion": env!("CARGO_PKG_VERSION") });
    if let Some(entries) = entries {
        p["kind"] = "dotnet".into();
        p["entries"] = entries.into();
    }
    p
}

/// `initialize` の結果が、使う種類に対応しているか。
pub fn check_kinds(result: &Value, dotnet: bool) -> Result<(), String> {
    let supports = result["kinds"]
        .as_array()
        .is_some_and(|k| k.iter().any(|k| k == "dotnet"));
    if dotnet && !supports {
        return Err(
            "the C# worker does not support .NET projects (kinds has no \"dotnet\"); use the worker built with this server".to_string(),
        );
    }
    Ok(())
}

/// ワーカーが通知する読み込み結果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadStatus {
    pub projects: u64,
    pub documents: u64,
    pub unresolved_references: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerState {
    /// 起動直後。まだ状態の通知がない。
    Starting,
    Loading,
    Ready(LoadStatus),
    /// 読み込めたが、一部の参照やプロジェクトが欠けている。
    Degraded(LoadStatus),
    /// 読み込めなかった。第2層は使えない。
    Failed(String),
    /// ワーカーが終了した。
    Exited(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerError {
    Timeout,
    /// ワーカーはいるが、まだワークスペースを読み込んでいない（エラーコード -32002）。
    NotReady,
    /// 要求は正しいが答えられない（ファイルが読み込んだプロジェクトにない、その位置にシンボルがない。-32001）。
    RequestFailed(String),
    Exited(String),
    Remote(String),
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, WorkerError>>>;

/// ワーカーの「まだ読み込んでいない」エラーコード。
const NOT_READY_CODE: i64 = -32002;
/// ワーカーの「答えられない」エラーコード。
const REQUEST_FAILED_CODE: i64 = -32001;

/// ログに出す不正な行の最大長。
const MAX_LOGGED_LINE: usize = 200;

/// 書き込みタスクへの指示。
enum Out {
    Line(String),
    /// ワーカーの標準入力を閉じる。
    Close,
}

struct Inner {
    out: mpsc::UnboundedSender<Out>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    state: watch::Sender<WorkerState>,
    /// 子プロセスを強制終了させる（`spawn` で起動したときだけ）。
    kill: Mutex<Option<oneshot::Sender<()>>>,
    /// 最後に届いた `projects`(.NET)と通し番号。読み取りのタスクの中で置くので、続く status より先に見える。
    projects: Mutex<Option<(u64, Arc<Vec<WorkerProject>>)>>,
    /// `reject` の理由。あれば status を無視する。
    rejected: Mutex<Option<String>>,
}

impl Inner {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// ワーカーとの接続が切れた。待っている要求をすべて失敗させる。
    /// 状態を先に変えるので、`request` は登録後の確認で取りこぼさない。
    fn exited(&self, reason: String) {
        let rejected = self
            .rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        self.state.send_if_modified(|s| {
            if rejected || matches!(s, WorkerState::Exited(_)) {
                return false;
            }
            *s = WorkerState::Exited(reason.clone());
            true
        });
        for (_, tx) in self.pending().drain() {
            let _ = tx.send(Err(WorkerError::Exited(reason.clone())));
        }
    }

    fn send(&self, method: &str, id: Option<u64>, params: Value) -> bool {
        let mut msg = serde_json::json!({"jsonrpc": "2.0", "method": method});
        if let Some(id) = id {
            msg["id"] = id.into();
        }
        // JSON-RPC 2.0 の params はオブジェクトか配列だけなので、null なら付けない。
        if !params.is_null() {
            msg["params"] = params;
        }
        self.out.send(Out::Line(format!("{msg}\n"))).is_ok()
    }

    fn handle_line(&self, raw: &[u8]) {
        let Ok(line) = std::str::from_utf8(raw) else {
            log_bad_line("is not UTF-8", &String::from_utf8_lossy(raw));
            return;
        };
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            log_bad_line("is not JSON", line);
            return;
        };
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let rejected = self
                .rejected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some();
            if method == "status" && rejected {
                // 使わないと決めたワーカーの状態は見ない
            } else if method == "status" {
                if let Some(state) = parse_status(msg.get("params").unwrap_or(&Value::Null)) {
                    self.state.send_replace(state);
                } else {
                    log_bad_line("has an unknown state", line);
                }
            } else if method == "projects" {
                match serde_json::from_value::<Vec<WorkerProject>>(
                    msg["params"]["projects"].clone(),
                ) {
                    Ok(p) => {
                        let mut slot = self.projects.lock().unwrap_or_else(|e| e.into_inner());
                        let seq = slot.as_ref().map_or(0, |(s, _)| s + 1);
                        *slot = Some((seq, Arc::new(p)));
                    }
                    Err(e) => log_bad_line(&format!("has unreadable projects ({e})"), line),
                }
            }
            return; // ほかの通知や、ワーカーからの要求は今は使わない
        }
        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
            log_bad_line("has no usable id", line);
            return;
        };
        let Some(tx) = self.pending().remove(&id) else {
            return; // 時間切れか取り消しになった要求への遅い応答
        };
        let error = msg.get("error").filter(|e| !e.is_null());
        let res = match (error, msg.get("result")) {
            (Some(err), _) if err.get("code").and_then(Value::as_i64) == Some(NOT_READY_CODE) => {
                Err(WorkerError::NotReady)
            }
            (Some(err), _)
                if err.get("code").and_then(Value::as_i64) == Some(REQUEST_FAILED_CODE) =>
            {
                Err(WorkerError::RequestFailed(
                    err.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("request failed")
                        .to_string(),
                ))
            }
            (Some(err), _) => Err(WorkerError::Remote(
                err.get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
                    .to_string(),
            )),
            (None, Some(result)) => Ok(result.clone()),
            (None, None) => Err(WorkerError::Remote(
                "worker reply has neither result nor error".to_string(),
            )),
        };
        let _ = tx.send(res);
    }
}

fn log_bad_line(what: &str, line: &str) {
    let shown: String = line.chars().take(MAX_LOGGED_LINE).collect();
    eprintln!("csharp-mcp: worker output {what}: {shown}");
}

/// `status` 通知の中身を状態にする。知らない状態名なら `None`（今の状態を保つ）。
fn parse_status(p: &Value) -> Option<WorkerState> {
    let num = |k: &str| p.get(k).and_then(Value::as_u64).unwrap_or(0);
    let status = || LoadStatus {
        projects: num("projects"),
        documents: num("documents"),
        unresolved_references: num("unresolvedReferences"),
        warnings: p
            .get("warnings")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|w| w.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    };
    let message = || {
        p.get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    Some(match p.get("state").and_then(Value::as_str)? {
        "loading" => WorkerState::Loading,
        "ready" => WorkerState::Ready(status()),
        "degraded" => WorkerState::Degraded(status()),
        "failed" => WorkerState::Failed(message()),
        _ => return None,
    })
}

/// 要求が終わる（応答・時間切れ・取り消し）と、待ち表から消す。
struct PendingGuard<'a> {
    inner: &'a Inner,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.inner.pending().remove(&self.id);
    }
}

/// ワーカーとの接続。複製しても同じ接続を指す。
#[derive(Clone)]
pub struct WorkerClient {
    inner: Arc<Inner>,
}

impl WorkerClient {
    /// ワーカーの出力（`reader`）と入力（`writer`）につなぐ。読み書きは裏のタスクで行う。
    /// `kill` は子プロセスを強制終了させる送信側（`spawn` から渡す）。
    pub fn connect<R, W>(reader: R, mut writer: W, kill: Option<oneshot::Sender<()>>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out, mut rx) = mpsc::unbounded_channel::<Out>();
        let (state, _) = watch::channel(WorkerState::Starting);
        let inner = Arc::new(Inner {
            out,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            state,
            kill: Mutex::new(kill),
            projects: Mutex::new(None),
            rejected: Mutex::new(None),
        });
        // 書き込み側は Weak で持つ（Inner が送信側を持つので、強参照だと終わらない）。
        let writer_inner = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some(Out::Line(line)) = rx.recv().await {
                let ok =
                    writer.write_all(line.as_bytes()).await.is_ok() && writer.flush().await.is_ok();
                if !ok {
                    if let Some(inner) = writer_inner.upgrade() {
                        inner.exited("failed to write to worker".to_string());
                    }
                    break;
                }
            }
            let _ = writer.shutdown().await;
        });
        let reader_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let mut buf = Vec::new();
            let reason = loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf).await {
                    Ok(0) => break "worker closed its output".to_string(),
                    Ok(_) => reader_inner.handle_line(&buf),
                    Err(e) => break format!("failed to read from worker: {e}"),
                }
            };
            reader_inner.exited(reason);
        });
        Self { inner }
    }

    /// ワーカーを起動してつなぐ。ワーカーのログ（標準エラー）はこのプロセスの標準エラーに流れる。
    /// ワーカーは標準入力が閉じたら終了する。読み込みは `initialize` 要求で始まる。
    pub fn spawn(path: &Path) -> std::io::Result<Self> {
        let mut cmd = tokio::process::Command::new(path);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            // 親にコンソールがないときに、ワーカーのコンソールウィンドウを出さない。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(std::io::Error::other("worker pipes are not available"));
        };
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            tokio::select! {
                status = child.wait() => match status {
                    Ok(s) => eprintln!("csharp-mcp: worker exited ({s})"),
                    Err(e) => eprintln!("csharp-mcp: failed to wait for worker: {e}"),
                },
                Ok(()) = kill_rx => {
                    eprintln!("csharp-mcp: worker did not exit in time; killing it");
                    let _ = child.kill().await;
                }
            }
        });
        Ok(Self::connect(stdout, stdin, Some(kill_tx)))
    }

    /// 要求を送り、応答を `timeout` まで待つ。
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, WorkerError> {
        let inner = &*self.inner;
        let id = inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        inner.pending().insert(id, tx);
        let _guard = PendingGuard { inner, id };
        if let WorkerState::Exited(reason) = &*inner.state.borrow() {
            return Err(WorkerError::Exited(reason.clone()));
        }
        if !inner.send(method, Some(id), params) {
            return Err(WorkerError::Exited("worker input is closed".to_string()));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(WorkerError::Exited("worker connection dropped".to_string())),
            Err(_) => Err(WorkerError::Timeout),
        }
    }

    /// 応答のいらない通知を送る。
    pub fn notify(&self, method: &str, params: Value) {
        self.inner.send(method, None, params);
    }

    /// 第2層を使えない状態にする（`initialize` の失敗など）。終了済みなら変えない。
    pub fn fail(&self, reason: String) {
        self.inner.state.send_if_modified(|s| {
            if matches!(s, WorkerState::Exited(_)) {
                return false;
            }
            *s = WorkerState::Failed(reason);
            true
        });
    }

    /// このワーカーを使わない(種類に対応していないなど)。`fail` と違い、あとから届く status でも戻らず、終了しても理由を残す。
    pub fn reject(&self, reason: String) {
        *self
            .inner
            .rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(reason.clone());
        self.inner.state.send_replace(WorkerState::Failed(reason));
    }

    /// ワーカーを止める。`exit` を送って標準入力を閉じ、`grace` だけ待っても終わらなければ強制終了する。
    pub async fn shutdown(&self, grace: Duration) {
        self.notify("exit", Value::Null);
        let _ = self.inner.out.send(Out::Close);
        let mut rx = self.subscribe();
        let exited = |s: &WorkerState| matches!(s, WorkerState::Exited(_));
        if tokio::time::timeout(grace, rx.wait_for(exited))
            .await
            .is_ok()
        {
            return;
        }
        let kill = self
            .inner
            .kill
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(kill) = kill {
            let _ = kill.send(());
            // 強制終了すると出力が閉じて Exited になる。
            let _ = tokio::time::timeout(Duration::from_secs(2), rx.wait_for(exited)).await;
        }
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.inner.pending().len()
    }

    /// 読み込みが終わる（Starting / Loading でなくなる）まで、最大 `timeout` 待って、そのときの状態を返す。
    pub async fn wait_ready(&self, timeout: Duration) -> WorkerState {
        let mut rx = self.subscribe();
        let done = |s: &WorkerState| !matches!(s, WorkerState::Starting | WorkerState::Loading);
        let _ = tokio::time::timeout(timeout, rx.wait_for(done)).await;
        rx.borrow().clone()
    }

    /// 最後に届いた `projects` と、その通し番号(届くたびに増える)。
    pub fn projects(&self) -> Option<(u64, Arc<Vec<WorkerProject>>)> {
        self.inner
            .projects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 状態の変化を待つための受信側。
    pub fn subscribe(&self) -> watch::Receiver<WorkerState> {
        self.inner.state.subscribe()
    }
}

/// ワーカーを探す。`--worker`、環境変数 `CSHARP_MCP_WORKER`、本体と同じフォルダの順。
pub fn find_worker(
    cli: Option<&Path>,
    env: Option<OsString>,
    exe_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(p) = cli {
        return Some(p.to_path_buf());
    }
    if let Some(e) = env.filter(|e| !e.is_empty()) {
        return Some(PathBuf::from(e));
    }
    let candidate = exe_dir?.join(WORKER_FILE_NAME);
    candidate.is_file().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

    /// クライアントと、テストが操作する偽のワーカー側の端を作る。
    fn pair() -> (WorkerClient, BufReader<DuplexStream>, DuplexStream) {
        let (client_read, worker_write) = tokio::io::duplex(64 * 1024);
        let (worker_read, client_write) = tokio::io::duplex(64 * 1024);
        let client = WorkerClient::connect(client_read, client_write, None);
        (client, BufReader::new(worker_read), worker_write)
    }

    async fn read_msg(r: &mut BufReader<DuplexStream>) -> Value {
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn send(w: &mut DuplexStream, v: Value) {
        w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
    }

    const T: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn projects_are_kept_before_the_status_that_follows_them() {
        let (client, _r, mut w) = pair();
        assert!(client.projects().is_none());
        let mut states = client.subscribe();
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"projects","params":{"projects":[
                {"name":"Lib(net8.0)","csproj":"Lib/Lib.csproj","target":"net8.0","targetOrder":0,
                 "symbols":["NET8_0"],"documents":["Lib/A.cs"],"assets":"Lib/obj/project.assets.json"},
                {"name":"App","symbols":[],"documents":[]}]}}),
        )
        .await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"ready","projects":2}}),
        )
        .await;
        // status を見たときには、その前の projects が届いている
        tokio::time::timeout(T, states.wait_for(|s| matches!(s, WorkerState::Ready(_))))
            .await
            .unwrap()
            .unwrap();
        let (seq, projects) = client.projects().unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].target.as_deref(), Some("net8.0"));
        assert_eq!(projects[0].documents, ["Lib/A.cs"]);
        assert_eq!(projects[1].csproj, None);
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"projects","params":{"projects":[]}}),
        )
        .await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"loading"}}),
        )
        .await;
        tokio::time::timeout(T, states.wait_for(|s| *s == WorkerState::Loading))
            .await
            .unwrap()
            .unwrap();
        assert!(client.projects().unwrap().0 > seq);
    }

    #[tokio::test]
    async fn a_rejected_worker_stays_failed_even_if_it_reports_ready() {
        let (client, _r, mut w) = pair();
        client.reject("no dotnet".to_string());
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"ready","projects":1}}),
        )
        .await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"ready","projects":2}}),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            *client.subscribe().borrow(),
            WorkerState::Failed("no dotnet".to_string())
        );
        drop(w); // ワーカーが終わっても、理由は残す
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            *client.subscribe().borrow(),
            WorkerState::Failed("no dotnet".to_string())
        );
    }

    #[test]
    fn initialize_params_carry_the_kind_and_entries_and_the_reply_must_support_it() {
        let root = Path::new("/repo");
        let unity = initialize_params(root, None);
        assert!(unity.get("kind").is_none());
        let dotnet = initialize_params(root, Some(&["App.slnx".to_string()]));
        assert_eq!(dotnet["kind"], "dotnet");
        assert_eq!(dotnet["entries"], json!(["App.slnx"]));
        assert!(check_kinds(&json!({"kinds":["unity","dotnet"]}), true).is_ok());
        assert!(check_kinds(&json!({}), false).is_ok()); // 古いワーカーでも Unity は動く
        let err = check_kinds(&json!({}), true).unwrap_err();
        assert!(err.contains("dotnet"), "{err}");
    }

    #[tokio::test]
    async fn request_is_written_as_one_json_line() {
        let (client, mut r, _w) = pair();
        let c = client.clone();
        tokio::spawn(async move { c.request("ping", json!({"a": 1}), T).await });
        let msg = read_msg(&mut r).await;
        assert_eq!(msg["jsonrpc"], "2.0");
        assert_eq!(msg["method"], "ping");
        assert_eq!(msg["params"], json!({"a": 1}));
        assert!(msg["id"].is_u64());
    }

    #[tokio::test]
    async fn responses_are_matched_by_id_even_out_of_order() {
        let (client, mut r, mut w) = pair();
        let (c1, c2) = (client.clone(), client.clone());
        let a = tokio::spawn(async move { c1.request("a", json!({}), T).await });
        let first = read_msg(&mut r).await;
        let b = tokio::spawn(async move { c2.request("b", json!({}), T).await });
        let second = read_msg(&mut r).await;
        assert_eq!(first["method"], "a");
        assert_eq!(second["method"], "b");
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":second["id"],"result":"B"}),
        )
        .await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":first["id"],"result":"A"}),
        )
        .await;
        assert_eq!(a.await.unwrap().unwrap(), json!("A"));
        assert_eq!(b.await.unwrap().unwrap(), json!("B"));
    }

    #[tokio::test]
    async fn error_response_becomes_remote_error() {
        let (client, mut r, mut w) = pair();
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        let msg = read_msg(&mut r).await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32000,"message":"boom"}}),
        )
        .await;
        assert_eq!(
            h.await.unwrap(),
            Err(WorkerError::Remote("boom".to_string()))
        );
    }

    #[tokio::test]
    async fn request_times_out_and_a_late_response_is_ignored() {
        let (client, mut r, mut w) = pair();
        let res = client
            .request("slow", json!({}), Duration::from_millis(50))
            .await;
        assert_eq!(res, Err(WorkerError::Timeout));
        let msg = read_msg(&mut r).await;
        send(&mut w, json!({"jsonrpc":"2.0","id":msg["id"],"result":1})).await;
        // 遅れた応答のあとも、次の要求は普通に使える。
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("next", json!({}), T).await });
        let msg = read_msg(&mut r).await;
        assert_eq!(msg["method"], "next");
        send(&mut w, json!({"jsonrpc":"2.0","id":msg["id"],"result":2})).await;
        assert_eq!(h.await.unwrap().unwrap(), json!(2));
    }

    #[tokio::test]
    async fn status_notification_updates_state() {
        let (client, _r, mut w) = pair();
        assert_eq!(*client.subscribe().borrow(), WorkerState::Starting);
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{
                "state":"degraded","projects":3,"documents":40,
                "unresolvedReferences":2,"warnings":["missing UnityEngine.dll"]}}),
        )
        .await;
        let mut rx = client.subscribe();
        let state = tokio::time::timeout(T, rx.wait_for(|s| *s != WorkerState::Starting))
            .await
            .unwrap()
            .unwrap()
            .clone();
        assert_eq!(
            state,
            WorkerState::Degraded(LoadStatus {
                projects: 3,
                documents: 40,
                unresolved_references: 2,
                warnings: vec!["missing UnityEngine.dll".to_string()],
            })
        );
    }

    #[tokio::test]
    async fn worker_exit_fails_pending_and_later_requests() {
        let (client, mut r, w) = pair();
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        read_msg(&mut r).await;
        drop(w); // ワーカーの標準出力が閉じた = 終了した
        assert!(matches!(h.await.unwrap(), Err(WorkerError::Exited(_))));
        let mut rx = client.subscribe();
        tokio::time::timeout(T, rx.wait_for(|s| matches!(s, WorkerState::Exited(_))))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            client.request("y", json!({}), T).await,
            Err(WorkerError::Exited(_))
        ));
    }

    #[tokio::test]
    async fn malformed_lines_are_skipped() {
        let (client, mut r, mut w) = pair();
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        let msg = read_msg(&mut r).await;
        w.write_all(b"not json\n\n{\"jsonrpc\":\"2.0\"}\n")
            .await
            .unwrap();
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":msg["id"],"result":"ok"}),
        )
        .await;
        assert_eq!(h.await.unwrap().unwrap(), json!("ok"));
    }

    #[tokio::test]
    async fn notify_writes_a_message_without_id() {
        let (client, mut r, _w) = pair();
        client.notify("exit", Value::Null);
        let msg = read_msg(&mut r).await;
        assert_eq!(msg["method"], "exit");
        assert!(msg.get("id").is_none());
    }

    #[test]
    fn worker_is_found_in_priority_order() {
        let d = tempfile::tempdir().unwrap();
        let exe_dir = d.path().join("bin");
        std::fs::create_dir(&exe_dir).unwrap();
        let next_to_exe = exe_dir.join(WORKER_FILE_NAME);
        std::fs::write(&next_to_exe, "").unwrap();
        let cli = PathBuf::from("/cli/worker");
        let env = PathBuf::from("/env/worker");

        assert_eq!(
            find_worker(
                Some(&cli),
                Some(env.clone().into_os_string()),
                Some(&exe_dir)
            ),
            Some(cli)
        );
        assert_eq!(
            find_worker(None, Some(env.clone().into_os_string()), Some(&exe_dir)),
            Some(env)
        );
        // 空の環境変数は指定なしと同じ
        assert_eq!(
            find_worker(None, Some(OsString::new()), Some(&exe_dir)),
            Some(next_to_exe)
        );
        assert_eq!(find_worker(None, None, Some(d.path())), None);
        assert_eq!(find_worker(None, None, None), None);
    }

    #[tokio::test]
    async fn spawning_a_missing_worker_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        assert!(WorkerClient::spawn(&d.path().join("no-such-worker")).is_err());
    }

    #[tokio::test]
    async fn timed_out_and_cancelled_requests_are_forgotten() {
        let (client, _r, _w) = pair();
        let res = client
            .request("slow", json!({}), Duration::from_millis(20))
            .await;
        assert_eq!(res, Err(WorkerError::Timeout));
        assert_eq!(client.pending_len(), 0);
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(client.pending_len(), 1);
        h.abort();
        let _ = h.await;
        assert_eq!(client.pending_len(), 0);
    }

    #[tokio::test]
    async fn invalid_utf8_line_is_skipped_without_dropping_the_connection() {
        let (client, mut r, mut w) = pair();
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        let msg = read_msg(&mut r).await;
        w.write_all(b"\x82\xa0 shift_jis log\n").await.unwrap();
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":msg["id"],"result":"ok"}),
        )
        .await;
        assert_eq!(h.await.unwrap().unwrap(), json!("ok"));
    }

    #[tokio::test]
    async fn null_error_field_means_success() {
        let (client, mut r, mut w) = pair();
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        let msg = read_msg(&mut r).await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":msg["id"],"result":{"n":1},"error":null}),
        )
        .await;
        assert_eq!(h.await.unwrap().unwrap(), json!({"n": 1}));
    }

    #[tokio::test]
    async fn reply_without_result_or_error_is_a_protocol_error() {
        let (client, mut r, mut w) = pair();
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        let msg = read_msg(&mut r).await;
        send(&mut w, json!({"jsonrpc":"2.0","id":msg["id"]})).await;
        assert!(matches!(h.await.unwrap(), Err(WorkerError::Remote(m)) if m.contains("neither")));
    }

    #[tokio::test]
    async fn null_params_are_omitted() {
        let (client, mut r, _w) = pair();
        client.notify("exit", Value::Null);
        let msg = read_msg(&mut r).await;
        assert!(msg.get("params").is_none(), "{msg}");
    }

    #[tokio::test]
    async fn unknown_state_keeps_the_previous_state() {
        let (client, _r, mut w) = pair();
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"loading"}}),
        )
        .await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"reloading"}}),
        )
        .await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"ready"}}),
        )
        .await;
        let mut rx = client.subscribe();
        let mut seen = Vec::new();
        tokio::time::timeout(T, async {
            loop {
                let s = rx.borrow_and_update().clone();
                seen.push(s.clone());
                if matches!(s, WorkerState::Ready(_)) {
                    break;
                }
                rx.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(
            !seen.iter().any(|s| matches!(s, WorkerState::Failed(_))),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn failed_write_marks_the_worker_exited() {
        let (client_read, _worker_write) = tokio::io::duplex(1024);
        let (worker_read, client_write) = tokio::io::duplex(1024);
        drop(worker_read); // ワーカーが標準入力を閉じた
        let client = WorkerClient::connect(client_read, client_write, None);
        let res = client.request("x", json!({}), T).await;
        assert!(matches!(res, Err(WorkerError::Exited(_))), "{res:?}");
    }

    #[tokio::test]
    async fn fail_sets_failed_unless_exited() {
        let (client, _r, _w) = pair();
        client.fail("initialize timed out".to_string());
        assert_eq!(
            *client.subscribe().borrow(),
            WorkerState::Failed("initialize timed out".to_string())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_kills_a_worker_that_ignores_exit() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("stubborn-worker");
        // 標準入力を読まずに居座るワーカー
        std::fs::write(&script, "#!/bin/sh\nexec sleep 60\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = WorkerClient::spawn(&script).unwrap();
        let started = std::time::Instant::now();
        client.shutdown(Duration::from_millis(200)).await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(matches!(
            *client.subscribe().borrow(),
            WorkerState::Exited(_)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawned_worker_round_trip() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let script = d.path().join("echo-worker");
        // 1 行読んで、id 1 への応答を返す
        std::fs::write(
            &script,
            "#!/bin/sh\nread line\necho '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"hi\"}'\nread line\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let client = WorkerClient::spawn(&script).unwrap();
        assert_eq!(
            client.request("initialize", json!({}), T).await.unwrap(),
            json!("hi")
        );
        client.shutdown(Duration::from_secs(2)).await;
        assert!(matches!(
            *client.subscribe().borrow(),
            WorkerState::Exited(_)
        ));
    }

    #[tokio::test]
    async fn wait_ready_returns_when_loading_ends_or_times_out() {
        let (client, _r, mut w) = pair();
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"loading"}}),
        )
        .await;
        let state = client.wait_ready(Duration::from_millis(50)).await;
        assert!(
            matches!(state, WorkerState::Starting | WorkerState::Loading),
            "{state:?}"
        );

        let c = client.clone();
        let h = tokio::spawn(async move { c.wait_ready(T).await });
        send(
            &mut w,
            json!({"jsonrpc":"2.0","method":"status","params":{"state":"ready","projects":1}}),
        )
        .await;
        assert!(matches!(h.await.unwrap(), WorkerState::Ready(_)));
        // もう読み込み済みなら待たない
        assert!(matches!(
            client.wait_ready(Duration::ZERO).await,
            WorkerState::Ready(_)
        ));
    }

    #[tokio::test]
    async fn not_ready_error_code_is_its_own_variant() {
        let (client, mut r, mut w) = pair();
        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        let msg = read_msg(&mut r).await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32002,"message":"not loaded"}}),
        )
        .await;
        assert_eq!(h.await.unwrap(), Err(WorkerError::NotReady));

        let c = client.clone();
        let h = tokio::spawn(async move { c.request("x", json!({}), T).await });
        let msg = read_msg(&mut r).await;
        send(
            &mut w,
            json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32001,"message":"no symbol"}}),
        )
        .await;
        assert_eq!(
            h.await.unwrap(),
            Err(WorkerError::RequestFailed("no symbol".to_string()))
        );
    }
}
