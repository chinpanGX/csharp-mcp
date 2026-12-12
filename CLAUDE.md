# CLAUDE.md

Unity と .NET のプロジェクトの C# コードを AI が速く・軽く検索できるようにする MCP サーバーです。
第1層(構文解析)は Rust + tree-sitter、第2層(意味解析)は C# + Roslyn のワーカーです。
解析対象は Unity プロジェクトと .NET のプロジェクト(SDK 形式の csproj、sln / slnx / slnf)の C# だけです。対象 OS は Windows と macOS です。
.NET 対応の決めごとは `docs/dotnet-plan.md` にあります。

## 構成

- `crates/csharp-mcp`: MCP サーバー本体(Rust)
- `crates/csharp-mcp-syntax`: `#if` の評価と tree-sitter によるパース(Rust)
- `crates/parse-survey`: 構文エラー率と速度を測る検証ツール(Rust)
- `worker/CSharpMcp.Worker`: 第2層のワーカー(C# + Roslyn、`csharp-mcp-worker`)。テストは `worker/CSharpMcp.Worker.Tests`
- `spikes/RoslynUnityProbe`: Roslyn で Unity の csproj を読む検証ツール(C#)
- `tests/fixtures/UnityProbeProject`: 検証用の小さな Unity プロジェクト
- `tests/fixtures/DotnetProbeProject`: 検証用の小さな .NET のプロジェクト(ソリューション、複数ターゲットなど)
- `.claude/hooks/guard-git.sh`: main への push などを止めるフック(テストは `tests/hooks/`)
- `bench/`: Serena を基準線にしたベンチマーク(Python)。定義と実行のしかたは `docs/benchmark.md`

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
python -m unittest discover -s bench -p "test_*.py"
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

## 性能を改善するときのルール

目的は、利用者が待つ時間を減らすことです。ベンチマークの数字を良くすることではありません。
速さと結果の正しさがぶつかったら、正しさを優先してください。

- **結果を変えない**: 変更の前後で検索結果(ファイル、行、種類、`[STATUS:...]` などの見出し行)を比べ、一致を確かめる。
  編集、ファイルの追加、csproj の再生成のあとも比べる。違いが出たら、変更前の誤りだと証拠で示せるときだけ採用し、
  その誤りを再現するテストを足す。
- **結果が欠けうる高速化をしない**: ソースジェネレーターを止める、読み込むプロジェクトや参照 DLL を減らす、など。
- **時間切れは正しさの問題として扱う**: 時間切れで近似の結果に落ちるなら、遅い原因を直す。
  制限時間を延ばして済ませない。縮めて早く近似に落とすこともしない。
  近似や不完全な結果は、必ず見出し行(`docs/tools.md` の一覧)で知らせる。
- **ベンチマーク専用の変更をしない**: 計測対象のシンボルやファイルだけの特別扱い、計測のときだけ速くなる設定、など。
- **原因を計測で確かめてから直す**: 推測で直さない。ウイルス対策ソフトを切る、除外に入れる、を前提にした改善もしない。
- **偏りなく測る**: 対象は乱数のシードを固定して無作為に選び、結果を見てから外さない。失敗、時間切れ、遅くなった場面も載せる。
- **実際の使い方で測る**: 数千ファイルの規模で、起動直後だけでなく、編集、スクリプトの追加、csproj の再生成、
  ブランチの切り替えのあとも測る。時間だけでなく、CPU とメモリの増え方も載せる。
  結果は PR 本文に載せる。測れない環境では「Windows 実機での確認が必要」と書き、測るまでマージしない。
- **ベンチマークは `docs/benchmark.md` の定義で測る**: 基準線は Serena。`bench/compare.py` の表を PR 本文に載せる。

## Unity を使う検証

Unity はライセンスが必要なので CI では動きません。Unity や実機の Unity プロジェクトが要る検証は、
開発者の Windows PC(`C:\Work\csharp-mcp`)で行います。CI に載せられない検証を足したときは、
手順を README か `docs/` に書き、PR 本文に「Windows 実機での確認が必要」と明記してください。
`tests/fixtures/UnityProbeProject` のソースは Unity なしでも読めるので、CI のテストの入力に使ってかまいません。
