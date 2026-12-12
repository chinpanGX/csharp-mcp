using System.Xml.Linq;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.MSBuild;
using Microsoft.CodeAnalysis.Text;

namespace CSharpMcp.Worker;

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
    /// </summary>
    public static (Solution? Solution, LoadStatus Status) Load(string root, IReadOnlyList<string> entries)
    {
        var paths = entries.Select(e => WorkspaceHost.FullPath(root, e)).ToList();
        var warnings = new List<string>();
        // BuildHost(別プロセス)は読み込みが終わると自分で終わる。破棄したあとも Solution は使える
        using var workspace = MSBuildWorkspace.Create();
        workspace.RegisterWorkspaceFailedHandler(e =>
        {
            lock (warnings)
            {
                warnings.Add(FirstLines(e.Diagnostic.Message));
            }
        });
        Solution solution;
        try
        {
            if (paths is [var only] && IsSolution(only))
            {
                solution = workspace.OpenSolutionAsync(only).GetAwaiter().GetResult();
            }
            else
            {
                foreach (var path in paths)
                {
                    // 先に開いた csproj の参照として入ったものを、もう一度開くと例外になる
                    if (!workspace.CurrentSolution.Projects.Any(p => SamePath(p.FilePath, path)))
                    {
                        workspace.OpenProjectAsync(path).GetAwaiter().GetResult();
                    }
                }
                solution = workspace.CurrentSolution;
            }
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
            solution.Projects.Sum(p => p.DocumentIds.Count),
            0,
            WorkspaceHost.Limit(warnings),
            message);
        return (solution, status);
    }

    /// <summary>
    /// restore していないプロジェクトを警告に足す。restore していなくても MSBuildWorkspace は知らせないので、自分で調べる。
    /// <c>project.assets.json</c> がない、または参照 DLL が 1 つもないものを、restore していないとみなす。
    /// </summary>
    static bool NotRestored(Solution solution, List<string> warnings)
    {
        var found = false;
        foreach (var project in solution.Projects.OrderBy(p => p.Name, StringComparer.Ordinal))
        {
            if (project.FilePath is not { } csproj || !UsesPackageRestore(csproj))
            {
                continue; // packages.config のプロジェクトには、もともと project.assets.json がない
            }
            var assets = HasAssetsFile(project.CompilationOutputInfo.AssemblyPath);
            if (assets is null)
            {
                warnings.Add($"cannot tell whether {project.Name} is restored (no intermediate output path)");
            }
            else if (assets is false || project.MetadataReferences.Count == 0)
            {
                warnings.Add($"{project.Name} is not restored (no project.assets.json or no references); run `dotnet restore`");
                found = true;
            }
        }
        return found;
    }

    /// <summary>
    /// <c>obj/Debug/net8.0/Lib.dll</c> から上にたどって <c>project.assets.json</c> を探す。
    /// RID 付き(<c>obj/Debug/net8.0/win-x64/</c>)や artifacts の配置(<c>artifacts/obj/Lib/debug_net8.0/</c>)も届く深さまで。
    /// 場所が分からなければ null。
    /// </summary>
    static bool? HasAssetsFile(string? assemblyPath)
    {
        if (string.IsNullOrEmpty(assemblyPath) || Path.GetDirectoryName(assemblyPath) is not { } start)
        {
            return null;
        }
        var dir = new DirectoryInfo(start);
        for (var i = 0; i < 5 && dir is not null; i++, dir = dir.Parent)
        {
            if (File.Exists(Path.Combine(dir.FullName, "project.assets.json")))
            {
                return true;
            }
        }
        return false;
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
