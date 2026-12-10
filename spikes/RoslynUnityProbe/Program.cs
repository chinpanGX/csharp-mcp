// Phase 0 検証ツール: Unity が生成した .csproj を MSBuild を使わずに XML から読み、
// Roslyn の AdhocWorkspace を組み立てて、型がどれだけ解決できるかを数える。
//
// 使い方: dotnet run -c Release -- <Unityプロジェクトのルート>
// 結果はコンソールと roslyn-probe-result.txt に出力する（ソースコード本文は出力しない）。

using System.Diagnostics;
using System.Text;
using System.Xml.Linq;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.Text;

if (args.Length < 1 || !Directory.Exists(args[0]))
{
    Console.Error.WriteLine("usage: RoslynUnityProbe <UnityProjectRoot>");
    return 2;
}

var root = Path.GetFullPath(args[0]);
var report = new StringBuilder();
void Log(string line)
{
    Console.WriteLine(line);
    report.AppendLine(line);
}

Log($"root: {root}");
Log($"runtime: {System.Runtime.InteropServices.RuntimeInformation.FrameworkDescription} / {System.Runtime.InteropServices.RuntimeInformation.OSDescription}");
var versionFile = Path.Combine(root, "ProjectSettings", "ProjectVersion.txt");
if (File.Exists(versionFile))
{
    Log($"unity: {File.ReadLines(versionFile).FirstOrDefault()}");
}
Log($"Library/ScriptAssemblies exists: {Directory.Exists(Path.Combine(root, "Library", "ScriptAssemblies"))}");

var csprojPaths = Directory.GetFiles(root, "*.csproj", SearchOption.TopDirectoryOnly).OrderBy(p => p, StringComparer.OrdinalIgnoreCase).ToList();
Log($"csproj files at root: {csprojPaths.Count}");
if (csprojPaths.Count == 0)
{
    Log("No .csproj found. Open the project in Unity and use 'Regenerate project files' (Preferences > External Tools) first.");
    File.WriteAllText("roslyn-probe-result.txt", report.ToString());
    return 1;
}

var total = Stopwatch.StartNew();

// 1. XML を読む
var projects = csprojPaths.Select(UnityCsproj.Load).ToList();
var ids = projects.ToDictionary(p => p.Path, p => ProjectId.CreateNewId(p.Name), StringComparer.OrdinalIgnoreCase);
var refCache = new Dictionary<string, MetadataReference>(StringComparer.OrdinalIgnoreCase);
var missingRefs = new SortedSet<string>(StringComparer.OrdinalIgnoreCase);
var missingSources = 0;
var sdkStyle = projects.Count(p => p.IsSdkStyle);
Log($"sdk-style csproj: {sdkStyle} / {projects.Count}");

// 2. AdhocWorkspace を組み立てる
var infos = new List<ProjectInfo>();
foreach (var p in projects)
{
    var id = ids[p.Path];
    var docs = new List<DocumentInfo>();
    foreach (var src in p.Compile)
    {
        if (!File.Exists(src)) { missingSources++; continue; }
        var text = SourceText.From(File.ReadAllText(src), Encoding.UTF8);
        docs.Add(DocumentInfo.Create(
            DocumentId.CreateNewId(id, src),
            Path.GetFileName(src),
            loader: TextLoader.From(TextAndVersion.Create(text, VersionStamp.Create(), src)),
            filePath: src));
    }

    var metadata = new List<MetadataReference>();
    foreach (var hint in p.HintPaths)
    {
        if (!File.Exists(hint)) { missingRefs.Add(hint); continue; }
        if (!refCache.TryGetValue(hint, out var r))
        {
            r = MetadataReference.CreateFromFile(hint);
            refCache[hint] = r;
        }
        metadata.Add(r);
    }

    var projectRefs = p.ProjectReferences
        .Where(ids.ContainsKey)
        .Select(r => new ProjectReference(ids[r]))
        .ToList();

    var langVersion = LanguageVersion.Latest;
    if (p.LangVersion is { } lv && !LanguageVersionFacts.TryParse(lv, out langVersion))
    {
        langVersion = LanguageVersion.Latest;
    }

    var parseOptions = new CSharpParseOptions(
        languageVersion: langVersion,
        documentationMode: DocumentationMode.None,
        preprocessorSymbols: p.DefineConstants);

    var nullable = p.Nullable is { } n && Enum.TryParse<NullableContextOptions>(n, ignoreCase: true, out var parsed)
        ? parsed
        : NullableContextOptions.Disable;

    var compilationOptions = new CSharpCompilationOptions(
        OutputKind.DynamicallyLinkedLibrary,
        allowUnsafe: p.AllowUnsafeBlocks,
        nullableContextOptions: nullable);

    infos.Add(ProjectInfo.Create(
        id,
        VersionStamp.Create(),
        p.Name,
        p.AssemblyName,
        LanguageNames.CSharp,
        filePath: p.Path,
        compilationOptions: compilationOptions,
        parseOptions: parseOptions,
        documents: docs,
        projectReferences: projectRefs,
        metadataReferences: metadata));
}

using var workspace = new AdhocWorkspace();
var solution = workspace.AddSolution(SolutionInfo.Create(SolutionId.CreateNewId(), VersionStamp.Create(), projects: infos));
var loadMs = total.ElapsedMilliseconds;
Log($"workspace built in {loadMs} ms: projects={infos.Count} documents={infos.Sum(i => i.Documents.Count)} unique_dlls={refCache.Count}");
Log($"missing source files: {missingSources}");
Log($"missing HintPath dlls: {missingRefs.Count}");
foreach (var m in missingRefs.Take(10)) Log($"  missing: {m}");

// 3. プロジェクトごとにコンパイルして型解決を数える
long allTypeRefs = 0, allErrorTypeRefs = 0, allErrors = 0;
var diagById = new Dictionary<string, (int Count, string Example)>();
var compileWatch = Stopwatch.StartNew();
foreach (var project in solution.Projects.OrderBy(p => p.Name, StringComparer.OrdinalIgnoreCase))
{
    var sw = Stopwatch.StartNew();
    var compilation = await project.GetCompilationAsync();
    if (compilation is null) continue;

    var objectResolved = compilation.GetSpecialType(SpecialType.System_Object).TypeKind != TypeKind.Error;
    var monoBehaviour = compilation.GetTypeByMetadataName("UnityEngine.MonoBehaviour") is not null;
    var errors = compilation.GetDiagnostics().Where(d => d.Severity == DiagnosticSeverity.Error).ToList();
    foreach (var d in errors)
    {
        diagById[d.Id] = diagById.TryGetValue(d.Id, out var v) ? (v.Count + 1, v.Example) : (1, d.GetMessage());
    }

    long typeRefs = 0, errorTypeRefs = 0;
    foreach (var tree in compilation.SyntaxTrees)
    {
        var model = compilation.GetSemanticModel(tree);
        var rootNode = await tree.GetRootAsync();
        foreach (var t in rootNode.DescendantNodes().OfType<TypeSyntax>())
        {
            if (t.Parent is QualifiedNameSyntax || !SyntaxFacts.IsInTypeOnlyContext(t)) continue;
            typeRefs++;
            if (model.GetTypeInfo(t).Type is { TypeKind: TypeKind.Error }) errorTypeRefs++;
        }
    }

    allTypeRefs += typeRefs;
    allErrorTypeRefs += errorTypeRefs;
    allErrors += errors.Count;
    var ratio = typeRefs == 0 ? 0 : 100.0 * errorTypeRefs / typeRefs;
    Log($"[{project.Name}] docs={project.DocumentIds.Count} refs={project.MetadataReferences.Count} object={(objectResolved ? "ok" : "NG")} MonoBehaviour={(monoBehaviour ? "ok" : "NG")} errors={errors.Count} error_types={errorTypeRefs}/{typeRefs} ({ratio:F2}%) {sw.ElapsedMilliseconds}ms");
}

Log("");
Log($"TOTAL: error_types={allErrorTypeRefs}/{allTypeRefs} ({(allTypeRefs == 0 ? 0 : 100.0 * allErrorTypeRefs / allTypeRefs):F2}%) compile_errors={allErrors}");
Log($"time: build_workspace={loadMs}ms compile_and_scan={compileWatch.ElapsedMilliseconds}ms total={total.ElapsedMilliseconds}ms");
Log($"memory: working_set={Process.GetCurrentProcess().WorkingSet64 / (1024 * 1024)}MB");
Log("top error ids:");
foreach (var (id, (count, example)) in diagById.OrderByDescending(kv => kv.Value.Count).Take(10))
{
    Log($"  {id} x{count}: {example}");
}

File.WriteAllText("roslyn-probe-result.txt", report.ToString());
Console.WriteLine();
Console.WriteLine($"Saved to {Path.GetFullPath("roslyn-probe-result.txt")}");
return 0;

/// <summary>Unity が生成した .csproj から、AdhocWorkspace に必要な要素だけを読む。</summary>
sealed record UnityCsproj(
    string Path,
    string Name,
    string AssemblyName,
    bool IsSdkStyle,
    IReadOnlyList<string> Compile,
    IReadOnlyList<string> HintPaths,
    IReadOnlyList<string> ProjectReferences,
    IReadOnlyList<string> DefineConstants,
    string? LangVersion,
    string? Nullable,
    bool AllowUnsafeBlocks)
{
    public static UnityCsproj Load(string path)
    {
        var dir = System.IO.Path.GetDirectoryName(path)!;
        var doc = XDocument.Load(path);
        // 旧形式は MSBuild 名前空間付き、SDK 形式は名前空間なし。LocalName で両方を扱う。
        IEnumerable<XElement> All(string name) => doc.Descendants().Where(e => e.Name.LocalName == name);
        string? Last(string name) => All(name).Select(e => e.Value.Trim()).LastOrDefault(v => v.Length > 0);
        string Full(string p) => System.IO.Path.GetFullPath(System.IO.Path.Combine(dir, p.Replace('\\', System.IO.Path.DirectorySeparatorChar)));

        var defines = All("DefineConstants")
            .SelectMany(e => e.Value.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries))
            .Where(s => !s.StartsWith("$(", StringComparison.Ordinal))
            .Distinct(StringComparer.Ordinal)
            .ToList();

        var name = System.IO.Path.GetFileNameWithoutExtension(path);
        return new UnityCsproj(
            path,
            name,
            Last("AssemblyName") ?? name,
            doc.Root?.Attribute("Sdk") is not null,
            All("Compile").Select(e => e.Attribute("Include")?.Value).OfType<string>().Select(Full).ToList(),
            All("Reference").Select(e => e.Elements().FirstOrDefault(c => c.Name.LocalName == "HintPath")?.Value.Trim())
                .OfType<string>().Where(s => s.Length > 0).Select(Full).ToList(),
            All("ProjectReference").Select(e => e.Attribute("Include")?.Value).OfType<string>().Select(Full).ToList(),
            defines,
            Last("LangVersion"),
            Last("Nullable"),
            string.Equals(Last("AllowUnsafeBlocks"), "true", StringComparison.OrdinalIgnoreCase));
    }
}
