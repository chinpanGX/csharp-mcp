# Phase 2 の実機確認（Windows）

Unity と実際の Unity プロジェクトが要る確認です。CI では動かないので、開発者の Windows PC（`C:\Work\csharp-mcp`）で行います。
結果をリポジトリや PR に書くときは、件数や時間などの数字だけにしてください（プロジェクト名やパスは書かない）。

## 準備

```powershell
cd C:\Work\csharp-mcp
git pull
cargo build --release
dotnet publish worker/CSharpMcp.Worker -c Release -o target/worker
```

対象の Unity プロジェクトで、Unity の **Preferences > External Tools > Regenerate project files** を実行して csproj を作っておきます。

Claude Code に登録します（`<Unityプロジェクト>` は実際のパス）。

```powershell
claude mcp add csharp-mcp -- C:\Work\csharp-mcp\target\release\csharp-mcp.exe --root <Unityプロジェクト> --worker C:\Work\csharp-mcp\target\worker\csharp-mcp-worker.exe
```

ログ（標準エラー）に `worker state: Ready(...)` が出るまでの時間と、`projects` / `documents` の数を控えます。

## 完了条件ごとの確認

1. **UnityEngine の型が解決される**: `MonoBehaviour` を継承したクラスの `Update` に `find_references` を使い、`[NOTE:UNITY_IMPLICIT_REF]` が付くこと。ログが `Ready`（`Degraded` でない）こと
2. **DLL が欠けると DEGRADED**: csproj の `<HintPath>` を 1 つ存在しないパスに書き換えてから MCP サーバーを起動し直し、`find_references` に `[WARN:DEGRADED unresolved_refs=1` が付くこと。確認後は Regenerate project files で元に戻す
3. **監視が落ちない・戻れる**: Unity で大きなアセットを再インポート（`Library/` に大量のファイルができる）している間に、`Assets/` のスクリプトにメソッド呼び出しを 1 行足して保存し、数秒後の `find_references` にその行が出ること。スクリプトのフォルダを丸ごと移動・削除したあとも、結果が追従すること
4. **読み込み前のフォールバック**: MCP サーバーを起動した直後に `wait_for_ready_ms: 0` で `find_references` を呼び、`[STATUS:LOADING_FALLBACK layer=1 reason="semantic layer is still loading"` が返ること。読み込み後は通常の結果になること
5. **並行負荷**: Claude Code から `find_references` と `search_symbols` を続けて 10 回ずつ並べて呼び、その間に `edit_symbol` で 1 つのメソッドを数回書き換えて、エラーやハングがないこと

## 記録すること

- Ready までの時間（1 回目と 2 回目）、projects / documents の数
- `find_references` の応答時間（ログの時刻か体感）
- 失敗した確認と、そのときのエラーメッセージ（パスやプロジェクト名は伏せる）
