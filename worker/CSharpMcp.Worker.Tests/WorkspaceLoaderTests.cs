using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;

namespace CSharpMcp.Worker.Tests;

public class WorkspaceLoaderTests
{
    [Fact]
    public async Task LoadsUnityStyleProjectsAndResolvesUnityEngine()
    {
        using var p = Sample.Create();
        var host = new WorkspaceHost();

        var status = host.Load(p.Root);

        Assert.Equal("ready", status.State);
        Assert.Equal(2, status.Projects);
        Assert.Equal(3, status.Documents);
        Assert.Equal(0, status.UnresolvedReferences);
        var player = host.Solution!.Projects.Single(x => x.Name == "Assembly-CSharp");
        var compilation = (await player.GetCompilationAsync())!;
        var errors = compilation.GetDiagnostics().Where(d => d.Severity == DiagnosticSeverity.Error).ToList();
        Assert.Empty(errors);
        Assert.NotNull(compilation.GetTypeByMetadataName("UnityEngine.MonoBehaviour"));
    }

    [Fact]
    public void AppliesDefineConstantsAndLangVersion()
    {
        using var p = Sample.Create();
        var host = new WorkspaceHost();
        host.Load(p.Root);

        var options = (CSharpParseOptions)host.Solution!.Projects.Single(x => x.Name == "Assembly-CSharp").ParseOptions!;
        Assert.Contains("UNITY_EDITOR", options.PreprocessorSymbolNames);
        Assert.Equal(LanguageVersion.CSharp9, options.SpecifiedLanguageVersion);
    }

    [Fact]
    public void MissingReferenceMakesTheWorkspaceDegraded()
    {
        using var p = Sample.Create();
        p.Csproj("Game.Core", [Sample.HealthPath, Sample.EnemyPath], extraHintPaths: [Path.Combine(p.Root, "Missing", "Foo.Bar.dll")]);
        var host = new WorkspaceHost();

        var status = host.Load(p.Root);

        Assert.Equal("degraded", status.State);
        Assert.Equal(1, status.UnresolvedReferences);
        Assert.Contains(status.Warnings, w => w.Contains("Foo.Bar.dll", StringComparison.Ordinal));
        Assert.NotNull(host.Solution);
    }

    [Fact]
    public void UnreadableReferenceIsReportedInsteadOfFailingTheLoad()
    {
        using var p = Sample.Create();
        p.Write("Native/native.dll", "not a .NET assembly");
        p.Csproj("Game.Core", [Sample.HealthPath, Sample.EnemyPath], extraHintPaths: [Path.Combine(p.Root, "Native", "native.dll")]);
        var host = new WorkspaceHost();

        var status = host.Load(p.Root);

        Assert.Equal("degraded", status.State);
        Assert.Equal(1, status.UnresolvedReferences);
        Assert.Contains(status.Warnings, w => w.Contains("native.dll", StringComparison.Ordinal));
    }

    [Fact]
    public void BrokenCsprojIsReportedAndOthersStillLoad()
    {
        using var p = Sample.Create();
        p.Write("Broken.csproj", "<Project");
        var host = new WorkspaceHost();

        var status = host.Load(p.Root);

        Assert.Equal("degraded", status.State);
        Assert.Equal(2, status.Projects);
        Assert.Contains(status.Warnings, w => w.Contains("Broken.csproj", StringComparison.Ordinal));
    }

    [Fact]
    public void NoCsprojFails()
    {
        using var p = new FakeUnityProject();
        p.Write("Assets/A.cs", "class A {}");
        var host = new WorkspaceHost();

        var status = host.Load(p.Root);

        Assert.Equal("failed", status.State);
        Assert.Contains(".csproj", status.Message);
        Assert.Null(host.Solution);
    }
}
