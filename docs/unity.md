# Unity で使うときの注意とトラブルシューティング

## csproj とプリプロセッサシンボル

`#if UNITY_EDITOR` などを正しく判定するため、起動時にプロジェクト直下の `.csproj`（Unity が生成するもの）から `<DefineConstants>` と `<Compile Include>` を読みます。ファイルごとに、そのファイルが入っているプロジェクトのシンボルを使います。どの `.csproj` にも載っていない新しいファイルには `Assembly-CSharp` のシンボルを使います。

`.csproj` は Git で管理しないことが多いので、クローンした直後はありません。そのときは `[WARN:NO_CSPROJ]` を出し、`ProjectSettings/ProjectVersion.txt` のバージョンから `UNITY_EDITOR` と `UNITY_2022_3_OR_NEWER` のようなバージョンシンボルを推定して使います。プラットフォームのシンボル（`UNITY_IOS` など）や Scripting Define Symbols は推定できません。

正確なシンボルを使うには、Unity で **Preferences > External Tools > Regenerate project files** を実行して `.csproj` を作ってから、MCP サーバーを起動し直してください（`.csproj` は起動時にだけ読みます）。

無効な分岐（定義されていないシンボルの `#if`）の中のコードは、一覧にも検索にも出ません。`[NOTE:PREPROCESSOR inactive_branches=N]` が付いているときは、無効な分岐があります。文字列で探したいときは `search_pattern` を使ってください（こちらは無効な分岐も探します）。

## 書き込める範囲

- 既定で書き込めるのは `Assets/` の下だけです
- 埋め込みパッケージ（`Packages/com.example.mypackage` など）を編集するときは、`--allow-write Packages/com.example.mypackage` を付けて起動します
- `Library/`、`Temp/`、`Logs/`、`obj/`、`UserSettings/`、`.git/`、`.vs/`、`.idea/` には、`--allow-write` を付けても書き込めません
- `Library/PackageCache/` のパッケージは検索・閲覧だけできます
- `edit_symbol` は既存のファイルを書き換えるだけで、新しいファイルや `.meta` は作りません

## Unity エディターと一緒に使う

- `edit_symbol` で書き換えると、Unity は通常の保存と同じようにファイルの変更を検知して再コンパイルします
- MCP サーバーは検索のたびに更新日時とサイズを見るので、Unity や IDE で直した内容も次の検索から反映されます
- Perforce などで読み取り専用になっているファイルは、チェックアウトするまで書き換えられません

## トラブルシューティング

### Claude Code にツールが出てこない

- `claude mcp list` で `csharp-mcp` が `Connected` になっているか確かめてください
- `csharp-mcp --version` がターミナルで動くか確かめてください。動かなければ、`~/.cargo/bin`（Windows では `%USERPROFILE%\.cargo\bin`）が PATH に入っていません。登録のときにフルパスを書いても構いません

```sh
claude mcp add csharp-mcp -- /Users/you/.cargo/bin/csharp-mcp
```

### シンボルが見つからない

- `#if` の中なら、上の「csproj とプリプロセッサシンボル」を見てください
- `path_glob` を付けているなら、`[NOTE:NO_FILES_MATCHED]` が出ていないか見てください
- `Samples~` のような `~` で終わるフォルダや、`Library/PackageCache/` 以外の `Library/` は検索しません
- ファイルが UTF-16 で保存されていると解析しません（`[WARN:ENCODING]` が出ます）。UTF-8 で保存し直してください

### 最初の検索が遅い

起動直後は、裏ですべての .cs を解析しています。9,000 ファイル規模で数秒かかります。2 回目以降は、変わったファイルだけを解析し直します。

### edit_symbol が拒否される

エラーメッセージに理由が書いてあります。

| メッセージ | 対処 |
| :--- | :--- |
| `conflict: ...` | 宣言かファイルが変わっています。`get_symbol_body` か `get_outline` で読み直して、新しいハッシュで再実行します |
| `new_code has a syntax error ...` | `new_code` を直します。何行目かが書いてあります |
| `... unbalanced #if/#endif ...` | `#if` と `#endif` の対応を確かめます |
| `... is read-only ...` | ファイルをチェックアウトするか、読み取り専用を外します |
| `path is not in a writable area` | `--allow-write` で書き込みを許可します |
| `... is not valid UTF-8 ...` | UTF-8 で保存し直します |

### ログを見たい

ログは標準エラーに出ます。起動時に、ルート、Unity プロジェクトかどうか、読んだ `.csproj` の数、キャッシュを作るのにかかった時間が出ます。
