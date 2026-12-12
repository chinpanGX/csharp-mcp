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

    /// <summary>
    /// 検索しない(XAML や Razor からの参照は返らない)ので、あれば知らせるファイルの拡張子と種類。
    /// Avalonia の .axaml も XAML として数える。
    /// </summary>
    static readonly Dictionary<string, string> s_notSearched = new(StringComparer.OrdinalIgnoreCase)
    {
        [".xaml"] = "xaml",
        [".axaml"] = "xaml",
        [".razor"] = "razor",
        [".cshtml"] = "cshtml",
    };

    static readonly string[] s_notSearchedOrder = ["xaml", "razor", "cshtml"];

    /// <param name="Dir">csproj のフォルダ(末尾に区切りを付ける)。</param>
    /// <param name="Default">ドキュメントが「csproj のフォルダの下の全 .cs」と一致する(既定の取り込みのまま)。</param>
    sealed record ProjectFolder(ProjectId Id, string Dir, bool Default);

    readonly List<ProjectFolder> _projects;

    /// <summary>
    /// 読み込む前にディスクにあったが、どのプロジェクトのドキュメントでもない .cs(<c>Compile Remove</c> で外したものなど)。
    /// csproj のフォルダの下のもの。フォルダの外を取り込むプロジェクトがあるときは、ルートの下のもの。
    /// </summary>
    readonly HashSet<string> _removed;

    /// <summary>フォルダの外のファイルを取り込むプロジェクト(<c>../Shared/**/*.cs</c> など)がある。</summary>
    readonly bool _includesOutside;

    /// <summary>csproj のフォルダの下にある、検索しないファイルの種類(xaml、razor、cshtml の順)。</summary>
    public IReadOnlyList<string> NotSearchedFiles { get; }

    DotnetLayout(List<ProjectFolder> projects, HashSet<string> removed, bool includesOutside, IReadOnlyList<string> notSearchedFiles)
    {
        _projects = projects;
        _removed = removed;
        _includesOutside = includesOutside;
        NotSearchedFiles = notSearchedFiles;
    }

    /// <summary>
    /// 読み込みを始める前のルートの下の .cs と、検索しないファイル。MSBuild が glob を評価したあとにできたファイルを、
    /// 外してあるファイルと取り違えないよう、読み込みの前に歩く(読み込みの間にできたファイルは、ここに入らず、新しいファイルとして扱われる)。
    /// </summary>
    public sealed record Snapshot(HashSet<string> Sources, List<(string Path, string Kind)> NotSearched);

    public static Snapshot TakeSnapshot(string root) => Walk(WithSeparator(Path.GetFullPath(root)));

    public static DotnetLayout Create(Solution solution, string root, Snapshot before)
    {
        var projects = new List<ProjectFolder>();
        var documents = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var includesOutside = false;
        // フォルダの下の .cs を前方一致の範囲で取り出せるよう、並べておく
        var sorted = before.Sources.Order(StringComparer.OrdinalIgnoreCase).ToArray();
        foreach (var project in solution.Projects)
        {
            if (Path.GetDirectoryName(project.FilePath) is not { } csprojDir)
            {
                continue;
            }
            var dir = WithSeparator(csprojDir);
            var docs = project.Documents
                .Select(d => d.FilePath)
                .OfType<string>()
                .Where(f => !IsGenerated(root, dir, f))
                .ToHashSet(StringComparer.OrdinalIgnoreCase);
            documents.UnionWith(docs);
            var outside = docs.Any(f => !f.StartsWith(dir, StringComparison.OrdinalIgnoreCase));
            includesOutside |= outside;
            var sources = Under(sorted, dir).Where(f => !IsExcludedUnder(dir, f));
            // 読み込みの間にできたファイル(歩いたときになかったもの)は比べない
            var compared = docs.Where(before.Sources.Contains);
            projects.Add(new ProjectFolder(project.Id, dir, !outside && compared.ToHashSet(StringComparer.OrdinalIgnoreCase).SetEquals(sources)));
        }
        var removed = before.Sources.Where(f => !documents.Contains(f) && (includesOutside || projects.Any(p => f.StartsWith(p.Dir, StringComparison.OrdinalIgnoreCase))));
        var kinds = s_notSearchedOrder
            .Where(k => before.NotSearched.Any(n => n.Kind == k && projects.Any(p => n.Path.StartsWith(p.Dir, StringComparison.OrdinalIgnoreCase))))
            .ToList();
        return new DotnetLayout(projects, removed.ToHashSet(StringComparer.OrdinalIgnoreCase), includesOutside, kinds);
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

    /// <summary>
    /// <paramref name="root"/> から <paramref name="path"/> までに、探さないフォルダがある。
    /// <paramref name="path"/> がルートの外なら false(ルートより上の名前は見ない。<c>.worktrees/</c> の下のリポジトリなど)。
    /// </summary>
    public static bool IsExcludedUnder(string root, string path)
    {
        var rel = Path.GetRelativePath(root, path);
        if (rel == ".." || rel.StartsWith(".." + Path.DirectorySeparatorChar, StringComparison.Ordinal) || Path.IsPathRooted(rel))
        {
            return false;
        }
        return rel.Split(Path.DirectorySeparatorChar, Path.AltDirectorySeparatorChar).SkipLast(1).Any(IsExcludedName);
    }

    /// <summary>
    /// 生成物の置き場(obj/ など)のドキュメント。csproj のフォルダの下ならそこから、外ならルートから見る
    /// (artifacts の配置の <c>artifacts/obj/...</c> も外す)。
    /// </summary>
    static bool IsGenerated(string root, string dir, string path) =>
        path.StartsWith(dir, StringComparison.OrdinalIgnoreCase) ? IsExcludedUnder(dir, path) : IsExcludedUnder(root, path);

    static bool IsExcludedName(string name) => s_excludedNames.Contains(name) || name.StartsWith('.');

    /// <summary><paramref name="sorted"/>(大文字小文字を区別しない順)のうち、<paramref name="dir"/> の下のもの。</summary>
    static IEnumerable<string> Under(string[] sorted, string dir)
    {
        var i = Array.BinarySearch(sorted, dir, StringComparer.OrdinalIgnoreCase);
        for (i = i < 0 ? ~i : i; i < sorted.Length && sorted[i].StartsWith(dir, StringComparison.OrdinalIgnoreCase); i++)
        {
            yield return sorted[i];
        }
    }

    static string WithSeparator(string dir) => dir.TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar;

    /// <summary>
    /// フォルダの下を歩く。探さないフォルダには入らない。
    /// shortcut: シンボリックリンクやジャンクションの先は歩かない。MSBuild はたどるので、そのプロジェクトは「既定でない」になり、
    /// ファイルを足すたびに読み直す(結果は正しく、遅くなるだけ)。問題になったら、たどって循環を防ぐ
    /// </summary>
    static Snapshot Walk(string dir)
    {
        var snapshot = new Snapshot(new HashSet<string>(StringComparer.OrdinalIgnoreCase), []);
        var options = new EnumerationOptions { IgnoreInaccessible = true, RecurseSubdirectories = false, AttributesToSkip = FileAttributes.ReparsePoint };
        var pending = new Stack<DirectoryInfo>([new DirectoryInfo(dir)]);
        while (pending.TryPop(out var current))
        {
            try
            {
                foreach (var file in current.EnumerateFiles("*", options))
                {
                    if (file.Extension.Equals(".cs", StringComparison.OrdinalIgnoreCase))
                    {
                        snapshot.Sources.Add(file.FullName);
                    }
                    else if (s_notSearched.TryGetValue(file.Extension, out var kind))
                    {
                        snapshot.NotSearched.Add((file.FullName, kind));
                    }
                }
                foreach (var sub in current.EnumerateDirectories("*", options))
                {
                    if (!IsExcludedName(sub.Name))
                    {
                        pending.Push(sub);
                    }
                }
            }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException)
            {
                Console.Error.WriteLine($"csharp-mcp-worker: cannot list {current.FullName}: {e.Message}");
            }
        }
        return snapshot;
    }
}
