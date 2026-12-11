# Phase 2 の計画

Phase 2 では、第2層（C# + Roslyn のワーカー）を作り、`find_references` を使えるようにします。
`get_diagnostics` は仕様どおり Phase 3 で作ります。

## 構成

```text
Claude Code ──MCP(stdio)── csharp-mcp（Rust）──JSON Lines(stdio)── csharp-mcp-worker（C#）
                              │ 第1層: tree-sitter            │ 第2層: AdhocWorkspace + Roslyn
                              │ ファイル監視（notify）         │
```

- MCP を話すのは Rust だけです。ワーカーは Rust の子プロセスで、Rust が起動・停止します。
- アンカー ID を扱うのも Rust だけです。Rust はアンカーを「ファイルと行・列」に直してワーカーに渡し、ワーカーは位置で答えます。
- ファイル監視は Rust 側に置きます。変わったファイルの一覧を、第1層のキャッシュとワーカーの両方に渡します。
  Rust の `notify` クレートは Windows と macOS の両方で動き、テストもクラウドの手元で回せます。
- ワーカーがない、起動できない、読み込みに失敗した場合は、第1層だけで動き続けます（仕様 3.2 の Fatal）。

## ワーカーとの通信

1 行に 1 つの JSON（JSON-RPC 2.0 の形）を、ワーカーの標準入出力でやり取りします。
MCP を使わないのは、内部の通信に初期化の手順やツール一覧が要らず、C# 側を `System.Text.Json` だけで書けるからです。
ワーカーのログは標準エラーに出し、Rust はそれを自分の標準エラーに流します。

```jsonc
// Rust → ワーカー（最初の要求: 読み込みを始める。応答はすぐ返し、読み込みは裏で進める）
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"root":"/path/to/UnityProject","clientVersion":"0.0.1"}}
{"jsonrpc":"2.0","id":1,"result":{"version":"0.0.1"}}
// Rust → ワーカー（要求）
{"jsonrpc":"2.0","id":2,"method":"findReferences","params":{"path":"Assets/A.cs","line":10,"column":17,"kind":"all"}}
// ワーカー → Rust（応答）
{"jsonrpc":"2.0","id":2,"result":{...}}
{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"..."}}
// ワーカー → Rust（通知: 読み込みの状態）
{"jsonrpc":"2.0","method":"status","params":{"state":"ready","projects":15,"documents":556,"unresolvedReferences":0,"warnings":[]}}
// Rust → ワーカー（通知: ファイルが変わった / 終了）
{"jsonrpc":"2.0","method":"filesChanged","params":{"paths":["Assets/A.cs"]}}
{"jsonrpc":"2.0","method":"reload"}   // csproj / asmdef が変わった、または監視が取りこぼした
{"jsonrpc":"2.0","method":"exit"}
```

- ワーカーの標準出力は UTF-8 で、1 行に 1 つの JSON だけを書きます。ログはすべて標準エラーに出します（.NET は `Console.OutputEncoding` を UTF-8 にします）。
- ワーカーは `exit` 通知を受けたとき、または標準入力が閉じたときに終了します。読み込み中も標準入力を見張ります。
  Rust は終了するとき `exit` を送って標準入力を閉じ、2 秒待っても終わらなければ強制終了します。
- 応答の来ない要求は、Rust 側で時間切れにします。時間切れのあとに届いた応答は捨てます。
- 行と列は 1 始まりです。列は UTF-16 のコード単位で数えます（Roslyn の `LinePosition` と同じ）。1 行目の BOM は数えません。
- パスはルートからの相対パスで、区切りは `/` です。
- 状態は `loading` → `ready`（または `degraded` / `failed`）です。`degraded` のとき、第2層のツールは `[WARN:DEGRADED ...]` を付けます。

## ワーカーの置き場所

次の順に探します。

1. `--worker <PATH>` オプション
2. 環境変数 `CSHARP_MCP_WORKER`
3. `csharp-mcp` 本体と同じフォルダの `csharp-mcp-worker`（Windows では `.exe`）

相対パスは、`--root` ではなく起動したときのカレントフォルダから数えます。指定するのは実行ファイル（`dotnet publish` で作る apphost）で、`.dll` は指定できません。

ワーカーの配布方法（`dotnet tool` にするかなど）は、動くものができてから決めます。それまでは `dotnet publish` で作ったものを上のどれかで指定します。

## PR の分け方

| PR | 内容 | テスト |
| :--- | :--- | :--- |
| E | 計画、通信の Rust 側（`worker.rs`: 起動、要求と応答の対応付け、状態、タイムアウト、異常終了） | Rust（手元）。偽のワーカーを使う |
| F | C# ワーカー: csproj の XML を読んで `AdhocWorkspace` を組み立てる（Phase 0 の検証ツールを元にする）、状態の通知、`findReferences` | xUnit（CI のみ）。Unity なしで作れる偽の Unity 形式 csproj と `UnityEngine` のスタブ DLL を使う |
| G | `find_references` ツール（アンカー → 位置、`kind`、`wait_for_ready_ms`、`[STATUS:LOADING_FALLBACK]`、`[NOTE:UNITY_IMPLICIT_REF]`、決まった並び順） | Rust（手元）+ CI で本物のワーカーとの E2E |
| H | ファイル監視（Assets/ と Packages/ だけを再帰的に監視、300ms のデバウンス、フォルダの削除・移動、取りこぼし時と csproj の再生成時の読み直し、`edit_symbol` 直後の自分の書き込みの抑止） | Rust（手元）+ C#（CI） |

Unity と実プロジェクトが要る確認は Windows 実機で行います。手順は [Phase 2 の実機確認](phase2-verification.md) にあります。

## 完了条件（仕様 7 の Phase 2）

1. 実 Unity プロジェクト（旧形式 csproj）を読み、`UnityEngine` の型が解決されること
2. DLL が欠けているとき `[WARN:DEGRADED]` が出ること
3. `Library/` に大量のファイルができても監視が落ちず、取りこぼしから戻れること
4. 読み込み前の `find_references` が `wait_for_ready_ms` だけ待ち、時間切れでフォールバックすること
5. 10 並列の読み取りと連続編集で、デッドロックや例外が起きないこと

標準 .NET 向けの `MSBuildWorkspace` は、対象を Unity に絞ったので作りません。
