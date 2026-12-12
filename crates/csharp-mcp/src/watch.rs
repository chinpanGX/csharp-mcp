//! ファイル監視（仕様 3.3）。変わった .cs を第1層のキャッシュと第2層のワーカーに知らせる。
//!
//! - 除外フォルダ（Library、Temp、隠しフォルダ、`~` で終わるフォルダなど）の変更は無視する
//! - 変更はデバウンスしてまとめて送る（既定 300ms）
//! - Assets/ と Packages/ を再帰的に、ルート直下を再帰なしで監視する（Library/ の大量の変更を OS のバッファに入れない）
//! - フォルダが消えた・移動したときはフォルダのパスを送り、ワーカーが中の .cs を確かめる
//! - ルート直下の .csproj が変わったら、ワーカーに読み直しを頼む（Unity の再生成）
//! - 監視が取りこぼした（バッファあふれなど）ときも、ワーカーに読み直しを頼む
//! - `edit_symbol` が書いた直後の、同じ内容の変更通知は無視する（自分の書き込み）

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::{EventKind, RecursiveMode, Watcher};

use crate::tools::Context;
use crate::workspace::EXCLUDED_DIRS;

/// 再帰的に監視するフォルダ（Unity の C# はこの中にある）。
const WATCHED_DIRS: &[&str] = &["Assets", "Packages"];

/// 既定のデバウンス時間。
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(300);
/// 変更が続いても、この時間ごとには送る。
const MAX_DELAY: Duration = Duration::from_secs(2);

/// 監視しているパスの種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Source,
    /// ルート直下の .csproj（Unity が作り直した）。
    Project,
    /// それ以外（フォルダかもしれない）。消えたり名前が変わったりしたときだけ、ワーカーに確かめさせる。
    Other,
}

/// `path` が監視の対象なら、その種類とルートからの相対パス（区切りは /）。
/// 除外フォルダの中、.meta、書き込み用の一時ファイルは None。
pub fn classify(root: &Path, path: &Path) -> Option<(PathKind, String)> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<&str> = rel
        .components()
        .map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let (file, dirs) = parts.split_last()?;
    let excluded = |d: &&str| d.starts_with('.') || d.ends_with('~') || EXCLUDED_DIRS.contains(d);
    if dirs.iter().any(excluded) || excluded(file) {
        return None;
    }
    let lower = file.to_ascii_lowercase();
    let kind = if lower.ends_with(".cs") {
        PathKind::Source
    } else if dirs.is_empty() && lower.ends_with(".csproj") {
        PathKind::Project
    } else if lower.ends_with(".meta") || lower.ends_with(".tmp") {
        return None;
    } else {
        PathKind::Other
    };
    Some((kind, parts.join("/")))
}

/// デバウンス中に集めた変更。
#[derive(Debug, Default)]
pub struct Batch {
    /// ワーカーに確かめさせるパス（.cs ファイル、または消えた・名前が変わったフォルダ）。
    pub sources: BTreeSet<String>,
    /// プロジェクト構成が変わった、または取りこぼした。ワーカーに読み直しを頼む。
    pub reload: bool,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty() && !self.reload
    }

    pub fn add_event(&mut self, root: &Path, event: &notify::Event) {
        if event.need_rescan() {
            // 除外フォルダの中の取りこぼしは無視する（パスがなければルート全体とみなす）
            let relevant = event.paths.is_empty()
                || event
                    .paths
                    .iter()
                    .any(|p| p == root || classify(root, p).is_some());
            if relevant {
                self.reload = true;
            }
        }
        let moved_or_removed = matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Modify(notify::event::ModifyKind::Name(_))
        );
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        for p in &event.paths {
            match classify(root, p) {
                Some((PathKind::Source, rel)) => {
                    self.sources.insert(rel);
                }
                Some((PathKind::Project, _)) => self.reload = true,
                // フォルダごと消えた・移動したときは、フォルダのパスしか届かない
                Some((PathKind::Other, rel)) if moved_or_removed => {
                    self.sources.insert(rel);
                }
                _ => {}
            }
        }
    }
}

/// まとめた変更を、キャッシュとワーカーに知らせる。自分の書き込みは除く。
/// 読み直すときも、同じまとまりの変更を後から送る（読み直しで、csproj にまだない新しいファイルが消えないように）。
pub fn deliver(ctx: &Context, batch: Batch) {
    let root = ctx.guard.root().to_path_buf();
    let mut changed = Vec::new();
    for rel in batch.sources {
        let abs = root.join(&rel);
        ctx.cache.invalidate(&abs);
        if !ctx.is_own_write(&abs) {
            changed.push(rel);
        }
    }
    let Some(worker) = &ctx.worker else {
        return;
    };
    if batch.reload {
        worker.notify("reload", serde_json::Value::Null);
    }
    if !changed.is_empty() {
        worker.notify("filesChanged", serde_json::json!({ "paths": changed }));
    }
}

/// 監視を止めるには、これを捨てる。
pub struct WatchHandle {
    _watcher: notify::RecommendedWatcher,
}

/// ルート以下を監視する。変更はデバウンスして `deliver` する。
pub fn start(ctx: Arc<Context>, debounce: Duration) -> notify::Result<WatchHandle> {
    let root: PathBuf = ctx.guard.root().to_path_buf();
    let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
    let mut watcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })?;
    // Library/ などを OS の通知バッファに入れないよう、C# があるフォルダだけを再帰的に監視する
    // （Windows のバッファあふれは通知されないため）。ルート直下は csproj のために再帰なしで監視する。
    watcher.watch(&root, RecursiveMode::NonRecursive)?;
    for dir in WATCHED_DIRS {
        let d = root.join(dir);
        if d.is_dir() {
            watcher.watch(&d, RecursiveMode::Recursive)?;
        }
    }
    std::thread::Builder::new()
        .name("csharp-mcp-watch".to_string())
        .spawn(move || {
            let mut batch = Batch::default();
            let mut first: Option<Instant> = None;
            loop {
                match rx.recv_timeout(debounce) {
                    Ok(Ok(event)) => {
                        batch.add_event(&root, &event);
                        if !batch.is_empty() {
                            first.get_or_insert_with(Instant::now);
                        }
                        // 変更が続いても、MAX_DELAY ごとには送る
                        if !first.is_some_and(|t| t.elapsed() >= MAX_DELAY) {
                            continue;
                        }
                    }
                    Ok(Err(e)) => {
                        eprintln!(
                            "csharp-mcp: file watcher error: {e}; asking the worker to reload"
                        );
                        batch.reload = true;
                        first.get_or_insert_with(Instant::now);
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if !batch.is_empty() {
                    deliver(&ctx, std::mem::take(&mut batch));
                    first = None;
                }
            }
        })
        .map_err(|e| notify::Error::generic(&e.to_string()))?;
    Ok(WatchHandle { _watcher: watcher })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::PathGuard;
    use crate::worker::WorkerClient;
    use crate::workspace::Workspace;
    use serde_json::Value;
    use std::fs;
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn ctx_in(dir: &Path) -> Context {
        fs::create_dir_all(dir.join("Assets")).unwrap();
        // Unity のプロジェクトにする
        fs::create_dir_all(dir.join("ProjectSettings")).unwrap();
        fs::write(dir.join("ProjectSettings/ProjectVersion.txt"), "").unwrap();
        let guard = PathGuard::new(dir, &[PathBuf::from("Assets")], false).unwrap();
        let workspace = Workspace::load(guard.root(), None);
        Context::new(guard, workspace)
    }

    /// ワーカーに届いたメッセージを受け取れる偽のワーカー。
    fn fake_worker() -> (WorkerClient, tokio::sync::mpsc::UnboundedReceiver<Value>) {
        let (client_read, _worker_write) = tokio::io::duplex(1 << 16);
        let (worker_read, client_write) = tokio::io::duplex(1 << 16);
        // 書き込み側を閉じるとワーカーが終了扱いになるので、テストの間は持っておく
        std::mem::forget(_worker_write);
        let client = WorkerClient::connect(client_read, client_write, None);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(worker_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        (client, rx)
    }

    async fn next(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) -> Value {
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("no message from the watcher")
            .unwrap()
    }

    #[test]
    fn classifies_sources_and_project_files() {
        let root = Path::new("/p");
        let c = |p: &str| classify(root, &root.join(p));
        let kind = |p: &str| c(p).map(|x| x.0);
        assert_eq!(
            c("Assets/A.cs"),
            Some((PathKind::Source, "Assets/A.cs".to_string()))
        );
        assert_eq!(kind("Packages/com.x/B.CS"), Some(PathKind::Source));
        assert_eq!(kind("Assembly-CSharp.csproj"), Some(PathKind::Project));
        // asmdef の変更では読み直さない（Unity が csproj を作り直したときに読み直す）
        assert_eq!(kind("Assets/Game/Game.asmdef"), Some(PathKind::Other));
        assert_eq!(kind("Assets/Sub/X.csproj"), Some(PathKind::Other)); // ルート直下だけ
        assert_eq!(kind("Assets/Game.Core"), Some(PathKind::Other));
        assert_eq!(c("Assets/A.cs.meta"), None);
        assert_eq!(c("Assets/.A.cs.1.csharp-mcp.tmp"), None);
        assert_eq!(c("Library/PackageCache/x/A.cs"), None);
        assert_eq!(c("Temp/A.cs"), None);
        assert_eq!(c(".git/A.cs"), None);
        assert_eq!(c("Assets/Samples~/A.cs"), None);
        assert_eq!(c("Library"), None);
        assert_eq!(classify(root, Path::new("/other/A.cs")), None);
    }
    #[test]
    fn batch_collects_sources_and_reload_requests() {
        let root = Path::new("/p");
        let mut b = Batch::default();
        let ev = |kind, p: &str| notify::Event::new(kind).add_path(root.join(p));
        b.add_event(
            root,
            &ev(
                EventKind::Access(notify::event::AccessKind::Any),
                "Assets/X.cs",
            ),
        );
        assert!(b.is_empty());
        b.add_event(root, &ev(EventKind::Any, "Assets/A.cs"));
        b.add_event(root, &ev(EventKind::Any, "Assets/A.cs"));
        b.add_event(root, &ev(EventKind::Any, "Library/B.cs"));
        assert_eq!(b.sources.len(), 1);
        assert!(!b.reload);
        // 除外フォルダの中の取りこぼしは無視する
        b.add_event(
            root,
            &notify::Event::new(EventKind::Other)
                .add_path(root.join("Library/Artifacts"))
                .set_flag(notify::event::Flag::Rescan),
        );
        assert!(!b.reload);
        b.add_event(
            root,
            &notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan),
        );
        assert!(b.reload);
    }

    #[test]
    fn removed_or_renamed_folders_are_sent_for_resync() {
        use notify::event::{ModifyKind, RemoveKind, RenameMode};
        let root = Path::new("/p");
        let mut b = Batch::default();
        let ev = |kind, p: &str| notify::Event::new(kind).add_path(root.join(p));
        b.add_event(root, &ev(EventKind::Remove(RemoveKind::Any), "Assets/Old"));
        b.add_event(
            root,
            &ev(
                EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
                "Assets/Game.Core",
            ),
        );
        // 内容の変更だけなら、.cs 以外は送らない
        b.add_event(
            root,
            &ev(EventKind::Modify(ModifyKind::Any), "Assets/Tex.png"),
        );
        b.add_event(
            root,
            &ev(EventKind::Remove(RemoveKind::Any), "Assets/Old.meta"),
        );
        let got: Vec<&str> = b.sources.iter().map(String::as_str).collect();
        assert_eq!(got, ["Assets/Game.Core", "Assets/Old"]);
        assert!(!b.reload);
    }
    #[tokio::test]
    async fn deliver_skips_own_writes_and_sends_reload() {
        let d = tempfile::tempdir().unwrap();
        let mut ctx = ctx_in(d.path());
        let (w, mut rx) = fake_worker();
        ctx.worker = Some(w);
        let root = ctx.guard.root().to_path_buf();
        fs::write(root.join("Assets/Mine.cs"), "class Mine {}").unwrap();
        fs::write(root.join("Assets/Theirs.cs"), "class Theirs {}").unwrap();
        ctx.record_write(&root.join("Assets/Mine.cs"), b"class Mine {}");

        let mut b = Batch::default();
        b.sources.insert("Assets/Mine.cs".to_string());
        b.sources.insert("Assets/Theirs.cs".to_string());
        deliver(&ctx, b);
        let msg = next(&mut rx).await;
        assert_eq!(msg["method"], "filesChanged");
        assert_eq!(
            msg["params"]["paths"],
            serde_json::json!(["Assets/Theirs.cs"])
        );

        // 自分の書き込みのあとに、ほかの誰かが同じファイルを変えたら知らせる
        fs::write(root.join("Assets/Mine.cs"), "class Mine { int x; }").unwrap();
        let mut b = Batch::default();
        b.sources.insert("Assets/Mine.cs".to_string());
        deliver(&ctx, b);
        assert_eq!(
            next(&mut rx).await["params"]["paths"],
            serde_json::json!(["Assets/Mine.cs"])
        );

        // 読み直しのあとに、同じまとまりの変更も送る（読み直しで消えないように）
        let mut b = Batch {
            reload: true,
            ..Batch::default()
        };
        b.sources.insert("Assets/Theirs.cs".to_string());
        deliver(&ctx, b);
        assert_eq!(next(&mut rx).await["method"], "reload");
        let after = next(&mut rx).await;
        assert_eq!(after["method"], "filesChanged");
        assert_eq!(
            after["params"]["paths"],
            serde_json::json!(["Assets/Theirs.cs"])
        );
    }

    #[tokio::test]
    async fn watcher_reports_changes_on_disk() {
        let d = tempfile::tempdir().unwrap();
        let mut ctx = ctx_in(d.path());
        let (w, mut rx) = fake_worker();
        ctx.worker = Some(w);
        let root = ctx.guard.root().to_path_buf();
        fs::create_dir_all(root.join("Library")).unwrap();
        let ctx = Arc::new(ctx);
        let _handle = start(ctx.clone(), Duration::from_millis(100)).unwrap();
        // 監視の開始を待つ（macOS の FSEvents は少し遅れて始まる）
        tokio::time::sleep(Duration::from_millis(500)).await;

        fs::write(root.join("Library/Ignored.cs"), "class I {}").unwrap();
        fs::write(root.join("Assets/A.cs"), "class A {}").unwrap();
        let msg = loop {
            let m = next(&mut rx).await;
            if m["method"] == "filesChanged" {
                break m;
            }
        };
        let paths = msg["params"]["paths"].as_array().unwrap();
        assert!(paths.contains(&Value::from("Assets/A.cs")), "{msg}");
        assert!(
            !paths
                .iter()
                .any(|p| p.as_str().unwrap().starts_with("Library")),
            "{msg}"
        );

        fs::write(root.join("Assembly-CSharp.csproj"), "<Project />").unwrap();
        loop {
            if next(&mut rx).await["method"] == "reload" {
                break;
            }
        }
    }
}
