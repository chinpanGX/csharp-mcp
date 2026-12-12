using System.Security.Cryptography;
using System.Text;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.Diagnostics;
using Microsoft.CodeAnalysis.Text;

namespace CSharpMcp.Worker;

/// <summary>読み込みの結果。<c>status</c> 通知の中身になる。</summary>
public sealed record LoadStatus(
    string State,
    int Projects,
    int Documents,
    int UnresolvedReferences,
    IReadOnlyList<string> Warnings,
    string? Message = null);

/// <summary>
/// Unity プロジェクトの <c>Solution</c> を持つ。
/// 読み取りはそのときの <see cref="Solution"/>（不変）を使うのでロックしない。
/// 変更（読み込み・ファイルの変更）は 1 つずつ行う（仕様 3.3 の単一ライター）。
/// </summary>
public sealed class WorkspaceHost
{
    /// <summary>警告に並べる最大数（残りは件数だけ出す）。</summary>
    const int MaxWarnings = 10;

    static readonly DirectoryAnalyzerLoader s_analyzerLoader = new();

    /// <summary>
    /// 読み込んだ中身。検索が途中の状態を読まないように、1 回で差し替える。
    /// <c>Workspace.TryApplyChanges</c> は使わない。変更を 1 つずつ反映するうえ、
    /// 同じファイルを持つプロジェクトの間で本文をそろえ、古い本文を残すことがある。
    /// </summary>
    /// <param name="Shape">読んだ csproj の <see cref="ShapeOf"/>。次の読み直しで使えなければ null。</param>
    /// <param name="Status"><see cref="Build"/> の結果。</param>
    /// <param name="Dotnet">.NET のプロジェクト(<see cref="DotnetLoader"/> で読んだもの)なら true。</param>
    /// <param name="Layout">.NET で、読み込んだ時点のプロジェクトとフォルダの対応。</param>
    /// <param name="GeneratorOutput">.NET で、読み込んだ時点にソースジェネレーターの出力を持つプロジェクトがあるか(裏で調べる)。</param>
    /// <param name="Background">裏の調べ(<paramref name="GeneratorOutput"/>)の取り消し。読み直しで差し替えたら取り消す。</param>
    sealed record State(
        Solution Solution,
        string Root,
        string? Shape,
        LoadStatus Status,
        bool Dotnet = false,
        DotnetLayout? Layout = null,
        Task<bool>? GeneratorOutput = null,
        CancellationTokenSource? Background = null);

    readonly object _writeGate = new();
    readonly object _changesGate = new();
    State? _state;
    Task _changes = Task.CompletedTask;

    /// <summary>csproj になく、<see cref="FilesChanged"/> で暫定的に足したファイル（ルートからの相対）。</summary>
    readonly HashSet<string> _looseFiles = new(StringComparer.OrdinalIgnoreCase);

    /// <summary>.NET で、ディスクから消えたのでプロジェクトから外したファイル(フルパス)と、入っていたプロジェクト。戻ってきたら入れ直す。</summary>
    readonly Dictionary<string, ProjectId[]> _removedDotnetFiles = new(StringComparer.OrdinalIgnoreCase);

    /// <summary>.NET の、組み立て中の読み直しの数(取り消したものは数えない)。</summary>
    int _reloading;

    /// <summary>受け取ったファイルの変更の通し番号。</summary>
    long _changeCount;

    /// <summary>読み直しの間に受け取ったファイルの変更(ルートからの相対パスと、最後に受け取ったときの通し番号)。差し替えたあとに当て直す。</summary>
    readonly Dictionary<string, long> _changeLog = new(StringComparer.OrdinalIgnoreCase);

    /// <summary>
    /// .NET で、新しいファイルが入るかを MSBuild に聞き直す(読み直す)必要ができたとき。引数は理由。
    /// 読み直しは呼び出し側(<see cref="WorkerServer"/>)が行う。
    /// </summary>
    public event Action<string>? ReloadRequested;

    /// <summary>.NET なら、読み込んだプロジェクトの説明(<c>projects</c> 通知の中身)。Unity やまだ読み込んでいなければ null。</summary>
    public IReadOnlyList<DotnetProject>? DescribeProjects() =>
        Volatile.Read(ref _state) is { Dotnet: true } state ? DotnetLoader.Describe(state.Solution, state.Root) : null;

    /// <summary>読み込み済みならそのときのソリューション。まだなら null。</summary>
    public Solution? Solution => Volatile.Read(ref _state)?.Solution;

    /// <summary><paramref name="root"/> 直下の .csproj を読んでワークスペースを作る。</summary>
    /// 2 回目からは、csproj のファイルの一覧のほかに変わったものがなければ、変わったドキュメントだけを更新する。
    /// 読み直しで失敗したとき（Unity が csproj を書き直している最中など）は、前のワークスペースを使い続ける。
    /// csproj にまだない新しいファイル（<see cref="FilesChanged"/> で足したもの）は、読み直したあとも足し直す。
    public LoadStatus Load(string root)
    {
        lock (_writeGate)
        {
            root = Path.GetFullPath(root);
            var previous = _state;
            var (projects, warnings) = ReadCsprojs(root);
            if (projects.Count == 0)
            {
                var message = warnings.Count == 0
                    ? "no .csproj found at the project root; regenerate project files in Unity (Preferences > External Tools)"
                    : "no .csproj could be read";
                return previous is null
                    ? new LoadStatus("failed", 0, 0, 0, Limit(warnings), message)
                    : new LoadStatus(
                        "degraded",
                        previous.Solution.ProjectIds.Count,
                        CountDocuments(previous.Solution),
                        0,
                        [$"reload failed ({message}); still using the previous projects"]);
            }
            // DLL を開く前に控える。開いたあとに変わったら、次の読み直しで形が違うと分かる。
            var shape = warnings.Count == 0 ? ShapeOf(projects) : null;
            var updated = shape is not null && previous?.Root == root && previous.Shape == shape
                ? UpdateDocuments(previous.Solution, projects)
                : null;
            var next = updated is null
                ? Build(root, projects, warnings, shape)
                : previous! with { Solution = updated, Status = previous.Status with { Documents = CountDocuments(updated) } };
            Volatile.Write(ref _state, next);
            var loose = _looseFiles.ToList();
            _looseFiles.Clear();
            if (loose.Count > 0)
            {
                FilesChanged(loose);
            }
            return next.Status;
        }
    }

    /// <summary>
    /// .NET のプロジェクトを入口(ソリューション、または csproj のいくつか)から <c>MSBuildWorkspace</c> で読む。
    /// 読み直しで失敗したときは、前のワークスペースを使い続ける。読み込みの間は、変更も検索も待たせる(最初の読み込みに使う)。
    /// </summary>
    public LoadStatus LoadDotnet(string root, IReadOnlyList<string> entries, CancellationToken ct = default)
    {
        lock (_writeGate)
        {
            root = Path.GetFullPath(root);
            var before = DotnetLayout.TakeSnapshot(root);
            var (solution, status) = DotnetLoader.Load(root, entries, ct);
            return SwapDotnet(root, solution, status, before);
        }
    }

    /// <summary>
    /// .NET の読み直し。検索を止めないよう、組み立ては変更の列の外で行い、差し替えだけを列で行う。
    /// 組み立ての間も、ファイルの変更は前の中身に当たり、検索は前の中身で答える(結果に <c>reloading</c> が付く)。
    /// 組み立てを始めてから届いた変更は、差し替えたあとにディスクから読み直して当て直す。
    /// 取り消すと(次の読み直しが来たときなど) <see cref="OperationCanceledException"/> を投げ、前の中身のまま。
    /// </summary>
    /// <returns>差し替えたあとの状態。</returns>
    public async Task<LoadStatus> ReloadDotnetAsync(string root, IReadOnlyList<string> entries, CancellationToken ct)
    {
        root = Path.GetFullPath(root);
        long since;
        var ended = false; // _writeGate の中で読み書きする。EndReload をちょうど 1 回にする
        void End()
        {
            if (!ended)
            {
                ended = true;
                EndReload();
            }
        }
        lock (_writeGate)
        {
            _reloading++;
            since = _changeCount;
        }
        var swapped = new TaskCompletionSource<LoadStatus>(TaskCreationOptions.RunContinuationsAsynchronously);
        try
        {
            var (before, solution, status) = await Task.Run(() =>
            {
                var snapshot = DotnetLayout.TakeSnapshot(root);
                var (s, st) = DotnetLoader.Load(root, entries, ct);
                return (snapshot, s, st);
            }, ct);
            Enqueue(() =>
            {
                if (ct.IsCancellationRequested)
                {
                    swapped.TrySetCanceled(ct);
                    return;
                }
                try
                {
                    lock (_writeGate)
                    {
                        var replay = _changeLog.Where(c => c.Value > since).Select(c => c.Key).ToList();
                        var result = SwapDotnet(root, solution, status, before);
                        // 組み立ての間は読み直しを求めなかったので、新しいファイルが入るかはここで決める。
                        // 読み込めなかったときは当て直さない(変更は前の中身に当たっている。当て直して読み直しを求めると、失敗が続く間繰り返す)
                        if (solution is not null && replay.Count > 0)
                        {
                            FilesChanged(replay, swapping: true);
                            result = result with { Documents = DotnetLoader.CountFiles(_state!.Solution) };
                        }
                        End(); // 当て直しまで済んでから、reloading を外す
                        swapped.TrySetResult(result);
                    }
                }
                catch (Exception e)
                {
                    lock (_writeGate)
                    {
                        End();
                    }
                    swapped.TrySetException(e);
                }
            }, "reload");
        }
        catch
        {
            lock (_writeGate)
            {
                End();
            }
            throw;
        }
        try
        {
            return await swapped.Task;
        }
        catch (OperationCanceledException)
        {
            lock (_writeGate)
            {
                End(); // 差し替えの前に取り消された
            }
            throw;
        }
    }

    /// <summary>読み直しを 1 つ終える(<see cref="_writeGate"/> の中で呼ぶ)。読み直しがなくなれば、変更の記録を捨てる。</summary>
    void EndReload()
    {
        if (--_reloading == 0)
        {
            _changeLog.Clear();
        }
    }

    /// <summary>
    /// 読み込んだ <paramref name="solution"/> に差し替える。null(読み込めなかった)なら、前のワークスペースを使い続ける。
    /// <see cref="_writeGate"/> の中で呼ぶ。
    /// </summary>
    LoadStatus SwapDotnet(string root, Solution? solution, LoadStatus status, DotnetLayout.Snapshot before)
    {
        var previous = _state;
        if (solution is null)
        {
            return previous is null
                ? status
                : new LoadStatus(
                    "degraded",
                    previous.Solution.ProjectIds.Count,
                    DotnetLoader.CountFiles(previous.Solution),
                    0,
                    [$"reload failed ({status.Message}); still using the previous projects"]);
        }
        var layout = DotnetLayout.Create(solution, root, before);
        var background = new CancellationTokenSource();
        Volatile.Write(ref _state, new State(
            solution, root, null, status, Dotnet: true, layout, HasGeneratorOutputAsync(solution, background.Token), background));
        previous?.Background?.Cancel(); // 古い Solution のジェネレーターを動かし続けない
        _looseFiles.Clear();
        _removedDotnetFiles.Clear();
        return status;
    }

    static int CountDocuments(Solution solution) => solution.Projects.Sum(p => p.DocumentIds.Count);

    /// <summary>
    /// ソースジェネレーターの出力を持つプロジェクトがあるか。SDK はどのプロジェクトにも標準のジェネレーターを入れるので、
    /// 「ジェネレーターがある」ではなく「出力がある」で決める。ジェネレーターを動かすので、読み込みを待たせないよう裏で始める。
    /// プロジェクトを並列に調べ、見つかったら残りは止める。
    /// shortcut: 読み込んだ時点の結果を、次の読み直しまで使う。編集で出力ができた・なくなったことは反映しない
    /// </summary>
    static Task<bool> HasGeneratorOutputAsync(Solution solution, CancellationToken ct) => Task.Run(async () =>
    {
        using var found = CancellationTokenSource.CreateLinkedTokenSource(ct);
        try
        {
            await Parallel.ForEachAsync(solution.Projects, found.Token, async (project, token) =>
            {
                if ((await project.GetSourceGeneratedDocumentsAsync(token)).Any())
                {
                    await found.CancelAsync();
                }
            });
            return false;
        }
        catch (OperationCanceledException) when (found.IsCancellationRequested && !ct.IsCancellationRequested)
        {
            return true;
        }
        catch (Exception e)
        {
            // 分からないとき(取り消したときを含む)は「検索していないものがある」と知らせる側に倒す
            Console.Error.WriteLine($"csharp-mcp-worker: cannot run source generators: {e.Message}");
            return true;
        }
    }, CancellationToken.None);

    /// <summary>
    /// ドキュメントを csproj とディスクに合わせる。読めないファイルがあれば null を返す（全体を作り直す）。
    /// </summary>
    static Solution? UpdateDocuments(Solution solution, IReadOnlyList<UnityCsproj> projects)
    {
        try
        {
            var sources = projects.Select(p => ExistingSources(p).ToList()).ToList();
            var texts = ReadInParallel(sources.SelectMany(s => s), ReadText, StringComparer.Ordinal);
            foreach (var (p, paths) in projects.Zip(sources))
            {
                var project = solution.Projects.Single(x => x.FilePath == p.Path);
                // 大文字小文字だけの改名を見逃さないように、ここでは区別する
                var current = project.Documents.ToDictionary(d => d.FilePath!, StringComparer.Ordinal);
                foreach (var path in paths)
                {
                    if (!current.Remove(path, out var document))
                    {
                        solution = solution.AddDocument(CreateDocument(project.Id, path, texts[path].Value));
                        continue;
                    }
                    var text = texts[path].Value;
                    if (!text.ContentEquals(document.GetTextAsync().GetAwaiter().GetResult()))
                    {
                        solution = solution.WithDocumentText(document.Id, text);
                    }
                }
                solution = solution.RemoveDocuments([.. current.Values.Select(d => d.Id)]);
            }
            return solution;
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            return null;
        }
    }

    /// <summary>
    /// <see cref="Build"/> が csproj から読むもののうち、ソースファイルの一覧を除いたすべて。
    /// ここに漏れがあると、変わったことに気づかず古い結果を返す。
    /// </summary>
    static string ShapeOf(IReadOnlyList<UnityCsproj> projects)
    {
        var stamps = new Dictionary<string, string>(StringComparer.Ordinal);
        string Stamp(string path)
        {
            if (!stamps.TryGetValue(path, out var stamp))
            {
                stamps[path] = stamp = ReadStamp(path);
            }
            return stamp;
        }
        static string ReadStamp(string path)
        {
            try
            {
                var file = new FileInfo(path);
                if (!file.Exists)
                {
                    return path;
                }
                // リンクの大きさと日時は、リンク先のものではない
                file = (FileInfo?)file.ResolveLinkTarget(returnFinalTarget: true) ?? file;
                return file.Exists ? $"{path}|{file.Length}|{file.LastWriteTimeUtc.Ticks}" : path;
            }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException)
            {
                return Guid.NewGuid().ToString(); // 分からないものは、変わったことにする
            }
        }
        var text = string.Join('\n', projects.SelectMany(p => (IEnumerable<string>)
        [
            $"{p.Path}|{p.Name}|{p.AssemblyName}|{p.LangVersion}|{p.Nullable}|{p.AllowUnsafeBlocks}",
            "defines", .. p.DefineConstants,
            "dlls", .. p.HintPaths.Select(Stamp),
            "projects", .. p.ProjectReferences,
            "analyzers", .. p.Analyzers.Select(Stamp),
        ]));
        // 大きなプロジェクトでは何 MB にもなるので、ハッシュだけを持つ
        return Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(text)));
    }

    /// <summary>プロジェクトに入れるソースファイル。</summary>
    static IEnumerable<string> ExistingSources(UnityCsproj project) =>
        project.Compile.Where(File.Exists).Distinct(StringComparer.OrdinalIgnoreCase);

    /// <summary>ルート直下の csproj を読む。読めなかったものは警告にする。</summary>
    static (List<UnityCsproj> Projects, List<string> Warnings) ReadCsprojs(string root)
    {
        var projects = new List<UnityCsproj>();
        var warnings = new List<string>();
        foreach (var path in Directory.GetFiles(root, "*.csproj", SearchOption.TopDirectoryOnly)
            .OrderBy(p => p, StringComparer.OrdinalIgnoreCase))
        {
            try
            {
                projects.Add(UnityCsproj.Load(path));
            }
            catch (Exception e) when (e is System.Xml.XmlException or IOException or UnauthorizedAccessException)
            {
                warnings.Add($"failed to read {Path.GetFileName(path)}: {e.Message}");
            }
        }
        return (projects, warnings);
    }

    static State Build(string root, List<UnityCsproj> projects, List<string> warnings, string? shape)
    {
        var ids = projects.ToDictionary(p => p.Path, p => ProjectId.CreateNewId(p.Name), StringComparer.OrdinalIgnoreCase);
        var sources = projects.Select(p => ExistingSources(p).ToList()).ToList();
        var texts = ReadInParallel(sources.SelectMany(s => s), ReadText, StringComparer.Ordinal);
        var dlls = ReadInParallel(projects.SelectMany(p => p.HintPaths).Where(File.Exists), OpenDll, StringComparer.OrdinalIgnoreCase);
        var analyzers = new Dictionary<string, AnalyzerFileReference>(StringComparer.OrdinalIgnoreCase);
        var missingReferences = new SortedSet<string>(StringComparer.OrdinalIgnoreCase);
        var infos = new List<ProjectInfo>();
        foreach (var (p, paths) in projects.Zip(sources))
        {
            var id = ids[p.Path];
            var documents = paths
                .Select(src => CreateDocument(id, src, texts[src].Value))
                .ToList();

            var metadata = new List<MetadataReference>();
            foreach (var hint in p.HintPaths)
            {
                if (!dlls.TryGetValue(hint, out var dll))
                {
                    missingReferences.Add(hint);
                    continue;
                }
                try
                {
                    metadata.Add(dll.Value);
                }
                catch (Exception e) when (e is BadImageFormatException or IOException or UnauthorizedAccessException)
                {
                    if (e is not BadImageFormatException)
                    {
                        shape = null; // 一時的に開けないだけかもしれないので、次は全体を作り直す
                    }
                    missingReferences.Add(hint);
                    // 1 つずつ開いていたときと同じく、この DLL を参照する次のプロジェクトでは開き直す
                    dlls[hint] = new Lazy<MetadataReference>(() => OpenDll(hint));
                }
            }

            var analyzerRefs = new List<AnalyzerReference>();
            foreach (var a in p.Analyzers.Where(File.Exists))
            {
                if (!analyzers.TryGetValue(a, out var ar))
                {
                    ar = new AnalyzerFileReference(a, s_analyzerLoader);
                    analyzers[a] = ar;
                }
                analyzerRefs.Add(ar);
            }

            foreach (var missing in p.ProjectReferences.Where(r => !ids.ContainsKey(r)))
            {
                missingReferences.Add(missing);
            }
            var projectRefs = p.ProjectReferences
                .Where(ids.ContainsKey)
                .Select(r => new ProjectReference(ids[r]))
                .ToList();

            var langVersion = LanguageVersion.Latest;
            if (p.LangVersion is { } lv && !LanguageVersionFacts.TryParse(lv, out langVersion))
            {
                langVersion = LanguageVersion.Latest;
            }
            var parseOptions = new CSharpParseOptions(
                languageVersion: langVersion,
                documentationMode: DocumentationMode.None, // cref を読むなら ReferenceFinder.FindByNameAsync も合わせる
                preprocessorSymbols: p.DefineConstants);
            var nullable = p.Nullable is { } n && Enum.TryParse<NullableContextOptions>(n, ignoreCase: true, out var parsed)
                ? parsed
                : NullableContextOptions.Disable;
            var compilationOptions = new CSharpCompilationOptions(
                OutputKind.DynamicallyLinkedLibrary,
                allowUnsafe: p.AllowUnsafeBlocks,
                nullableContextOptions: nullable);

            infos.Add(ProjectInfo.Create(
                id,
                VersionStamp.Create(),
                p.Name,
                p.AssemblyName,
                LanguageNames.CSharp,
                filePath: p.Path,
                compilationOptions: compilationOptions,
                parseOptions: parseOptions,
                documents: documents,
                projectReferences: projectRefs,
                metadataReferences: metadata,
                analyzerReferences: analyzerRefs));
        }

        foreach (var m in missingReferences)
        {
            warnings.Add($"missing reference: {Path.GetFileName(m)}");
        }

        var workspace = new AdhocWorkspace();
        var solution = workspace.AddSolution(SolutionInfo.Create(SolutionId.CreateNewId(), VersionStamp.Create(), projects: infos));
        // ワークスペースは最初の Solution を持ち続ける。そのままだと、編集したあともコンパイル結果が解放されないので、空にする。
        workspace.ClearSolution();
        var state = warnings.Count == 0 ? "ready" : "degraded";
        var status = new LoadStatus(
            state,
            infos.Count,
            infos.Sum(i => i.Documents.Count),
            missingReferences.Count,
            Limit(warnings));
        return new State(solution, root, shape, status);
    }

    internal static IReadOnlyList<string> Limit(List<string> warnings)
    {
        if (warnings.Count <= MaxWarnings)
        {
            return warnings;
        }
        var shown = warnings.Take(MaxWarnings).ToList();
        shown.Add($"... and {warnings.Count - MaxWarnings} more");
        return shown;
    }

    static DocumentInfo CreateDocument(ProjectId project, string path, SourceText text) =>
        DocumentInfo.Create(
            DocumentId.CreateNewId(project, path),
            Path.GetFileName(path),
            loader: TextLoader.From(TextAndVersion.Create(text, VersionStamp.Create(), path)),
            filePath: path);

    /// <summary>
    /// ファイルを並列に読む。ファイルを開くたびにウイルス対策ソフトのスキャンを待つことがあり、1 つずつ開くと待ち時間が積み重なる。
    /// 読めなかったときの例外は、その <c>Value</c> を使ったところで出る。
    /// </summary>
    static Dictionary<string, Lazy<T>> ReadInParallel<T>(IEnumerable<string> paths, Func<string, T> read, StringComparer comparer)
    {
        var files = paths.Distinct(comparer).ToDictionary(p => p, p => new Lazy<T>(() => read(p)), comparer);
        // 待つだけの時間が長いので、コアの数にはよらない
        Parallel.ForEach(files.Values, new ParallelOptions { MaxDegreeOfParallelism = 16 }, file =>
        {
            try
            {
                _ = file.Value;
            }
            catch (Exception)
            {
                // Lazy が覚えていて、Value を使ったところでもう一度投げる
            }
        });
        return files;
    }

    static MetadataReference OpenDll(string path)
    {
        // 壊れた DLL やネイティブ DLL（.NET のアセンブリでないもの）をここで弾く
        System.Reflection.AssemblyName.GetAssemblyName(path);
        return MetadataReference.CreateFromFile(path);
    }

    static SourceText ReadText(string path) => SourceText.From(File.ReadAllText(path, Encoding.UTF8), Encoding.UTF8);

    /// <summary>
    /// ファイルの変更を反映する（パスはルートからの相対）。
    /// 消えたファイルはプロジェクトから外し、どのプロジェクトにもない新しい .cs は Assembly-CSharp（なければ最初のプロジェクト）に足す。
    /// </summary>
    public void FilesChanged(IEnumerable<string> relativePaths) => FilesChanged(relativePaths, swapping: false);

    /// <param name="swapping">読み直しの差し替えの中で、組み立ての間の変更を当て直している(その読み直しは、まだ終わっていない)。</param>
    void FilesChanged(IEnumerable<string> relativePaths, bool swapping)
    {
        string? reload = null;
        lock (_writeGate)
        {
            if (_state is not { } state)
            {
                return;
            }
            var solution = state.Solution;
            if (_reloading > 0)
            {
                foreach (var rel in relativePaths)
                {
                    _changeLog[rel] = ++_changeCount;
                }
            }
            Func<string, SourceText> read = state.Dotnet ? DotnetLoader.ReadText : ReadText;
            var changed = ExpandDirectories(solution, state.Root, relativePaths).ToList();
            var texts = ReadInParallel(
                changed.Select(rel => FullPath(state.Root, rel)).Where(f => IsSource(f) && File.Exists(f)), read, StringComparer.Ordinal);
            foreach (var rel in changed)
            {
                var full = FullPath(state.Root, rel);
                SourceText Text() => texts.TryGetValue(full, out var text) ? text.Value : read(full);
                var existing = DocumentIds(solution, full);
                var exists = File.Exists(full);
                try
                {
                    if (existing.Count > 0)
                    {
                        if (!exists && state.Dotnet)
                        {
                            _removedDotnetFiles[full] = [.. existing.Select(id => id.ProjectId)];
                        }
                        // 中身が同じなら入れ替えない。csproj の読み直しのあとに届く変更通知(一括変更、ブランチの切り替え)は、
                        // 読み直しがもう反映している。入れ替えると、そのプロジェクトとそれを参照するプロジェクトをコンパイルし直す
                        if (exists)
                        {
                            var text = Text();
                            solution = existing.Aggregate(solution, (s, id) => SameText(s.GetDocument(id)!, text, state.Dotnet) ? s : s.WithDocumentText(id, text));
                        }
                        else
                        {
                            solution = solution.RemoveDocuments([.. existing]);
                        }
                    }
                    else if (exists && state.Dotnet && _removedDotnetFiles.TryGetValue(full, out var projects))
                    {
                        // 消えて戻ったファイル(git stash と stash pop、ブランチの切り替えなど)は、元のプロジェクトに戻す。
                        // 読めなかったら(ロック中など)記録を残し、次の変更で入れ直す
                        var text = Text();
                        foreach (var id in projects.Where(id => solution.ContainsProject(id)))
                        {
                            solution = solution.AddDocument(CreateDocument(id, full, text));
                        }
                        _removedDotnetFiles.Remove(full);
                    }
                    else if (exists && IsSource(full) && state.Layout is { } layout && !DotnetLayout.IsExcludedUnder(state.Root, full))
                    {
                        // 既定の取り込みのままのプロジェクトには入れる。そうでないものがあれば、読み直しを待つ間も入れておく。
                        // 読み直しは、ファイルを読めなかった(保存中でロックされているなど)ときも求める
                        var (addTo, needsReload) = layout.PlanAddition(full);
                        if (needsReload)
                        {
                            reload ??= $"{rel} was added where MSBuild must decide whether it is compiled";
                        }
                        var ids = addTo.Where(solution.ContainsProject).ToList();
                        if (ids.Count > 0)
                        {
                            var text = Text();
                            solution = ids.Aggregate(solution, (s, id) => s.AddDocument(CreateDocument(id, full, text)));
                        }
                    }
                    else if (exists && IsSource(full) && !state.Dotnet)
                    {
                        var project = ProjectForNewFile(solution, state.Root, full);
                        if (project is not null)
                        {
                            solution = solution.AddDocument(CreateDocument(project.Id, full, Text()));
                            _looseFiles.Add(rel);
                        }
                    }
                    if (!exists)
                    {
                        _looseFiles.Remove(rel);
                    }
                }
                catch (Exception e) when (e is IOException or UnauthorizedAccessException or InvalidDataException)
                {
                    // InvalidDataException: FileTextLoader（.NET）が大きすぎるファイルで投げる
                    Console.Error.WriteLine($"csharp-mcp-worker: failed to read {rel}: {e.Message}");
                }
            }
            Volatile.Write(ref _state, state with { Solution = solution });
            if (_reloading - (swapping ? 1 : 0) > 0)
            {
                // 組み立て中の読み直しを取り消してやり直さない。入るかは、差し替えたあとの当て直しで決める
                reload = null;
            }
        }
        if (reload is not null)
        {
            ReloadRequested?.Invoke(reload); // ロックの外で呼ぶ(当て直しのときは、差し替えのロックの中)
        }
    }

    /// <summary>
    /// <paramref name="fullPath"/> のドキュメント(大文字小文字は区別しない)。ソリューションが持つパスの索引で探す。
    /// 変更が数千件あるとき、1 件ごとにすべてのドキュメントを見ると、それだけで数秒かかる。
    /// </summary>
    static List<DocumentId> DocumentIds(Solution solution, string fullPath) =>
        [.. solution.GetDocumentIdsWithFilePath(fullPath).Where(id => solution.GetDocument(id) is not null)];

    /// <summary>
    /// 読み込み済みの本文と、本文も文字コードも同じか。文字コードは、バイト位置を行と列に直すのに使う(<see cref="PositionOfByteOffsetAsync"/>)。
    /// </summary>
    /// <param name="lazy">
    /// 本文を最初に使うときにディスクから読む(.NET)。まだ読んでいないドキュメントは、比べない。比べるために読むと、
    /// 変更の数だけディスクを 1 つずつ読むことになる。守るコンパイル結果もまだない。
    /// Unity は読み込みのときにすべての本文を読んであるので、いつでも比べる。
    /// </param>
    static bool SameText(Document document, SourceText text, bool lazy)
    {
        SourceText? current;
        if (!lazy)
        {
            current = document.GetTextAsync().GetAwaiter().GetResult();
        }
        else if (!document.TryGetText(out current))
        {
            return false;
        }
        return Equals(current.Encoding, text.Encoding) && current.ContentEquals(text);
    }

    /// <summary>
    /// フォルダのパスを、その中の .cs に広げる。消えたフォルダは、その下にあったドキュメントのパスにする
    /// （フォルダごと消したり移動したりすると、監視からはフォルダのパスしか届かない）。
    /// </summary>
    static IEnumerable<string> ExpandDirectories(Solution solution, string root, IEnumerable<string> relativePaths)
    {
        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (var rel in relativePaths)
        {
            var full = FullPath(root, rel);
            IEnumerable<string> expanded;
            if (Directory.Exists(full))
            {
                try
                {
                    expanded = Directory.EnumerateFiles(full, "*.cs", SearchOption.AllDirectories)
                        .Select(f => RelativePath(root, f))
                        .OfType<string>()
                        .ToList();
                }
                catch (Exception e) when (e is IOException or UnauthorizedAccessException)
                {
                    Console.Error.WriteLine($"csharp-mcp-worker: cannot list {rel}: {e.Message}");
                    expanded = [];
                }
            }
            else if (!File.Exists(full) && DocumentIds(solution, full).Count == 0)
            {
                var prefix = full.TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
                expanded = solution.Projects
                    .SelectMany(p => p.Documents)
                    .Select(d => d.FilePath)
                    .OfType<string>()
                    .Where(f => f.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
                    .Select(f => RelativePath(root, f))
                    .OfType<string>()
                    .Append(rel)
                    .ToList();
            }
            else
            {
                expanded = [rel];
            }
            foreach (var e in expanded)
            {
                if (seen.Add(e))
                {
                    yield return e;
                }
            }
        }
    }

    /// <summary>
    /// ファイルの変更を、受け取った順に裏で反映する。<see cref="FindReferencesAsync"/> は、
    /// それより前に受け取った変更が反映されるのを待ってから答える。
    /// </summary>
    public void EnqueueFilesChanged(IReadOnlyList<string> relativePaths) =>
        Enqueue(() => FilesChanged(relativePaths), "filesChanged");

    /// <summary>
    /// 変更を受け取った順に裏で行う（ファイルの変更や読み直し）。
    /// <see cref="FindReferencesAsync"/> は、それより前に受け取った変更が終わるのを待ってから答える。
    /// </summary>
    public void Enqueue(Action change, string name)
    {
        lock (_changesGate)
        {
            _changes = _changes.ContinueWith(
                _ =>
                {
                    try
                    {
                        change();
                    }
                    catch (Exception e)
                    {
                        Console.Error.WriteLine($"csharp-mcp-worker: {name} failed: {e}");
                    }
                },
                CancellationToken.None,
                TaskContinuationOptions.None,
                TaskScheduler.Default);
        }
    }

    /// <summary>
    /// どのプロジェクトにも入っていない新しい .cs の入れ先（Unity が csproj を作り直すまでの暫定）。
    /// 親フォルダをたどって最初に見つかった .asmdef の name のプロジェクト。なければ
    /// Editor フォルダの中なら Assembly-CSharp-Editor、それ以外は Assembly-CSharp（なければ最初のプロジェクト）。
    /// </summary>
    internal static Project? ProjectForNewFile(Solution solution, string root, string fullPath)
    {
        Project? Named(string name) =>
            solution.Projects.FirstOrDefault(p => string.Equals(p.Name, name, StringComparison.OrdinalIgnoreCase));

        for (var dir = Path.GetDirectoryName(fullPath); dir is not null && dir.Length >= root.Length; dir = Path.GetDirectoryName(dir))
        {
            foreach (var asmdef in Directory.EnumerateFiles(dir, "*.asmdef"))
            {
                if (AsmdefName(asmdef) is { } name && Named(name) is { } project)
                {
                    return project;
                }
            }
            if (string.Equals(dir, root, StringComparison.OrdinalIgnoreCase))
            {
                break;
            }
        }
        var rel = RelativePath(root, fullPath) ?? "";
        var inEditor = rel.Split('/').Contains("Editor", StringComparer.OrdinalIgnoreCase);
        return (inEditor ? Named("Assembly-CSharp-Editor") : null)
            ?? Named("Assembly-CSharp")
            ?? solution.Projects.OrderBy(p => p.Name, StringComparer.Ordinal).FirstOrDefault();
    }

    static string? AsmdefName(string path)
    {
        try
        {
            using var doc = System.Text.Json.JsonDocument.Parse(File.ReadAllText(path));
            return doc.RootElement.TryGetProperty("name", out var n) && n.ValueKind == System.Text.Json.JsonValueKind.String
                ? n.GetString()
                : null;
        }
        catch (Exception e) when (e is System.Text.Json.JsonException or IOException or UnauthorizedAccessException)
        {
            return null;
        }
    }


    static bool IsSource(string path) => path.EndsWith(".cs", StringComparison.OrdinalIgnoreCase);

    internal static string FullPath(string root, string relativePath) => Path.GetFullPath(Path.Combine(root, relativePath));

    internal static IEnumerable<Document> FindDocuments(Solution solution, string fullPath) =>
        solution.Projects
            .SelectMany(p => p.Documents)
            .Where(d => string.Equals(d.FilePath, fullPath, StringComparison.OrdinalIgnoreCase));

    /// <summary>ルートからの相対パス（区切りは /）。ルートの外なら null。</summary>
    internal static string? RelativePath(string root, string? fullPath)
    {
        if (string.IsNullOrEmpty(fullPath) || !Path.IsPathRooted(fullPath))
        {
            return null;
        }
        var rel = Path.GetRelativePath(root, fullPath);
        if (rel == ".." || rel.StartsWith(".." + Path.DirectorySeparatorChar, StringComparison.Ordinal) || Path.IsPathRooted(rel))
        {
            return null;
        }
        return rel.Replace('\\', '/');
    }

    public async Task<FindReferencesResult> FindReferencesAsync(
        string path, int line, int column, string kind, CancellationToken ct, int? byteOffset = null)
    {
        Task changes;
        lock (_changesGate)
        {
            changes = _changes;
        }
        await changes.WaitAsync(ct);
        // 中身より先に読む。差し替えは中身を書いてから reloading を外すので、外れていれば新しい中身が見える
        var reloading = Volatile.Read(ref _reloading) > 0;
        var state = Volatile.Read(ref _state)
            ?? throw new RpcException(RpcException.NotReady, "the workspace is not loaded yet");
        if (byteOffset is { } offset)
        {
            (line, column) = await PositionOfByteOffsetAsync(state, path, offset, ct);
        }
        var result = await ReferenceFinder.FindAsync(state.Root, state.Solution, path, line, column, kind, ct, state.Dotnet);
        if (state.Layout is null)
        {
            return result; // Unity
        }
        // 裏の調べが終わっていなければ待たずに、出力がある側に倒す(全プロジェクトのコンパイルを待たせない)
        IEnumerable<string> notSearched = state.GeneratorOutput is { IsCompletedSuccessfully: true, Result: false } ? [] : ["generators"];
        notSearched = notSearched.Concat(state.Layout.NotSearchedFiles).ToList();
        return result with
        {
            NotSearched = notSearched.Any() ? [.. notSearched] : null,
            // 読み直しの組み立て中は、前の中身で答えている(古いかもしれない)
            Reloading = reloading ? true : null,
        };
    }

    /// <summary>
    /// ファイル先頭からのバイト位置を、行と列(1 始まり、列は UTF-16)に直す。
    /// Rust は UTF-8 として正しくないバイトを 1 バイトずつ数えるので、Shift_JIS などのファイルでは列が合わない。
    /// ドキュメントを読んだのと同じ文字コードで、先頭からそこまでのバイトを文字に直す(BOM は飛ばす)。
    /// </summary>
    static async Task<(int Line, int Column)> PositionOfByteOffsetAsync(State state, string path, int offset, CancellationToken ct)
    {
        var full = FullPath(state.Root, path);
        var document = FindDocuments(state.Solution, full).FirstOrDefault()
            ?? throw new RpcException(RpcException.RequestFailed, $"{path} is not in any loaded project");
        var text = await document.GetTextAsync(ct);
        var bytes = await File.ReadAllBytesAsync(full, ct);
        if (offset < 0 || offset > bytes.Length)
        {
            throw new RpcException(RpcException.InvalidParams, $"byteOffset {offset} is out of range (0-{bytes.Length})");
        }
        // BOM のない UTF-8 は、正しくないバイトで例外を投げる設定で読まれている。例外を出さないよう、そのときだけ U+FFFD に置き換えて数える
        // (ほかは読んだときと同じ置き換えのまま。違う置き換えにすると、下の比較で本文が違うと誤る)。
        // 複製して設定を変える(コードページの番号から作り直すと、その文字コードが登録されているかに左右される)
        var loaded = text.Encoding ?? Encoding.UTF8;
        var encoding = (Encoding)loaded.Clone();
        if (loaded.DecoderFallback is DecoderExceptionFallback)
        {
            encoding.DecoderFallback = new DecoderReplacementFallback("\uFFFD");
        }
        var preamble = loaded.GetPreamble();
        var skip = bytes.AsSpan().StartsWith(preamble) ? preamble.Length : 0;
        if (offset > 0 && offset < skip)
        {
            throw new RpcException(RpcException.InvalidParams, $"byteOffset {offset} is inside the byte order mark of {path}");
        }
        // Rust はディスクのバイトで位置を出す。読み込み済みの本文が古い(filesChanged がまだ届いていない)と、別のシンボルを指してしまう
        if (!text.ContentEquals(SourceText.From(encoding.GetString(bytes, skip, bytes.Length - skip))))
        {
            throw new RpcException(RpcException.RequestFailed, $"{path} changed on disk after it was read; retry when the change has been read");
        }
        var length = Math.Max(0, offset - skip);
        var position = encoding.GetDecoder().GetCharCount(bytes, skip, length, flush: false);
        // 文字の途中なら、残りのバイトが文字にならずに残る(置き換えで数えると、1 文字多くなる)
        if (position != encoding.GetCharCount(bytes, skip, length))
        {
            throw new RpcException(RpcException.InvalidParams, $"byteOffset {offset} is inside a character of {path}");
        }
        var at = text.Lines.GetLinePosition(position);
        return (at.Line + 1, at.Character + 1);
    }
}
