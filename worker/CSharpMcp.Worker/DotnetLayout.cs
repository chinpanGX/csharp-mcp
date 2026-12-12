using Microsoft.CodeAnalysis;

namespace CSharpMcp.Worker;

/// <summary>
/// 読み込んだ時点の、.NET のプロジェクトとフォルダの対応。新しい .cs をどのプロジェクトに入れるか、
/// 読み直しが要るかを決めるのに使う(<c>docs/dotnet-plan.md</c> の「ファイルの追加と削除」)。
/// </summary>
internal sealed class DotnetLayout
{
    /// <summary>
    /// 探さないフォルダの名前(構文の層の .NET の除外と同じ。<c>.</c> で始まる名前も除く)。
    /// SDK の既定の取り込みが外すのはプロジェクト自身の bin/ と obj/ だけだが、構文の層に合わせてどの深さでも外す。
    /// </summary>
    static readonly HashSet<string> s_excludedNames = new(StringComparer.Ordinal) { "bin", "obj", "node_modules" };

    /// <summary>検索しない(XAML や Razor からの参照は返らない)ので、あれば知らせるファイルの種類。</summary>
    static readonly string[] s_notSearchedKinds = ["xaml", "razor", "cshtml"];

    /// <param name="Dir">csproj のフォルダ(末尾に区切りを付ける)。</param>
    /// <param name="Default">ドキュメントが「csproj のフォルダの下の全 .cs」と一致する(既定の取り込みのまま)。</param>
    sealed record ProjectFolder(ProjectId Id, string Dir, bool Default);

    readonly List<ProjectFolder> _projects;

    /// <summary>csproj のフォルダの下にあるが、どのプロジェクトのドキュメントでもない .cs(<c>Compile Remove</c> で外したものなど)。</summary>
    readonly HashSet<string> _removed;

    /// <summary>フォルダの外のファイルを取り込むプロジェクト(<c>../Shared/**/*.cs</c> など)がある。</summary>
    readonly bool _includesOutside;

    /// <summary>csproj のフォルダの下にある <see cref="s_notSearchedKinds"/>。</summary>
    public IReadOnlyList<string> NotSearchedFiles { get; }

    DotnetLayout(List<ProjectFolder> projects, HashSet<string> removed, bool includesOutside, IReadOnlyList<string> notSearchedFiles)
    {
        _projects = projects;
        _removed = removed;
        _includesOutside = includesOutside;
        NotSearchedFiles = notSearchedFiles;
    }

    public static DotnetLayout Create(Solution solution)
    {
        var walked = new Dictionary<string, (HashSet<string> Sources, HashSet<string> Kinds)>(StringComparer.OrdinalIgnoreCase);
        var projects = new List<ProjectFolder>();
        var documents = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var onDisk = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var includesOutside = false;
        foreach (var project in solution.Projects)
        {
            if (Path.GetDirectoryName(project.FilePath) is not { } csprojDir)
            {
                continue;
            }
            var dir = csprojDir.TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;
            if (!walked.TryGetValue(dir, out var found))
            {
                // shortcut: 入れ子のプロジェクトのフォルダは、親を歩くときにも歩く。遅ければ、1 回の歩きで分ける
                walked[dir] = found = Walk(dir);
            }
            var docs = project.Documents
                .Select(d => d.FilePath)
                .OfType<string>()
                .Where(f => !IsExcludedUnder(dir, f))
                .ToHashSet(StringComparer.OrdinalIgnoreCase);
            var outside = docs.Any(f => !f.StartsWith(dir, StringComparison.OrdinalIgnoreCase));
            includesOutside |= outside;
            projects.Add(new ProjectFolder(project.Id, dir, !outside && docs.SetEquals(found.Sources)));
            documents.UnionWith(docs);
            onDisk.UnionWith(found.Sources);
        }
        onDisk.ExceptWith(documents);
        var kinds = s_notSearchedKinds.Where(k => walked.Values.Any(w => w.Kinds.Contains(k))).ToList();
        return new DotnetLayout(projects, onDisk, includesOutside, kinds);
    }

    /// <summary>
    /// 新しい .cs(フルパス)を入れるプロジェクトと、読み直しが要るか。
    /// 入れるのは、ファイルを含むフォルダの csproj のうち、既定の取り込みのままのもの(入れ子なら親も、ターゲットが複数なら全部)。
    /// ほかに既定の取り込みでないものがあれば、MSBuild に聞き直す(読み直す)。
    /// </summary>
    public (IReadOnlyList<ProjectId> AddTo, bool Reload) PlanAddition(string fullPath)
    {
        if (_removed.Contains(fullPath))
        {
            return ([], false); // 外してあるファイル。保存するたびに読み直さない
        }
        var owners = _projects
            .Where(p => fullPath.StartsWith(p.Dir, StringComparison.OrdinalIgnoreCase) && !IsExcludedUnder(p.Dir, fullPath))
            .ToList();
        if (owners.Count == 0)
        {
            return ([], _includesOutside);
        }
        return ([.. owners.Where(p => p.Default).Select(p => p.Id)], owners.Any(p => !p.Default));
    }

    /// <summary><paramref name="root"/> から <paramref name="path"/> までに、探さないフォルダがある。</summary>
    public static bool IsExcludedUnder(string root, string path)
    {
        var rel = Path.GetRelativePath(root, path);
        if (rel.StartsWith("..", StringComparison.Ordinal) || Path.IsPathRooted(rel))
        {
            // ルートの外。artifacts/obj/... のような生成物の置き場は、パス全体で見る
            rel = path;
        }
        var parts = rel.Split(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar);
        return parts.SkipLast(1).Any(IsExcludedName);
    }

    static bool IsExcludedName(string name) => s_excludedNames.Contains(name) || name.StartsWith('.');

    /// <summary>フォルダの下の .cs と、<see cref="s_notSearchedKinds"/> の種類。探さないフォルダには入らない。</summary>
    static (HashSet<string> Sources, HashSet<string> Kinds) Walk(string dir)
    {
        var sources = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var kinds = new HashSet<string>(StringComparer.Ordinal);
        var options = new EnumerationOptions { IgnoreInaccessible = true, RecurseSubdirectories = false, AttributesToSkip = FileAttributes.ReparsePoint };
        var pending = new Stack<string>([dir]);
        while (pending.TryPop(out var current))
        {
            try
            {
                foreach (var file in Directory.EnumerateFiles(current, "*", options))
                {
                    var ext = Path.GetExtension(file).TrimStart('.').ToLowerInvariant();
                    if (ext == "cs")
                    {
                        sources.Add(file);
                    }
                    else if (s_notSearchedKinds.Contains(ext))
                    {
                        kinds.Add(ext);
                    }
                }
                foreach (var sub in Directory.EnumerateDirectories(current, "*", options))
                {
                    if (!IsExcludedName(Path.GetFileName(sub)))
                    {
                        pending.Push(sub);
                    }
                }
            }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException)
            {
                Console.Error.WriteLine($"csharp-mcp-worker: cannot list {current}: {e.Message}");
            }
        }
        return (sources, kinds);
    }
}
