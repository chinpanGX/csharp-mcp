using System.Text;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;

namespace CSharpMcp.Worker.Tests;

/// <summary>
/// Unity なしで作る、Unity 形式（旧形式 csproj）の小さなプロジェクト。
/// UnityEngine.dll はテスト中にスタブをコンパイルして作る。
/// </summary>
sealed class FakeUnityProject : IDisposable
{
    const string EngineSource = """
        namespace UnityEngine
        {
            public class Object {}
            public class Component : Object {}
            public class Behaviour : Component {}
            public class MonoBehaviour : Behaviour {}
            public class ScriptableObject : Object {}
            [System.AttributeUsage(System.AttributeTargets.Field)]
            public sealed class SerializeField : System.Attribute {}
        }
        """;

    static readonly Lazy<string> s_engineDll = new(BuildEngineDll);

    public string Root { get; }

    public FakeUnityProject()
    {
        Root = Directory.CreateTempSubdirectory("csharp-mcp-worker-").FullName;
    }

    /// <summary>このテストの実行環境の .NET ランタイムの DLL（Unity の csproj が参照する mscorlib などの代わり）。</summary>
    public static IReadOnlyList<string> RuntimeDlls { get; } = LoadRuntimeDlls();

    public static string EngineDll => s_engineDll.Value;

    public void Write(string relativePath, string text)
    {
        var path = Path.Combine(Root, relativePath);
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        File.WriteAllText(path, text, new UTF8Encoding(false));
    }

    public string Read(string relativePath) => File.ReadAllText(Path.Combine(Root, relativePath));

    /// <summary>Unity が生成するのと同じ形の csproj をルート直下に書く。</summary>
    public void Csproj(
        string name,
        IEnumerable<string> compile,
        IEnumerable<string>? projectReferences = null,
        IEnumerable<string>? extraHintPaths = null,
        string defines = "UNITY_EDITOR;DEBUG;TRACE")
    {
        var sb = new StringBuilder();
        sb.AppendLine("""<?xml version="1.0" encoding="utf-8"?>""");
        sb.AppendLine("""<Project ToolsVersion="4.0" DefaultTargets="Build" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">""");
        sb.AppendLine("  <PropertyGroup>");
        sb.AppendLine("    <LangVersion>9.0</LangVersion>");
        sb.AppendLine($"    <AssemblyName>{name}</AssemblyName>");
        sb.AppendLine($"    <DefineConstants>{defines}</DefineConstants>");
        sb.AppendLine("  </PropertyGroup>");
        sb.AppendLine("  <ItemGroup>");
        foreach (var c in compile)
        {
            // Unity は区切りに \ を使う
            sb.AppendLine($"""    <Compile Include="{c.Replace('/', '\\')}" />""");
        }
        sb.AppendLine("  </ItemGroup>");
        sb.AppendLine("  <ItemGroup>");
        foreach (var dll in RuntimeDlls.Append(EngineDll).Concat(extraHintPaths ?? Enumerable.Empty<string>()))
        {
            sb.AppendLine($"""    <Reference Include="{Path.GetFileNameWithoutExtension(dll)}">""");
            sb.AppendLine($"      <HintPath>{dll}</HintPath>");
            sb.AppendLine("    </Reference>");
        }
        sb.AppendLine("  </ItemGroup>");
        sb.AppendLine("  <ItemGroup>");
        foreach (var p in projectReferences ?? Enumerable.Empty<string>())
        {
            sb.AppendLine($"""    <ProjectReference Include="{p}.csproj">""");
            sb.AppendLine($"      <Name>{p}</Name>");
            sb.AppendLine("    </ProjectReference>");
        }
        sb.AppendLine("  </ItemGroup>");
        sb.AppendLine("</Project>");
        Write(name + ".csproj", sb.ToString());
    }

    /// <summary>
    /// <paramref name="relativePath"/> の中で <paramref name="needle"/> が <paramref name="occurrence"/> 回目に
    /// 現れる位置を、1 始まりの行と列（UTF-16）で返す。
    /// </summary>
    public (int Line, int Column) Locate(string relativePath, string needle, int occurrence = 1)
    {
        var lines = Read(relativePath).Replace("\r\n", "\n").Split('\n');
        var seen = 0;
        for (var i = 0; i < lines.Length; i++)
        {
            var from = 0;
            while ((from = lines[i].IndexOf(needle, from, StringComparison.Ordinal)) >= 0)
            {
                if (++seen == occurrence)
                {
                    return (i + 1, from + 1);
                }
                from += needle.Length;
            }
        }
        throw new InvalidOperationException($"'{needle}' #{occurrence} not found in {relativePath}");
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

    /// <summary>ファイルを読めなくする。戻り値を破棄すると元に戻る。</summary>
    public static IDisposable MakeUnreadable(string path)
    {
        if (OperatingSystem.IsWindows())
        {
            return File.Open(path, FileMode.Open, FileAccess.Read, FileShare.None);
        }
        var mode = File.GetUnixFileMode(path);
        File.SetUnixFileMode(path, UnixFileMode.None);
        return new RestoreMode(path, mode);
    }

    sealed class RestoreMode(string path, UnixFileMode mode) : IDisposable
    {
        public void Dispose()
        {
            if (!OperatingSystem.IsWindows())
            {
                File.SetUnixFileMode(path, mode);
            }
        }
    }

    static IReadOnlyList<string> LoadRuntimeDlls()
    {
        var runtimeDir = Path.GetDirectoryName(typeof(object).Assembly.Location)!;
        return Directory.GetFiles(runtimeDir, "*.dll")
            .Where(p => !Path.GetFileName(p).StartsWith("Microsoft.VisualBasic", StringComparison.Ordinal))
            .Where(IsManagedAssembly)
            .OrderBy(p => p, StringComparer.Ordinal)
            .ToList();
    }

    static bool IsManagedAssembly(string path)
    {
        try
        {
            System.Reflection.AssemblyName.GetAssemblyName(path);
            return true;
        }
        catch (BadImageFormatException)
        {
            return false;
        }
    }

    static string BuildEngineDll() => BuildDll("UnityEngine", EngineSource);

    /// <summary>ソースから DLL を作り、そのパスを返す。</summary>
    public static string BuildDll(string name, string source, params string[] references)
    {
        var dir = Directory.CreateTempSubdirectory("csharp-mcp-dll-").FullName;
        var path = Path.Combine(dir, name + ".dll");
        var compilation = CSharpCompilation.Create(
            name,
            [CSharpSyntaxTree.ParseText(source)],
            RuntimeDlls.Concat(references).Select(p => MetadataReference.CreateFromFile(p)),
            new CSharpCompilationOptions(OutputKind.DynamicallyLinkedLibrary));
        var result = compilation.Emit(path);
        if (!result.Success)
        {
            throw new InvalidOperationException(
                $"failed to build {name}.dll: " + string.Join("; ", result.Diagnostics));
        }
        return path;
    }
}
