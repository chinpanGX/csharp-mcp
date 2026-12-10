# RoslynUnityProbe（Phase 0 検証）

Unity が生成した `.csproj` を MSBuild を通さずに XML から読み、Roslyn の `AdhocWorkspace` を組み立てて、
`UnityEngine` などの型がどれだけ解決できるかを数えるツールです。第2層（C# ワーカー）の方式が成り立つかを確かめます。

ソースコードの本文は出力しません。出力されるのは件数・時間・ファイルパス・エラーメッセージ（上位 10 種類の例）です。

## Windows での実行手順

1. **.NET 10 SDK を入れる**（未導入なら）。PowerShell で:

   ```powershell
   winget install Microsoft.DotNet.SDK.10
   dotnet --version   # 10.x と表示されれば OK
   ```

2. **このリポジトリを取得する。** 以降のコマンドはリポジトリのルートで実行します。

   ```powershell
   git clone https://github.com/chinpanGX/csharp-mcp.git
   cd csharp-mcp
   ```

3. **Unity 側で .csproj を生成する。** 対象の Unity プロジェクトを開き、
   `Edit > Preferences > External Tools` で `Regenerate project files` を押します。
   Unity プロジェクトのルートに `Assembly-CSharp.csproj` などができていれば OK です。
   一度 Unity でコンパイルが通っている状態（`Library/ScriptAssemblies` がある状態）にしておいてください。

   リポジトリ内の `tests/fixtures/UnityProbeProject` は、Unity を閉じた状態でバッチモードでも生成できます。
   Unity の External Tools で外部エディターを設定しておいてください。
   終了コードが 0 以外なら `tests\fixtures\UnityProbeProject\sync.log` を確認してください。

   ```powershell
   $p = Start-Process "C:\Program Files\Unity\Hub\Editor\6000.6.10f1\Editor\Unity.exe" -Wait -PassThru -ArgumentList '-batchmode','-quit','-projectPath','tests\fixtures\UnityProbeProject','-executeMethod','Probe.Editor.ProjectFiles.Sync','-logFile','tests\fixtures\UnityProbeProject\sync.log'; $p.ExitCode
   ```

4. **検証ツールを実行する。** パスは対象の Unity プロジェクトのルートです。

   ```powershell
   dotnet run -c Release --project spikes/RoslynUnityProbe -- "tests\fixtures\UnityProbeProject" --repeat 2
   ```

5. 実行したフォルダに `roslyn-probe-result.txt` ができます。中身をそのまま共有してください。

## 結果の見方

| 項目 | 意味 | 期待値 |
| :--- | :--- | :--- |
| `object=ok` | `System.Object` が解決できた（標準ライブラリの参照が通った） | すべて ok |
| `MonoBehaviour=ok` | `UnityEngine.MonoBehaviour` が解決できた | ランタイム系の csproj で ok |
| `error_types=a/b (x%)` | 型として書かれた箇所 b 件のうち、解決できなかった a 件 | 0% に近いほど良い |
| `missing HintPath dlls` | csproj が参照しているのに存在しない DLL | 0 件（あれば `[WARN:DEGRADED]` の対象） |
| `sdk-style csproj` | SDK 形式の csproj の数 | 旧形式なら 0 |
| `top error ids` | コンパイルエラーの種類の上位 | `CS0246`（型が見つからない）が多いと参照解決に問題あり |
