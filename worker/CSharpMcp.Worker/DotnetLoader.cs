using System.Xml.Linq;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.MSBuild;
using Microsoft.CodeAnalysis.Text;

namespace CSharpMcp.Worker;

/// <summary>
/// <c>projects</c> 通知の 1 件(Roslyn のプロジェクト 1 つ。ターゲットが複数の csproj は、ターゲットごとに 1 件)。
/// パスはルートの下ならルートからの相対(区切りは /)、外なら絶対パス。
/// </summary>
/// <param name="Target">ターゲット(<c>net8.0</c> など)。ターゲットが 1 つの csproj では null。</param>
/// <param name="TargetOrder">同じ csproj の中での順番(csproj の <c>TargetFrameworks</c> に書かれた順。読めなければ名前順)。0 始まり。</param>
/// <param name="Symbols"><c>#if</c> のシンボル。</param>
/// <param name="Documents">ルートの下のソースファイル(bin、obj などの下の生成物は除く)。</param>
/// <param name="Assets"><c>project.assets.json</c> のパス。見つからなければ null。</param>
public sealed record DotnetProject(
    string Name,
    string? Csproj,
    string? Target,
    int TargetOrder,
    IReadOnlyList<string> Symbols,
    IReadOnlyList<string> Documents,
    string? Assets);

/// <summary>
/// .NET のプロジェクト(SDK 形式の csproj、<c>.sln</c> / <c>.slnx</c> / <c>.slnf</c>)を <c>MSBuildWorkspace</c> で読む。
/// design-time build を行うので、リポジトリの MSBuild のコードが動き、<c>obj/</c> にファイルが書かれる。restore はしない。
/// </summary>
internal static class DotnetLoader
{
    static readonly string[] s_solutionExtensions = [".sln", ".slnx", ".slnf"];

    public static bool IsSolution(string path) =>
        s_solutionExtensions.Contains(Path.GetExtension(path), StringComparer.OrdinalIgnoreCase);

    /// <summary>
    /// 入口(ソリューション 1 つ、または csproj のいくつか。ルートからの相対でもよい)を開く。
    /// 開けなければ Solution は null で、状態は failed になる。
    /// 取り消すと <see cref="OperationCanceledException"/> を投げる(リポジトリの target が止まったときに抜け出すため)。
    /// </summary>
    public static (Solution? Solution, LoadStatus Status) Load(string root, IReadOnlyList<string> entries, CancellationToken ct = default)
    {
        ct.ThrowIfCancellationRequested();
        var paths = entries.Select(e => WorkspaceHost.FullPath(root, e)).ToList();
        var warnings = new List<string>();
        Solution solution;
        try
        {
            // 始まった design-time build の途中では、BuildHost は取り消しを受け付けない(target が止まると、取り消しても戻らなかった)。
            // 待つのをやめて抜け出す。shortcut: 止まった BuildHost とその子は、target が終わるか、ワーカーが終わるまで残る(ChildProcesses)。
            // 読み直しのたびに残るのが問題になったら、取り消した読み込みの BuildHost を探して止める
            var open = Task.Run(() => Open(paths, warnings, ct), CancellationToken.None);
            _ = open.ContinueWith(t => _ = t.Exception, TaskContinuationOptions.OnlyOnFaulted);
            solution = open.WaitAsync(ct).GetAwaiter().GetResult();
        }
        catch (Exception e) when (e is not OperationCanceledException)
        {
            // .NET SDK がない、global.json の版がない、入口がない、など。BuildHost の例外は種類が決まっていない
            Console.Error.WriteLine($"csharp-mcp-worker: MSBuild load failed: {e}");
            return (null, new LoadStatus("failed", 0, 0, 0, WorkspaceHost.Limit(warnings), $"MSBuild could not open the projects: {FirstLines(e.Message)}"));
        }

        var notRestored = NotRestored(solution, warnings);
        var message = notRestored ? "some projects are not restored; run `dotnet restore` and reload" : null;
        var status = new LoadStatus(
            warnings.Count == 0 ? "ready" : "degraded",
            solution.ProjectIds.Count,
            CountFiles(solution),
            0,
            WorkspaceHost.Limit(warnings),
            message);
        return (solution, status);
    }

    static async Task<Solution> Open(List<string> paths, List<string> warnings, CancellationToken ct)
    {
        // BuildHost(別プロセス)は読み込みが終わると自分で終わる。破棄したあとも Solution は使える
        using var workspace = MSBuildWorkspace.Create();
        workspace.RegisterWorkspaceFailedHandler(e =>
        {
            lock (warnings)
            {
                warnings.Add(FirstLines(e.Diagnostic.Message));
            }
        });
        if (paths is [var only] && IsSolution(only))
        {
            return await workspace.OpenSolutionAsync(only, cancellationToken: ct);
        }
        foreach (var path in paths)
        {
            // 先に開いた csproj の参照として入ったものを、もう一度開くと例外になる
            if (!workspace.CurrentSolution.Projects.Any(p => SamePath(p.FilePath, path)))
            {
                await workspace.OpenProjectAsync(path, cancellationToken: ct);
            }
        }
        return workspace.CurrentSolution;
    }

    /// <summary>
    /// restore していないプロジェクトを警告に足す。restore していなくても MSBuildWorkspace は知らせないので、自分で調べる。
    /// <c>project.assets.json</c> がない、または参照 DLL が 1 つもないものを、restore していないとみなす。
    /// </summary>
    /// ターゲットが複数のプロジェクトは、ターゲットごとに Project が分かれるので、csproj ごとにまとめて 1 回だけ知らせる。
    static bool NotRestored(Solution solution, List<string> warnings)
    {
        var found = false;
        var byCsproj = solution.Projects
            .Where(p => p.FilePath is not null)
            .GroupBy(p => p.FilePath!, StringComparer.OrdinalIgnoreCase)
            .OrderBy(g => g.Key, StringComparer.Ordinal);
        foreach (var targets in byCsproj)
        {
            if (!UsesPackageRestore(targets.Key))
            {
                continue; // packages.config のプロジェクトには、もともと project.assets.json がない
            }
            var name = Path.GetFileNameWithoutExtension(targets.Key);
            var assets = targets.Select(p => HasAssetsFile(p.CompilationOutputInfo.AssemblyPath)).ToList();
            if (targets.Any(p => p.MetadataReferences.Count == 0) || assets.Contains(false))
            {
                warnings.Add($"{name} is not restored (no project.assets.json or no references); run `dotnet restore`");
                found = true;
            }
            else if (assets.Contains(null))
            {
                warnings.Add($"cannot tell whether {name} is restored (no intermediate output path)");
            }
        }
        return found;
    }

    /// <summary>ファイルの数。ターゲットが複数のプロジェクトでは、同じファイルがターゲットの数だけドキュメントになるので、1 つに数える。</summary>
    internal static int CountFiles(Solution solution) =>
        solution.Projects.SelectMany(p => p.Documents).Select(d => d.FilePath ?? d.Id.Id.ToString()).Distinct(StringComparer.OrdinalIgnoreCase).Count();

    /// <summary>
    /// <c>obj/Debug/net8.0/Lib.dll</c> から上にたどって <c>project.assets.json</c> を探す。
    /// RID 付き(<c>obj/Debug/net8.0/win-x64/</c>)や artifacts の配置(<c>artifacts/obj/Lib/debug_net8.0/</c>)も届く深さまで。
    /// 場所が分からなければ null。
    /// </summary>
    static bool? HasAssetsFile(string? assemblyPath) =>
        string.IsNullOrEmpty(assemblyPath) || Path.GetDirectoryName(assemblyPath) is null ? null : FindAssetsFile(assemblyPath) is not null;

    static string? FindAssetsFile(string? assemblyPath)
    {
        if (string.IsNullOrEmpty(assemblyPath) || Path.GetDirectoryName(assemblyPath) is not { } start)
        {
            return null;
        }
        var dir = new DirectoryInfo(start);
        for (var i = 0; i < 5 && dir is not null; i++, dir = dir.Parent)
        {
            var assets = Path.Combine(dir.FullName, "project.assets.json");
            if (File.Exists(assets))
            {
                return assets;
            }
        }
        return null;
    }

    /// <summary><c>projects</c> 通知の中身。Rust の構文の層が <c>#if</c> を評価するのに使う。</summary>
    public static IReadOnlyList<DotnetProject> Describe(Solution solution, string root)
    {
        string PathOf(string path) => WorkspaceHost.RelativePath(root, path) ?? path;
        var described = new List<DotnetProject>();
        foreach (var group in solution.Projects.GroupBy(p => p.FilePath ?? p.Name, StringComparer.OrdinalIgnoreCase))
        {
            var written = group.First().FilePath is { } csproj ? ReadTargetFrameworks(csproj) : [];
            // ターゲットが 1 つの csproj は名前を分けない(Tool(old).csproj の "old" をターゲットと取り違えない)
            var several = group.Count() > 1;
            var targets = group
                .Select(p => (Project: p, Target: several ? TargetOf(p.Name) : null))
                .OrderBy(x => x.Target is null ? -1 : written.IndexOf(x.Target) is var i and >= 0 ? i : int.MaxValue)
                .ThenBy(x => x.Target, StringComparer.Ordinal)
                .ToList();
            foreach (var (index, (project, target)) in targets.Index())
            {
                var documents = project.Documents
                    .Select(d => d.FilePath)
                    .OfType<string>()
                    .Where(f => WorkspaceHost.RelativePath(root, f) is not null && !DotnetLayout.IsExcludedUnder(root, f))
                    .Select(PathOf)
                    .Order(StringComparer.Ordinal)
                    .ToList();
                described.Add(new DotnetProject(
                    project.Name,
                    project.FilePath is { } f ? PathOf(f) : null,
                    target,
                    index,
                    [.. ((project.ParseOptions as Microsoft.CodeAnalysis.CSharp.CSharpParseOptions)?.PreprocessorSymbolNames ?? []).Order(StringComparer.Ordinal)],
                    documents,
                    FindAssetsFile(project.CompilationOutputInfo.AssemblyPath) is { } a ? PathOf(a) : null));
            }
        }
        return described;
    }

    /// <summary>MSBuildWorkspace はターゲットが複数のプロジェクトを <c>Lib(net8.0)</c> の名前にする。</summary>
    static string? TargetOf(string projectName) =>
        projectName.EndsWith(')') && projectName.LastIndexOf('(') is var open and > 0 ? projectName[(open + 1)..^1].Trim() : null; // TargetFrameworks の空白が残る

    /// <summary>csproj に書かれた <c>TargetFrameworks</c> の順。props の中にあるなど、読めなければ空。</summary>
    static List<string> ReadTargetFrameworks(string csproj)
    {
        try
        {
            var value = XDocument.Load(csproj).Descendants().FirstOrDefault(e => e.Name.LocalName == "TargetFrameworks")?.Value;
            if (value is null || value.Contains("$(", StringComparison.Ordinal))
            {
                return [];
            }
            return [.. value.Split(';', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries)];
        }
        catch (Exception e) when (e is System.Xml.XmlException or IOException or UnauthorizedAccessException)
        {
            return [];
        }
    }

    /// <summary>SDK 形式か、<c>PackageReference</c> を使う csproj。読めなければ調べる側に倒す。</summary>
    static bool UsesPackageRestore(string csproj)
    {
        try
        {
            var root = XDocument.Load(csproj).Root;
            if (root is null)
            {
                return true;
            }
            return root.Attribute("Sdk") is not null
                || root.Descendants().Any(e =>
                    e.Name.LocalName is "Sdk" or "PackageReference"
                    || (e.Name.LocalName == "Import" && e.Attribute("Sdk") is not null));
        }
        catch (Exception e) when (e is System.Xml.XmlException or IOException or UnauthorizedAccessException)
        {
            return true;
        }
    }

    /// <summary>
    /// ファイルの変更を読み直す。<c>MSBuildWorkspace</c> が最初に読んだのと同じ読み方にする
    /// (BOM と UTF-8 を見て、どちらでもなければ OS の既定のコードページ)。Unity の読み方(UTF-8 に固定)とは違う。
    /// </summary>
    public static SourceText ReadText(string path) =>
        new FileTextLoader(path, defaultEncoding: null)
            .LoadTextAndVersionAsync(new LoadTextOptions(SourceHashAlgorithm.Sha256), CancellationToken.None)
            .GetAwaiter().GetResult().Text;

    static bool SamePath(string? a, string b) => string.Equals(a, b, StringComparison.OrdinalIgnoreCase);

    /// <summary>BuildHost の例外はスタックトレースまで含んで長いので、最初の数行だけにする。</summary>
    static string FirstLines(string message) =>
        string.Join(' ', message.Split('\n').Select(l => l.Trim()).Where(l => l.Length > 0).Take(3));
}
