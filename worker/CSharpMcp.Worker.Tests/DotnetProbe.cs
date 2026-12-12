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

    DotnetProbe(bool restore)
    {
        Root = Directory.CreateTempSubdirectory("csharp-mcp-dotnet-").FullName;
        Copy(s_fixture.Value, Root);
        // 既定の取り込みは bin/ と obj/ を外す。ここに置いた .cs が検索に出ないことを確かめる
        Write("Lib/bin/BinDummy.cs", "namespace Lib; public class BinDummy {}");
        Write("Lib/obj/ObjDummy.cs", "namespace Lib; public class ObjDummy {}");
        if (restore)
        {
            Dotnet("restore", Slnx);
        }
    }

    public static DotnetProbe Create(bool restore = true) => new(restore);

    public string Full(string relativePath) => Path.Combine(Root, relativePath);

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
            Directory.Delete(Root, recursive: true);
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
