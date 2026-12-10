# csharp-mcp

Unity プロジェクトの C# コードを、AI コーディングエージェントが**速く・少ないトークンで**検索・理解・編集するための MCP サーバーです。

- 対象: C# のみ / Unity プロジェクトのみ
- 対応 OS: macOS / Windows
- 構成: MCP の窓口と構文解析（第1層）は Rust（tree-sitter）、参照検索と診断（第2層）は C#（Roslyn）のワーカープロセス

> 開発中です（Phase 0: リスク検証）。まだ MCP サーバーとしては動きません。

## リポジトリ構成

| パス | 内容 |
| :--- | :--- |
| `crates/csharp-mcp` | MCP サーバー本体（Phase 1 で実装） |
| `crates/csharp-mcp-syntax` | 第1層: `#if` 処理と tree-sitter パース |
| `crates/parse-survey` | Phase 0 検証ツール（コーパスの構文エラー率と速度を測る） |
| `docs/` | 検証結果などのメモ |

## 開発

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

## License

MIT
