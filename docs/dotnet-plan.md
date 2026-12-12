# .NET プロジェクト対応の計画

Unity プロジェクトに加えて、ふつうの .NET のプロジェクト(SDK 形式の csproj、`.sln` / `.slnx` / `.slnf`)でも使えるようにする計画です。
**Unity プロジェクトでの動きと結果(見出し行を含む)は変えません。**

[Phase 2 の計画](phase2-plan.md) では「標準 .NET 向けの `MSBuildWorkspace` は、対象を Unity に絞ったので作りません」と決めていました。この計画で、その決定を変えます。

## 方針

- **プロジェクトの種類は Rust が起動時に決め、ワーカーに渡す。** `Assets/` と `ProjectSettings/ProjectVersion.txt` があれば Unity、なければ .NET です(今の `workspace.rs` の `is_unity`)。
  入口(どのソリューション・プロジェクトを読むか)も Rust が決めて `initialize` で渡します。決める場所を 1 つにして、構文の層とワーカーの食い違いをなくします。
- **Unity の読み込みは今のまま。** csproj の XML を直接読み、`AdhocWorkspace` を組み立てます。.NET SDK がなくても動きます。
- **.NET は `MSBuildWorkspace` で読み込む。** SDK 形式の csproj には、ファイルの自動の取り込み、`Directory.Build.props`、条件、NuGet、ターゲットごとのシンボル、
  `obj/` に生成される暗黙の `using` など、XML を読むだけでは再現できないものが多く、自前で読むと結果が黙って欠けるためです。
- **リポジトリの MSBuild のコードを実行する。** `MSBuildWorkspace` は design-time build を行い、プロジェクトの評価と `Compile` までのターゲットを実行します(`dotnet build` と同じ扱い)。
  信頼していないリポジトリで MCP サーバーを起動すると、そのコードが動きます。README と getting-started に明記し、起動時に標準エラーに 1 行出します。
  第1層だけで動かす `--no-semantic` を足します(.NET でもワーカーを起動しない)。
  **決定: 既定で実行する。** このツールは Serena より軽く速い IDE を目指すので、IDE(Visual Studio、Rider、VS Code の C# 拡張)と同じく、開いたら design-time build を動かします。
  止めたい人は `--no-semantic` を付けます。IDE は開く前に信頼の確認(VS Code の Workspace Trust など)を出しますが、MCP サーバーは対話できないので、
  代わりに起動時の標準エラーの 1 行と、README・getting-started の注意で知らせます(C2b)。
- **design-time build は `obj/` を書く。** `GlobalUsings.g.cs`、`AssemblyInfo.cs`、`*.AssemblyReference.cache` などです。restore はしませんが、`obj/` を書かないわけではありません。
  IDE のビルドと同時に走ると、同じファイルを書き合うことがあります。文書に書きます。
- **design-time build が止まっても抜け出せる。** リポジトリの target が止まる(入力待ちの `Exec`、ネットワーク待ちなど)と、読み込みが終わりません。
  新しい読み込み(csproj が変わって届く `reload`)が来たら、前の読み込みを取り消します(IDE でプロジェクトを開き直すのと同じ)。時間切れは設けません。
  始まったビルドの途中では BuildHost が取り消しを受け付けないので、ワーカーは待つのをやめて先に進みます。止まった BuildHost とその子は、target が終わるまで残ります。
  **C2b で確かめたこと**: design-time build の途中でワーカーが止められると(MCP サーバーを強制終了したときなど)、BuildHost は親がいなくなったあとも残ります(Windows で 10 分以上残った)。
  読み込みが終わったあとに止めたときは残りませんでした。
  **直したこと**: ワーカーが終わるときに、BuildHost とその子を止めます。Windows では、ワーカーが起動の最初に自分を Job Object(最後のハンドルが閉じたら中のプロセスをすべて止める)に入れ、子はそれを受け継ぎます。強制終了されたときも止まります。
  macOS では、標準入力が閉じて終わるときに子のプロセスの木を止めます。macOS でワーカーが強制終了(SIGKILL)されたときは止められません(Rust は標準入力を閉じて終わらせるので、ふつうはこちらを通る)。
  読み直しで前の読み込みを取り消したときは、ワーカーが動いているあいだ BuildHost が残ります。そのあいだ、取り消した側のビルドと新しいビルドが、同じ `obj/` を同時に書くことがあります。
- **SDK の解決でネットワークに出ることがある。** `Sdk="Name/1.0"` のような NuGet の SDK は、design-time build のときに NuGet から取ってきます(IDE と同じ)。README に書きます(C2b)。

### 試作で確かめたこと(スクラッチパッド、Windows、.NET SDK 10.0.404、Roslyn 5.12.0)

`Microsoft.CodeAnalysis.Workspaces.MSBuild` 5.12.0 で次を開きました。

| 対象 | 開く時間 | プロジェクト | コンパイルエラー | メモリ |
| :--- | ---: | ---: | ---: | ---: |
| 小さな `.slnx`(2 プロジェクト、片方は `net8.0;net10.0`、`Directory.Build.props` あり) | 1.5〜2.2 秒 | 3 | 0 | 156 MB |
| このリポジトリの `CSharpMcp.Worker.Tests.csproj`(ワーカーを参照) | 2.7 秒 | 2 | 0 | 187 MB |

- `Microsoft.Build.Locator` は不要です。登録しなくても開けました。BuildHost(別プロセス)が SDK を自分で見つけます(ソリューションのフォルダを基準に `global.json` に従う)。
- 複数のターゲットを持つプロジェクトは、ターゲットごとに別のプロジェクト(`Lib(net8.0)`、`Lib(net10.0)`)になり、同じファイルが両方に入ります。
- `obj/` に生成された `GlobalUsings.g.cs` などもプロジェクトに入ります。`Directory.Build.props` の `DefineConstants` と、`NET8_0` などのシンボルも入ります。
- **複数ターゲットでは、階層をたどる API がほかのターゲットに広がらない。** `Lib(net8.0)` の `Base.Run` から `FindOverridesAsync` を呼ぶと、
  `net10.0` 側だけを参照する `App` の `Derived.Run` が返りません(`net10.0` 側から呼ぶと返る)。`FindReferencesAsync` は両方に広がります。
- Shift_JIS のファイルは、`MSBuildWorkspace` では正しく読めます。ワーカーの `ReadText`(UTF-8 に固定)とは読み方が違います。
- **restore していないと、黙って欠ける。** `net8.0` 側の参照 DLL が 0 個になり、コンパイルエラーが 35 件出ましたが、`WorkspaceFailed` の知らせは 0 件でした。
  `obj/` の場所は `CompilationOutputInfo.AssemblyPath`(`obj/Debug/net8.0/Lib.dll`)から分かります。restore していない状態でも、design-time build は `obj/Debug` を作りました。

## 種類で変わるもの

| もの | Unity(今のまま) | .NET |
| :--- | :--- | :--- |
| 読み込み(ワーカー) | ルート直下の csproj を XML で読む | Rust が決めた入口を `MSBuildWorkspace` で開く |
| 入口 | ルート直下の `*.csproj`(`--solution` は構文の層の `#if` だけに使い、ワーカーには渡さない。今のまま) | 下の「入口」 |
| 構文の層の `#if` のシンボル | 今のまま。ワーカーからは受け取らない | 下の「構文の層」 |
| 検索するフォルダ | ルート(除外あり)と `Library/PackageCache` | ルート(除外あり)だけ |
| 除外するフォルダ | 今の `EXCLUDED_DIRS`、`.` で始まる名前、`~` で終わる名前 | bin、obj、.git、.vs、.idea、node_modules、`.` で始まる名前。Unity 用の名前(Library、Temp、Logs、UserSettings、Builds、`~`)は外す |
| 並び順 | `Assets/`、`Packages/`、`Library/PackageCache/`、その他 | パスの順 |
| 書き込める場所の既定 | `Assets/`(`ALWAYS_DENIED` はルート直下だけ。今のまま) | ルート全体。ただし除外するフォルダは、どの深さでも書き込めない |
| 監視 | 今のまま | 下の「監視」 |
| csproj にない新しい .cs | asmdef、Editor フォルダ、Assembly-CSharp に暫定で入れる | 下の「ファイルの追加と削除」 |
| `[NOTE:UNITY_IMPLICIT_REF]` | 出す | 出さない |

除外の名前は、`tools.rs` の `collect_files`、`watch.rs` の `classify`、`workspace.rs` の csproj の探索、`paths.rs` の `ALWAYS_DENIED` の 4 か所で、種類ごとの一覧を使うようにします。
`watch.rs` は、ワーカーがあるときだけ動くので、.NET でワーカーを有効にする C2b で変えます。.NET の csproj の探索は `dotnet.rs` にあります。
.NET のルートの中にある Unity のプロジェクト(`Assets/` と `ProjectSettings/ProjectVersion.txt` があるフォルダ)の下では、検索にも Unity の除外(`Library/`、`Temp/` など)を当てます(C1)。
ツールの説明(`server.rs`、AI が読む)は Unity 向けの書き方のままです。D で .NET の違いも書きます。

## 入口(.NET)

Rust が次の順で決めます。

1. `--solution` で指定したもの(`.sln`、`.slnx`、`.slnf`、`.csproj`)
2. ルート直下のソリューション。1 つならそれ。`.sln` と `.slnx` が同じ名前で並んでいれば `.slnx`。名前の違うものが複数あれば、名前順で最初のものを使い、見出し行で知らせる
3. ソリューションがなければ、除外するフォルダを飛ばして見つけた全 `*.csproj`(深さの制限なし)。このときは、その旨を見出し行で知らせる

Rust は `.sln`、`.slnx`、`.slnf` の中のプロジェクトのパスを読みます(構文の層の推測に使う)。
全 csproj に落ちたとき、中にある Unity のプロジェクト(`Assets/` と `ProjectSettings/` を持つフォルダ)の csproj は読み込みから外し、警告を出します。
2 と 3 の見出し行は、`find_references` の応答には毎回、ほかの応答には最初の 1 回だけ付けます(C1 で `[WARN:SOLUTION_CHOSEN]` と `[NOTE:NO_SOLUTION]` に決めた)。
2 で探すのは `.sln` と `.slnx` だけです。`.slnf` はソリューションの絞り込みなので、`--solution` で指定したときだけ使います(C1 で決定)。

## ワーカー(.NET)

### 読み込み

- `MSBuildWorkspace` で開き、失敗の知らせは `RegisterWorkspaceFailedHandler` で受けます(`WorkspaceFailed` イベントは `[Obsolete]` で、ワーカーは警告をエラーにしているため使えない)。
- **.NET SDK がないとき**: BuildHost の失敗として届きます。読み込みを `failed` にし、理由(SDK が見つからない、`global.json` の版がない)を `message` に入れます。構文の層はそのまま動きます。
- **restore していないとき**: 知らせが来ないので、自分で調べます。プロジェクトごとに、`CompilationOutputInfo.AssemblyPath` から上にたどって `obj/` のフォルダを見つけ、
  `project.assets.json` があるかを見ます。ない、または参照 DLL が 0 個のプロジェクトがあれば `degraded` にし、`dotnet restore` を勧める理由を `message` と、.NET のときだけ見出し行に入れます。
  `obj/` のフォルダを見つけられなければ「restore の状態が分からない」と知らせます。自分では restore しません(ネットワークから取得し、ファイルを書くため)。
  調べるのは、SDK 形式か `PackageReference` を使うプロジェクトだけです(`packages.config` のプロジェクトには、もともと `project.assets.json` がない)。
  macOS では、SDK 形式でない csproj は読めない(net472 の BuildHost が要る)ので、読めなかったプロジェクトの名前を `degraded` の理由に入れます。
  restore のあとにパッケージを足し、`project.assets.json` が古いままの状態は、この検出では見つかりません。既知の漏れとして文書に書きます。
  `IntermediateOutputPath` だけを `MSBuildProjectExtensionsPath`(`project.assets.json` の場所)と別の場所に移した構成では、restore 済みでも `degraded` になります(B1 は `obj/Debug/net8.0/` から 5 階層上までしか探さない)。これも既知の漏れです。
- SDK がなくて `failed` になったあとに SDK を入れても、読み直しのきっかけはありません。サーバーの起動し直しが要ることを文書に書きます。
- **BuildHost の注意**: 種類ごとに 1 つの BuildHost を使い回すので、フォルダごとに `global.json` の版が違う構成では、最初のプロジェクトの SDK が全体に使われます。文書に書きます。
  macOS で GUI から起動した MCP クライアントは PATH に `dotnet` がないことがあります。BuildHost の起動に PATH を使うかを実装で確かめ、使うなら失敗の理由に「`dotnet` が見つからない」を出し、文書に書きます。
- **読み込む構成は Debug だけ**です。`#if !DEBUG` の中は検索に出ません。文書に書き、`find_references` の結果に `#if` で無効な部分があるファイルが含まれるときは、構文の層と同じ `[NOTE:PREPROCESSOR]` で知らせます。
- **文字コード**: `MSBuildWorkspace` が読んだ本文と、ワーカーがあとで読み直す本文(ファイルの変更)の読み方をそろえます。
  規則を自前で書かず、`MSBuildWorkspace` が読むのと同じ公開の `FileTextLoader(path, defaultEncoding: null)` で読み直します
  (ワーカーは `InvariantGlobalization=true` なので、自前でカルチャから既定のコードページを取るとずれるおそれがある)。Unity の読み方(UTF-8 に固定)は変えません。
  csproj で `<CodePage>` を指定したプロジェクトは、`MSBuildWorkspace` がその文字コードで読みますが、読み直しは `defaultEncoding: null` なので、BOM も UTF-8 でもないファイルでは読み方が変わります。既知の漏れとして文書に書きます。
  OS の既定のコードページは OS や言語の設定で変わる(日本語の Windows は 932、英語の Windows は 1252)ので、同じリポジトリでも PC によって読み方が変わります。文書に書きます。
  macOS で既定の読み方が Latin-1 になると、Shift_JIS の 2 バイト目の 0x85 が改行(NEL)として扱われ、行番号が Rust とずれるおそれがあります。macOS で 1 回確かめます。
- **位置**: Rust は UTF-8 として正しくないバイトを 1 バイトずつ数えるので、Shift_JIS のファイルでは Rust の列とワーカーの列がずれます。
  .NET では、Rust が `findReferences` に行と列のほかに、ファイル先頭からのバイト位置も入れ、ワーカーはバイト位置を使います。
  ワーカーは生のバイトの先頭からそこまでを、上と同じ読み方(BOM は飛ばす)で文字に直し、位置を決めます。
  Unity では今のまま(行と列)です。
  **結果の列も同じ理由でずれます**(ワーカーの列は自分が読んだ本文の UTF-16 の数で、Rust はバイトで数える)。
  **決定(C2a)**: 直しません。Rust は結果の列を表示せず、並べ替え(同じ行の中の順)にだけ使うので、ずれても出力は変わりません。行はそろっています。

### 複数のターゲット

- **起点**: 起点の位置のファイルを含むすべてのプロジェクトの文書(`GetLinkedDocumentIds`)で、それぞれシンボルを探し、見つかったものをすべて起点にします。
  `#if` で一部のターゲットにしかないシンボルも、これで見つかります。
- **ターゲットの並び**: csproj の XML の `TargetFrameworks` に書かれた順にします(`MSBuildWorkspace` からは順を読めない見込み)。値が props の中にあって csproj から読めないときは、名前順にします。
  推測の段階(Rust)でも同じ規則を使います。この並びを使うのは、`projects` 通知(B3b)と構文の層の `#if` の評価(C1、C2)です。
  参照検索の結果のシンボルの表示は、起点のうち `MSBuildWorkspace` のプロジェクトの順で最初のものを使います(ターゲットごとに位置が別のシンボルになるときだけ違いが出る)。
- **関連するシンボル**(`RelatedSymbolsAsync`)と実装・派生の検索(`FindImplementationsAsync`)は、起点のシンボルそれぞれについて求めて合わせます。
  参照の検索は、もともと別のターゲットにも広がります。`FindByNameAsync` は合わせた関連するシンボルで 1 回だけ、`FindReferencesAsync` は起点のうちキー(ドキュメントの ID)の違うものごとに 1 回行います
  (ターゲットごとにオーバーロードの解決が違うと、同じ位置が別のシンボルになるため)。
- **結果**: 同じ位置の結果は 1 つにまとめます。`#if` でターゲットごとに違うコードは、どれかのターゲットで使われていれば出します。
- この変更は `ReferenceFinder`(Unity と共通)に入りますが、すべての文書を起点にするのは .NET だけです。
  Unity でも、Unity の設定で "Player projects" の csproj を作ると、同じファイルが `Assembly-CSharp` と `Assembly-CSharp.Player` などの両方に入ります。
  そこで全部を起点にすると Unity の結果が変わる(`#if !UNITY_EDITOR` の中のシンボルが起点になる、など)ので、Unity は今までどおり最初の文書だけを使います。
  Unity でも全部を起点にするかは、Player projects ありの実規模の構成で比べてから決めます。
  Player projects なしの実規模の Unity の構成で、変更前後の結果が一致することを確かめます。

### 結果に含めるもの

- ルートの外の文書(`../Shared/Shared.csproj` など)への参照は、今は黙って捨てています。.NET では捨てた件数を数え、`[WARN:OUTSIDE_ROOT count=N]` で知らせます。
- `obj/` の下の生成ファイル(`GlobalUsings.g.cs`、`*.g.cs`)の中の参照は、結果から外し、外した件数を `[NOTE:GENERATED_EXCLUDED count=N]` で知らせます(構文の層と同じく、生成物は検索しない)。
  `obj/` の下かは、ルートからのパスのどこかに `obj` という名前のフォルダがあるかで決めます(構文の層の除外と同じ規則)。
- 件数は、ワーカーが `findReferences` の結果の `outsideRoot` と `generatedExcluded` に入れます(B2)。同じ位置は 1 つに数えます(ターゲットが複数でも 1 回)。
  `outsideRoot` は Unity でも数えますが、見出し行を付けるのは .NET だけです(C2a)。`generatedExcluded` は .NET だけで、Unity では外さず 0 のままです。
- ソースジェネレーターの出力の中の参照、XAML や Razor からの参照は返りません。ソースジェネレーターの出力はプロジェクトのドキュメントではないので、ルートの外の件数にも数えません。
  プロジェクトにソースジェネレーターの出力、`.xaml`、`.razor`、`.cshtml` があるときは、
  `find_references` の結果に `[NOTE:NOT_SEARCHED kinds=...]` を付けて知らせます(`docs/tools.md` に足す)。
  .NET の SDK はどのプロジェクトにも標準のソースジェネレーター(正規表現、JSON など)を入れるので、「ジェネレーターがある」ではなく「出力がある」で決めます。
  ファイルを探すのは、読み込んだときに csproj のフォルダの下の .cs を調べるのと同じ時に行います(B3a)。
  ワーカーは種類を `findReferences` の結果の `notSearched`(`generators`、`xaml`、`razor`、`cshtml` の順。なければ欄がない)に入れます。
  ジェネレーターの出力は、読み込みのあとに裏でジェネレーターを動かして調べます(プロジェクトを並列に、見つかったら止める。読み直したら取り消す)。
  調べ終わっていない間の `findReferences` は、待たずに `generators` を入れます(全プロジェクトのコンパイルを待たせない。知らせすぎる側に倒す)。
  `.axaml`(Avalonia)も `xaml` として数えます。
  調べるのは読み込んだ時点だけで、編集で出力ができた・なくなったことは次の読み直しまで反映しません(既知の漏れとして文書に書く)。
- Unity の、ルートの外のローカルパッケージ(`file:../`)への参照を黙って捨てる動きは、CLAUDE.md の「不完全な結果は見出し行で知らせる」に反します。
  .NET の `[WARN:OUTSIDE_ROOT]` を Unity にも付けると Unity の出力が変わるので、付けるかは利用者の判断を待ちます(「決めていないこと」)。それまでは今のままです。

### 読み直し

- **検索を止めない。** 全体の読み直しは、変更の列(`_changes`)の外で新しい `Solution` を組み立てます。その間、状態は `ready` のままで、前の中身で検索に答えます。
- **組み立て中の変更で読み直しを求めない**: 組み立て中に、既定でないプロジェクトへのファイルの追加が届いても、読み直しを求めません(進んでいる組み立てを取り消してやり直さない)。
  入るかどうかは、差し替えたあとの当て直しで、新しいプロジェクトに照らして決めます。読み込めなかったときは当て直しません。
- **読み直しが例外で終わったとき**は、前の中身のまま `degraded` を送ります。
- **差し替え**: 組み上がったら、変更の列の中で差し替えます(`FilesChanged` との順番を守るため)。組み立ての間に届いたファイルの変更は、前の中身にもすぐ当て(検索が古くならないように)、
  パスで記録しておき、差し替えたあとにディスクから読み直して当て直します。
- **次の読み直しが来たら、組み立て中のものは取り消します**(B3b で決定)。止まった target(「方針」の design-time build が止まる場面)から抜け出すためです。
  組み上がったものを差し替えてから次を始める案は、組み立てが止まっていると次が始まらないので採りませんでした。
  読み直しが続くと差し替わらない間がありますが、その間も検索は前の中身(ファイルの変更は当たっている)で答え、`reloading` で知らせます。
- **古いかもしれないことを知らせる**: 組み立て中の読み直しがある間、ワーカーは `findReferences` の結果に `reloading: true` を入れます(ない間は欄がない)。
  Rust は .NET のときだけ見出し行 `[NOTE:RELOADING]` を付けます(`docs/tools.md` に足す)。
  反映していない変更の数(`pending`)は、ファイルの変更は前の中身にも当たっていて数える意味がないので、入れません(B3b で決定)。
- **状態**: .NET の読み直しの間は `loading` を送らず、`ready` のままにします。差し替えたら `projects` と `status` を送ります。最初の読み込みは今のまま(`loading` を送り、検索は読み込みを待つ)です。
- 差し替えたら、古い `MSBuildWorkspace` を破棄します。読み直しの間は古いものと新しいものの両方がメモリにあるので、最大メモリを計測に入れます。
- Unity の読み直しは今のまま(列の中で行う)です。
- **きっかけ**: 入口、どの深さの csproj、`*.props`、`*.targets`、`Directory.Packages.props`、`global.json`、`NuGet.config`、`packages.lock.json`、
  各プロジェクトの `project.assets.json`(ワーカーが読み込んだあとにパスを Rust に送る)の変更です。
- **連鎖しない**: 読み直しで design-time build が `obj/` を書いても、`obj/` の中は(`project.assets.json` を除き)きっかけにしないので、読み直しが連鎖しません。テストで確かめます。
- Unity で入れた「形が同じなら差分だけ読み直す」(#16)は、.NET では使いません。

### ファイルの追加と削除

- **削除**: 今の `FilesChanged` と同じく、ドキュメントから外すだけです。これで正確です。読み直しはしません。
- **追加**: 読み込んだ時点で、プロジェクトごとに「ドキュメントの一覧(除外するフォルダの下のものを除く)」と「csproj のフォルダの下の全 .cs(除外するフォルダを除く)」を比べ、
  一致するか(既定の取り込みのままか)を覚えておきます。ドキュメントが 1 つでも csproj のフォルダの外にあるプロジェクト(`../Shared/**/*.cs` など)は「一致しない」にします。
  - 足されたファイルを含むフォルダの csproj のプロジェクト(入れ子なら親も、ターゲットが複数なら全部)が、すべて「一致する」なら、それらすべてに入れます。これで正確です。
  - 1 つでも「一致しない」ものがあれば、全体を読み直します。読み直しを待つ間も、一致するプロジェクトには暫定で入れておき、`reloading`(見出し行 `[NOTE:RELOADING]`)で知らせます。
  - どの csproj のフォルダにも入らないファイルは、フォルダの外を取り込むプロジェクトがあれば読み直し、なければ無視します。
  - 除外するフォルダ(bin、obj、node_modules、`.` で始まる名前)の下のファイルは、どの深さでも無視します(構文の層と同じ)。
    SDK の既定の取り込みが外すのはプロジェクト自身の bin/ と obj/ だけなので、`src/bin/` のようなフォルダのファイルは、MSBuild は入れても、ここでは入れません。
  - 読み直しはワーカーが自分で始めます(`reload` が届いたときと同じ。検索は止めない)。
- **変更**: 今の `FilesChanged` と同じです。
- **全 .cs は読み込みの前に歩く**: MSBuild が glob を評価したあとにできたファイルを、外してあるファイルと取り違えないよう、ルートの下の .cs は読み込みを始める前に 1 回歩いて覚えます。
  読み込みの間にできたファイルは、比べる対象にも外してあるファイルにも入れず、変更が届いたら新しいファイルとして扱います。
- **外してあるファイル**: 読み込んだときに「csproj のフォルダの下にあるが、ドキュメントに入っていない .cs」(`Compile Remove` で外したものなど)を覚えておき、その変更は無視します。
  フォルダの外を取り込むプロジェクトがあるときは、ルートの下のどのプロジェクトにも入っていない .cs も覚えます(保存するたびに読み直さないように)。
  読み直しは、本当に新しいパスが足されたときだけにします(外したファイルを保存するたびに全体を読み直さないように)。

### Rust 側との約束

- `initialize` に `kind`(`unity` / `dotnet`)と、.NET では入口のパスの配列 `entries` を足します。`kind` がない `initialize` は Unity として扱います。
  `entries` はソリューション 1 つ、または csproj のいくつか(上の「入口」の 3)です。ソリューションをほかと一緒に渡すと `InvalidParams` です。
  例: `{"root":"/path/to/repo","kind":"dotnet","entries":["App.slnx"]}`
- `findReferences` には、.NET では `byteOffset`(ファイル先頭からのバイト位置)も入れます。あればワーカーは行と列ではなくこちらを使います(上の「位置」)。
  文字の途中を指すと `InvalidParams` です。ディスクの中身が、ワーカーが読んだ本文と違う(保存した直後で、`filesChanged` がまだ届いていない)ときは、
  別のシンボルを答えないよう `RequestFailed` で断ります。
  **決定(C2a)**: Rust は、断りの理由が「読んだあとにディスクが変わった」なら、そのファイルの `filesChanged` を送ってから 1 回だけ聞き直します(ワーカーは届いた変更を当ててから答えるので、待たずに聞き直せる)。
  逆の順番(Rust がバイト位置を出したあとに保存され、その変更が先にワーカーに届いた)は見分けられません。中身のハッシュを送って照らし合わせるのは入れません(C2a で決定)。
  Rust はバイト位置を出す直前にファイルを読むので、この隙間はファイルを読んでから要求を送るまでの短い間だけで、そこで保存されると古い位置のシンボルを答えることがあります(既知の漏れとして文書に書く)。
- ワーカーは `initialize` の結果に、対応する種類の一覧 `kinds`(`["unity","dotnet"]`)を入れます。合わなければ(新しいサーバーと古いワーカー)、Rust は読み込みを失敗させ、理由を知らせます。
  古いワーカーは `kind` を見ずに Unity として読み込みを続けるので、Rust はそのワーカーを止め、あとから届く `status` でも失敗のままにします(C2a)。
- .NET では、読み込みが終わるたびに、新しい通知 `projects` を `status` より先に送ります。Unity では送りません。
  例: `{"method":"projects","params":{"projects":[{"name":"Lib(net8.0)","csproj":"Lib/Lib.csproj","target":"net8.0","targetOrder":0,"symbols":["DEBUG","NET8_0",...],"documents":["Lib/Base.cs",...],"assets":"Lib/obj/project.assets.json"}]}}`
  - 1 件は Roslyn のプロジェクト 1 つ(ターゲットが複数の csproj はターゲットごと)。`target` はターゲットが 1 つなら欄がない(`csproj`、`assets` も、ないときは欄がない)、`targetOrder` は同じ csproj の中での順番(上の「ターゲットの並び」)
  - パスはルートの下ならルートからの相対(区切りは /)、外なら絶対パス。`documents` はルートの下のものだけで、除外するフォルダの下の生成物は入れない
  - 大きなソリューションでは数 MB になりえます。読み直しのたびに全体を送り直します(差分にはしない)。

## 構文の層(Rust、.NET)

- **`#if` のシンボルの世代**: `Context.workspace` を差し替えられるようにし(`RwLock<Arc<Workspace>>`)、世代の番号を持たせます。
  `FileCache` の各項目に、解析したときの世代を持たせ、世代が違えば解析し直します。差し替えたら `warm_up` をもう一度回します。
- **推測の段階**: ワーカーから `projects` が届くまでは、SDK 形式の csproj から推測します(`TargetFramework(s)` から `NET8_0` などを作り、`DefineConstants`、`DEBUG`、`TRACE` を足す)。
  ファイルとプロジェクトの対応は、csproj のフォルダの下の .cs をそのプロジェクトのものとします。`Directory.Build.props` や条件は見ないので、外れることがあります。
  その間は、`#if` を評価したファイルを含む応答のたびに、見出し行 `[WARN:SYMBOLS_GUESSED]` を付けます(`docs/tools.md` に足す)。
  付けるのは、`#if` のあるファイルの宣言を返す `get_outline`、`get_symbol_body`、`search_symbols` です。`search_pattern` は本文をそのまま照合するので付けません(C1)。
  どの csproj のフォルダにも入らないファイルは、推測の段階でもシンボルなしで評価します(`SYMBOLS_GUESSED` の `note` に書く)。`[NOTE:NOT_IN_PROJECT]` は C2a で足しました。
  SDK 形式でない csproj(`TargetFrameworkVersion`)からは、ターゲットのシンボルを作りません(暗黙のシンボルは Microsoft.NET.Sdk のターゲットが作るもので、古い形式では立たない)。
  ソリューションの名前順は、拡張子を除いた名前を大文字小文字を区別せずに比べます。
  ターゲットのシンボル(`NET8_0`、`NET5_0_OR_GREATER` など)は SDK の規則で作ります。OS 付きのターゲット(`net8.0-windows`)は OS の名前(`WINDOWS`)だけを立て、版のシンボルは作りません。
  推測の段階で返したアンカーが、`projects` のあとに変わることがあります(`ANCHOR_NOT_FOUND`)。その旨も文書に書きます。
- **確定後**: `projects` のシンボルを使います。ターゲットが複数のファイルは、`TargetFrameworks` の順で最初のターゲットのシンボルで評価し、`[NOTE:FIRST_TARGET target=net8.0]` を付けます。
- **`projects` にないファイル**: まず推測の段階と同じフォルダの規則(csproj のフォルダの下ならそのプロジェクト)を当てます(ワーカーが暫定で入れた新しいファイルを、Rust は次の `projects` まで知らないため)。
  どの csproj のフォルダにも入らないとき、またはワーカーが外したと分かっているとき(`Compile Remove`)だけ、シンボルなしで評価し、`[NOTE:NOT_IN_PROJECT]` を付けます。
- **世代の取り方**: 解析に使うシンボルと、キャッシュに記録する世代は、同じ `Arc<Workspace>` から取ります(差し替えの途中で、古いシンボルに新しい世代が付かないように)。
  世代は、シンボルとファイルの対応が変わったときだけ上げます(読み直しのたびに全ファイルを解析し直さないように)。
- **当てる時(C2a で決定)**: ワーカーとの接続が、届いた `projects` を読み取りのタスクの中で置き(続く `status` より先)、Rust は Workspace を読むたびに新しいものがあれば当てます。
  裏のタスクを使わないので、`ready` を見たあとの応答には必ず反映されます。
  外されたもの(`Compile Remove`)は、読み込みを始める直前(`initialize` / `reload` を送る前)に覚えたルートの .cs のうち、csproj のフォルダの下にあるのにどのプロジェクトにもないファイルです。
  読み込みの途中に作られたファイルは、ワーカーの `projects` にまだないので、外されたものにはせず、フォルダの規則で評価します(C2a のレビューで決定)。
  ワーカーが自分で始めた読み直し(B3a)では基準を取り直さないので、そのあとに作られて外されたファイルは、フォルダの規則で評価されます(既知の漏れ)。
- **別の csproj にも入るファイル**(リンクしたファイル)は、最初の csproj のシンボルで評価し、`[NOTE:FIRST_TARGET target=<その csproj の最初のプロジェクト>]` を付けます。
- `[NOTE:NOT_IN_PROJECT]` はファイルごとに 1 行です(件数でまとめるかは、使われ方を見て決める)。
  差し替えたあとに `warm_up` を回し直すのはやめました(次の `search_symbols` が並列に解析し直すので、待ち時間は同じ)。
- **読み込みに失敗したとき**(SDK がない、`--no-semantic`): 推測のまま動き、`[WARN:SYMBOLS_GUESSED]` を付け続けます。

## 監視(Rust、.NET)

- ルートを再帰的に監視し、除外するフォルダの中の変更は捨てます。例外は、ワーカーから受け取った `project.assets.json` のパスです。
- 読み直しのきっかけは、上の「読み直し」の一覧です。
- **取りこぼしの安全網**: Windows では、監視のバッファがあふれても通知されないことがあります(`dotnet build` 中など)。
  - 基準: Rust は `initialize` と `reload` を送る直前にファイルを歩き、.cs と読み直しのきっかけになるファイルの更新日時と大きさを覚えます(早めに取るので、外れても余分に送るほうに外れる)。
  - 監視が送った変更でも、基準を更新します(同じ変更を 2 回送らないように)。
  - `find_references` の前に、もう一度歩いて基準と比べます。変わった・増えた・消えた .cs は `filesChanged` で、読み直しのきっかけになるファイルが変わっていれば `reload` で送り、基準を更新します。
  - `find_references` は今ファイルを歩かないので、この時間を計測に入れます。
  - **Unity では無効**から始めます(Unity の動きを変えない)。Unity で有効にするかは、計測を見て別に決めます。
  - `project.assets.json` のパスは読み込んだあとにワーカーから受け取るので、最初の基準には入りません。
    前の基準にないものは、基準を取った時刻より前に書かれていれば変わっていないとみなします(restore で書き直されたものだけを読み直しのきっかけにする。C2b で決定)。
- **取りこぼしの通知**(監視のバッファあふれ、macOS の rescan)を受けたら、.NET では読み直さずに歩いて基準と比べます(読み直しは design-time build で重い。C2b のレビューで決定)。
- 監視と安全網が同じ変更で `reload` を 2 回送ることがあります(きっかけのファイルを書いた直後の `find_references`)。結果は変わりません(既知の無駄)。
- **ソリューションのきっかけ**: 入口だけでなく、ルートの下のどの `.sln` / `.slnx` / `.slnf` の変更でも読み直します(入口は起動したときに決めるので、余分に読み直すだけで結果は変わらない)。
- ルートの下の Unity のプロジェクトの `Library/` などの変更は、監視でも見ません(歩くときと同じ)。

## 書き込める場所(.NET)

- 既定はルート全体です。除外するフォルダは、どの深さでも書き込めません。`edit_symbol` はすでにある .cs しか書き換えないので、`.env` などが書き換えられることはありません。
- `obj/` の外の生成ファイル(`*.Designer.cs`、`*.g.cs`)を書き換えると、次の生成で上書きされます。書き換えの結果に注意を付けます。
- Unity の規則(`Assets/` が既定、`ALWAYS_DENIED` はルート直下だけ)は変えません。

## テスト

- **fixture**: `tests/fixtures/DotnetProbeProject`。テストは fixture を一時フォルダに複製し、複製した先で `dotnet restore` してから使います
  (design-time build が `obj/` を書くので並列のテストが書き合わないように。`project.assets.json` には絶対パスが入るので、別の場所で restore したものは使わない)。
  パッケージを使わず、8.0 と 10.0 のパックが入っていれば、restore にネットワークは要りません。
  .NET 8 の SDK やパックがない開発機では、最初の restore で nuget.org から `Microsoft.NETCore.App.Ref` 8.0 を取りに行きます(2 回目からは NuGet のキャッシュを使う)。
  fixture の `bin/` と `obj/` は `.gitignore` に入れます(ダミーの .cs を置く `bin/`、`obj/` は、テストが複製先に作る)。`.slnx`(と同じ名前の `.sln`)、プロジェクト 3 つ。
  - `Lib`(`net8.0;net10.0`、`#if NET10_0_OR_GREATER`、`Directory.Build.props` の define、`ImplicitUsings`、`Base`)
  - `App`(`net10.0`、`Lib` を参照、`Derived : Base`)
  - `Tools`(`Compile Remove` で外したファイルを持つ)
  - Shift_JIS のファイル 1 つ、`bin/`、`obj/` の下のダミーの .cs(検索に出ないこと)
  - NuGet のパッケージは使いません。
- **CI**: `setup-dotnet` に `8.0.x` と `10.0.x` を入れます(`net8.0` の restore でターゲットのパックを取りに行かないように)。
- **ワーカー(xUnit)**:
  - 読み込み(プロジェクト、シンボル、生成ファイル)
  - 複数ターゲット: `Lib(net8.0)` の位置から `Base.Run` を探して、`App` の `Derived.Run` と呼び出しが出ること(試作で漏れを確認した場面)。同じ位置の重複がまとまること。`#if` の中の起点
  - ファイルの追加(既定の取り込みのプロジェクトは差分、`Compile Remove` のあるプロジェクトは読み直し)、削除、変更のあとの中身が、新しく読み込んだものと一致すること
  - 読み直しの最中も検索が近似に落ちず、前の中身で答え、`reloading` が付くこと。差し替えの前の変更が失われないこと。取り消した読み直しは前の中身を残し、`reloading` が消えること
  - 入れ子のプロジェクト(親の既定の取り込みに子のフォルダのファイルが入る)へのファイルの追加
  - 読み直しで `obj/` が書かれても、次の読み直しが連鎖しないこと
  - restore していない(fixture を `obj/` なしで一時フォルダに複製)と `degraded` と理由が出ること
  - SDK がない(存在しない版を `rollForward: disable` で固定した `global.json`)と `failed` と理由が出ること
  - ワーカーを読み込みの途中で止めたとき、BuildHost のプロセスが残らないこと。残るなら、Windows は Job Object、macOS はプロセスグループで、まとめて止めるようにする
    (B1 で Windows で確かめた: 途中で止めても BuildHost は残らず、読み込みが終われば BuildHost は自分で終わる。macOS は未確認)
  - Shift_JIS のファイルで、バイト位置からの起点と、ファイルの変更のあとの本文が正しいこと
  - restore していない検出(`project.assets.json` がない、参照 DLL が 0 個)
  - ルートの外のプロジェクトへの参照の件数、生成ファイルの除外の件数
- **Rust**: 種類の判定、入口の決め方(`.sln` と `.slnx` が並ぶ場合、複数、なし)、`.slnx` / `.sln` / `.slnf` の読み取り、除外の名前、書き込める場所(どの深さの `bin/`、`obj/` も拒否)、
  監視の分類、`#if` のシンボルの推測、世代での解析し直し、`[WARN:SYMBOLS_GUESSED]` の付き方、古いワーカーとの組み合わせでの失敗。
- **E2E**: `worker_e2e` に .NET の fixture での `find_references` を足します。
- **Unity が変わらないこと**: 今のテストがすべて通ること。Unity の fixture で、`find_references` などの出力が見出し行まで変わらないことを CI で確かめるテストを先に足します。
  `ReferenceFinder` を変える PR と、Unity と共通の部分(監視、`initialize`、除外)を変える PR では、実規模の Unity の構成で変更前後の結果が一致することも確かめます。
  起動直後だけでなく、編集、ファイルの追加、csproj の再生成のあとも比べます。

## 計測

CLAUDE.md の性能のルールに従い、.NET では次を測って PR に載せます。

- 数千ファイルの公開のリポジトリ(シードを固定して選んだシンボル。結果を見てから外さない)。単一ターゲットのものと、4〜5 ターゲットのもの(ワークロードがない構成を含む)
- 起動から最初の正確な結果までの時間、CPU、メモリ。`FindByNameAsync` の時間がターゲットの数でどう増えるか
- .cs の追加・編集・削除、csproj の変更、restore、ブランチの切り替えのあとの読み直しの時間と、その間の検索の時間。それぞれの CPU とメモリの増え方
- 失敗、時間切れ、近似に落ちた場面、遅くなった場面も、すべて載せます
- 構文の層の検索の時間(`node_modules` を含むリポジトリも)
- ワーカーの配布物の大きさ

計測に使うリポジトリの名前は PR に書いてよいです(公開のもの)。手元に複製したものは、計測が終わったら消します。
Unity は CI で動かないので、Unity の実規模の比較は開発者の Windows 実機で行います。測れていない PR には「Windows 実機での確認が必要」と書き、測るまでマージしません。

## PR の分け方

| PR | 内容 |
| :--- | :--- |
| A | 計画(この文書)。Unity の出力が見出し行まで変わらないことを確かめるテスト |
| B1 | ワーカー: `kind` と入口の受け取り、`MSBuildWorkspace` での読み込み、SDK がない・restore していないときの知らせ、文字コード。fixture と xUnit。CI の `setup-dotnet` |
| B2 | ワーカー: 複数ターゲット向けの `ReferenceFinder`、ルートの外と生成ファイルの扱い(`outsideRoot`、`generatedExcluded`)。Unity の実規模での比較 |
| B3a | ワーカー: ファイルの追加と削除、`[NOTE:NOT_SEARCHED]` のための調べ(ソースジェネレーターの出力、`.xaml`、`.razor`、`.cshtml`)。Unity の実規模での比較 |
| B3b | ワーカー: 検索を止めない読み直し(`reloading`)、`projects` 通知 |
| C1 | Rust: 種類の判定、入口、除外の名前、検索するフォルダと並び順、書き込める場所、`--no-semantic`、`#if` のシンボルの推測と `[WARN:SYMBOLS_GUESSED]`。**この PR では .NET のときワーカーを起動しない**(第1層だけで正しく動く状態にする) |
| C2a | Rust: `initialize` の `kind` と入口、`kinds` の確かめ、`projects` の受け取り、世代、見出し行(`RELOADING`、`NOT_SEARCHED`、`OUTSIDE_ROOT`、`GENERATED_EXCLUDED`、`FIRST_TARGET`、`NOT_IN_PROJECT`、`find_references` の `PREPROCESSOR`)、バイト位置と聞き直し。ワーカーはまだ起動しない(偽のワーカーで確かめる) |
| C2b | Rust: 監視、取りこぼしの安全網、実行されるコードの知らせ(README と getting-started の該当部分も)。**この PR で .NET のワーカーを有効にする**。E2E。.NET の実規模の計測 |
| D | 文書: README、CLAUDE.md、`docs/getting-started.md`、`docs/tools.md` の残り。`docs/unity.md` は Unity 用のまま。.NET 向けの注意(構成、BuildHost、生成物、XAML など)。BuildHost を残さない直しと一緒に入れた |

B1 では、.NET の新しいファイルをまだプロジェクトに入れません(検索から黙って欠ける)。
消えてから戻ったファイル(`git stash` と `stash pop`、ブランチの切り替えなど)だけは、元のプロジェクトに戻します。そのため **C2b(.NET のワーカーを有効にする)は B3a と B3b のあとにマージします**。

## 決めていないこと

コンパイル済みの DLL は、宣言の検索だけを入れることに決まりました(逆コンパイルはしない)。[別の計画](dll-declarations-plan.md)にします。

- Unity の、ルートの外のローカルパッケージへの参照を捨てたときに、見出し行で知らせるか(Unity の出力が変わる)。
- 取りこぼしの安全網を Unity でも有効にするか(計測を見て決める。それまでは無効)。
