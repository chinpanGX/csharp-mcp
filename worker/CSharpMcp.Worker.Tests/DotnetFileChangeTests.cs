namespace CSharpMcp.Worker.Tests;

/// <summary>
/// .NET のファイルの追加。csproj の既定の取り込みのままのプロジェクトには、読み直さずに入れる。
/// そうでないプロジェクト(<c>Compile Remove</c> など)は、読み直しを求める。
/// </summary>
public class DotnetFileChangeTests
{
    /// <summary>プロジェクトとファイル(ルートからの相対)の組。obj/ の生成ファイルは除く。</summary>
    static string[] Documents(WorkspaceHost host, string root) =>
    [
        .. host.Solution!.Projects
            .SelectMany(p => p.Documents.Select(d => $"{p.Name}|{WorkspaceHost.RelativePath(root, d.FilePath)}"))
            .Where(x => !x.Contains("/obj/", StringComparison.Ordinal))
            .Order(StringComparer.Ordinal),
    ];

    /// <summary>新しく読み込んだときの <see cref="Documents"/>。ファイルを足したあとの中身が、これと一致すること。</summary>
    static string[] Fresh(DotnetProbe p, params string[] entries)
    {
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, entries);
        return Documents(host, p.Root);
    }

    static (WorkspaceHost Host, List<string> Reloads) Load(DotnetProbe p, params string[] entries)
    {
        var host = new WorkspaceHost();
        var reloads = new List<string>();
        host.ReloadRequested += reloads.Add;
        Assert.Equal("ready", host.LoadDotnet(p.Root, entries.Length == 0 ? [DotnetProbe.Slnx] : entries).State);
        return (host, reloads);
    }

    [Fact]
    public void FileAddedToAProjectThatUsesTheDefaultItemsIsAddedToEveryTargetWithoutReloading()
    {
        using var p = DotnetProbe.Create();
        var (host, reloads) = Load(p);
        p.Write("Lib/Added.cs", "namespace Lib; public class Added {}");
        p.Write("App/Sub/AddedToo.cs", "namespace App; public class AddedToo {}");

        host.FilesChanged(["Lib/Added.cs", "App/Sub/AddedToo.cs"]);

        Assert.Empty(reloads);
        Assert.Equal(Fresh(p, DotnetProbe.Slnx), Documents(host, p.Root));
        Assert.Contains("Lib(net8.0)|Lib/Added.cs", Documents(host, p.Root));
        Assert.Contains("Lib(net10.0)|Lib/Added.cs", Documents(host, p.Root));
    }

    [Fact]
    public void FileAddedToAProjectThatRemovesItemsIsLeftToAReload()
    {
        using var p = DotnetProbe.Create();
        var (host, reloads) = Load(p);
        p.Write("Tools/Added.cs", "namespace Tools; public class Added {}");

        host.FilesChanged(["Tools/Added.cs"]);

        // Tools は Compile Remove で外しているので、MSBuild に聞き直さないと入るかが分からない
        Assert.Single(reloads);
        Assert.DoesNotContain("Tools|Tools/Added.cs", Documents(host, p.Root));
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        Assert.Contains("Tools|Tools/Added.cs", Documents(host, p.Root));
    }

    [Fact]
    public void ChangingAFileThatTheProjectRemovesIsIgnored()
    {
        using var p = DotnetProbe.Create();
        var (host, reloads) = Load(p);
        p.Write("Tools/Excluded/Old.cs", "namespace Tools; public static class Old { }");

        host.FilesChanged(["Tools/Excluded/Old.cs"]);

        // 外したファイルを保存するたびに全体を読み直さない
        Assert.Empty(reloads);
        Assert.Equal(Fresh(p, DotnetProbe.Slnx), Documents(host, p.Root));
    }

    [Fact]
    public void FilesUnderBinObjAndOutsideEveryProjectAreIgnored()
    {
        using var p = DotnetProbe.Create();
        var (host, reloads) = Load(p);
        p.Write("Lib/obj/New.cs", "namespace Lib; public class New {}");
        p.Write("Lib/bin/New.cs", "namespace Lib; public class New {}");
        p.Write("Loose.cs", "public class Loose {}");

        host.FilesChanged(["Lib/obj/New.cs", "Lib/bin/New.cs", "Loose.cs"]);

        Assert.Empty(reloads);
        Assert.Equal(Fresh(p, DotnetProbe.Slnx), Documents(host, p.Root));
    }

    [Fact]
    public void FileAddedUnderANestedProjectIsAddedToTheParentToo()
    {
        using var p = DotnetProbe.Create();
        // App の既定の取り込みには、入れ子の Inner のフォルダのファイルも入る
        p.Write("App/Inner/Inner.csproj", """<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework><ImplicitUsings>disable</ImplicitUsings></PropertyGroup></Project>""");
        p.Write("App/Inner/First.cs", "namespace Inner; public class First {}");
        p.Restore("App/Inner/Inner.csproj");
        string[] entries = ["App/App.csproj", "App/Inner/Inner.csproj"];
        var (host, reloads) = Load(p, entries);
        p.Write("App/Inner/Second.cs", "namespace Inner; public class Second {}");

        host.FilesChanged(["App/Inner/Second.cs"]);

        Assert.Empty(reloads);
        Assert.Equal(Fresh(p, entries), Documents(host, p.Root));
        Assert.Contains("App|App/Inner/Second.cs", Documents(host, p.Root));
        Assert.Contains("Inner|App/Inner/Second.cs", Documents(host, p.Root));
    }

    [Fact]
    public void FileAddedNextToAProjectThatIncludesFilesFromOutsideItsFolderIsLeftToAReload()
    {
        using var p = DotnetProbe.Create();
        IncludeShared(p);
        var (host, reloads) = Load(p);
        p.Write("Shared/More.cs", "namespace Shared; public static class More {}");

        host.FilesChanged(["Shared/More.cs"]);

        // Shared はどの csproj のフォルダでもないが、Tools がフォルダの外を取り込んでいる
        Assert.Single(reloads);
    }

    /// <summary>Tools が csproj のフォルダの外(<c>../Shared</c>)を取り込むようにする。</summary>
    static void IncludeShared(DotnetProbe p)
    {
        p.Write("Shared/Common.cs", "namespace Shared; public static class Common {}");
        p.Write("Tools/Tools.csproj", """
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup>
              <ItemGroup>
                <Compile Remove="Excluded/**" />
                <Compile Include="../Shared/**/*.cs" />
              </ItemGroup>
            </Project>
            """);
    }

    [Fact]
    public void ChangingAFileThatNoProjectCompilesDoesNotReloadEvenWhenAProjectIncludesFilesFromOutside()
    {
        using var p = DotnetProbe.Create();
        IncludeShared(p);
        p.Write("Loose.cs", "public class Loose {}");
        var (host, reloads) = Load(p);
        p.Write("Loose.cs", "public class Loose { int x; }");

        host.FilesChanged(["Loose.cs"]);
        host.FilesChanged(["Loose.cs"]);

        // 読み込んだときにあって、どのプロジェクトにも入っていなかったファイル。保存するたびに読み直さない
        Assert.Empty(reloads);
    }

    [Fact]
    public void FileAddedOutsideEveryProjectFolderIsLeftToAReloadEvenWhenTheRootIsUnderADotFolder()
    {
        // superpowers の worktree などは、.worktrees/ の下にリポジトリがある
        using var p = DotnetProbe.Create(under: ".worktrees/feat");
        IncludeShared(p);
        var (host, reloads) = Load(p);
        p.Write("Shared/More.cs", "namespace Shared; public static class More {}");

        host.FilesChanged(["Shared/More.cs"]);

        Assert.Single(reloads);
    }

    [Fact]
    public void FileCreatedWhileTheProjectsWereLoadingIsNotTakenForARemovedFile()
    {
        using var p = DotnetProbe.Create();
        var before = DotnetLayout.TakeSnapshot(p.Root);
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        // 読み込みの途中(MSBuild が glob を評価したあと)にできたファイル(AI が続けてファイルを作るときなど)
        p.Write("App/Late.cs", "namespace App; public class Late {}");

        var layout = DotnetLayout.Create(host.Solution!, p.Root, before);
        var (addTo, reload) = layout.PlanAddition(Path.GetFullPath(p.Full("App/Late.cs")));

        // 外してあるファイルとして無視せず、既定の取り込みの App に入れる
        Assert.Equal(["App"], addTo.Select(id => host.Solution!.GetProject(id)!.Name));
        Assert.False(reload);
    }

    [Fact]
    public async Task SourceGeneratorOutputIsReportedAsNotSearched()
    {
        using var p = DotnetProbe.Create();
        var (host, _) = Load(p);

        var r = await host.FindReferencesAsync("Lib/Base.cs", 3, 14, "all", CancellationToken.None);

        // App/Patterns.cs の GeneratedRegex。生成されたコードの中の参照は返らない
        Assert.Equal(["generators"], r.NotSearched);
    }

    [Fact]
    public async Task XamlRazorAndCshtmlFilesAreReportedAsNotSearched()
    {
        using var p = DotnetProbe.Create();
        p.Write("App/Views/Main.xaml", "<Window />");
        p.Write("Lib/Pages/Index.cshtml", "@page");
        p.Write("Lib/obj/Ignored.razor", "<p />"); // obj/ の下は見ない
        var (host, _) = Load(p);

        var r = await host.FindReferencesAsync("Lib/Base.cs", 3, 14, "all", CancellationToken.None);

        Assert.Equal(["generators", "xaml", "cshtml"], r.NotSearched);
    }

    [Fact]
    public async Task UnityReportsNothingAsNotSearched()
    {
        using var p = Sample.Create();
        var host = new WorkspaceHost();
        host.Load(p.Root);
        var (line, column) = p.Locate(Sample.HealthPath, "Current");

        var r = await host.FindReferencesAsync(Sample.HealthPath, line, column, "all", CancellationToken.None);

        Assert.Null(r.NotSearched);
    }
}
