using System.Diagnostics;

namespace CSharpMcp.Worker.Tests;

/// <summary>
/// <c>tests/fixtures/DotnetProbeProject</c> を一時フォルダに複製したもの。
/// design-time build が <c>obj/</c> を書くので、テストごと(またはクラスごと)に別の複製を使う。
/// <c>project.assets.json</c> には絶対パスが入るので、restore も複製した先で行う。
/// </summary>
sealed class DotnetProbe : IDisposable
{
    public const string Slnx = "DotnetProbe.slnx";
    public const string Sln = "DotnetProbe.sln";
    public const string SjisPath = "App/Sjis.cs";

    static readonly Lazy<string> s_fixture = new(FindFixture);

    public string Root { get; }

    /// <summary>消す一時フォルダ(<see cref="Root"/> か、その上)。</summary>
    readonly string _top;

    DotnetProbe(bool restore, string? under)
    {
        _top = Directory.CreateTempSubdirectory("csharp-mcp-dotnet-").FullName;
        Root = under is null ? _top : Directory.CreateDirectory(Path.Combine(_top, under)).FullName;
        Copy(s_fixture.Value, Root);
        // 既定の取り込みは bin/ と obj/ を外す。ここに置いた .cs が検索に出ないことを確かめる
        Write("Lib/bin/BinDummy.cs", "namespace Lib; public class BinDummy {}");
        Write("Lib/obj/ObjDummy.cs", "namespace Lib; public class ObjDummy {}");
        if (restore)
        {
            Dotnet("restore", Slnx);
        }
    }

    /// <param name="under">一時フォルダの下のこのフォルダに複製する(<c>.worktrees/feat</c> など、ルートのパスの途中に特別な名前がある場面)。</param>
    public static DotnetProbe Create(bool restore = true, string? under = null) => new(restore, under);

    /// <summary>複製した先で <c>dotnet restore</c> する(テストで足したプロジェクトなど)。</summary>
    public void Restore(string relativePath) => Dotnet("restore", relativePath);

    public string Full(string relativePath) => Path.Combine(Root, relativePath);

    public const string HangPath = "Hang/Hang.csproj";

    /// <summary>
    /// design-time build で止まる(<c>go</c> ができるまで、最大 5 分待つ)プロジェクトを <see cref="HangPath"/> に書く。リポジトリの target がハングした場面の代わり。
    /// 止まる前に同じフォルダに <c>hung</c> を作り、待っているプロセスの ID を <c>pid</c> に書く。<c>go</c> は <see cref="Dispose"/> でも作る(テストのあとに止まったプロセスを残さない)。restore では止まらない。
    /// </summary>
    public void WriteHangingProject() =>
        Write(HangPath, """
            <Project Sdk="Microsoft.NET.Sdk" InitialTargets="HangInDesignTimeBuild">
              <PropertyGroup>
                <TargetFramework>net10.0</TargetFramework>
              </PropertyGroup>
              <Target Name="HangInDesignTimeBuild" Condition="'$(DesignTimeBuild)' == 'true' And !Exists('$(MSBuildThisFileDirectory)go')">
                <Touch Files="$(MSBuildThisFileDirectory)hung" AlwaysCreate="true" />
                <Exec Command="powershell -NoProfile -Command &quot;$PID | Set-Content pid; while (-not (Test-Path go) -and $i++ -lt 300) { Start-Sleep 1 }&quot;" Condition="'$(OS)' == 'Windows_NT'" />
                <Exec Command="echo $$ &gt; pid; i=0; while [ ! -f go ] &amp;&amp; [ $i -lt 300 ]; do sleep 1; i=`expr $i + 1`; done" Condition="'$(OS)' != 'Windows_NT'" />
              </Target>
            </Project>
            """);

    /// <summary><see cref="WriteHangingProject"/> の design-time build が止まるまで待つ。</summary>
    public async Task WaitUntilHungAsync()
    {
        using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(60));
        while (!File.Exists(Full("Hang/hung")))
        {
            await Task.Delay(100, cts.Token);
        }
    }

    public void Write(string relativePath, string content)
    {
        var path = Full(relativePath);
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        File.WriteAllText(path, content);
    }

    void Dotnet(params string[] args)
    {
        var start = new ProcessStartInfo("dotnet")
        {
            WorkingDirectory = Root,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
        };
        foreach (var a in args)
        {
            start.ArgumentList.Add(a);
        }
        using var process = Process.Start(start)!;
        var stdout = process.StandardOutput.ReadToEndAsync();
        var stderr = process.StandardError.ReadToEndAsync();
        process.WaitForExit();
        if (process.ExitCode != 0)
        {
            throw new InvalidOperationException(
                $"dotnet {string.Join(' ', args)} failed ({process.ExitCode}):\n{stdout.Result}\n{stderr.Result}");
        }
    }

    static string FindFixture()
    {
        for (var dir = new DirectoryInfo(AppContext.BaseDirectory); dir is not null; dir = dir.Parent)
        {
            var candidate = Path.Combine(dir.FullName, "tests", "fixtures", "DotnetProbeProject");
            if (Directory.Exists(candidate))
            {
                return candidate;
            }
        }
        throw new DirectoryNotFoundException("tests/fixtures/DotnetProbeProject not found above " + AppContext.BaseDirectory);
    }

    static void Copy(string from, string to)
    {
        foreach (var dir in Directory.EnumerateDirectories(from, "*", SearchOption.AllDirectories))
        {
            var name = Path.GetFileName(dir);
            if (name is "bin" or "obj")
            {
                continue; // 手元で restore やビルドをした跡は持ち込まない
            }
            Directory.CreateDirectory(Path.Combine(to, Path.GetRelativePath(from, dir)));
        }
        foreach (var file in Directory.EnumerateFiles(from, "*", SearchOption.AllDirectories))
        {
            var rel = Path.GetRelativePath(from, file);
            if (rel.Split(Path.DirectorySeparatorChar).Any(part => part is "bin" or "obj"))
            {
                continue;
            }
            File.Copy(file, Path.Combine(to, rel));
        }
    }

    public void Dispose()
    {
        try
        {
            if (Directory.Exists(Full("Hang")))
            {
                File.WriteAllText(Full("Hang/go"), "");
                Thread.Sleep(TimeSpan.FromSeconds(2)); // 止まっている design-time build が終わるのを待つ
            }
            Directory.Delete(_top, recursive: true);
        }
        catch (IOException)
        {
            // 一時フォルダなので、消せなくてもテストは失敗させない
        }
        catch (UnauthorizedAccessException)
        {
        }
    }
}
