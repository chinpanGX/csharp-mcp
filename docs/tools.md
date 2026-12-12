# ツールリファレンス

すべてのツールはテキストを返します。一覧と検索のツールは 1 行に 1 エントリです（`get_symbol_body` は本文をそのまま複数行で返します）。

## 共通の約束

### アンカー ID

型やメンバーを指す ID です。オーバーロード・`partial`・ネスト型を区別できます。

```text
<種類>:<完全修飾名(引数の型)>#<ハッシュ6桁>
M:Game.Player.Move(Vector2,float)#a3f91c
```

- 種類: `T`（型）/ `M`（メソッド・コンストラクタ・演算子）/ `P`（プロパティ・インデクサ）/ `F`（フィールド・enum 値）/ `E`（イベント）
- コンストラクタは `.ctor(...)`、静的コンストラクタは `.cctor()`、インデクサは `this[int]`、明示的なインターフェース実装は `IFoo.Bar()` の形になります
- 型名はソースの書き方のままです（名前解決はしません）
- ハッシュは宣言のテキストから作ります。宣言が変わるとハッシュも変わり、`edit_symbol` の楽観ロックに使われます（改行コードの違いでは変わりません）

### 出力の形

- 列は ` | ` で区切ります。値の中の改行は `\n`、タブは空白、`|` は `\|` になるので、一覧と検索の 1 エントリは必ず 1 行です
- 注意や問題があるときだけ、先頭に `[WARN:...]` や `[NOTE:...]` の行が付きます
- 件数が上限を超えると、末尾に次の 1 行が付きます

```text
... (+14 more items omitted; refine filter or raise limit)
```

### パス

パスはプロジェクトのルートからの相対パス（`Assets/Scripts/Player.cs`）で指定します。ルート配下の絶対パスも使えます。ルートの外は読めません。

検索と一覧では、次のフォルダを見ません: `Library/`（`Library/PackageCache/` は検索の対象）、`Temp/`、`Logs/`、`obj/`、`bin/`、`UserSettings/`、`Builds/`、`.git/` などの隠しフォルダ、`Samples~` のように名前が `~` で終わるフォルダ。シンボリックリンクのフォルダもたどりません。

Unity のプロジェクト(ルートに `Assets/` と `ProjectSettings/ProjectVersion.txt` がある)でなければ .NET のプロジェクトとして扱い、次のように変わります([.NET 対応の計画](dotnet-plan.md))。

- 見ないフォルダは、どの深さの `bin/`、`obj/`、`node_modules/` と、`.` で始まる名前のフォルダです(Unity 用の `Library/`、`Temp/` などは見ます)
- 結果はパスの順に並べます(`Assets/` を先にしない)
- 書き込める場所の既定はルート全体です。見ないフォルダの中は、どの深さでも書き込めません
- 第2層(`find_references`)のワーカーは、プロジェクトを `MSBuildWorkspace` で読みます(design-time build。リポジトリの MSBuild のコードが動きます。[注意](getting-started.md#net-のプロジェクトで使うとき))
- `find_references` の前に、ルートを歩いてファイルの監視の取りこぼしを確かめ、変わったファイルをワーカーに送ります

---

## search_symbols

型・メンバーをプロジェクト全体から名前で探します。

| 引数 | 既定 | 内容 |
| :--- | :--- | :--- |
| `query` | （必須） | 名前。大文字小文字は区別しません。部分一致で探します。`*` `?` を含めると名前全体とのワイルドカード照合になります（`Play*` は前方一致で、途中に `Play` を含む名前には当たりません）。`Player.Move` のように `.` を含めると完全修飾名で探します（型引数と引数は無視するので `Pool.Return` や `Player.Move(int)` でも当たります） |
| `kind` | `all` | `all` / `type` / `method` / `property` / `field` / `event` |
| `path_glob` | すべての .cs | 対象ファイルの glob（例: `Assets/Scripts/**`）。`\` 区切りや、ワイルドカードのないフォルダ名（`Assets/Scripts`）も使えます |
| `limit` | 50 | 最大件数（最大 200） |

並び順は、完全一致 → 前方一致 → 部分一致（ワイルドカードの結果はすべて同じ順位）、同じ順位なら `Assets/` → `Packages/` → `Library/PackageCache/` → その他、パス、行の順です。

```text
Assets/Scripts/Player/PlayerController.cs:12 | T:Game.PlayerController#81b20e | public class PlayerController : MonoBehaviour
Assets/Scripts/Player/PlayerController.cs:45 | M:Game.PlayerController.Move(Vector2,float)#a3f91c | public void Move(Vector2 dir, float speed) [#if !DISABLE_INPUT]
```

起動直後に、裏ですべての .cs を解析してキャッシュします（MCP の応答は待たせません）。キャッシュができる前の最初の検索は、それを待ってから始まります。2 回目以降は、更新日時かサイズが変わったファイルだけを解析し直します。

## search_pattern

正規表現でファイルの行を探します（grep のような使い方）。文字列リテラル、コメント、宣言でないコードを探すときに使います。

| 引数 | 既定 | 内容 |
| :--- | :--- | :--- |
| `pattern` | （必須） | 正規表現（Rust の regex 構文）。1 行ずつ照合します |
| `path_glob` | `**/*.cs` | 対象ファイルの glob。`**/*.asmdef` などで .cs 以外も探せます |
| `case_sensitive` | false | 大文字小文字を区別するか |
| `context_lines` | 0 | 前後に付ける行数（最大 5） |
| `limit` | 50 | 一致した行の最大件数（最大 200） |

一致した行は `パス:行`、前後の行は `パス-行` で始まります。2 列目は、その行を含むメンバーのアンカーです（メンバーの外なら `-`）。

```text
Assets/Scripts/Enemy.cs-4 | - | {
Assets/Scripts/Enemy.cs:5 | M:Enemy.Update()#3c1d2e | // TODO: attack
Assets/Scripts/Enemy.cs-6 | - | Attack();
```

バイナリと UTF-16 のファイルは飛ばします。16 MB を超えるファイルは読まずに `[NOTE:FILES_SKIPPED]` で数を返します。長い行は、一致した場所を中心に 300 文字に切り詰めます。

## get_outline

ファイル、またはフォルダ内のすべての .cs の型とメンバーを一覧します。

| 引数 | 既定 | 内容 |
| :--- | :--- | :--- |
| `path` | （必須） | ファイルかフォルダ |
| `include_fields` | true | フィールドと enum 値を含めるか |
| `visibility` | `all` | `all` / `public` / `non_private` |
| `max_depth` | 3 | 型の入れ子の深さ（1 ならトップレベルの型だけ） |
| `limit` | 200 | 最大行数 |

```text
# Assets/Scripts/Player/PlayerController.cs (file_hash=c49d10a2)
L10-L120 | T:Game.PlayerController#81b20e | [RequireComponent(typeof(Rigidbody))] public class PlayerController : MonoBehaviour
  L12-L12 | F:Game.PlayerController.speed#2b7e10 | [SerializeField] private float speed
  L45-L71 | M:Game.PlayerController.Move(Vector2,float)#a3f91c | public void Move(Vector2 dir, float speed) [#if !DISABLE_INPUT]
```

- `file_hash` は `edit_symbol` の `add_usings` で使います
- 重要な属性（`[SerializeField]`、`[RequireComponent]`、`[MenuItem]` など）はシグネチャの前に付きます
- 親の型と同じ `#if` 注記は、メンバーでは繰り返しません

## get_symbol_body

1 つのファイルから、指定したメンバーや型の本文を返します。

| 引数 | 既定 | 内容 |
| :--- | :--- | :--- |
| `path` | （必須） | ファイル |
| `anchors` | （必須） | アンカー（最大 10 個）。ファイル内で一意なら単純名（`Move`）や修飾名（`Player.Move`）でも構いません |
| `include_context` | false | ファイルの using と、含まれる型のフィールドも返すか |

```text
# Assets/Scripts/Player/PlayerController.cs (file_hash=c49d10a2)
[CONTEXT:USINGS] UnityEngine, System.Collections
[CONTEXT:FIELDS] [SerializeField] private float speed; private Rigidbody rb
--- M:Game.PlayerController.Move(Vector2,float)#a3f91c [L45-L71] (hash=a3f91c) ---
    public void Move(Vector2 dir, float speed)
    {
        ...
    }
```

- 宣言が変わってハッシュが古くなったアンカーでも、名前が同じなら今の本文を返し、`[WARN:ANCHOR_STALE ... current=...]` で新しいアンカーを知らせます
- 名前が複数に当たる、または見つからないアンカーがあると、他のアンカーの本文に `[WARN:ANCHOR_AMBIGUOUS]` / `[WARN:ANCHOR_NOT_FOUND]` を付けて候補を知らせます。1 つも見つからないときはエラーになり、エラーメッセージに候補が入ります
- 型名は自分のコンストラクタより優先されます

## edit_symbol

メンバー単位でコードを書き換えます。

| 引数 | 必須 | 内容 |
| :--- | :--- | :--- |
| `path` | ○ | 書き換える .cs ファイル |
| `action` | ○ | 下の表のどれか |
| `anchor` | `add_usings` 以外 | 対象のアンカー。ファイル内で一意なら単純名（`Move`）や修飾名（`Player.Move`）でも構いません |
| `expected_hash` | `add_usings` と、末尾に `#hash` のないアンカーのとき | 楽観ロック。アンカー末尾の 6 桁（`add_usings` では `get_outline` の `file_hash`）。省くと、アンカーの末尾の `#hash` を使います |
| `new_code` | `delete_member` 以外 | 新しいコード |

| action | 内容 |
| :--- | :--- |
| `replace_body` | メソッドや型の `{ }` の中身を置き換える。`new_code` は中の文だけ（`{ }` ごと渡しても構いません）。式形式のメンバーや自動プロパティには使えません（`replace_member` を使う） |
| `replace_member` | 宣言全体（属性を含む）を置き換える。`new_code` が `///` で始まるなら、古いドキュメントコメントも置き換える。宣言の中に `#if` / `#endif` の行がある（`#if UNITY_EDITOR` で囲んだ属性など）と拒否するので、`replace_body` か、`delete_member` と `insert_*` の組み合わせを使う |
| `insert_after` | 宣言の後ろにメンバーを足す |
| `insert_before` | 宣言の前（ドキュメントコメントや属性の `#if` より前）にメンバーを足す |
| `delete_member` | 宣言を消す。直前の `///` と、属性だけを囲む `#if ... #endif` も一緒に消す |
| `add_usings` | using を足す。`new_code` は名前空間を改行かカンマで区切ったもの。もうあるものは足さない |

成功すると 1 行を返します。

```text
OK | hash=f28c90 | file_hash=77a1bc04 | lines=L45-L71
```

- `hash` は、書き換えたあとの宣言のハッシュです。同じ宣言を続けて書き換えるときの `expected_hash` に使います。`replace_body` と `replace_member` で、宣言の名前と引数が変わらなかったときに返します
- 名前、種類、引数が変わったとき（`replace_member`）と、足したメンバー（`insert_after` / `insert_before`）は、`hash` の代わりに `new_anchor=M:Game.PlayerController.Move(Vector2)#f28c90` を返します
- `delete_member` は消した行の範囲（`removed=L45-L71`）を、`add_usings` は足した名前空間（`added=...`）を返します
- `file_hash` は、書き換えたあとのファイルのハッシュです（`add_usings` の `expected_hash` に使う）

### 書き込みの安全策

- 改行コード（CRLF / LF）と BOM は元のファイルのままです。`new_code` は宣言の位置に合わせてインデントし直します（タブのファイルではタブ）。複数行の文字列リテラルの中身は変えません
- `expected_hash` が今の宣言と違えば、書き込まずに最新のアンカーを返します
- 次のどれかに当たれば、ファイルには一切手を加えません
  - `new_code` 単体に構文エラーがある、または `#if` / `#endif` の対応が取れていない
  - 置き換えた後のファイルで、構文エラーや `#if` の不整合が増える
  - 読み込んでから書き込むまでの間に、ファイルが変わった
- 書き込めるのは、Unity では `Assets/`、.NET ではルート全体と、`--allow-write` で指定したフォルダの .cs だけです。`Library/`、`Temp/`、`.git/`(.NET では見ないフォルダ)などには書き込めません。シンボリックリンク、読み取り専用のファイル（バージョン管理でチェックアウトしていないファイルなど）、UTF-8 でないファイルも拒否します
- 書き込みは 1 つずつ行います。同じフォルダの一時ファイルに書いてから、元のファイルと置き換えます
- `int a, b;` のように 1 つの宣言に複数の名前がある場合、他の名前が消えてしまう削除や置き換えは拒否します

構文チェックは tree-sitter による構文だけです。型の間違いや存在しないメソッドの呼び出しは検出しません（今後追加する `get_diagnostics` で扱います）。

## find_references

シンボルへの参照を、Roslyn（第2層の C# ワーカー）でプロジェクト全体から探します。
ワーカーの入れ方は [インストールと登録](getting-started.md#ワーカーを入れるfind_references-を使うとき) を参照してください。

| 引数 | 既定 | 内容 |
| :--- | :--- | :--- |
| `path` | （必須） | シンボルがあるファイル |
| `anchor` | | 対象のアンカー（ファイル内で一意なら単純名も可） |
| `line` / `column` | | `anchor` の代わりに位置で指定する（1 始まり。列は UTF-16 のコード単位） |
| `kind` | `all` | `all` / `implementations`（実装・派生・オーバーライド）/ `calls` / `writes` |
| `limit` | 50 | 最大件数（最大 200） |
| `wait_for_ready_ms` | 2500 | 第2層の読み込みを待つ時間（最大 30000） |

```text
[NOTE:UNITY_IMPLICIT_REF symbol=PlayerController.speed reason="serialized field; its value may come from scenes, prefabs or assets"]
[DEF] Assets/Scripts/Player/PlayerController.cs:14 | F:Game.PlayerController.speed#2b7e10 | [SerializeField] private float speed;
[WRITE] Assets/Scripts/Player/PlayerController.cs:30 | M:Game.PlayerController.Init(Config)#91aa02 | speed = config.DefaultSpeed;
[READ] Assets/Scripts/Player/PlayerController.cs:52 | M:Game.PlayerController.Move(Vector2,float)#a3f91c | var v = dir * speed;
```

- 種類は `DEF`（宣言）/ `READ` / `WRITE` / `CALL` / `IMPL`（実装など）/ `REF`（型への参照、メソッドグループなど）です。2 列目はその行を含むメンバーのアンカーです
- 実装しているインターフェースのメンバーや、オーバーライド元・先への参照も含めます。同じインターフェースの別の実装への呼び出しは含めません
- Unity がリフレクションで呼ぶメソッド（`Update` など）や、シリアライズされるフィールドには `[NOTE:UNITY_IMPLICIT_REF]` が付きます。シーンやプレハブからの参照はコードに現れないためです
- 参照 DLL が欠けているなど、読み込みが不完全なときは `[WARN:DEGRADED unresolved_refs=N]` が付きます
- 次のときは、`[STATUS:LOADING_FALLBACK layer=1 reason=...]` を付けて、識別子が単語として現れる行（`search_pattern` と同じ形式）を返します。`reason` に理由が入ります
  - ワーカーがない、読み込みに失敗した、ワーカーが終了した
  - 読み込みが `wait_for_ready_ms` までに終わらない、またはワーカーが 30 秒以内に答えない
  - ファイルがワーカーの読み込んだプロジェクトにない（Unity が csproj に入れないパッケージなど）、その位置にシンボルが見つからない
- インデクサは識別子で近似できないので、第2層が使えないときはエラーになります

---

## 見出し行の一覧

| 見出し | 意味 |
| :--- | :--- |
| `[WARN:NO_CSPROJ]` | `.csproj` を 1 つも読めなかった（最初に成功した応答に 1 回だけ）。[Unity の注意](unity.md#csproj-とプリプロセッサシンボル) を参照 |
| `[WARN:CSPROJ]` | 一部の `.csproj` の読み込みに失敗した |
| `[WARN:SYNTAX_ERRORS]` | ファイルに構文エラーがある（一覧が欠けることがある） |
| `[WARN:PREPROCESSOR_UNBALANCED]` | `#if` / `#endif` の対応が取れていない |
| `[WARN:ENCODING]` | UTF-16 や UTF-8 でないファイル |
| `[WARN:READ_FAILED]` | ファイルを読めなかった |
| `[WARN:ANCHOR_STALE]` / `[WARN:ANCHOR_AMBIGUOUS]` / `[WARN:ANCHOR_NOT_FOUND]` | アンカーが古い / 複数に当たる / 見つからない |
| `[NOTE:PREPROCESSOR]` | 無効な `#if` 分岐がある（その中のシンボルは一覧に出ない） |
| `[NOTE:NO_MATCHES]` | 何も見つからなかった |
| `[NOTE:NO_FILES_MATCHED]` | `path_glob` に当たるファイルがなかった |
| `[NOTE:NO_FILES]` | フォルダに .cs がない |
| `[NOTE:FILES_NOT_READ]` | 上限に達したので、残りのファイルは読んでいない |
| `[NOTE:FILES_SKIPPED]` | 大きすぎるファイルを読まなかった |
| `[WARN:DEGRADED]` | 第2層の読み込みが不完全（参照 DLL が欠けているなど） |
| `[NOTE:UNITY_IMPLICIT_REF]` | Unity がコードを通さず使うシンボル（メッセージメソッド、シリアライズされるフィールド） |
| `[STATUS:LOADING_FALLBACK]` | 第2層が使えないので、第1層の識別子の一致で近似した |
| `[WARN:SYMBOLS_GUESSED]` | .NET: `#if` を、csproj から推測したシンボル(最初のターゲット、`DefineConstants`、`DEBUG`、`TRACE`)で評価した。`Directory.Build.props` や条件は読まないので、外れることがある。`#if` のあるファイルを含む応答(`get_outline`、`get_symbol_body`、`search_symbols`)のたびに付く |
| `[WARN:SOLUTION_CHOSEN]` | .NET: ルートにソリューションが複数あるので、名前順で最初のものを使った(`others` に残り)。`--solution` で選べる。`find_references` には毎回、ほかの応答には最初の 1 回だけ付く |
| `[NOTE:NO_SOLUTION]` | .NET: ルートに `.sln` / `.slnx` がないので、ルートの下の全 `.csproj` を使った(`csproj` に数)。付き方は `SOLUTION_CHOSEN` と同じ |
| `[NOTE:FIRST_TARGET]` | .NET: ターゲットが複数のプロジェクトのファイルの `#if` を、最初のターゲット(`target`、csproj に書いた順)のシンボルで評価した。ほかのターゲットでは違うことがある |
| `[NOTE:NOT_IN_PROJECT]` | .NET: 読み込んだどのプロジェクトにも入っていないファイル(`path`)の `#if` を、シンボルなしで評価した |
| `[NOTE:RELOADING]` | .NET: `find_references` が、読み直しの最中なので前の中身で答えた(ファイルの変更は当たっている) |
| `[NOTE:NOT_SEARCHED]` | .NET: `find_references` は、ソースジェネレーターの出力や XAML / Razor からの参照を返さない。プロジェクトにあるもの(`kinds`: `generators`、`xaml`、`razor`、`cshtml`)を知らせる |
| `[WARN:OUTSIDE_ROOT]` | .NET: `find_references` で、ルートの外のファイルの参照(`count` 件)を出していない |
| `[NOTE:GENERATED_EXCLUDED]` | .NET: `find_references` で、`obj/` の下の生成ファイルの参照(`count` 件)を出していない |

.NET の `find_references` では、表示したファイルに無効な `#if` の分岐があると `[NOTE:PREPROCESSOR inactive_branches=N files=M]` が付きます(読み込む構成は Debug だけなので、その中の参照は返らない)。
