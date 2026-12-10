// Phase 0 検証ツール: Unity が生成した .csproj を MSBuild を使わずに XML から読み、
// Roslyn の AdhocWorkspace を組み立てて、型がどれだけ解決できるかを数える。
//
// 使い方: dotnet run -c Release -- <Unityプロジェクトのルート> [--repeat N] [--no-generators]
// 結果はコンソールと roslyn-probe-result.txt に出力する（ソースコード本文は出力しない）。
// csproj は全 PropertyGroup の値を Condition を見ずにまとめて読む（Debug/Release が混ざる）。検証用の簡略化。
//
// --repeat N: 構築からコンパイルまでを N 回繰り返す（2 回目以降はディスクキャッシュが温まった状態の時間）。
// --no-generators: csproj の <Analyzer> を読み込まない（ソースジェネレーターを動かさない）。

using System.Diagnostics;
using System.Reflection;
using System.Runtime.Loader;
using System.Text;
using System.Xml.Linq;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.Diagnostics;
using Microsoft.CodeAnalysis.Text;

string? rootArg = null;
var repeat = 1;
var useGenerators = true;
for (var i = 0; i < args.Length; i++)
{
    switch (args[i])
    {
        case "--repeat" when i + 1 < args.Length:
            repeat = Math.Max(1, int.Parse(args[++i]));
            break;
        case "--no-generators":
            useGenerators = false;
            break;
        default:
            rootArg = args[i];
            break;
    }
}

if (rootArg is null || !Directory.Exists(rootArg))
{
    Console.Error.WriteLine("usage: RoslynUnityProbe <UnityProjectRoot> [--repeat N] [--no-generators]");
    return 2;
}

var root = Path.GetFullPath(rootArg);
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
Log($"options: repeat={repeat} generators={useGenerators}");

var csprojPaths = Directory.GetFiles(root, "*.csproj", SearchOption.TopDirectoryOnly).OrderBy(p => p, StringComparer.OrdinalIgnoreCase).ToList();
Log($"csproj files at root: {csprojPaths.Count}");
if (csprojPaths.Count == 0)
{
    Log("No .csproj found. Open the project in Unity and use 'Regenerate project files' (Preferences > External Tools) first.");
    File.WriteAllText("roslyn-probe-result.txt", report.ToString());
    return 1;
}

var loader = new DirectoryAnalyzerLoader();
for (var iteration = 1; iteration <= repeat; iteration++)
{
    Log("");
    Log($"===== run {iteration}/{repeat} =====");
    await RunOnce(iteration == repeat);
}

File.WriteAllText("roslyn-probe-result.txt", report.ToString());
Console.WriteLine();
Console.WriteLine($"Saved to {Path.GetFullPath("roslyn-probe-result.txt")}");
return 0;

async Task RunOnce(bool detailed)
{
    var total = Stopwatch.StartNew();
    var phase = Stopwatch.StartNew();

    // 1. XML を読む
    var projects = csprojPaths.Select(UnityCsproj.Load).ToList();
    var xmlMs = phase.ElapsedMilliseconds;
    Log($"sdk-style csproj: {projects.Count(p => p.IsSdkStyle)} / {projects.Count}");

    var ids = projects.ToDictionary(p => p.Path, p => ProjectId.CreateNewId(p.Name), StringComparer.OrdinalIgnoreCase);
    var refCache = new Dictionary<string, MetadataReference>(StringComparer.OrdinalIgnoreCase);
    var analyzerCache = new Dictionary<string, AnalyzerFileReference>(StringComparer.OrdinalIgnoreCase);
    var missingRefs = new SortedSet<string>(StringComparer.OrdinalIgnoreCase);
    var missingSources = 0;
    var unresolvedProjectRefs = 0;
    long sourceMs = 0, dllMs = 0, analyzerMs = 0;
    var slowDlls = new List<(string Path, long Ms, long Bytes)>();

    // 2. AdhocWorkspace を組み立てる
    var infos = new List<ProjectInfo>();
    foreach (var p in projects)
    {
        var id = ids[p.Path];

        phase.Restart();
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
        sourceMs += phase.ElapsedMilliseconds;

        phase.Restart();
        var metadata = new List<MetadataReference>();
        foreach (var hint in p.HintPaths)
        {
            if (!refCache.TryGetValue(hint, out var r))
            {
                if (!File.Exists(hint)) { missingRefs.Add(hint); continue; }
                var one = Stopwatch.StartNew();
                r = MetadataReference.CreateFromFile(hint);
                slowDlls.Add((hint, one.ElapsedMilliseconds, new FileInfo(hint).Length));
                refCache[hint] = r;
            }
            metadata.Add(r);
        }
        dllMs += phase.ElapsedMilliseconds;

        phase.Restart();
        var analyzers = new List<AnalyzerReference>();
        if (useGenerators)
        {
            foreach (var a in p.Analyzers)
            {
                if (!File.Exists(a)) continue;
                if (!analyzerCache.TryGetValue(a, out var ar))
                {
                    ar = new AnalyzerFileReference(a, loader);
                    analyzerCache[a] = ar;
                }
                analyzers.Add(ar);
            }
        }
        analyzerMs += phase.ElapsedMilliseconds;

        unresolvedProjectRefs += p.ProjectReferences.Count(r => !ids.ContainsKey(r));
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
            metadataReferences: metadata,
            analyzerReferences: analyzers));
    }

    phase.Restart();
    using var workspace = new AdhocWorkspace();
    var solution = workspace.AddSolution(SolutionInfo.Create(SolutionId.CreateNewId(), VersionStamp.Create(), projects: infos));
    var addMs = phase.ElapsedMilliseconds;
    var loadMs = total.ElapsedMilliseconds;

    Log($"workspace built in {loadMs} ms: projects={infos.Count} documents={infos.Sum(i => i.Documents.Count)} unique_dlls={refCache.Count} unique_analyzers={analyzerCache.Count}");
    Log($"  breakdown: xml={xmlMs}ms sources={sourceMs}ms dlls={dllMs}ms analyzers={analyzerMs}ms add_solution={addMs}ms");
    var dllBytes = slowDlls.Sum(d => d.Bytes);
    Log($"  dll total size: {dllBytes / (1024 * 1024)}MB");
    if (detailed)
    {
        foreach (var d in slowDlls.OrderByDescending(d => d.Ms).Take(5))
        {
            Log($"  slowest dll: {d.Ms}ms {d.Bytes / 1024}KB {Path.GetFileName(d.Path)}");
        }
    }
    Log($"missing source files: {missingSources}");
    Log($"unresolved ProjectReferences: {unresolvedProjectRefs}");
    Log($"missing HintPath dlls: {missingRefs.Count}");
    if (detailed)
    {
        foreach (var m in missingRefs.Take(10)) Log($"  missing: {m}");
    }

    if (useGenerators)
    {
        var generatorCount = 0;
        foreach (var ar in analyzerCache.Values)
        {
            try
            {
                generatorCount += ar.GetGenerators(LanguageNames.CSharp).Length;
            }
            catch (Exception e)
            {
                Log($"  analyzer load failed: {Path.GetFileName(ar.FullPath)}: {e.GetType().Name}: {e.Message}");
            }
        }
        Log($"source generators found: {generatorCount}");
    }

    // 3. プロジェクトごとにコンパイルして型解決を数える
    long allTypeRefs = 0, allErrorTypeRefs = 0, allErrors = 0, allGenerated = 0;
    long allGeneratedTypeRefs = 0, allGeneratedErrorTypeRefs = 0;
    var errorSamples = new List<string>();
    var diagById = new Dictionary<string, (int Count, string Example)>();
    var compileWatch = Stopwatch.StartNew();
    foreach (var project in solution.Projects.OrderBy(p => p.Name, StringComparer.OrdinalIgnoreCase))
    {
        var sw = Stopwatch.StartNew();
        var compilation = await project.GetCompilationAsync();
        if (compilation is null) continue;
        var generated = (await project.GetSourceGeneratedDocumentsAsync()).Count();
        allGenerated += generated;

        var objectResolved = compilation.GetSpecialType(SpecialType.System_Object).TypeKind != TypeKind.Error;
        var monoBehaviour = compilation.GetTypeByMetadataName("UnityEngine.MonoBehaviour") is not null;
        var errors = compilation.GetDiagnostics().Where(d => d.Severity == DiagnosticSeverity.Error).ToList();
        foreach (var d in errors)
        {
            diagById[d.Id] = diagById.TryGetValue(d.Id, out var v) ? (v.Count + 1, v.Example) : (1, d.GetMessage());
        }

        // 型参照を数える。ユーザーのファイルだけを対象にし、生成コードは別に数える。
        // Foo? / Foo[] / Foo* の内側と、int などの組み込み型は数えない。
        long typeRefs = 0, errorTypeRefs = 0, generatedTypeRefs = 0, generatedErrorTypeRefs = 0;
        var userFiles = project.Documents.Select(d => d.FilePath).OfType<string>().ToHashSet(StringComparer.OrdinalIgnoreCase);
        foreach (var tree in compilation.SyntaxTrees)
        {
            var isUser = userFiles.Contains(tree.FilePath);
            var model = compilation.GetSemanticModel(tree);
            var rootNode = await tree.GetRootAsync();
            foreach (var t in rootNode.DescendantNodes().OfType<TypeSyntax>())
            {
                if (t is PredefinedTypeSyntax) continue;
                if (t.Parent is QualifiedNameSyntax or NullableTypeSyntax or ArrayTypeSyntax or PointerTypeSyntax) continue;
                if (!SyntaxFacts.IsInTypeOnlyContext(t)) continue;
                var isError = model.GetTypeInfo(t).Type is { TypeKind: TypeKind.Error };
                if (isUser)
                {
                    typeRefs++;
                    if (isError)
                    {
                        errorTypeRefs++;
                        if (errorSamples.Count < 10)
                        {
                            var line = t.GetLocation().GetLineSpan().StartLinePosition.Line + 1;
                            errorSamples.Add($"{Path.GetRelativePath(root, tree.FilePath)}:{line} parent={t.Parent?.Kind()}");
                        }
                    }
                }
                else
                {
                    generatedTypeRefs++;
                    if (isError) generatedErrorTypeRefs++;
                }
            }
        }
        allGeneratedTypeRefs += generatedTypeRefs;
        allGeneratedErrorTypeRefs += generatedErrorTypeRefs;

        allTypeRefs += typeRefs;
        allErrorTypeRefs += errorTypeRefs;
        allErrors += errors.Count;
        if (detailed)
        {
            var ratio = typeRefs == 0 ? 0 : 100.0 * errorTypeRefs / typeRefs;
            Log($"[{project.Name}] docs={project.DocumentIds.Count} generated={generated} refs={project.MetadataReferences.Count} analyzers={project.AnalyzerReferences.Count} object={(objectResolved ? "ok" : "NG")} MonoBehaviour={(monoBehaviour ? "ok" : "NG")} errors={errors.Count} error_types={errorTypeRefs}/{typeRefs} ({ratio:F2}%) generated_error_types={generatedErrorTypeRefs}/{generatedTypeRefs} {sw.ElapsedMilliseconds}ms");
        }
    }

    Log($"TOTAL: error_types={allErrorTypeRefs}/{allTypeRefs} ({(allTypeRefs == 0 ? 0 : 100.0 * allErrorTypeRefs / allTypeRefs):F2}%) generated_error_types={allGeneratedErrorTypeRefs}/{allGeneratedTypeRefs} compile_errors={allErrors} generated_documents={allGenerated}");
    Log($"time: build_workspace={loadMs}ms compile_and_scan={compileWatch.ElapsedMilliseconds}ms total={total.ElapsedMilliseconds}ms");
    if (detailed)
    {
        foreach (var e in errorSamples) Log($"  unresolved type at {e}");
    }
    Log($"memory: working_set={Process.GetCurrentProcess().WorkingSet64 / (1024 * 1024)}MB");
    if (detailed)
    {
        Log("top error ids:");
        foreach (var (id, (count, example)) in diagById.OrderByDescending(kv => kv.Value.Count).Take(10))
        {
            Log($"  {id} x{count}: {example}");
        }
    }
}

/// <summary>Unity が生成した .csproj から、AdhocWorkspace に必要な要素だけを読む。</summary>
sealed record UnityCsproj(
    string Path,
    string Name,
    string AssemblyName,
    bool IsSdkStyle,
    IReadOnlyList<string> Compile,
    IReadOnlyList<string> HintPaths,
    IReadOnlyList<string> ProjectReferences,
    IReadOnlyList<string> Analyzers,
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
        IReadOnlyList<string> Includes(string name) => All(name).Select(e => e.Attribute("Include")?.Value).OfType<string>().Select(Full).ToList();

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
            Includes("Compile"),
            All("Reference").Select(e => e.Elements().FirstOrDefault(c => c.Name.LocalName == "HintPath")?.Value.Trim())
                .OfType<string>().Where(s => s.Length > 0).Select(Full).ToList(),
            Includes("ProjectReference"),
            Includes("Analyzer"),
            defines,
            Last("LangVersion"),
            Last("Nullable"),
            string.Equals(Last("AllowUnsafeBlocks"), "true", StringComparison.OrdinalIgnoreCase));
    }
}

/// <summary>
/// アナライザー / ソースジェネレーターの DLL を読み込む。依存 DLL は同じフォルダから探す。
/// Microsoft.CodeAnalysis 本体はこのプロセスが読み込んだもの（新しい版）を使う。
/// </summary>
sealed class DirectoryAnalyzerLoader : IAnalyzerAssemblyLoader
{
    private readonly HashSet<string> _directories = new(StringComparer.OrdinalIgnoreCase);

    public DirectoryAnalyzerLoader()
    {
        AssemblyLoadContext.Default.Resolving += (context, name) =>
        {
            foreach (var dir in _directories)
            {
                var candidate = Path.Combine(dir, name.Name + ".dll");
                if (File.Exists(candidate)) return context.LoadFromAssemblyPath(candidate);
            }
            return null;
        };
    }

    public void AddDependencyLocation(string fullPath)
    {
        if (Path.GetDirectoryName(fullPath) is { } dir) _directories.Add(dir);
    }

    public Assembly LoadFromPath(string fullPath)
    {
        AddDependencyLocation(fullPath);
        return AssemblyLoadContext.Default.LoadFromAssemblyPath(fullPath);
    }
}
