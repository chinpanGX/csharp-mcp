# インストールと登録

## 必要なもの

- macOS または Windows
- Rust 1.88 以降（[rustup](https://rustup.rs) で入れられます）
- MCP クライアント（このドキュメントでは Claude Code を例にします）
- `find_references` を正確な結果で使うときは、.NET 10 SDK（[ワーカーを入れる](#ワーカーを入れるfind_references-を使うとき)）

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

## ワーカーを入れる（find_references を使うとき）

`find_references` は、C#（Roslyn）のワーカー `csharp-mcp-worker` が答えます。ワーカーは `cargo install` では入りません。
ワーカーがないと、`find_references` は `[STATUS:LOADING_FALLBACK]` を付けて、識別子の一致による近似を返します。ほかのツールは、ワーカーなしで使えます。

ワーカーのビルドには .NET 10 SDK が、実行には .NET 10 のランタイムが要ります（ランタイムは SDK に入っています。[ダウンロード](https://dotnet.microsoft.com/download)）。

```sh
git clone https://github.com/chinpanGX/csharp-mcp
cd csharp-mcp
dotnet publish worker/CSharpMcp.Worker -c Release -o target/worker
# できあがり: target/worker/csharp-mcp-worker（Windows では csharp-mcp-worker.exe）
```

`target/worker` には、実行ファイルのほかに DLL ができます。実行ファイルだけを別の場所に移すと動きません。移すときはフォルダごと移してください。

登録のときに、`--worker` で実行ファイルを指定します（`.dll` は指定できません）。相対パスは `--root` からではなく、サーバーを起動したときのカレントフォルダから数えるので、絶対パスで書いてください。
すでに登録してあるときは、`claude mcp remove csharp-mcp` で消してから登録し直します。

```sh
cd /path/to/YourUnityProject
# macOS
claude mcp add csharp-mcp -- csharp-mcp --worker /path/to/csharp-mcp/target/worker/csharp-mcp-worker
# Windows
claude mcp add csharp-mcp -- csharp-mcp --worker C:/path/to/csharp-mcp/target/worker/csharp-mcp-worker.exe
```

`--scope project` で `.mcp.json` を共有するときは、人によってパスが違うので、`--worker` を書かずに、各自が環境変数 `CSHARP_MCP_WORKER` に実行ファイルのパスを入れてください。

サーバーは、ワーカーを次の順に探します。

1. `--worker <PATH>` オプション
2. 環境変数 `CSHARP_MCP_WORKER`
3. `csharp-mcp` 本体と同じフォルダの `csharp-mcp-worker`（Windows では `csharp-mcp-worker.exe`）

ワーカーは、Unity が生成した `.csproj` を読みます。`.csproj` がないときは、Unity で **Preferences > External Tools > Regenerate project files** を実行してください。

動いているかは、`find_references` の答えで確かめられます。答えの先頭に並ぶ `[...]` の行に `[STATUS:LOADING_FALLBACK]` がなければ、ワーカーが答えています。
起動した直後は読み込み中なので、読み込みが終わるまでは近似になります。付いたままのときは、[トラブルシューティング](unity.md#find_references-に-statusloading_fallback-が付く) を見てください。

ワーカーを更新するときは、MCP サーバー（Claude Code）を終了してから、`git pull` と同じ `dotnet publish` を実行し、起動し直します。

## コマンドラインオプション

| オプション | 内容 |
| :--- | :--- |
| `--root <DIR>` | 対象の Unity プロジェクト（既定: 現在のフォルダ） |
| `--solution <PATH>` | プリプロセッサシンボルを読む `.csproj`（ルートからの相対パス）。`.sln` を指定すると、その `.sln` と同じフォルダの `.csproj` をすべて読む（`.sln` の中身は読まない）。省略するとルート直下の `.csproj` をすべて読み、1 つもなければ 3 階層下まで探す |
| `--read-only` | 書き込みをすべて拒否する |
| `--allow-write <DIR>` | `Assets/` 以外にも書き込みを許可する（複数回指定できる。例: `--allow-write Packages/com.example.mypackage`） |
| `--no-semantic` | C# ワーカーを起動しない（`find_references` は近似になる） |
| `--worker <PATH>` | `find_references` に使う C# ワーカーの実行ファイル（既定: 環境変数 `CSHARP_MCP_WORKER`、なければ `csharp-mcp` と同じフォルダの `csharp-mcp-worker`） |
| `-h`, `--help` | ヘルプ |
| `-V`, `--version` | バージョン |

ログは標準エラーに出ます（標準出力は MCP の通信専用です）。

## 使い方の流れ

エージェントには、次の順で使うよう案内されます（サーバーがクライアントに渡す説明に書いてあります）。

1. `search_symbols` で型やメンバーを名前で探す。文字列やコメントは `search_pattern` で探す
2. `get_outline` でファイルやフォルダの型・メンバーとアンカーを一覧する
3. `get_symbol_body` で必要なメンバーの本文だけを読む
4. `edit_symbol` でアンカーとハッシュを指定して書き換える
5. `find_references` でシンボルの呼び出し元、書き込み、実装を探す（ワーカーが要ります）

各ツールの引数と出力は [ツールリファレンス](tools.md) を見てください。
