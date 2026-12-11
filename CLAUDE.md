# CLAUDE.md

Unity の C# コードを AI が速く・軽く検索できるようにする MCP サーバーです。
第1層(構文解析)は Rust + tree-sitter、第2層(意味解析)は C# + Roslyn のワーカーです。
解析対象は Unity プロジェクトの C# だけです。対象 OS は Windows と macOS です。

## 構成

- `crates/csharp-mcp`: MCP サーバー本体(Rust)
- `crates/csharp-mcp-syntax`: `#if` の評価と tree-sitter によるパース(Rust)
- `crates/parse-survey`: 構文エラー率と速度を測る検証ツール(Rust)
- `worker/CSharpMcp.Worker`: 第2層のワーカー(C# + Roslyn、`csharp-mcp-worker`)。テストは `worker/CSharpMcp.Worker.Tests`
- `spikes/RoslynUnityProbe`: Roslyn で Unity の csproj を読む検証ツール(C#)
- `tests/fixtures/UnityProbeProject`: 検証用の小さな Unity プロジェクト
- `.claude/hooks/guard-git.sh`: main への push などを止めるフック(テストは `tests/hooks/`)

## コマンド

CI と同じ確認を手元で回すときは、次をすべて通してください。

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all
dotnet build spikes/RoslynUnityProbe -c Release
dotnet test worker/CSharpMcp.Worker.Tests -c Release
dotnet publish worker/CSharpMcp.Worker -c Release -o target/worker
cargo build -p csharp-mcp && cargo run -p csharp-mcp --example worker_e2e -- target/worker target/debug/csharp-mcp  # Windows では csharp-mcp.exe
bash tests/hooks/guard-git.test.sh
```

クラウドのセッションでは .NET を取得できないので、C# のビルドとテストは CI で確かめます。

## 進め方

コミット、push、PR 作成、マージまでは確認なしで進めてよいです。ただし次の順番を守ってください。

1. main から作業ブランチを切る(main で直接作業しない)。
2. superpowers の `test-driven-development` で、失敗するテストを先に書いてから実装する。
3. 上の「コマンド」をすべて手元で通す(`verification-before-completion`)。
4. push して PR を作る。PR 本文は日本語で、何を変えたか・どう確かめたかを書く。
5. superpowers の `requesting-code-review` でレビューを回し、指摘を直す。
6. CI(`CI OK` チェック)が緑になってから squash でマージする。赤のままマージしない。

## 禁止事項

- main への直接 push、force push(`--force` / `-f` / `+refspec`)。自分のブランチの作り直しに限り `--force-with-lease` は可。
- `--no-verify`、`gh pr merge --admin` など、フックやブランチ保護を飛ばす操作。
- ブランチ保護や CI の必須チェックを外す・弱める変更。
- CI を緑にするためにテストを消す・スキップする・`#[ignore]` を付ける・警告を握りつぶす。
- 実在の非公開プロジェクトの名前、パス、コードをリポジトリ・PR・コミットメッセージに書くこと。
  検証結果は件数や時間などの数字だけを載せる。
- `.env` や認証情報をコミットすること。

## Unity を使う検証

Unity はライセンスが必要なので CI では動きません。Unity や実機の Unity プロジェクトが要る検証は、
開発者の Windows PC(`C:\Work\csharp-mcp`)で行います。CI に載せられない検証を足したときは、
手順を README か `docs/` に書き、PR 本文に「Windows 実機での確認が必要」と明記してください。
`tests/fixtures/UnityProbeProject` のソースは Unity なしでも読めるので、CI のテストの入力に使ってかまいません。
