namespace CSharpMcp.Worker.Tests;

/// <summary>
/// .NET のプロジェクトでの参照検索。ターゲットが複数のプロジェクト(Lib は net8.0 と net10.0)、
/// ルートの外の文書、<c>obj/</c> の生成ファイル。
/// </summary>
public class MultiTargetReferenceTests(DotnetWorkspaceTests.Restored restored) : IClassFixture<DotnetWorkspaceTests.Restored>
{
    DotnetProbe P => restored.Probe;

    WorkspaceHost Load(string root, string entry)
    {
        var host = new WorkspaceHost();
        Assert.Equal("ready", host.LoadDotnet(root, [entry]).State);
        return host;
    }

    /// <summary><paramref name="needle"/> が <paramref name="occurrence"/> 回目に現れる位置(1 始まり、列は UTF-16)。</summary>
    (int Line, int Column) Locate(string relativePath, string needle, int occurrence = 1)
    {
        var lines = File.ReadAllText(P.Full(relativePath)).Replace("\r\n", "\n", StringComparison.Ordinal).Split('\n');
        var seen = 0;
        for (var i = 0; i < lines.Length; i++)
        {
            for (var from = 0; (from = lines[i].IndexOf(needle, from, StringComparison.Ordinal)) >= 0; from += needle.Length)
            {
                if (++seen == occurrence)
                {
                    return (i + 1, from + 1);
                }
            }
        }
        throw new InvalidOperationException($"'{needle}' #{occurrence} not found in {relativePath}");
    }

    string At(string kind, string path, string needle, int occurrence = 1)
    {
        var (line, column) = Locate(path, needle, occurrence);
        return $"{kind} {path}:{line}:{column}";
    }

    /// <summary>結果が <paramref name="expected"/> と(順を問わず)同じこと。</summary>
    static void AssertResults(string[] expected, FindReferencesResult r, string prefix = "") =>
        Assert.Equal(
            expected.Order(StringComparer.Ordinal),
            r.References.Select(x => $"{x.Kind} {prefix}{x.Path}:{x.Line}:{x.Column}").Order(StringComparer.Ordinal));

    Task<FindReferencesResult> Find(WorkspaceHost host, string path, string needle, int occurrence = 1, string kind = "all", string? root = null)
    {
        var (line, column) = Locate(root is null ? path : $"{root}/{path}", needle, occurrence);
        return host.FindReferencesAsync(path, line, column, kind, CancellationToken.None);
    }

    [Fact]
    public async Task OverrideInAProjectThatUsesOnlyTheOtherTargetIsFound()
    {
        var host = Load(P.Root, DotnetProbe.Slnx);

        // App は Lib の net10.0 だけを参照する。net8.0 の Base.Run だけを起点にすると、Derived.Run が漏れる
        var all = await Find(host, "Lib/Base.cs", "Run");
        var implementations = await Find(host, "Lib/Base.cs", "Run", kind: "implementations");

        AssertResults(
            [At("def", "Lib/Base.cs", "Run"), At("impl", "App/Derived.cs", "Run"), At("call", "App/Derived.cs", "Run", 2)],
            all);
        AssertResults([At("impl", "App/Derived.cs", "Run")], implementations);
    }

    [Fact]
    public async Task SymbolThatOnlyOneTargetHasIsFoundInEitherBranchOfTheIf()
    {
        var host = Load(P.Root, DotnetProbe.Slnx);

        // 1 つ目の Hello は net10.0 にだけ、2 つ目は net8.0 にだけある
        var net10 = await Find(host, "Lib/Greeter.cs", "Hello", 1);
        var net8 = await Find(host, "Lib/Greeter.cs", "Hello", 2);

        AssertResults(
            [At("call", "App/Program.cs", "Hello"), At("def", "Lib/Greeter.cs", "Hello", 1)],
            net10);
        AssertResults([At("def", "Lib/Greeter.cs", "Hello", 2)], net8);
    }

    [Fact]
    public async Task CallThatResolvesToADifferentOverloadInEachTargetFindsBoth()
    {
        var host = Load(P.Root, DotnetProbe.Slnx);

        // Take(1) は net10.0 では Take(long)、net8.0 では Take(int)
        var all = await Find(host, "Lib/Overloads.cs", "Take", 3);
        var calls = await Find(host, "Lib/Overloads.cs", "Take", 3, kind: "calls");

        AssertResults(
            [At("def", "Lib/Overloads.cs", "Take", 1), At("def", "Lib/Overloads.cs", "Take", 2), At("call", "Lib/Overloads.cs", "Take", 3)],
            all);
        AssertResults([At("call", "Lib/Overloads.cs", "Take", 3)], calls);
    }

    [Fact]
    public async Task CallsFilterAlsoFindsCallsThroughTheOtherTarget()
    {
        var host = Load(P.Root, DotnetProbe.Slnx);

        var calls = await Find(host, "Lib/Base.cs", "Run", kind: "calls");

        AssertResults([At("call", "App/Derived.cs", "Run", 2)], calls);
    }

    [Fact]
    public async Task ReferencesInGeneratedFilesUnderObjAreLeftOutAndCounted()
    {
        var host = Load(P.Root, DotnetProbe.Slnx);

        // App.csproj の <Using Include="Lib.Base" Alias="BaseAlias" /> で、obj/ の GlobalUsings.g.cs に参照がある
        var r = await Find(host, "Lib/Base.cs", "Base");

        AssertResults(
            [At("def", "Lib/Base.cs", "Base"), At("impl", "App/Derived.cs", "Derived"), At("ref", "App/Derived.cs", "Base")],
            r);
        Assert.Equal(1, r.GeneratedExcluded);
        Assert.Equal(0, r.OutsideRoot);
    }

    [Fact]
    public async Task OutputOfSourceGeneratorsIsNotReturnedNorCountedAsOutsideTheRoot()
    {
        var host = Load(P.Root, DotnetProbe.Slnx);

        // 生成されたコードにも partial class Patterns の宣言がある
        var type = await Find(host, "App/Patterns.cs", "Patterns");
        var method = await Find(host, "App/Patterns.cs", "Letters");

        AssertResults([At("def", "App/Patterns.cs", "Patterns")], type);
        AssertResults([At("def", "App/Patterns.cs", "Letters"), At("call", "App/Patterns.cs", "Letters", 2)], method);
        Assert.Equal(0, type.OutsideRoot);
        Assert.Equal(0, type.GeneratedExcluded);
    }

    [Fact]
    public async Task ReferencesOutsideTheRootAreLeftOutAndCounted()
    {
        // ルートを App にすると、Lib はルートの外になる
        var host = Load(P.Full("App"), "../" + DotnetProbe.Slnx);

        var r = await Find(host, "Derived.cs", "Base", root: "App");

        AssertResults(
            [At("impl", "App/Derived.cs", "Derived"), At("ref", "App/Derived.cs", "Base")],
            r, "App/");
        Assert.Equal(1, r.OutsideRoot); // Lib/Base.cs の宣言。ターゲットが 2 つでも同じ位置は 1 回
        Assert.Equal(1, r.GeneratedExcluded);
    }
}
