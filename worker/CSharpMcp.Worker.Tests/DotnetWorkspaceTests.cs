using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;

namespace CSharpMcp.Worker.Tests;

/// <summary>.NET のプロジェクトを <c>MSBuildWorkspace</c> で読み込む。</summary>
public class DotnetWorkspaceTests(DotnetWorkspaceTests.Restored restored) : IClassFixture<DotnetWorkspaceTests.Restored>
{
    /// <summary>読み取りだけのテストで使い回す、restore 済みの複製。</summary>
    public sealed class Restored : IDisposable
    {
        internal DotnetProbe Probe { get; } = DotnetProbe.Create();

        public void Dispose() => Probe.Dispose();
    }

    DotnetProbe P => restored.Probe;

    static string[] Names(Solution solution) =>
        [.. solution.Projects.Select(p => p.Name).Order(StringComparer.Ordinal)];

    [Fact]
    public async Task LoadsEveryProjectAndTargetOfTheSolution()
    {
        var host = new WorkspaceHost();

        var status = host.LoadDotnet(P.Root, [DotnetProbe.Slnx]);

        Assert.Equal("ready", status.State);
        Assert.Equal(4, status.Projects);
        var solution = host.Solution!;
        Assert.Equal(["App", "Lib(net10.0)", "Lib(net8.0)", "Tools"], Names(solution));
        var app = solution.Projects.Single(p => p.Name == "App");
        var errors = (await app.GetCompilationAsync())!.GetDiagnostics().Where(d => d.Severity == DiagnosticSeverity.Error);
        Assert.Empty(errors);
        var net10 = (CSharpParseOptions)solution.Projects.Single(p => p.Name == "Lib(net10.0)").ParseOptions!;
        Assert.Contains("FROM_PROPS", net10.PreprocessorSymbolNames);
        Assert.Contains("NET10_0", net10.PreprocessorSymbolNames);
        var net8 = (CSharpParseOptions)solution.Projects.Single(p => p.Name == "Lib(net8.0)").ParseOptions!;
        Assert.Contains("NET8_0", net8.PreprocessorSymbolNames);
        Assert.DoesNotContain("NET10_0", net8.PreprocessorSymbolNames);
    }

    [Fact]
    public void GeneratedUsingsAreLoadedButBinObjSourcesAndRemovedFilesAreNot()
    {
        var host = new WorkspaceHost();
        host.LoadDotnet(P.Root, [DotnetProbe.Slnx]);

        var files = host.Solution!.Projects.SelectMany(p => p.Documents).Select(d => Path.GetFileName(d.FilePath!)).ToList();

        Assert.Contains(files, f => f.EndsWith("GlobalUsings.g.cs", StringComparison.Ordinal));
        Assert.DoesNotContain("BinDummy.cs", files);
        Assert.DoesNotContain("ObjDummy.cs", files);
        Assert.DoesNotContain("Old.cs", files);
        Assert.Contains("Tool.cs", files);
    }

    [Fact]
    public void OpensTheSlnLikeTheSlnx()
    {
        var host = new WorkspaceHost();

        var status = host.LoadDotnet(P.Root, [DotnetProbe.Sln]);

        Assert.Equal("ready", status.State);
        Assert.Equal(["App", "Lib(net10.0)", "Lib(net8.0)", "Tools"], Names(host.Solution!));
    }

    [Fact]
    public void OpensSeveralProjectFilesEvenWhenOneReferencesAnother()
    {
        var host = new WorkspaceHost();

        // App が Lib を参照するので、App を開いた時点で Lib も入る
        var status = host.LoadDotnet(P.Root, ["App/App.csproj", "Lib/Lib.csproj"]);

        Assert.Equal("ready", status.State);
        Assert.Equal(["App", "Lib(net10.0)", "Lib(net8.0)"], Names(host.Solution!));
    }

    [Fact]
    public async Task ReadingAChangedShiftJisFileAgainKeepsTheWorkspacesDecoding()
    {
        var host = new WorkspaceHost();
        host.LoadDotnet(P.Root, [DotnetProbe.Slnx]);
        var before = (await Sjis(host).GetTextAsync()).ToString();
        Assert.Contains("class Sjis", before, StringComparison.Ordinal);

        host.FilesChanged([DotnetProbe.SjisPath]);

        Assert.Equal(before, (await Sjis(host).GetTextAsync()).ToString());
    }

    [Fact]
    public async Task ByteOffsetFindsTheSymbolInAShiftJisFile()
    {
        var host = new WorkspaceHost();
        host.LoadDotnet(P.Root, [DotnetProbe.Slnx]);
        var bytes = File.ReadAllBytes(P.Full(DotnetProbe.SjisPath));
        var offset = bytes.AsSpan().IndexOf("Name()"u8);

        // 行と列はわざと外れた値にする。バイト位置のほうを使うこと
        var result = await host.FindReferencesAsync(DotnetProbe.SjisPath, 1, 1, "all", CancellationToken.None, byteOffset: offset);

        Assert.Equal("Name", result.Symbol.Name);
        Assert.Equal(
            [(6, 19, "def"), (8, 28, "call")],
            result.References.Select(r => (r.Line, r.Column, r.Kind)).Order().ToArray());
    }

    [Fact]
    public async Task ByteOffsetPastTheEndOfTheFileIsInvalid()
    {
        var host = new WorkspaceHost();
        host.LoadDotnet(P.Root, [DotnetProbe.Slnx]);
        var length = (int)new FileInfo(P.Full(DotnetProbe.SjisPath)).Length;

        var e = await Assert.ThrowsAsync<RpcException>(() =>
            host.FindReferencesAsync(DotnetProbe.SjisPath, 1, 1, "all", CancellationToken.None, byteOffset: length + 1));

        Assert.Equal(RpcException.InvalidParams, e.Code);
    }

    static Document Sjis(WorkspaceHost host) =>
        host.Solution!.Projects.SelectMany(p => p.Documents).Single(d => d.Name == "Sjis.cs");
}

/// <summary>restore していない・SDK がない・読み直しに失敗した、など、複製を書き換えるテスト。</summary>
public class DotnetWorkspaceFailureTests
{
    [Fact]
    public void ProjectsThatAreNotRestoredMakeTheLoadDegraded()
    {
        using var p = DotnetProbe.Create(restore: false);
        var host = new WorkspaceHost();

        var status = host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);

        Assert.Equal("degraded", status.State);
        Assert.Contains("dotnet restore", status.Message, StringComparison.Ordinal);
        Assert.Contains(status.Warnings, w => w.Contains("Lib(net8.0)", StringComparison.Ordinal));
        Assert.NotNull(host.Solution);
    }

    [Fact]
    public void MissingSdkFailsTheLoadWithTheReason()
    {
        using var p = DotnetProbe.Create(restore: false);
        p.Write("global.json", """{ "sdk": { "version": "9.9.999", "rollForward": "disable" } }""");
        var host = new WorkspaceHost();

        var status = host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);

        Assert.Equal("failed", status.State);
        Assert.Contains("SDK", status.Message, StringComparison.Ordinal);
        Assert.Contains("9.9.999", status.Message, StringComparison.Ordinal);
        Assert.Null(host.Solution);
    }

    [Fact]
    public void FailedReloadKeepsThePreviousProjects()
    {
        using var p = DotnetProbe.Create();
        var host = new WorkspaceHost();
        Assert.Equal("ready", host.LoadDotnet(p.Root, [DotnetProbe.Slnx]).State);
        p.Write("global.json", """{ "sdk": { "version": "9.9.999", "rollForward": "disable" } }""");

        var status = host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);

        Assert.Equal("degraded", status.State);
        Assert.Contains(status.Warnings, w => w.Contains("still using the previous projects", StringComparison.Ordinal));
        Assert.Equal(4, host.Solution!.ProjectIds.Count);
    }
}
