# インストールと登録

## 必要なもの

- macOS または Windows
- Rust 1.88 以降（[rustup](https://rustup.rs) で入れられます）
- MCP クライアント（このドキュメントでは Claude Code を例にします）

ビルド済みのバイナリはまだ配布していません。ソースからビルドします。

## インストール

```sh
cargo install --locked --git https://github.com/chinpanGX/csharp-mcp csharp-mcp
```

`~/.cargo/bin`（Windows では `%USERPROFILE%\.cargo\bin`）に `csharp-mcp` が入ります。rustup で Rust を入れていれば、このフォルダは PATH に入っています。

```sh
csharp-mcp --version
```

更新するときは、同じコマンドに `--force` を付けて実行します。

### リポジトリからビルドする場合

```sh
git clone https://github.com/chinpanGX/csharp-mcp
cd csharp-mcp
cargo build --release
# できあがり: target/release/csharp-mcp（Windows では csharp-mcp.exe）
```

## Claude Code に登録する

Unity プロジェクトのフォルダ（`Assets/` と `ProjectSettings/` があるフォルダ）で実行します。

```sh
cd /path/to/YourUnityProject
claude mcp add csharp-mcp -- csharp-mcp
```

`--` より後ろが、サーバーを起動するコマンドです。`--root` を省略すると、Claude Code を起動したフォルダが対象になります。別のフォルダを対象にするときは `--root` を付けます。

```sh
claude mcp add csharp-mcp -- csharp-mcp --root /path/to/YourUnityProject
```

チームで共有したいときは `--scope project` を付けると、プロジェクト直下の `.mcp.json` に書かれます。

```sh
claude mcp add --scope project csharp-mcp -- csharp-mcp
```

`.mcp.json` を直接書く場合は次のとおりです。

```json
{
  "mcpServers": {
    "csharp-mcp": {
      "command": "csharp-mcp",
      "args": []
    }
  }
}
```

登録できたかは `claude mcp list` で確かめられます。Claude Code の中では `/mcp` で状態を見られます。

### 他の MCP クライアント

標準入出力（stdio）で動く普通の MCP サーバーです。クライアントの設定に、コマンド `csharp-mcp` と必要な引数（`--root` など）を書いてください。

## コマンドラインオプション

| オプション | 内容 |
| :--- | :--- |
| `--root <DIR>` | 対象の Unity プロジェクト（既定: 現在のフォルダ） |
| `--solution <PATH>` | プリプロセッサシンボルを読む `.csproj`（ルートからの相対パス）。`.sln` を指定すると、その `.sln` と同じフォルダの `.csproj` をすべて読む（`.sln` の中身は読まない）。省略するとルート直下の `.csproj` をすべて読み、1 つもなければ 3 階層下まで探す |
| `--read-only` | 書き込みをすべて拒否する |
| `--allow-write <DIR>` | `Assets/` 以外にも書き込みを許可する（複数回指定できる。例: `--allow-write Packages/com.example.mypackage`） |
| `-h`, `--help` | ヘルプ |
| `-V`, `--version` | バージョン |

ログは標準エラーに出ます（標準出力は MCP の通信専用です）。

## 使い方の流れ

エージェントには、次の順で使うよう案内されます（サーバーがクライアントに渡す説明に書いてあります）。

1. `search_symbols` で型やメンバーを名前で探す。文字列やコメントは `search_pattern` で探す
2. `get_outline` でファイルやフォルダの型・メンバーとアンカーを一覧する
3. `get_symbol_body` で必要なメンバーの本文だけを読む
4. `edit_symbol` でアンカーとハッシュを指定して書き換える

各ツールの引数と出力は [ツールリファレンス](tools.md) を見てください。
