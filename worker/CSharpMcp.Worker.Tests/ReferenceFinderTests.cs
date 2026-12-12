namespace CSharpMcp.Worker.Tests;

public class ReferenceFinderTests : IDisposable
{
    readonly FakeUnityProject _p = Sample.Create();
    readonly WorkspaceHost _host = new();

    public ReferenceFinderTests()
    {
        _host.Load(_p.Root);
    }

    public void Dispose() => _p.Dispose();

    Task<FindReferencesResult> Find(string path, string needle, int occurrence = 1, string kind = "all")
    {
        var (line, column) = _p.Locate(path, needle, occurrence);
        return _host.FindReferencesAsync(path, line, column, kind, CancellationToken.None);
    }

    static string Show(FindReferencesResult r) =>
        string.Join("\n", r.References.Select(x => $"{x.Kind} {x.Path}:{x.Line}:{x.Column}"));

    [Fact]
    public async Task FindsDefinitionAndCallsAcrossProjects()
    {
        var r = await Find(Sample.HealthPath, "TakeDamage", occurrence: 2);

        var (defLine, defColumn) = _p.Locate(Sample.HealthPath, "TakeDamage", 2);
        var (callLine, callColumn) = _p.Locate(Sample.PlayerPath, "TakeDamage");
        Assert.Equal("TakeDamage", r.Symbol.Name);
        Assert.Equal("Method", r.Symbol.Kind);
        Assert.Contains(r.References, x => x is { Kind: "def", Path: Sample.HealthPath } && x.Line == defLine && x.Column == defColumn);
        Assert.Contains(r.References, x => x is { Kind: "call", Path: Sample.PlayerPath } && x.Line == callLine && x.Column == callColumn);
    }

    [Fact]
    public async Task ClassifiesWritesAndReads()
    {
        var r = await Find(Sample.HealthPath, "Current");

        var (writeLine, _) = _p.Locate(Sample.HealthPath, "Current", 2);
        var (readLine, _) = _p.Locate(Sample.PlayerPath, "Current");
        Assert.Contains(r.References, x => x is { Kind: "write", Path: Sample.HealthPath } && x.Line == writeLine);
        Assert.Contains(r.References, x => x is { Kind: "read", Path: Sample.PlayerPath } && x.Line == readLine);
    }

    [Fact]
    public async Task IncrementIsAWrite()
    {
        var r = await Find(Sample.PlayerPath, "frames");

        var (line, _) = _p.Locate(Sample.PlayerPath, "frames", 2);
        Assert.Contains(r.References, x => x.Kind == "write" && x.Line == line);
    }

    [Fact]
    public async Task WritesFilterReturnsOnlyWrites()
    {
        var r = await Find(Sample.HealthPath, "Current", kind: "writes");

        Assert.NotEmpty(r.References);
        Assert.All(r.References, x => Assert.Equal("write", x.Kind));
    }

    [Fact]
    public async Task FindsImplementationsOfAnInterfaceMember()
    {
        var r = await Find(Sample.HealthPath, "TakeDamage", occurrence: 1, kind: "implementations");

        var (implLine, _) = _p.Locate(Sample.HealthPath, "TakeDamage", 2);
        Assert.Contains(r.References, x => x.Kind == "impl" && x.Line == implLine);
        Assert.All(r.References, x => Assert.Equal("impl", x.Kind));
    }

    [Fact]
    public async Task FindsImplementationsOfAnInterface()
    {
        var r = await Find(Sample.HealthPath, "IDamageable", occurrence: 1, kind: "implementations");

        var (line, _) = _p.Locate(Sample.HealthPath, "class Health");
        Assert.Contains(r.References, x => x.Kind == "impl" && x.Line == line);
    }

    [Fact]
    public async Task CallsFilterReturnsOnlyCallsToThatImplementation()
    {
        // Enemy.TakeDamage の呼び出し（同じインターフェースの別の実装）は含めない。
        // メソッドグループ（health.TakeDamage を delegate に渡す）は呼び出しではない。
        var r = await Find(Sample.HealthPath, "TakeDamage", occurrence: 2, kind: "calls");

        var (line, column) = _p.Locate(Sample.PlayerPath, "health.TakeDamage(speed)");
        var call = Assert.Single(r.References);
        Assert.Equal(("call", line, column + "health.".Length), (call.Kind, call.Line, call.Column));
    }

    [Fact]
    public async Task MethodGroupIsAReferenceNotACall()
    {
        var r = await Find(Sample.HealthPath, "TakeDamage", occurrence: 2);

        var (line, _) = _p.Locate(Sample.PlayerPath, "System.Action<int> hit");
        Assert.Contains(r.References, x => x.Kind == "ref" && x.Line == line);
    }

    [Fact]
    public async Task InterfaceMemberIncludesCallsToEveryImplementation()
    {
        var r = await Find(Sample.HealthPath, "TakeDamage", occurrence: 1, kind: "calls");

        Assert.Equal(2, r.References.Count);
    }

    [Fact]
    public async Task TypeSearchDoesNotRepeatConstructorCalls()
    {
        var r = await Find(Sample.EnemyPath, "Enemy", kind: "all");

        var (line, _) = _p.Locate(Sample.PlayerPath, "new Enemy()");
        var atNew = r.References.Where(x => x.Path == Sample.PlayerPath && x.Line == line).ToList();
        Assert.Equal("call", Assert.Single(atNew).Kind);
    }

    [Fact]
    public async Task ExtensionMethodCanBeSearchedFromItsCallSite()
    {
        const string path = "Assets/Ext.cs";
        _p.Write(path, """
            public static class Ext
            {
                public static void Poke(this int value) {}
                static void Run(int n) { n.Poke(); Ext.Poke(n); }
            }
            """);
        _host.FilesChanged([path]);

        var fromDeclaration = await Find(path, "Poke", occurrence: 1);
        var fromCall = await Find(path, "Poke", occurrence: 2);

        Assert.Equal(3, fromDeclaration.References.Count);
        Assert.Equal(Show(fromDeclaration), Show(fromCall));
    }

    [Fact]
    public async Task ResultsAreSortedByPathThenPosition()
    {
        var r = await Find(Sample.HealthPath, "Current");

        var sorted = r.References
            .OrderBy(x => x.Path, StringComparer.Ordinal)
            .ThenBy(x => x.Line)
            .ThenBy(x => x.Column)
            .ToList();
        Assert.Equal(sorted, r.References);
    }

    [Fact]
    public async Task FlagsUnityMessagesAndSerializedFields()
    {
        Assert.True((await Find(Sample.PlayerPath, "Update")).Symbol.UnityMessage);
        Assert.True((await Find(Sample.PlayerPath, "speed")).Symbol.SerializedField);
        Assert.True((await Find(Sample.PlayerPath, "health")).Symbol.SerializedField);
        Assert.False((await Find(Sample.PlayerPath, "frames")).Symbol.SerializedField);
        Assert.False((await Find(Sample.PlayerPath, "EditorOnly")).Symbol.SerializedField); // static
        Assert.False((await Find(Sample.HealthPath, "Current")).Symbol.SerializedField); // MonoBehaviour ではない
        Assert.False((await Find(Sample.HealthPath, "TakeDamage", 2)).Symbol.UnityMessage);
    }

    [Fact]
    public async Task PicksUpChangedFiles()
    {
        var before = await Find(Sample.HealthPath, "TakeDamage", occurrence: 2, kind: "calls");
        _p.Write(Sample.PlayerPath, Sample.Player.Replace(
            "health.TakeDamage(speed);",
            "health.TakeDamage(speed);\n        health.TakeDamage(1);"));

        _host.FilesChanged([Sample.PlayerPath]);

        var after = await Find(Sample.HealthPath, "TakeDamage", occurrence: 2, kind: "calls");
        Assert.Equal(before.References.Count + 1, after.References.Count);
    }

    [Fact]
    public void UnreadableFileDoesNotStopTheOthers()
    {
        _p.Write(Sample.HealthPath, Sample.Health + "// edited");
        _p.Write(Sample.PlayerPath, Sample.Player + "// edited");

        using (FakeUnityProject.MakeUnreadable(Path.Combine(_p.Root, Sample.HealthPath)))
        {
            _host.FilesChanged([Sample.HealthPath, Sample.PlayerPath]);
        }

        string TextOf(string name) => _host.Solution!.Projects
            .SelectMany(p => p.Documents).Single(d => d.Name == name).GetTextAsync().Result.ToString();
        Assert.EndsWith("// edited", TextOf("Player.cs"));
        Assert.False(TextOf("Health.cs").EndsWith("// edited", StringComparison.Ordinal));
    }

    [Fact]
    public void UnreadableFileFailsTheFirstLoad()
    {
        var host = new WorkspaceHost();
        using (FakeUnityProject.MakeUnreadable(Path.Combine(_p.Root, Sample.HealthPath)))
        {
            var e = Record.Exception(() => host.Load(_p.Root));
            Assert.True(e is IOException or UnauthorizedAccessException, e?.ToString() ?? "no exception");
        }
        Assert.Null(host.Solution);
    }

    [Fact]
    public void UnreadableFileKeepsThePreviousProjectsOnReload()
    {
        var before = _host.Solution;
        _p.Write(Sample.HealthPath, Sample.Health + "// edited");
        using (FakeUnityProject.MakeUnreadable(Path.Combine(_p.Root, Sample.HealthPath)))
        {
            var e = Record.Exception(() => _host.Load(_p.Root));
            Assert.True(e is IOException or UnauthorizedAccessException, e?.ToString() ?? "no exception");
        }
        Assert.Same(before, _host.Solution);
    }

    [Fact]
    public void NewFileGoesToTheProjectOfItsAsmdef()
    {
        _p.Write("Assets/Core/Game.Core.asmdef", """{ "name": "Game.Core", "references": [] }""");
        _p.Write("Assets/Core/Sub/Armor.cs", "namespace Game.Core { public class Armor {} }");
        _p.Write("Assets/Loose.cs", "public class Loose {}");

        _host.FilesChanged(["Assets/Core/Sub/Armor.cs", "Assets/Loose.cs"]);

        string ProjectOf(string name) => _host.Solution!.Projects
            .Single(p => p.Documents.Any(d => d.Name == name)).Name;
        Assert.Equal("Game.Core", ProjectOf("Armor.cs"));
        Assert.Equal("Assembly-CSharp", ProjectOf("Loose.cs"));
    }

    [Fact]
    public void RemovedFolderRemovesItsDocuments()
    {
        Directory.Delete(Path.Combine(_p.Root, "Assets", "Core"), recursive: true);

        _host.FilesChanged(["Assets/Core"]);

        Assert.DoesNotContain(_host.Solution!.Projects.SelectMany(p => p.Documents), d => d.Name == "Health.cs");
    }

    [Fact]
    public void MovedFolderAddsItsFiles()
    {
        _p.Write("Assets/Moved/Deep/Shield.cs", "public class Shield {}");

        _host.FilesChanged(["Assets/Moved"]);

        Assert.Contains(_host.Solution!.Projects.SelectMany(p => p.Documents), d => d.Name == "Shield.cs");
    }

    [Fact]
    public void ReloadKeepsFilesNotYetInAnyCsproj()
    {
        _p.Write("Assets/Loose.cs", "public class Loose {}");
        _host.FilesChanged(["Assets/Loose.cs"]);

        _host.Load(_p.Root);

        Assert.Contains(_host.Solution!.Projects.SelectMany(p => p.Documents), d => d.Name == "Loose.cs");
    }

    [Fact]
    public void FailedReloadKeepsThePreviousWorkspace()
    {
        foreach (var csproj in Directory.GetFiles(_p.Root, "*.csproj"))
        {
            File.Delete(csproj);
        }

        var status = _host.Load(_p.Root);

        Assert.Equal("degraded", status.State);
        Assert.Contains(status.Warnings, w => w.Contains("previous", StringComparison.Ordinal));
        Assert.NotNull(_host.Solution);
    }

    [Fact]
    public async Task DeletedFilesAreRemoved()
    {
        File.Delete(Path.Combine(_p.Root, Sample.PlayerPath));

        _host.FilesChanged([Sample.PlayerPath]);

        var r = await Find(Sample.HealthPath, "TakeDamage", occurrence: 2, kind: "calls");
        Assert.Empty(r.References);
    }

    [Fact]
    public async Task UnknownFileIsAnError()
    {
        var e = await Assert.ThrowsAsync<RpcException>(() =>
            _host.FindReferencesAsync("Assets/Nope.cs", 1, 1, "all", CancellationToken.None));
        Assert.Contains("Assets/Nope.cs", e.Message);
    }

    [Fact]
    public async Task PositionWithoutSymbolIsAnError()
    {
        // 3 行目は空行
        await Assert.ThrowsAsync<RpcException>(() =>
            _host.FindReferencesAsync(Sample.PlayerPath, 3, 1, "all", CancellationToken.None));
        await Assert.ThrowsAsync<RpcException>(() =>
            _host.FindReferencesAsync(Sample.PlayerPath, 999, 1, "all", CancellationToken.None));
    }

    [Fact]
    public async Task UnknownKindIsAnError()
    {
        await Assert.ThrowsAsync<RpcException>(() => Find(Sample.HealthPath, "Current", kind: "bogus"));
    }

    [Fact]
    public async Task NotLoadedIsAnError()
    {
        var e = await Assert.ThrowsAsync<RpcException>(() =>
            new WorkspaceHost().FindReferencesAsync(Sample.PlayerPath, 1, 1, "all", CancellationToken.None));
        Assert.Equal(RpcException.NotReady, e.Code);
    }

    [Fact]
    public async Task UnityUsesOnlyTheFirstProjectOfAFileThatSeveralProjectsCompile()
    {
        // "Player projects" を有効にすると、Unity は同じファイルを Assembly-CSharp と Assembly-CSharp.Player の両方に入れる。
        // .NET のように全プロジェクトのシンボルを起点にすると Unity の結果が変わるので、実規模で比べるまでは今のまま
        // (名前順で最初のプロジェクトだけを使う)にしておく
        using var p = new FakeUnityProject();
        p.Write("Assets/Both.cs", """
            public class Both
            {
            #if UNITY_EDITOR
                public void EditorOnly() { }
            #else
                public void PlayerOnly() { }
            #endif
            }
            """);
        p.Csproj("Assembly-CSharp", ["Assets/Both.cs"]);
        p.Csproj("Assembly-CSharp.Player", ["Assets/Both.cs"], defines: "DEBUG;TRACE");
        var host = new WorkspaceHost();
        host.Load(p.Root);

        var (line, column) = p.Locate("Assets/Both.cs", "PlayerOnly");
        var e = await Assert.ThrowsAsync<RpcException>(() =>
            host.FindReferencesAsync("Assets/Both.cs", line, column, "all", CancellationToken.None));

        Assert.Equal(RpcException.RequestFailed, e.Code);
        Assert.Contains("no symbol", e.Message, StringComparison.Ordinal);
    }
}
