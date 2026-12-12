namespace CSharpMcp.Worker.Tests;

/// <summary>
/// .NET の読み直しは検索を止めない。組み立ては変更の列の外で行い、その間は前の中身で答える。
/// 止まる design-time build(<see cref="DotnetProbe.WriteHangingProject"/>)で、読み直しの途中の状態を作る。
/// </summary>
public class DotnetReloadTests
{
    static readonly string[] s_entries = ["App/App.csproj", DotnetProbe.HangPath];

    /// <summary>Hang を含めて読み込み、次の読み直しが止まるようにする(go を消す)。</summary>
    static WorkspaceHost LoadThenArmHang(DotnetProbe p, string[]? entries = null)
    {
        p.WriteHangingProject();
        p.Write("Hang/go", ""); // 最初の読み込みは止めない
        var host = new WorkspaceHost();
        Assert.NotEqual("failed", host.LoadDotnet(p.Root, entries ?? s_entries).State); // Hang は restore していないので degraded
        File.Delete(p.Full("Hang/go"));
        File.Delete(p.Full("Hang/hung"));
        return host;
    }

    static Task<FindReferencesResult> FindRun(WorkspaceHost host) =>
        host.FindReferencesAsync("App/Derived.cs", 5, 26, "all", CancellationToken.None); // Derived.Run の宣言

    [Fact]
    public async Task SearchesAreAnsweredFromThePreviousProjectsWhileReloading()
    {
        using var p = DotnetProbe.Create();
        var host = LoadThenArmHang(p);
        var reload = host.ReloadDotnetAsync(p.Root, s_entries, CancellationToken.None);
        await p.WaitUntilHungAsync();

        // 読み直しを待たずに、前の中身で答える(近似に落ちない)
        var during = await FindRun(host).WaitAsync(TimeSpan.FromSeconds(30));

        Assert.True(during.Reloading);
        Assert.Contains(during.References, r => r is { Kind: "call", Line: 7 });

        p.Write("Hang/go", "");
        await reload.WaitAsync(TimeSpan.FromSeconds(120));
        var after = await FindRun(host);
        Assert.Null(after.Reloading);
    }

    [Fact]
    public async Task ChangesThatArriveWhileReloadingAreKeptAfterTheSwap()
    {
        using var p = DotnetProbe.Create();
        var host = LoadThenArmHang(p);
        var reload = host.ReloadDotnetAsync(p.Root, s_entries, CancellationToken.None);
        await p.WaitUntilHungAsync();

        // 組み立てが始まったあとの変更。前の中身にもすぐ当たり、差し替えたあとも残る
        p.Write("App/Derived.cs", File.ReadAllText(p.Full("App/Derived.cs")).Replace("void Call() => Run();", "void Call() => Run();\n    void Again() => Run();", StringComparison.Ordinal));
        host.FilesChanged(["App/Derived.cs"]);
        p.Write("App/Added.cs", "namespace App;\npublic class Added { void Use(Derived d) => d.Run(); }\n");
        host.FilesChanged(["App/Added.cs"]);
        var during = await FindRun(host);
        Assert.Equal(3, during.References.Count(r => r.Kind == "call"));

        p.Write("Hang/go", "");
        var status = await reload.WaitAsync(TimeSpan.FromSeconds(120));

        Assert.NotNull(status);
        var after = await FindRun(host);
        Assert.Equal(3, after.References.Count(r => r.Kind == "call"));
        Assert.Contains(after.References, r => r.Path == "App/Added.cs");
    }

    [Fact]
    public async Task FileAddedWhileReloadingDoesNotRestartTheBuildButIsDecidedAfterTheSwap()
    {
        using var p = DotnetProbe.Create();
        string[] entries = ["App/App.csproj", "Tools/Tools.csproj", DotnetProbe.HangPath];
        var host = LoadThenArmHang(p, entries);
        var requests = new List<string>();
        host.ReloadRequested += requests.Add;
        var reload = host.ReloadDotnetAsync(p.Root, entries, CancellationToken.None);
        await p.WaitUntilHungAsync();

        // Tools は Compile Remove があるので、ふだんは読み直しを求める。
        // 組み立て中に求めると、進んでいる組み立てを取り消してやり直すことになる
        p.Write("Tools/Added.cs", "namespace Tools; public class Added {}");
        host.FilesChanged(["Tools/Added.cs"]);

        Assert.Empty(requests);
        p.Write("Hang/go", "");
        await reload.WaitAsync(TimeSpan.FromSeconds(120));
        // 組み立ては Added.cs を見る前に glob を評価したかもしれないので、差し替えたあとの当て直しで決める(多くても 1 回)
        Assert.True(requests.Count <= 1);
    }

    [Fact]
    public async Task CancelledReloadLeavesThePreviousProjectsAndStopsReportingReloading()
    {
        using var p = DotnetProbe.Create();
        var host = LoadThenArmHang(p);
        var before = host.Solution;
        using var cts = new CancellationTokenSource();
        var reload = host.ReloadDotnetAsync(p.Root, s_entries, cts.Token);
        await p.WaitUntilHungAsync();

        cts.Cancel();

        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => reload.WaitAsync(TimeSpan.FromSeconds(60)));
        Assert.Same(before, host.Solution);
        Assert.Null((await FindRun(host)).Reloading);
    }

    [Fact]
    public void ProjectsDescribeTargetsInTheOrderOfTheCsprojAndTheirSymbolsAndFiles()
    {
        using var p = DotnetProbe.Create();
        // 名前順(net10.0 が先)と違う順に書く
        p.Write("Lib/Lib.csproj", File.ReadAllText(p.Full("Lib/Lib.csproj")).Replace("net8.0;net10.0", "net8.0; net10.0", StringComparison.Ordinal));
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);

        var projects = host.DescribeProjects()!;

        var lib = projects.Where(x => x.Csproj == "Lib/Lib.csproj").OrderBy(x => x.TargetOrder).ToList();
        Assert.Equal(["net8.0", "net10.0"], lib.Select(x => x.Target));
        Assert.Contains("NET8_0", lib[0].Symbols);
        Assert.Contains("FROM_PROPS", lib[0].Symbols);
        Assert.Contains("Lib/Base.cs", lib[0].Documents);
        Assert.DoesNotContain(lib[0].Documents, d => d.Contains("/obj/", StringComparison.Ordinal));
        Assert.EndsWith("project.assets.json", lib[0].Assets, StringComparison.Ordinal);
        var app = projects.Single(x => x.Name == "App");
        Assert.Null(app.Target); // ターゲットが 1 つ
        Assert.Equal(0, app.TargetOrder);
    }

    [Fact]
    public void UnityHasNoProjectsDescription()
    {
        using var p = Sample.Create();
        var host = new WorkspaceHost();
        host.Load(p.Root);

        Assert.Null(host.DescribeProjects());
    }
}
