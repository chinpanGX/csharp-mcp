using System.Text;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;

namespace CSharpMcp.Worker.Tests;

/// <summary>
/// csproj の読み直し。変わったドキュメントだけを更新しても、全体を読み込んだときと同じ中身になること。
/// </summary>
public class IncrementalReloadTests : IDisposable
{
    const string NewPath = "Assets/New.cs";

    readonly FakeUnityProject _p = Sample.Create();
    readonly WorkspaceHost _host = new();

    public void Dispose() => _p.Dispose();

    void Core(params string[] compile) => _p.Csproj("Game.Core", compile);

    void Game(params string[] compile) => _p.Csproj("Assembly-CSharp", compile, projectReferences: ["Game.Core"]);

    void EditCsproj(string from, string to, string name = "Assembly-CSharp")
    {
        var text = _p.Read(name + ".csproj");
        Assert.Contains(from, text);
        _p.Write(name + ".csproj", text.Replace(from, to));
    }

    string FullPath(string relative) => Path.GetFullPath(Path.Combine(_p.Root, relative));

    IReadOnlyList<ProjectId> Ids() => _host.Solution!.ProjectIds;

    static string Show(LoadStatus s) =>
        $"{s.State} projects={s.Projects} documents={s.Documents} unresolved={s.UnresolvedReferences} {string.Join("; ", s.Warnings)} {s.Message}";

    /// <summary>ワークスペースの中身を、比べられる文字列にする。</summary>
    static string Dump(WorkspaceHost host)
    {
        var sb = new StringBuilder();
        var solution = host.Solution!;
        foreach (var p in solution.Projects.OrderBy(p => p.Name, StringComparer.Ordinal))
        {
            var parse = (CSharpParseOptions)p.ParseOptions!;
            var options = (CSharpCompilationOptions)p.CompilationOptions!;
            sb.AppendLine($"project {p.Name} assembly={p.AssemblyName} lang={parse.LanguageVersion} nullable={options.NullableContextOptions} unsafe={options.AllowUnsafe}");
            sb.AppendLine("  defines " + string.Join(";", parse.PreprocessorSymbolNames));
            sb.AppendLine("  dlls " + string.Join(";", p.MetadataReferences.Select(r => $"{r.Display}={Identity(r)}")));
            sb.AppendLine("  projects " + string.Join(";", p.ProjectReferences.Select(r => solution.GetProject(r.ProjectId)!.Name)));
            sb.AppendLine("  analyzers " + string.Join(";", p.AnalyzerReferences.Select(a => a.FullPath)));
            foreach (var d in p.Documents.OrderBy(d => d.FilePath, StringComparer.Ordinal))
            {
                sb.AppendLine($"  document {d.FilePath} name={d.Name}\n{d.GetTextAsync().Result}");
            }
        }
        return sb.ToString();
    }

    // DLL を同じパスで差し替えたことが分かるように、モジュールの ID を見る
    static Guid Identity(MetadataReference reference) =>
        ((AssemblyMetadata)((PortableExecutableReference)reference).GetMetadata()).GetModules()[0].GetModuleVersionId();

    static string Dll(string source) => FakeUnityProject.BuildDll("Extra", source);

    string CopyDll(string source)
    {
        var path = Path.Combine(_p.Root, "Extra.dll");
        File.Copy(Dll(source), path, overwrite: true);
        return path;
    }

    void AddNewFile()
    {
        _p.Write(NewPath, "public class New { void F(Game.Core.Health h) { h.TakeDamage(1); } }");
        Game(Sample.PlayerPath, NewPath);
    }

    public static TheoryData<string> Changes => new(s_changes.Keys);

    static readonly Dictionary<string, Action<IncrementalReloadTests>> s_changes = new()
    {
        ["no change"] = _ => { },
        ["file added"] = t => t.AddNewFile(),
        ["file deleted"] = t =>
        {
            File.Delete(t.FullPath(Sample.EnemyPath));
            t.Core(Sample.HealthPath);
        },
        ["file deleted, csproj not rewritten yet"] = t => File.Delete(t.FullPath(Sample.EnemyPath)),
        ["file dropped from the csproj"] = t => t.Core(Sample.HealthPath),
        ["file moved to another folder"] = t =>
        {
            t._p.Write("Assets/Core/Sub/Enemy.cs", Sample.Enemy);
            File.Delete(t.FullPath(Sample.EnemyPath));
            t.Core(Sample.HealthPath, "Assets/Core/Sub/Enemy.cs");
        },
        ["file moved to another project"] = t =>
        {
            t.Core(Sample.HealthPath);
            t.Game(Sample.PlayerPath, Sample.EnemyPath);
        },
        ["file moved to another project and edited"] = t =>
        {
            t._p.Write(Sample.EnemyPath, Sample.Enemy + "\n// edited");
            t.Core(Sample.HealthPath);
            t.Game(Sample.PlayerPath, Sample.EnemyPath);
        },
        ["file shared by two projects"] = t => t.Game(Sample.PlayerPath, Sample.EnemyPath),
        ["file name changed in case only"] = t =>
        {
            File.Move(t.FullPath(Sample.EnemyPath), t.FullPath("Assets/Core/enemy.cs"));
            t.Core(Sample.HealthPath, "Assets/Core/enemy.cs");
        },
        ["file listed twice in different case"] = t => t.Core(Sample.HealthPath, Sample.EnemyPath, "Assets/Core/ENEMY.cs"),
        ["file edited without a notification"] = t => t._p.Write(Sample.EnemyPath, Sample.Enemy + "\n// edited"),
        ["file edited keeping its time"] = t =>
        {
            var time = File.GetLastWriteTimeUtc(t.FullPath(Sample.EnemyPath));
            t._p.Write(Sample.EnemyPath, Sample.Enemy.Replace("Enemy", "Anemy"));
            File.SetLastWriteTimeUtc(t.FullPath(Sample.EnemyPath), time);
        },
        ["loose file registered"] = t =>
        {
            t._p.Write(NewPath, "public class New {}");
            t._host.FilesChanged([NewPath]);
            t.Core(Sample.HealthPath, Sample.EnemyPath, NewPath);
        },
        ["loose file registered in another project and edited"] = t =>
        {
            t._p.Write(NewPath, "public class New {}");
            t._host.FilesChanged([NewPath]);
            t._p.Write(NewPath, "public class New { int edited; }");
            t.Core(Sample.HealthPath, Sample.EnemyPath, NewPath);
        },
        ["define"] = t => t.EditCsproj("UNITY_EDITOR;", ""),
        ["language version"] = t => t.EditCsproj("<LangVersion>9.0<", "<LangVersion>8.0<"),
        ["nullable"] = t => t.EditCsproj("<LangVersion>", "<Nullable>enable</Nullable><LangVersion>"),
        ["unsafe"] = t => t.EditCsproj("<LangVersion>", "<AllowUnsafeBlocks>true</AllowUnsafeBlocks><LangVersion>"),
        ["assembly name"] = t => t.EditCsproj("<AssemblyName>Assembly-CSharp<", "<AssemblyName>Other<"),
        ["project reference removed"] = t => t._p.Csproj("Assembly-CSharp", [Sample.PlayerPath]),
        ["project reference to a missing project"] = t => t._p.Csproj("Assembly-CSharp", [Sample.PlayerPath], projectReferences: ["Game.Core", "Nope"]),
        ["dll added"] = t => t._p.Csproj("Assembly-CSharp", [Sample.PlayerPath], projectReferences: ["Game.Core"], extraHintPaths: [t.CopyDll("public class A {}")]),
        ["dll missing"] = t => t._p.Csproj("Assembly-CSharp", [Sample.PlayerPath], projectReferences: ["Game.Core"], extraHintPaths: ["C:/nope/Missing.dll"]),
        ["analyzer added"] = t => t.EditCsproj("<Compile ", $"<Analyzer Include=\"{FakeUnityProject.EngineDll}\" /><Compile "),
        ["project added"] = t =>
        {
            t._p.Write(NewPath, "public class New {}");
            t._p.Csproj("Added", [NewPath]);
        },
        ["project removed"] = t =>
        {
            File.Delete(t.FullPath("Game.Core.csproj"));
        },
        ["broken csproj added"] = t => t._p.Write("Broken.csproj", "<Project>"),
        ["csproj broken"] = t => t._p.Write("Game.Core.csproj", "<Project>"),
    };

    [Theory]
    [MemberData(nameof(Changes))]
    public void ReloadEqualsAFreshLoad(string change)
    {
        _host.Load(_p.Root);
        s_changes[change](this);

        var status = _host.Load(_p.Root);

        var fresh = new WorkspaceHost();
        Assert.Equal(Show(fresh.Load(_p.Root)), Show(status));
        Assert.Equal(Dump(fresh), Dump(_host));
    }

    [Theory]
    [MemberData(nameof(Changes))]
    public void UndoingAChangeEqualsAFreshLoad(string change)
    {
        // 作り直しのあとの、次の読み直しも正しいこと
        var originals = Directory.GetFiles(_p.Root, "*", SearchOption.AllDirectories).ToDictionary(f => f, File.ReadAllBytes);
        _host.Load(_p.Root);
        s_changes[change](this);
        _host.Load(_p.Root);
        foreach (var f in Directory.GetFiles(_p.Root, "*", SearchOption.AllDirectories))
        {
            File.Delete(f);
        }
        foreach (var (f, bytes) in originals)
        {
            File.WriteAllBytes(f, bytes);
        }

        var status = _host.Load(_p.Root);

        var fresh = new WorkspaceHost();
        Assert.Equal(Show(fresh.Load(_p.Root)), Show(status));
        Assert.Equal(Dump(fresh), Dump(_host));
    }

    [Fact]
    public void AddingAFileKeepsTheProjects()
    {
        _host.Load(_p.Root);
        var ids = Ids();
        AddNewFile();

        _host.Load(_p.Root);

        Assert.Equal(ids, Ids());
    }

    [Fact]
    public async Task AddedFileIsSearched()
    {
        _host.Load(_p.Root);
        AddNewFile();

        _host.Load(_p.Root);

        var (line, column) = _p.Locate(Sample.HealthPath, "TakeDamage", 2);
        var r = await _host.FindReferencesAsync(Sample.HealthPath, line, column, "calls", CancellationToken.None);
        Assert.Contains(r.References, x => x.Path == NewPath);
    }

    [Fact]
    public void ReplacedDllIsReadAgain()
    {
        var dll = CopyDll("public class A {}");
        _p.Csproj("Assembly-CSharp", [Sample.PlayerPath], projectReferences: ["Game.Core"], extraHintPaths: [dll]);
        _host.Load(_p.Root);
        var ids = Ids();
        // Unity は DLL を作り直すとき、別のファイルに置き換える
        File.Delete(dll);
        CopyDll("public class A { public int Added; public int More; }");

        _host.Load(_p.Root);

        Assert.NotEqual(ids, Ids());
    }

    [Fact]
    public void MissingDllStaysReportedAfterAddingAFile()
    {
        _p.Csproj("Assembly-CSharp", [Sample.PlayerPath], projectReferences: ["Game.Core"], extraHintPaths: ["C:/nope/Missing.dll"]);
        var before = _host.Load(_p.Root);
        var ids = Ids();
        _p.Write(NewPath, "public class New {}");
        _p.Csproj("Assembly-CSharp", [Sample.PlayerPath, NewPath], projectReferences: ["Game.Core"], extraHintPaths: ["C:/nope/Missing.dll"]);

        var after = _host.Load(_p.Root);

        Assert.Equal("degraded", before.State);
        Assert.Equal(Show(before with { Documents = before.Documents + 1 }), Show(after));
        Assert.Equal(ids, Ids());
    }

    [Fact]
    public void RecoversWhenDeletedCsprojsComeBack()
    {
        var before = _host.Load(_p.Root);
        var csprojs = Directory.GetFiles(_p.Root, "*.csproj").ToDictionary(f => f, File.ReadAllText);
        foreach (var f in csprojs.Keys)
        {
            File.Delete(f);
        }
        Assert.Equal("degraded", _host.Load(_p.Root).State);
        foreach (var (f, text) in csprojs)
        {
            File.WriteAllText(f, text);
        }

        Assert.Equal(Show(before), Show(_host.Load(_p.Root)));
    }

    [Fact]
    public void FileThatDidNotChangeIsNotReadIntoTheSolutionAgain()
    {
        // csproj の読み直しのあとに、同じファイルの変更通知が届く(一括変更、ブランチの切り替え)。
        // 中身が同じなのに入れ替えると、そのプロジェクトと、それを参照するプロジェクトをコンパイルし直すことになる
        _host.Load(_p.Root);
        var before = _host.Solution;

        _host.FilesChanged([Sample.HealthPath, Sample.PlayerPath]);

        Assert.Same(before, _host.Solution);
    }

    // 大文字小文字を区別しないファイルシステム(Windows と、macOS の既定)が前提
    [Fact]
    public async Task PathInAnotherCaseUpdatesTheFile()
    {
        _host.Load(_p.Root);
        _p.Write(Sample.HealthPath, Sample.Health + "// edited");

        _host.FilesChanged([Sample.HealthPath.ToUpperInvariant()]);

        var document = _host.Solution!.Projects.SelectMany(p => p.Documents).Single(d => d.Name == "Health.cs");
        Assert.EndsWith("// edited", (await document.GetTextAsync()).ToString(), StringComparison.Ordinal);
    }

    [Fact]
    public void SeveralChangesInOneNotificationEqualAFreshLoad()
    {
        _host.Load(_p.Root);
        _p.Write(Sample.HealthPath, Sample.Health + "// edited");
        _p.Write(Sample.PlayerPath, _p.Read(Sample.PlayerPath) + "// edited");
        File.Delete(FullPath(Sample.EnemyPath));

        _host.FilesChanged([Sample.EnemyPath, Sample.HealthPath, Sample.PlayerPath, Sample.HealthPath]);

        var fresh = new WorkspaceHost();
        fresh.Load(_p.Root);
        Assert.Equal(Dump(fresh), Dump(_host));
    }

    [Fact]
    public void OldCompilationsAreReleased()
    {
        _host.Load(_p.Root);
        var old = Compile();
        _p.Write(Sample.HealthPath, Sample.Health + "// edited");
        _host.FilesChanged([Sample.HealthPath]);
        Compile();

        GC.Collect();
        GC.WaitForPendingFinalizers();
        GC.Collect();

        Assert.False(old.IsAlive);
    }

    // 呼び出し側のローカル変数に残らないように、別のメソッドにする
    [System.Runtime.CompilerServices.MethodImpl(System.Runtime.CompilerServices.MethodImplOptions.NoInlining)]
    WeakReference Compile() =>
        new(_host.Solution!.Projects.Single(p => p.Name == "Game.Core").GetCompilationAsync().GetAwaiter().GetResult());

    [Fact]
    public void ReplacedTargetOfALinkedDllIsReadAgain()
    {
        var target = CopyDll("public class A {}");
        var link = Path.Combine(_p.Root, "Link.dll");
        try
        {
            File.CreateSymbolicLink(link, target);
        }
        catch (Exception e) when (OperatingSystem.IsWindows() && e is IOException or UnauthorizedAccessException)
        {
            return; // Windows では、リンクを作る権限がないことがある（CI にはある）
        }
        _p.Csproj("Assembly-CSharp", [Sample.PlayerPath], projectReferences: ["Game.Core"], extraHintPaths: [link]);
        _host.Load(_p.Root);
        var ids = Ids();
        File.Delete(target);
        CopyDll("public class A { public int Added; public int More; }");

        _host.Load(_p.Root);

        Assert.NotEqual(ids, Ids());
    }

    [Fact]
    public void UnreadableDllIsReadOnTheNextReload()
    {
        var dll = CopyDll("public class A {}");
        _p.Csproj("Assembly-CSharp", [Sample.PlayerPath], projectReferences: ["Game.Core"], extraHintPaths: [dll]);
        using (FakeUnityProject.MakeUnreadable(dll))
        {
            Assert.Equal("degraded", _host.Load(_p.Root).State);
        }

        Assert.Equal("ready", _host.Load(_p.Root).State);
    }
}
