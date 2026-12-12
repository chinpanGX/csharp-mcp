# csharp-mcp

Unity と .NET のプロジェクトの C# コードを、AI コーディングエージェント（Claude Code など）が**速く・少ないトークンで**検索・理解・編集するための MCP サーバーです。

- 対象: C# のみ / Unity プロジェクトと、.NET のプロジェクト(SDK 形式の `.csproj`、`.sln` / `.slnx` / `.slnf`。[注意](docs/getting-started.md#net-のプロジェクトで使うとき))
- 対応 OS: macOS / Windows
- 構成: MCP の窓口と構文解析（第1層）は Rust（tree-sitter）。参照検索（第2層）は C#（Roslyn）のワーカーで、別に入れます

ファイルを丸ごと読ませる代わりに、「型とメンバーの一覧」→「必要なメンバーの本文だけ」→「メンバー単位の書き換え」と進めるので、エージェントが読むトークンを大きく減らせます。

## できること

| ツール | 内容 |
| :--- | :--- |
| `search_symbols` | 型・メンバーを名前で探す（完全一致 → 前方一致 → 部分一致。Unity では `Assets/` 優先） |
| `search_pattern` | 正規表現で行を探し、その行を含むメンバーも返す |
| `get_outline` | ファイルやフォルダの型・メンバーの一覧（行番号・アンカー・1 行のシグネチャ） |
| `get_symbol_body` | 指定したメンバーの本文だけを返す |
| `edit_symbol` | メンバー単位の書き換え（本文の置き換え・挿入・削除・using 追加）。改行コード・BOM・インデントを保ち、構文エラーになる編集は書き込まない |
| `find_references` | 参照・呼び出し・書き込み・実装を探す（第2層の C# ワーカーが必要。読み込み中やワーカーがないときは識別子の一致で近似） |

`#if UNITY_EDITOR` などの条件付きコードには `[#if UNITY_EDITOR]` の注記が付きます。.NET のプロジェクトでは、`#if` のシンボルを csproj から読みます。コンパイル診断（`get_diagnostics`）は今後追加する予定です。

## はじめかた

```sh
# Rust（https://rustup.rs）を入れてから
cargo install --locked --git https://github.com/chinpanGX/csharp-mcp csharp-mcp

# Unity か .NET のプロジェクトのフォルダで Claude Code に登録
cd /path/to/YourProject
claude mcp add csharp-mcp -- csharp-mcp
```

ここまでで、`find_references` 以外のツールが使えます。`find_references` を正確な結果で使うには、C# のワーカーも入れます（.NET 10 SDK が必要）。

```sh
git clone https://github.com/chinpanGX/csharp-mcp
cd csharp-mcp
dotnet publish worker/CSharpMcp.Worker -c Release -o target/worker

# ワーカーの場所を付けて登録し直す（Windows では csharp-mcp-worker.exe）
cd /path/to/YourProject
claude mcp remove csharp-mcp
claude mcp add csharp-mcp -- csharp-mcp --worker /path/to/csharp-mcp/target/worker/csharp-mcp-worker
```

.NET のプロジェクト(Unity でないフォルダ)では、ワーカーが IDE と同じく MSBuild の design-time build を行うので、**リポジトリの MSBuild のコードが動きます**。
信頼していないリポジトリでは `--no-semantic` を付けてください([.NET のプロジェクトで使うとき](docs/getting-started.md#net-のプロジェクトで使うとき))。

詳しくは次のドキュメントを見てください。

- [インストールと登録](docs/getting-started.md)
- [ツールリファレンス](docs/tools.md)
- [Unity で使うときの注意とトラブルシューティング](docs/unity.md)

## リポジトリ構成

| パス | 内容 |
| :--- | :--- |
| `crates/csharp-mcp` | MCP サーバー本体 |
| `crates/csharp-mcp-syntax` | 第1層: `#if` 処理、tree-sitter パース、シンボル抽出とアンカー ID |
| `crates/parse-survey` | 検証ツール（コーパスの構文エラー率と速度を測る） |
| `worker/CSharpMcp.Worker` | 第2層: C#（Roslyn）のワーカー。csproj の読み込みと参照検索 |
| `spikes/RoslynUnityProbe` | 検証ツール（Roslyn で Unity の csproj を読む） |
| `bench/` | Serena を基準線にしたベンチマーク（[定義と実行のしかた](docs/benchmark.md)） |
| `docs/` | 利用者向けドキュメントと検証結果 |

## 開発

CI と同じ確認のコマンド、進め方、ルールは [CLAUDE.md](CLAUDE.md) にあります。

## License

MIT
