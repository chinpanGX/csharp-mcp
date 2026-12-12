//! ファイル監視（仕様 3.3）。変わった .cs を第1層のキャッシュと第2層のワーカーに知らせる。
//!
//! - 除外フォルダ（Library、Temp、隠しフォルダ、`~` で終わるフォルダなど）の変更は無視する
//! - 変更はデバウンスしてまとめて送る（既定 300ms）
//! - Assets/ と Packages/ を再帰的に、ルート直下を再帰なしで監視する（Library/ の大量の変更を OS のバッファに入れない）
//! - フォルダが消えた・移動したときはフォルダのパスを送り、ワーカーが中の .cs を確かめる
//! - ルート直下の .csproj が変わったら、ワーカーに読み直しを頼む（Unity の再生成）
//! - 監視が取りこぼした（バッファあふれなど）ときも、ワーカーに読み直しを頼む
//! - `edit_symbol` が書いた直後の、同じ内容の変更通知は無視する（自分の書き込み）
//! - .NET: ルート全体を再帰的に監視し、.NET の除外(bin、obj、node_modules、`.` で始まる名前)を当てる。
//!   読み直しのきっかけは csproj、props、targets、ソリューション、global.json、NuGet.config、packages.lock.json と、
//!   ワーカーから受け取った project.assets.json。`find_references` の前に歩いて、監視の取りこぼしを送る(`sweep`)

use std::collections::{BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use notify::{EventKind, RecursiveMode, Watcher};

use crate::tools::Context;
use crate::workspace::{self, EXCLUDED_DIRS};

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
    /// ルート直下の .csproj（Unity が作り直した）。.NET では読み直しのきっかけ(`is_reload_trigger`)。
    Project,
    /// それ以外（フォルダかもしれない）。消えたり名前が変わったりしたときだけ、ワーカーに確かめさせる。
    Other,
}

/// .NET で読み直しのきっかけになるファイルの名前か(小文字で渡す)。
pub fn is_reload_trigger(lower: &str) -> bool {
    [".csproj", ".props", ".targets", ".sln", ".slnx", ".slnf"]
        .iter()
        .any(|e| lower.ends_with(e))
        || matches!(lower, "global.json" | "nuget.config" | "packages.lock.json")
}

/// 取りこぼしの安全網の基準に入れるファイルの名前か(.cs、読み直しのきっかけ、project.assets.json)。
pub fn is_baseline_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".cs") || is_reload_trigger(&lower) || lower == "project.assets.json"
}

/// `path` が監視の対象なら、その種類とルートからの相対パス（区切りは /）。
/// 除外フォルダの中、.meta、書き込み用の一時ファイルは None。
/// `dotnet` は .NET のときだけ、ワーカーから受け取った project.assets.json(ルートからの相対)。
pub fn classify(
    root: &Path,
    path: &Path,
    dotnet: Option<&HashSet<String>>,
) -> Option<(PathKind, String)> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<&str> = rel
        .components()
        .map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let (file, dirs) = parts.split_last()?;
    if let Some(assets) = dotnet {
        return classify_dotnet(root, &parts, assets);
    }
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

fn classify_dotnet(
    root: &Path,
    parts: &[&str],
    assets: &HashSet<String>,
) -> Option<(PathKind, String)> {
    let rel = parts.join("/");
    if parts.iter().any(|p| workspace::is_excluded_dir(false, p)) {
        // obj/ の中は、受け取った project.assets.json だけを見る(design-time build が obj/ を書いても連鎖しない)
        return assets.contains(&rel).then_some((PathKind::Project, rel));
    }
    // 中の Unity のプロジェクトの Library/ などは見ない(歩くときの collect_files と同じ)
    let (file, dirs) = parts.split_last()?;
    let in_unity = dirs.iter().enumerate().any(|(i, d)| {
        i > 0
            && EXCLUDED_DIRS.contains(d)
            && workspace::is_unity_root(&root.join(dirs[..i].join("/")))
    });
    if in_unity {
        return None;
    }
    let lower = file.to_ascii_lowercase();
    let kind = if lower.ends_with(".cs") {
        PathKind::Source
    } else if is_reload_trigger(&lower) {
        PathKind::Project
    } else if lower.ends_with(".tmp") {
        return None;
    } else {
        PathKind::Other
    };
    Some((kind, rel))
}

/// ワーカーから受け取った project.assets.json(ルートからの相対)。
fn assets_of(ctx: &Context) -> HashSet<String> {
    ctx.worker
        .as_ref()
        .and_then(|w| w.projects())
        .map(|(_, ps)| ps.iter().filter_map(|p| p.assets.clone()).collect())
        .unwrap_or_default()
}

/// 取りこぼしの安全網の基準: .cs と読み直しのきっかけの、大きさと更新日時。
#[derive(Clone)]
pub struct Snapshot {
    pub files: std::collections::HashMap<PathBuf, (u64, Option<std::time::SystemTime>)>,
    /// 取り始めた時刻。
    pub taken: std::time::SystemTime,
}

/// .NET のルートを歩いて基準を作る。project.assets.json はワーカーから受け取ったものだけを見る。
pub fn snapshot(ctx: &Context) -> Snapshot {
    let taken = std::time::SystemTime::now();
    let root = ctx.guard.root();
    let mut entries = Vec::new();
    crate::tools::collect_files(
        root,
        false,
        &|n| {
            let lower = n.to_ascii_lowercase();
            lower.ends_with(".cs") || is_reload_trigger(&lower)
        },
        // project.assets.json は obj/ の中なので歩かない(下で、受け取ったものだけを足す)
        &mut entries,
    );
    let mut files: std::collections::HashMap<_, _> = entries
        .into_iter()
        .map(|e| (e.path, (e.len, e.modified)))
        .collect();
    for rel in assets_of(ctx) {
        let p = root.join(&rel);
        if let Ok(m) = std::fs::metadata(&p) {
            files.insert(p, (m.len(), m.modified().ok()));
        }
    }
    Snapshot { files, taken }
}

fn is_assets(p: &Path) -> bool {
    p.file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("project.assets.json"))
}

/// .NET: 監視が取りこぼした変更を、基準と比べて送る(`find_references` の前)。変わった・増えた・消えた .cs は
/// `filesChanged`、読み直しのきっかけが変わっていれば `reload`。Unity(基準がない)では何もしない。
pub fn sweep(ctx: &Context) {
    let Some(worker) = &ctx.worker else {
        return;
    };
    if !ctx.has_baseline() {
        return;
    }
    let now = snapshot(ctx);
    let Some(old) = ctx.replace_baseline(now.clone()) else {
        return;
    };
    let mut changed = BTreeSet::new();
    let mut reload = false;
    let differs = now
        .files
        .iter()
        .filter(|(p, v)| match old.files.get(*p) {
            Some(o) => o != *v,
            // project.assets.json のパスは読み込んだあとに受け取るので、前の基準になくても、
            // その時点より前からあったものは変わっていない
            None => !(is_assets(p) && v.1.is_some_and(|m| m <= old.taken)),
        })
        .map(|(p, _)| p)
        .chain(old.files.keys().filter(|p| !now.files.contains_key(*p)));
    for p in differs {
        let is_cs = p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().ends_with(".cs"));
        if is_cs {
            ctx.cache.invalidate(p);
            changed.insert(ctx.guard.display(p));
        } else {
            reload = true;
        }
    }
    if reload {
        ctx.set_load_sources(&now);
        worker.notify("reload", serde_json::Value::Null);
    }
    if !changed.is_empty() {
        worker.notify("filesChanged", serde_json::json!({ "paths": changed }));
    }
}

/// デバウンス中に集めた変更。
#[derive(Debug, Default)]
pub struct Batch {
    /// ワーカーに確かめさせるパス（.cs ファイル、または消えた・名前が変わったフォルダ）。
    pub sources: BTreeSet<String>,
    /// プロジェクト構成が変わった、または取りこぼした。ワーカーに読み直しを頼む。
    pub reload: bool,
    /// .NET: 監視が取りこぼした。読み直す代わりに、歩いて基準と比べる(`sweep`)。
    pub rescan: bool,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty() && !self.reload && !self.rescan
    }

    pub fn add_event(
        &mut self,
        root: &Path,
        event: &notify::Event,
        dotnet: Option<&HashSet<String>>,
    ) {
        if event.need_rescan() {
            // 除外フォルダの中の取りこぼしは無視する（パスがなければルート全体とみなす）
            let relevant = event.paths.is_empty()
                || event
                    .paths
                    .iter()
                    .any(|p| p == root || classify(root, p, dotnet).is_some());
            if relevant && dotnet.is_some() {
                self.rescan = true;
            } else if relevant {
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
            match classify(root, p, dotnet) {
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
    // 送ったものは、取りこぼしの安全網で 2 回送らない
    ctx.refresh_baseline(changed.iter().map(|r| root.join(r)));
    if batch.reload {
        // 読み込みを始める前の基準を取り直す(.NET。外されたファイルと安全網に使う)
        if !ctx.workspace().is_unity {
            ctx.mark_load_start();
        }
        worker.notify("reload", serde_json::Value::Null);
    }
    if !changed.is_empty() {
        worker.notify("filesChanged", serde_json::json!({ "paths": changed }));
    }
    if batch.rescan {
        sweep(ctx);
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
    let unity = ctx.workspace().is_unity;
    if unity {
        // Library/ などを OS の通知バッファに入れないよう、C# があるフォルダだけを再帰的に監視する
        // （Windows のバッファあふれは通知されないため）。ルート直下は csproj のために再帰なしで監視する。
        watcher.watch(&root, RecursiveMode::NonRecursive)?;
        for dir in WATCHED_DIRS {
            let d = root.join(dir);
            if d.is_dir() {
                watcher.watch(&d, RecursiveMode::Recursive)?;
            }
        }
    } else {
        // .NET の C# はどこにでもある。あふれた取りこぼしは find_references の前の sweep で拾う
        watcher.watch(&root, RecursiveMode::Recursive)?;
    }
    std::thread::Builder::new()
        .name("csharp-mcp-watch".to_string())
        .spawn(move || {
            let mut batch = Batch::default();
            let mut first: Option<Instant> = None;
            // .NET: 受け取った project.assets.json(projects の通し番号が変わったら取り直す)
            let mut assets: Option<(u64, HashSet<String>)> = None;
            loop {
                match rx.recv_timeout(debounce) {
                    Ok(Ok(event)) => {
                        let dotnet = if unity {
                            None
                        } else {
                            let seq = ctx
                                .worker
                                .as_ref()
                                .and_then(|w| w.projects())
                                .map(|(s, _)| s);
                            if assets.as_ref().map(|(s, _)| Some(*s)) != Some(seq) {
                                assets = Some((seq.unwrap_or(u64::MAX), assets_of(&ctx)));
                            }
                            assets.as_ref().map(|(_, a)| a)
                        };
                        batch.add_event(&root, &event, dotnet);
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
                        if unity {
                            batch.reload = true;
                        } else {
                            batch.rescan = true;
                        }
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
        let c = |p: &str| classify(root, &root.join(p), None);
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
        assert_eq!(classify(root, Path::new("/other/A.cs"), None), None);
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
            None,
        );
        assert!(b.is_empty());
        b.add_event(root, &ev(EventKind::Any, "Assets/A.cs"), None);
        b.add_event(root, &ev(EventKind::Any, "Assets/A.cs"), None);
        b.add_event(root, &ev(EventKind::Any, "Library/B.cs"), None);
        assert_eq!(b.sources.len(), 1);
        assert!(!b.reload);
        // 除外フォルダの中の取りこぼしは無視する
        b.add_event(
            root,
            &notify::Event::new(EventKind::Other)
                .add_path(root.join("Library/Artifacts"))
                .set_flag(notify::event::Flag::Rescan),
            None,
        );
        assert!(!b.reload);
        b.add_event(
            root,
            &notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan),
            None,
        );
        assert!(b.reload);
    }

    #[test]
    fn removed_or_renamed_folders_are_sent_for_resync() {
        use notify::event::{ModifyKind, RemoveKind, RenameMode};
        let root = Path::new("/p");
        let mut b = Batch::default();
        let ev = |kind, p: &str| notify::Event::new(kind).add_path(root.join(p));
        b.add_event(
            root,
            &ev(EventKind::Remove(RemoveKind::Any), "Assets/Old"),
            None,
        );
        b.add_event(
            root,
            &ev(
                EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
                "Assets/Game.Core",
            ),
            None,
        );
        // 内容の変更だけなら、.cs 以外は送らない
        b.add_event(
            root,
            &ev(EventKind::Modify(ModifyKind::Any), "Assets/Tex.png"),
            None,
        );
        b.add_event(
            root,
            &ev(EventKind::Remove(RemoveKind::Any), "Assets/Old.meta"),
            None,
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

    /// .NET のルート(Lib/Lib.csproj、Lib/A.cs、Lib/C.cs)。
    fn dotnet_ctx_in(dir: &Path) -> Context {
        fs::create_dir_all(dir.join("Lib")).unwrap();
        fs::write(
            dir.join("Lib/Lib.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\" />",
        )
        .unwrap();
        fs::write(dir.join("Lib/A.cs"), "class A {}").unwrap();
        fs::write(dir.join("Lib/C.cs"), "class C {}").unwrap();
        let guard = PathGuard::new(dir, &[PathBuf::from(".")], false)
            .unwrap()
            .dotnet();
        let workspace = Workspace::load(guard.root(), None);
        assert!(!workspace.is_unity);
        Context::new(guard, workspace)
    }

    /// しばらく待って、届いたメッセージをすべて返す。
    async fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut out = Vec::new();
        while let Ok(m) = rx.try_recv() {
            out.push(m);
        }
        out
    }

    #[test]
    fn classifies_dotnet_paths() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        // ルートの下の Unity のプロジェクト
        fs::create_dir_all(root.join("client/Assets")).unwrap();
        fs::create_dir_all(root.join("client/ProjectSettings")).unwrap();
        fs::write(root.join("client/ProjectSettings/ProjectVersion.txt"), "").unwrap();
        let assets: HashSet<String> = ["Lib/obj/project.assets.json".to_string()].into();
        let kind = |p: &str| classify(root, &root.join(p), Some(&assets)).map(|x| x.0);
        assert_eq!(kind("src/A.cs"), Some(PathKind::Source));
        // .NET では Library や Temp は除外しない
        assert_eq!(kind("Library/B.cs"), Some(PathKind::Source));
        assert_eq!(kind("src/bin/A.cs"), None);
        assert_eq!(kind("src/obj/G.cs"), None);
        assert_eq!(kind("web/node_modules/x/A.cs"), None);
        assert_eq!(kind(".git/HEAD"), None);
        assert_eq!(kind("src/.A.cs.1.csharp-mcp.tmp"), None);
        // 読み直しのきっかけ(どの深さでも)
        for p in [
            "Lib/Lib.csproj",
            "deep/er/X.CSPROJ",
            "Directory.Build.props",
            "Directory.Packages.props",
            "build/Common.targets",
            "global.json",
            "NuGet.Config",
            "src/packages.lock.json",
            "All.sln",
            "All.slnx",
            "Some.slnf",
            "Lib/obj/project.assets.json",
        ] {
            assert_eq!(kind(p), Some(PathKind::Project), "{p}");
        }
        // 受け取っていない project.assets.json と、obj/ のほかのファイルはきっかけにしない(読み直しが連鎖しない)
        assert_eq!(kind("App/obj/project.assets.json"), None);
        assert_eq!(kind("Lib/obj/Lib.csproj.nuget.g.props"), None);
        assert_eq!(kind("src/readme.md"), Some(PathKind::Other));
        // 中の Unity のプロジェクトには Unity の除外を当てる
        assert_eq!(kind("client/Library/PackageCache/x/A.cs"), None);
        assert_eq!(kind("client/Assets/P.cs"), Some(PathKind::Source));
        assert_eq!(kind("tools/Library/L.cs"), Some(PathKind::Source));
    }

    #[tokio::test]
    async fn dotnet_watcher_watches_the_whole_root_and_ignores_obj() {
        let d = tempfile::tempdir().unwrap();
        let mut ctx = dotnet_ctx_in(d.path());
        let (w, mut rx) = fake_worker();
        ctx.worker = Some(w);
        let root = ctx.guard.root().to_path_buf();
        fs::create_dir_all(root.join("Lib/obj")).unwrap();
        let ctx = Arc::new(ctx);
        ctx.mark_load_start();
        let _handle = start(ctx.clone(), Duration::from_millis(100)).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // macOS の FSEvents は、監視を始める前に作ったファイルの通知を遅れて届けることがある
        drain(&mut rx).await;

        // design-time build が obj/ を書いても読み直さない
        fs::write(root.join("Lib/obj/Lib.AssemblyInfo.cs"), "// gen").unwrap();
        fs::write(root.join("Lib/obj/x.cache"), "x").unwrap();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::write(root.join("src/deep/N.cs"), "class N {}").unwrap();
        let msg = next(&mut rx).await;
        assert_eq!(msg["method"], "filesChanged", "{msg}");
        assert_eq!(msg["params"]["paths"], serde_json::json!(["src/deep/N.cs"]));

        fs::write(root.join("Directory.Build.props"), "<Project />").unwrap();
        loop {
            if next(&mut rx).await["method"] == "reload" {
                break;
            }
        }
    }

    #[tokio::test]
    async fn sweep_sends_what_the_watcher_missed_once() {
        let d = tempfile::tempdir().unwrap();
        let mut ctx = dotnet_ctx_in(d.path());
        let (w, mut rx) = fake_worker();
        ctx.worker = Some(w);
        let root = ctx.guard.root().to_path_buf();
        ctx.mark_load_start();
        sweep(&ctx);
        assert!(drain(&mut rx).await.is_empty());

        fs::write(root.join("Lib/A.cs"), "class A { int changed; }").unwrap();
        fs::write(root.join("Lib/B.cs"), "class B {}").unwrap();
        fs::remove_file(root.join("Lib/C.cs")).unwrap();
        fs::create_dir_all(root.join("Lib/obj")).unwrap();
        fs::write(root.join("Lib/obj/G.cs"), "class G {}").unwrap();
        sweep(&ctx);
        let got = drain(&mut rx).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0]["method"], "filesChanged");
        assert_eq!(
            got[0]["params"]["paths"],
            serde_json::json!(["Lib/A.cs", "Lib/B.cs", "Lib/C.cs"])
        );
        // 送ったものは 2 回送らない
        sweep(&ctx);
        assert!(drain(&mut rx).await.is_empty());

        // 監視が送ったものも送らない
        fs::write(root.join("Lib/B.cs"), "class B { int x; }").unwrap();
        let mut b = Batch::default();
        b.sources.insert("Lib/B.cs".to_string());
        deliver(&ctx, b);
        assert_eq!(drain(&mut rx).await.len(), 1);
        sweep(&ctx);
        assert!(drain(&mut rx).await.is_empty());

        // 読み直しのきっかけが変わっていれば reload
        fs::write(
            root.join("Lib/Lib.csproj"),
            "<Project Sdk=\"Microsoft.NET.Sdk\"></Project>",
        )
        .unwrap();
        sweep(&ctx);
        let got = drain(&mut rx).await;
        let methods: Vec<&str> = got.iter().map(|m| m["method"].as_str().unwrap()).collect();
        assert_eq!(methods, ["reload"]);
    }

    #[tokio::test]
    async fn renamed_folders_and_other_files_do_not_make_the_sweep_reload() {
        let d = tempfile::tempdir().unwrap();
        let mut ctx = dotnet_ctx_in(d.path());
        let (w, mut rx) = fake_worker();
        ctx.worker = Some(w);
        let root = ctx.guard.root().to_path_buf();
        ctx.mark_load_start();
        // フォルダの名前の変更や、.cs でないファイルの保存(一時ファイルからの置き換え)は、監視から名前の変更として届く
        fs::create_dir_all(root.join("Lib/NewDir")).unwrap();
        fs::write(root.join("notes.md~"), "x").unwrap();
        let mut b = Batch::default();
        b.sources.insert("Lib/NewDir".to_string());
        b.sources.insert("notes.md~".to_string());
        deliver(&ctx, b);
        drain(&mut rx).await;
        sweep(&ctx);
        assert!(drain(&mut rx).await.is_empty());
    }

    #[tokio::test]
    async fn dotnet_rescans_by_sweeping_instead_of_reloading() {
        let d = tempfile::tempdir().unwrap();
        let mut ctx = dotnet_ctx_in(d.path());
        let (w, mut rx) = fake_worker();
        ctx.worker = Some(w);
        let root = ctx.guard.root().to_path_buf();
        ctx.mark_load_start();
        let mut b = Batch::default();
        let assets = HashSet::new();
        b.add_event(
            &root,
            &notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan),
            Some(&assets),
        );
        assert!(!b.reload && !b.is_empty());
        // 監視が取りこぼした変更は、歩いて送る(.NET の読み直しは design-time build で重い)
        fs::write(root.join("Lib/A.cs"), "class A { int missed; }").unwrap();
        deliver(&ctx, b);
        let got = drain(&mut rx).await;
        let methods: Vec<&str> = got.iter().map(|m| m["method"].as_str().unwrap()).collect();
        assert_eq!(methods, ["filesChanged"]);
        assert_eq!(got[0]["params"]["paths"], serde_json::json!(["Lib/A.cs"]));
    }

    #[tokio::test]
    async fn sweep_does_nothing_for_unity() {
        let d = tempfile::tempdir().unwrap();
        let mut ctx = ctx_in(d.path());
        let (w, mut rx) = fake_worker();
        ctx.worker = Some(w);
        sweep(&ctx);
        fs::write(ctx.guard.root().join("Assets/A.cs"), "class A {}").unwrap();
        sweep(&ctx);
        assert!(drain(&mut rx).await.is_empty());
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
