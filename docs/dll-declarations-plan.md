# コンパイル済みの DLL の宣言を検索する計画

プロジェクトが参照するコンパイル済みの DLL(Unity のエンジンやパッケージの DLL、`Assets/Plugins` の DLL、.NET の標準ライブラリや NuGet のパッケージ)の中の、
型とメンバーの宣言を名前で検索できるようにする計画です。Unity と .NET の両方で使えます。

**宣言の検索だけを入れます。** 逆コンパイル(メソッドの中身を見せる)は入れません(利用者の判断)。
今のツールの出力は変えません。DLL を検索するのは、明示したときだけです。

## 使い方

`search_symbols` に `include_dlls`(既定は `false`)と `wait_for_ready_ms`(既定は `find_references` と同じ)を足します。`true` のとき、ソースの宣言と DLL の宣言を合わせて検索します。

```
search_symbols { "query": "Translate", "kind": "method", "include_dlls": true }
```

DLL の結果は、1 行に 1 つの宣言です。行番号とアンカーはありません(`get_symbol_body` や `find_references` の起点には使えない)。

```
[DLL] UnityEngine.CoreModule 0.0.0.0 | M:UnityEngine.Transform.Translate(UnityEngine.Vector3) | public void Translate(Vector3 translation)
```

- 先頭の `[DLL]` で、ソースの結果と見分けます。
- 1 つ目は、アセンブリの名前と版です。ファイル名だけでは区別できないため(Unity では `netstandard.dll` が 2 つのフォルダにあるなど、同じ名前の DLL が多い)。
  **DLL はパスごとにすべてたどり**、そのあとで、アセンブリの名前と版とドキュメント ID が同じ行を 1 つにまとめます。
  名前と版が同じでも中身が違う DLL があるためです(Unity の `netstandard 2.1.0.0` は、`NetStandard/ref/2.1.0` の側が 2,536 型を定義し、`unity-4.8-api/Facades` の側は定義せずに転送だけを持つ)。
  DLL を先に 1 つに選ぶと、転送だけの側を選んだときに宣言がすべて消えます。転送だけの DLL からは行が出ないので、行でまとめれば正しくなります。
- 2 つ目は、Roslyn のドキュメント ID です(型やオーバーロードを一意に示す)。
- 3 つ目は、1 行の宣言です。ソースの結果と同じ形にそろえます: アクセス修飾子、`static` などの修飾子、戻り値の型、名前、引数(`params`、`ref`/`out`/`in`、既定値を含む)。
  型には基底型とインターフェイスを付けます(ソースが `: MonoBehaviour` を出すのと同じ)。基底型の `object`、`ValueType`、`Enum` は、ソースでは書かないので省きます。nullable の注釈は、メタデータにあるとおりに出します。属性と XML ドキュメントは出しません。

`query` と `kind` の意味、並びの規則(完全一致、前方一致、部分一致)、`limit`、`...omitted` の数え方は、ソースの検索とまったく同じです。照合は Rust の同じ処理(`search.rs` の `Matcher`)で行うためです(下の「Rust」)。
同じ順位の中では、ソースの結果が先、DLL の結果はアセンブリの名前、ドキュメント ID の順です。
ソースと DLL を合わせて並べるので、DLL の完全一致がソースの前方一致より先に出て、`limit` の中からソースの行が押し出されることがあります。文書に書きます。
`path_glob` は DLL には当てません(文書に書く)。

## 名前の対応

ソースとメタデータでは名前の形が違うので、ワーカーが一覧を作るときに、ソースの第1層(`symbols.rs`)と同じ形の `name` と修飾名に直します。
修飾名は `name` と形が違うので、表には両方の列を作ります(今のソースの出力の例)。

| メタデータ | 直した `name` | 直した修飾名 |
| :--- | :--- | :--- |
| `.ctor`(`#ctor`) | 型の名前 | `Ns.T..ctor(...)` |
| `op_Addition` などの演算子 | `operator +` | `Ns.T.operator+(...)`(空白なし) |
| `op_CheckedAddition`(C# 11 の checked 演算子)、`op_AdditionAssignment`(C# 14 の複合代入演算子) | `operator checked +`、`operator +=` | ソースの今の出力にそろえる |
| `op_Implicit` / `op_Explicit` | `implicit operator int` | `Ns.T.implicitoperatorint(...)`(空白なし。型名は修飾しない) |
| インデクサー(`Item`) | `this[]` | `Ns.T.this[int]` |
| `Finalize`(デストラクター) | `~T` | `Ns.T.Finalize()` |
| ジェネリックの `` Box`1 ``、``` ``1 ``` | `Box` | `Ns.Box.Get` |
| 入れ子の型 `Outer+Inner` | `Inner` | `Ns.Outer.Inner` |

正確な規則は、実装のときに `symbols.rs` の今の出力から表にし、その表を Rust と xUnit の両方のテストで使います。

## 出すもの、出さないもの

- **出す**: DLL の外から使える宣言だけです。宣言そのものと、それを囲むすべての型が `public`、`protected`、`protected internal` のもの(public の型が internal の型の中にあるときは出さない)。
- **出さない**:
  - プロパティとイベントのアクセサー(`MethodKind` が `PropertyGet`、`PropertySet`、`EventAdd`、`EventRemove`、`EventRaise`)。プロパティとイベントそのものは出します
  - デリゲートの `Invoke`、`BeginInvoke`、`EndInvoke`
  - `IsImplicitlyDeclared` のもの、名前が `<` で始まるもの、record の `EqualityContract`
- **型の転送**: アセンブリの `GlobalNamespace` の下だけをたどるので、型を定義しているアセンブリにだけ出て、転送しているアセンブリには出ません(Unity では netstandard.dll が定義し、mscorlib.dll などのシムが転送している)。
  転送先が参照の中にない型は、どこにも出ません。そのプロジェクトからは使えない型なので、検索の漏れではありません。文書に書きます。
- `InternalsVisibleTo` で使える internal の宣言は出しません。sealed の型の `protected` メンバーは、外から使えなくても出します。文書に書きます。
- **Unity の `Library/ScriptAssemblies` の DLL**: Unity がプロジェクトのソースからコンパイルしたものです。検索するフォルダ(`Assets/`、`Packages/`、`Library/PackageCache/`)に同じ名前の asmdef があるもの(ソースがすでに検索に出るもの)は外し、外した数を `[NOTE:DLLS_FROM_SOURCE count=N]` で知らせます。
  ソースが検索するフォルダの外にあるもの(ルートの外のローカルパッケージなど)は出します。

## ワーカー

- **プロジェクトごとにコンパイルを作る。** 参照をすべて 1 つのコンパイルに入れると、版の違う同じ名前のアセンブリ(Unity の `unity-4.8-api` と `NetStandard/ref/2.1.0` の `netstandard.dll` など)のうち一方が黙って落ちます(試作で、421 個中 97 個のシンボルが null。診断は 0 件)。
  - Solution の各プロジェクトが持つ `MetadataReference` のオブジェクトをそのまま使い、ソースを持たない `CSharpCompilation` をプロジェクトごとに作ります(参照の集まりが同じプロジェクトは 1 つにまとめる)。DLL を開き直さないので、`find_references` と同じ中身を読みます。
  - `GetAssemblyOrModuleSymbol` が null になった参照は数え、`[NOTE:DLLS_SKIPPED count=N]` で知らせます。数えるのは、どのプロジェクトのコンパイルでもシンボルが得られなかったパスだけです。
  - 読み込みのときに開けなかった DLL(ネイティブの DLL、ないファイル)は、Solution に入っていないので、ここでは数えません。今の `[WARN:DEGRADED unresolved_refs=N]` が知らせています。
- **一覧**: 宣言ごとに、照合に使う `name`、修飾名、種類と、出力に使うアセンブリの名前と版、ドキュメント ID、1 行の宣言を作り、番号を振ります。作り終えたらコンパイルは捨て、文字列だけを持ちます。
  試作の目安: 参照 324 個で型 10,260、メンバー 108,203(アクセサーなどを外す前)、たどるのに 2.0 秒、ヒープ 165 MB(作る途中)。文字列だけなら 40 MB 前後の見込みです。実装で測ります。
- **作り直しの条件**: Solution が参照する DLL の「パス、大きさ、更新日時」の集まりが変わったときだけです。値は、読み込みで DLL を開く前に控えたものを使います(今の `ShapeOf` と同じ)。
  要求のたびにディスクの今の値を見ると、読み直しがないまま DLL が変わったときに、Solution は古い中身のままで世代だけが上がり、食い違うためです。
  `MetadataReference` のオブジェクトでは判定しません(今の `Build` は、`DefineConstants` が変わったときや csproj の警告で形が null のときも、DLL を開き直して新しいオブジェクトを作るため)。
  #16 の「形」にも結び付けません(.NET は #16 を使わないため)。ファイルの変更だけの読み直し、`DefineConstants` だけの変更では作り直しません。
- **世代**: 一覧には世代の番号を付けます。今のワーカーは起動し直さないので、番号は重なりません。将来ワーカーを起動し直すようにするときは、Rust が覚えた一覧を消します。
- **同時実行**:
  - 一覧は、最初の要求のときに作ります。作っている間に届いた要求は、作り終わるのを待ちます。
  - 読み直しの途中(`_changes` の列)なら、`find_references` と同じく、読み直しが終わるのを待ってから作ります。
  - 作っている途中で、参照する DLL の集まり(上の作り直しの条件と同じ基準)が変わったら、その一覧は返さずに作り直します。`FilesChanged` で状態が差し替わっても、DLL の集まりが同じなら作り直しません(編集が続いても一覧が完成するように)。
  - 失敗した結果は覚えておかず、次の要求でもう一度作ります。

### Rust に送るもの

一覧をまるごと送ると、宣言が約 12 万件、30〜50 MB の JSON の 1 行になり、両方のプロセスでメモリが一時的に大きく増えます。書いている間はほかの応答も待たされます。そこで 2 段に分けます。

- `metadataIndex { knownGeneration, page }`: 照合に使うものだけを送ります。宣言ごとに `[番号, アセンブリの番号, name, 修飾名, 種類]` の配列です。世代が同じなら「変わっていない」とだけ返します。
  - ワーカーは番号を(アセンブリの名前, 版, ドキュメント ID)の順に振ります。Rust は、順位が同じ DLL の行を番号の順に並べます。
  - 最初のページに、アセンブリの表(番号、名前、版、`Library/ScriptAssemblies` の下にあるか)と、`DLLS_SKIPPED` の数を付けます。Rust はこれで、詳細を受け取る前に `DLLS_FROM_SOURCE` の行を外せるので、`limit` と `...omitted` が正しく出ます。
  - 1 回の応答が大きくならないよう、1 万件ずつのページに分けます。JSON-RPC では 1 つの要求に応答は 1 つなので、Rust がページごとに要求を送ります。ワーカーは `Utf8JsonWriter` で直接書き出し、JSON の木を作りません。
  - 各ページの応答に世代を付けます。途中で世代が変わったら、最初のページから取り直します。取り直しは 1 回までで、それでも変わったら `[WARN:DLLS_NOT_SEARCHED reason=reloading]` にします。
  - `REQUEST_TIMEOUT`(30 秒)は、全ページを合わせた時間に当てます。
- `metadataDetails { generation, ids }`: 当たった上位 `limit` 件の番号について、ドキュメント ID と 1 行の宣言を返します。世代が変わっていたら、その旨を返し、Rust は一覧を取り直して検索をやり直します。
  やり直しは 1 回までで、それでも変わったら `[WARN:DLLS_NOT_SEARCHED reason=reloading]` にします(読み直しが続く間に検索が終わらなくなるのを防ぐ)。

Rust は応答を型を決めて読み込み(`serde_json::Value` を経由しない)、大きな行を読んだあとは読み取りのバッファーを縮めます。JSON として読めなかった行を標準エラーに出すときは、先頭だけに切り詰めます。

## Rust

- `include_dlls: true` のとき、ワーカーに `metadataIndex` を送り、受け取った一覧を世代と一緒に覚えます。2 回目からは「変わっていない」が返るので、送り直しはありません。
- 照合と並べ替えは、ソースの宣言と DLL の宣言を合わせて、今の `Matcher` で行います。照合を C# にもう 1 つ書かないので、規則がずれません。`limit` と `...omitted` も、合わせた数で正しく出ます。
  当たった上位 `limit` 件のうち DLL のものだけ、`metadataDetails` で詳細を受け取って出力します。
- **`Matcher` の変更**: 今の `Matcher::score(&Symbol, bool)` と `KindFilter::accepts(SymbolKind)` は構文の層の `Symbol` を受け取るので、`name` と修飾名と種類を受け取る形に変えます。
  今の照合の道を変えるので、変更の前後で `include_dlls` なしの結果が一致することを、今のテストと E2E の期待値で確かめます。
- **`DLLS_FROM_SOURCE` の判定は Rust が行います**(どのフォルダを検索するかを知っているのは Rust のため)。検索するフォルダの asmdef の JSON の `name`(ファイル名ではない)を集め、ワーカーから受け取ったアセンブリの名前と、`Library/ScriptAssemblies` の下にあるかで照らし合わせます。
- DLL に当たったときは、ソースが 0 件でも `[NOTE:NO_MATCHES]` を付けません。
- **ワーカーが使えないとき**(読み込み中で `wait_for_ready_ms` を過ぎた、失敗、`--no-semantic`、Unity で csproj がない)は、ソースの結果だけを返し、`[WARN:DLLS_NOT_SEARCHED reason=...]` を付けます。`Degraded` のときは、検索を続けます。
- **時間切れ**: 一覧を受け取るまでの待ち時間は、今の `REQUEST_TIMEOUT`(30 秒)のままです。延ばしません。超えたら `[WARN:DLLS_NOT_SEARCHED reason=timeout]` を付け、ワーカーは一覧を作り続けます(次の要求で使う)。
  試作では 2 秒なので超えない見込みですが、超える構成が見つかったら、遅い原因を直します。
- 新しい見出し行(`DLLS_NOT_SEARCHED`、`DLLS_SKIPPED`、`DLLS_FROM_SOURCE`)は `docs/tools.md` に足します。`include_dlls` を付けないときは、ワーカーに何も送らず、出力は 1 文字も変えません(E2E の期待値で確かめる)。

## テスト

- **ワーカー(xUnit)**: テストの中で小さな DLL をコンパイルして(`CSharpCompilation.Emit`)参照させ、次を確かめます。
  - 出すもの・出さないもの(アクセサー、デリゲートのメソッド、internal の型の中の public の型、record、コンパイラーが作ったもの)
  - 入れ子の型、ジェネリック、拡張メソッド、プロパティ、イベント、演算子、変換演算子、インデクサー、コンストラクター、デストラクターの名前の対応(表)
  - 型の転送で、定義している側だけが出ること
  - **版の違う同じ名前のアセンブリを、2 つのプロジェクトがそれぞれ参照するとき、両方が出ること**(1 つのコンパイルにまとめると落ちる場面)
  - **名前と版が同じで、一方は定義、一方は転送だけの 2 つの DLL があるとき、定義している側の宣言が出ること**(DLL を先に 1 つに選ぶと消える場面)
  - 1 つのプロジェクトでは null、別のプロジェクトでは取れたパスを `DLLS_SKIPPED` に数えないこと
  - `DefineConstants` だけの変更とファイルの変更で世代が上がらず、DLL の更新日時が変わると上がること
  - ページに分けた `metadataIndex` と、世代が変わったあとの `metadataDetails`
  - シンボルが null になった参照の数
  - 参照の集まりが変わる読み直しで世代が上がり、ファイルの変更では上がらないこと。作っている途中の差し替えで古い一覧を返さないこと
- **Rust**: 名前の対応の表で、ソースと DLL の宣言が同じ問い合わせで同じように当たること。`include_dlls` の有無での出力、合わせた `limit` と `...omitted`、`NO_MATCHES` の規則、ワーカーが使えないときと時間切れの見出し行、世代での覚え直し。
- **E2E**: `worker_e2e` の fixture の csproj に、ワーカーの配布物の中の版が固定された DLL(`Microsoft.CodeAnalysis.dll`)を参照させ、その DLL にしかない名前を `include_dlls: true` で検索した結果を期待値に入れます(実行時の DLL の中身は .NET の版で変わるので使わない)。
  `include_dlls` を付けない今の呼び出しの期待値は変えません。Roslyn の版を上げると、この DLL の版の列が変わるので、期待値の書き直しが要ります(その旨を期待値のファイルの近くに書く)。

## 計測

CLAUDE.md の性能のルールに従い、実規模の Unity のプロジェクト(参照 DLL 約 430 個)と、.NET の公開のリポジトリで測り、PR に載せます。

- 一覧を作る時間、CPU、最大メモリ(作る途中で一時的に増える分)と、作り終えたあとのメモリ(ワーカーと Rust の両方)
- 一覧を Rust に送る時間と大きさ、そのときのワーカーと Rust の最大メモリ、その間のほかの要求の待ち時間
- 2 回目からの検索の時間(シードを固定して選んだ名前。結果を見てから外さない)
- 編集、スクリプトの追加、csproj の再生成、ブランチの切り替えのあとの時間(世代が変わるときと、変わらないとき)
- `include_dlls` を付けない検索の時間が変わらないこと
- 失敗、時間切れ、遅くなった場面も、すべて載せます

Unity の実規模の計測は開発者の Windows 実機で行います。測れていない PR には「Windows 実機での確認が必要」と書き、測るまでマージしません。

## PR

1 つの PR(ワーカー、Rust、`docs/tools.md`、README)にします。.NET 対応(`docs/dotnet-plan.md`)とは機能としては独立していますが、どちらも `WorkspaceHost` を変えるので、衝突を避けるために .NET 対応の B1 のあとに入れます。
.NET の読み込みが入ったあとは、.NET のプロジェクトの参照にも同じ仕組みで効きます。

## 入れないもの

- 逆コンパイル、メソッドの中身、IL
- DLL の中の宣言を起点にした `find_references`。ソースの中で DLL のシンボルを使っている位置を起点にすれば、今の `find_references` で検索できます
- XML ドキュメントのコメント
