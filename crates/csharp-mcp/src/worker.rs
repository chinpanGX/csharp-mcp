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
    Exited(String),
    Remote(String),
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, WorkerError>>>;

struct Inner {
    out: mpsc::UnboundedSender<String>,
    pending: Mutex<Pending>,
    next_id: AtomicU64,
    state: watch::Sender<WorkerState>,
}

impl Inner {
    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// ワーカーの出力が閉じた。待っている要求をすべて失敗させる。
    /// 状態を先に変えるので、`request` は登録後の確認で取りこぼさない。
    fn exited(&self, reason: String) {
        self.state.send_replace(WorkerState::Exited(reason.clone()));
        for (_, tx) in self.pending().drain() {
            let _ = tx.send(Err(WorkerError::Exited(reason.clone())));
        }
    }

    fn handle_line(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            eprintln!("csharp-mcp: worker sent a line that is not JSON: {line}");
            return;
        };
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            let Some(tx) = self.pending().remove(&id) else {
                return; // 時間切れになった要求への遅い応答
            };
            let res = match msg.get("error") {
                Some(err) => Err(WorkerError::Remote(
                    err.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_string(),
                )),
                None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(res);
            return;
        }
        if msg.get("method").and_then(Value::as_str) == Some("status") {
            let state = parse_status(msg.get("params").unwrap_or(&Value::Null));
            self.state.send_replace(state);
        }
    }
}

fn parse_status(p: &Value) -> WorkerState {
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
    match p.get("state").and_then(Value::as_str) {
        Some("loading") => WorkerState::Loading,
        Some("ready") => WorkerState::Ready(status()),
        Some("degraded") => WorkerState::Degraded(status()),
        Some("failed") => WorkerState::Failed(message()),
        other => WorkerState::Failed(format!("unknown worker state: {other:?}")),
    }
}

/// ワーカーとの接続。複製しても同じ接続を指す。
#[derive(Clone)]
pub struct WorkerClient {
    inner: Arc<Inner>,
}

impl WorkerClient {
    /// ワーカーの出力（`reader`）と入力（`writer`）につなぐ。読み書きは裏のタスクで行う。
    pub fn connect<R, W>(reader: R, mut writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out, mut rx) = mpsc::unbounded_channel::<String>();
        let (state, _) = watch::channel(WorkerState::Starting);
        let inner = Arc::new(Inner {
            out,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            state,
        });
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err()
                {
                    break;
                }
            }
        });
        let reader_inner = Arc::clone(&inner);
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            let reason = loop {
                match lines.next_line().await {
                    Ok(Some(line)) => reader_inner.handle_line(&line),
                    Ok(None) => break "worker closed its output".to_string(),
                    Err(e) => break format!("failed to read from worker: {e}"),
                }
            };
            reader_inner.exited(reason);
        });
        Self { inner }
    }

    /// ワーカーを起動してつなぐ。ワーカーのログ（標準エラー）はこのプロセスの標準エラーに流れる。
    /// ワーカーは標準入力が閉じたら終了する（このプロセスが終わればワーカーも終わる）。
    /// 読み込みは `initialize` 要求で始まる。
    pub fn spawn(path: &Path) -> std::io::Result<Self> {
        let mut child = tokio::process::Command::new(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(std::io::Error::other("worker pipes are not available"));
        };
        tokio::spawn(async move {
            match child.wait().await {
                Ok(s) => eprintln!("csharp-mcp: worker exited ({s})"),
                Err(e) => eprintln!("csharp-mcp: failed to wait for worker: {e}"),
            }
        });
        Ok(Self::connect(stdout, stdin))
    }

    /// 要求を送り、応答を `timeout` まで待つ。
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, WorkerError> {
        let inner = &self.inner;
        let id = inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        inner.pending().insert(id, tx);
        if let WorkerState::Exited(reason) = &*inner.state.borrow() {
            inner.pending().remove(&id);
            return Err(WorkerError::Exited(reason.clone()));
        }
        let msg =
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if inner.out.send(format!("{msg}\n")).is_err() {
            inner.pending().remove(&id);
            return Err(WorkerError::Exited("worker input is closed".to_string()));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(WorkerError::Exited("worker connection dropped".to_string())),
            Err(_) => {
                inner.pending().remove(&id);
                Err(WorkerError::Timeout)
            }
        }
    }

    /// 応答のいらない通知を送る。
    pub fn notify(&self, method: &str, params: Value) {
        let msg = serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params});
        let _ = self.inner.out.send(format!("{msg}\n"));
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
        let client = WorkerClient::connect(client_read, client_write);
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
}
