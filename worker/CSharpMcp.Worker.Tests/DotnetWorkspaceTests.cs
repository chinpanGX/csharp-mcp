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
        // 宣言の列は読み方で変わる(日本語の Windows は cp932 で "表ソ" が 2 文字、ほかは cp1252 などで 4 文字)。ワーカーが読んだ本文で数える
        var line6 = (await Sjis(host).GetTextAsync()).Lines[5].ToString();
        var column = line6.IndexOf("Name()", StringComparison.Ordinal) + 1;
        Assert.Equal(
            [(6, column, "def"), (8, 28, "call")],
            result.References.Select(r => (r.Line, r.Column, r.Kind)).Order().ToArray());
    }

    [Fact]
    public async Task ByteOffsetCountsMultibyteCharactersOfAUtf8FileWithoutBom()
    {
        var host = new WorkspaceHost();
        host.LoadDotnet(P.Root, [DotnetProbe.Slnx]);
        var bytes = File.ReadAllBytes(P.Full("App/Utf8.cs"));
        var offset = bytes.AsSpan().IndexOf("Count()"u8);

        var result = await host.FindReferencesAsync("App/Utf8.cs", 1, 1, "all", CancellationToken.None, byteOffset: offset);

        Assert.Equal("Count", result.Symbol.Name);
        // "    /* 日本 */ public static int " は UTF-16 で 31 文字
        Assert.Equal(
            [(5, 32, "def"), (7, 32, "call")],
            result.References.Select(r => (r.Line, r.Column, r.Kind)).Order().ToArray());
    }

    [Fact]
    public async Task ByteOffsetInsideAMultibyteCharacterIsAnErrorOfTheRequest()
    {
        var host = new WorkspaceHost();
        host.LoadDotnet(P.Root, [DotnetProbe.Slnx]);
        var bytes = File.ReadAllBytes(P.Full("App/Utf8.cs"));
        var inside = bytes.AsSpan().IndexOf("日"u8) + 1;

        // 文字の途中は、文字コードの例外(InternalError)や、次の文字に寄せた答えではなく、要求の誤りとして返す
        var e = await Assert.ThrowsAsync<RpcException>(() =>
            host.FindReferencesAsync("App/Utf8.cs", 1, 1, "all", CancellationToken.None, byteOffset: inside));

        Assert.Equal(RpcException.InvalidParams, e.Code);
        Assert.Contains("inside a character", e.Message, StringComparison.Ordinal);
    }

    [Fact]
    public void FilesOfSeveralTargetsAreCountedOnce()
    {
        var host = new WorkspaceHost();

        var status = host.LoadDotnet(P.Root, [DotnetProbe.Slnx]);

        var paths = host.Solution!.Projects.SelectMany(p => p.Documents).Select(d => d.FilePath).Distinct().Count();
        Assert.True(paths < host.Solution.Projects.Sum(p => p.DocumentIds.Count)); // Lib は net8.0 と net10.0 で同じファイルを持つ
        Assert.Equal(paths, status.Documents);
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
        // ターゲットが 2 つの Lib も、csproj ごとに 1 回だけ知らせる
        Assert.Single(status.Warnings, w => w.StartsWith("Lib ", StringComparison.Ordinal));
        Assert.NotNull(host.Solution);
    }

    [Fact]
    public async Task CancellingTheLoadStopsADesignTimeBuildThatHangs()
    {
        using var p = DotnetProbe.Create(restore: false);
        p.WriteHangingProject();
        var host = new WorkspaceHost();
        using var cts = new CancellationTokenSource();
        var load = Task.Run(() => host.LoadDotnet(p.Root, [DotnetProbe.HangPath], cts.Token));
        await p.WaitUntilHungAsync();

        cts.Cancel();

        // 取り消さなければ 5 分止まる
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => load.WaitAsync(TimeSpan.FromSeconds(60)));
        Assert.Null(host.Solution);
    }

    [Fact]
    public async Task FileThatComesBackAfterBeingDeletedIsFoundAgain()
    {
        using var p = DotnetProbe.Create();
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        var original = File.ReadAllText(p.Full("Lib/Base.cs"));
        File.Delete(p.Full("Lib/Base.cs"));
        host.FilesChanged(["Lib/Base.cs"]);
        Assert.DoesNotContain(host.Solution!.Projects.SelectMany(x => x.Documents), d => d.Name == "Base.cs");

        // git stash と stash pop、ブランチの切り替えなど
        p.Write("Lib/Base.cs", original.Replace("class Base", "class Base /* back */", StringComparison.Ordinal));
        host.FilesChanged(["Lib/Base.cs"]);

        var documents = host.Solution!.Projects.SelectMany(x => x.Documents).Where(d => d.Name == "Base.cs").ToList();
        Assert.Equal(2, documents.Count); // net8.0 と net10.0 の両方に戻る
        foreach (var d in documents)
        {
            Assert.Contains("/* back */", (await d.GetTextAsync()).ToString(), StringComparison.Ordinal);
        }
    }

    [Fact]
    public async Task ByteOffsetWorksInAFileWithBomAndAnInvalidByte()
    {
        using var p = DotnetProbe.Create();
        // BOM 付き UTF-8 に、UTF-8 として正しくないバイト(0xFF)が 1 つある。読み込みでは U+FFFD に置き換わる
        byte[] content = [0xEF, 0xBB, 0xBF, .. "namespace App;\npublic static class Bad\n{\n    /* "u8, 0xFF, .. " */ public static int Odd() => 1;\n}\n"u8];
        File.WriteAllBytes(p.Full("App/Bad.cs"), content);
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        var offset = content.AsSpan().IndexOf("Odd()"u8);

        var result = await host.FindReferencesAsync("App/Bad.cs", 1, 1, "all", CancellationToken.None, byteOffset: offset);

        Assert.Equal("Odd", result.Symbol.Name);
        // BOM の途中は、文字の途中と同じく要求の誤り
        var e = await Assert.ThrowsAsync<RpcException>(() =>
            host.FindReferencesAsync("App/Bad.cs", 1, 1, "all", CancellationToken.None, byteOffset: 1));
        Assert.Equal(RpcException.InvalidParams, e.Code);
    }

    [Fact]
    public async Task ByteOffsetIntoAFileThatChangedOnDiskBeforeTheChangeArrivedIsRefused()
    {
        using var p = DotnetProbe.Create();
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        // 本文は最初に使うときにディスクから読まれる。一度検索して読ませておく
        var before = File.ReadAllBytes(p.Full("App/Utf8.cs")).AsSpan().IndexOf("Count()"u8);
        await host.FindReferencesAsync("App/Utf8.cs", 1, 1, "all", CancellationToken.None, byteOffset: before);
        // 保存した直後で、filesChanged がまだ届いていない。ディスクのバイト位置を、読み込み済みの古い本文に当てはめると、別のシンボルになる
        p.Write("App/Utf8.cs", "// added\n" + File.ReadAllText(p.Full("App/Utf8.cs")));
        var offset = File.ReadAllBytes(p.Full("App/Utf8.cs")).AsSpan().IndexOf("Count()"u8);

        var e = await Assert.ThrowsAsync<RpcException>(() =>
            host.FindReferencesAsync("App/Utf8.cs", 1, 1, "all", CancellationToken.None, byteOffset: offset));

        Assert.Equal(RpcException.RequestFailed, e.Code);
        Assert.Contains("changed on disk", e.Message, StringComparison.Ordinal);
    }

    [Fact]
    public void MissingSdkFailsTheLoadWithTheReason()
    {
        using var p = DotnetProbe.Create(restore: false);
        p.Write("global.json", """{ "sdk": { "version": "9.9.999", "rollForward": "disable" } }""");
        var host = new WorkspaceHost();

        var status = host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);

        Assert.Equal("failed", status.State);
        Assert.Contains("9.9.999", status.Message, StringComparison.Ordinal); // 文言は SDK の版で変わるので、版だけを見る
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

    [Fact]
    public async Task ChangingAFileOfSeveralTargetsUpdatesEveryTarget()
    {
        using var p = DotnetProbe.Create();
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        p.Write("Lib/Base.cs", "namespace Lib;\n\npublic class Base { public virtual void Walk() { } }\n");

        host.FilesChanged(["Lib/Base.cs"]);

        var documents = host.Solution!.Projects.SelectMany(x => x.Documents).Where(d => d.Name == "Base.cs").ToList();
        Assert.Equal(2, documents.Count); // net8.0 と net10.0
        foreach (var d in documents)
        {
            Assert.Contains("Walk", (await d.GetTextAsync()).ToString(), StringComparison.Ordinal);
        }
    }

    [Fact]
    public async Task FileSavedInAnotherEncodingIsReadAgainEvenWhenTheTextIsTheSame()
    {
        // バイト位置を行と列に直すのに、読んだときの文字コードを使う。本文が同じでも、文字コードが古いままだと位置がずれる
        using var p = DotnetProbe.Create();
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        // 本文は最初に使うときにディスクから読まれる。先に読ませて、BOM のない文字コードで持たせておく
        foreach (var d in BaseDocuments(host))
        {
            Assert.Empty((await d.GetTextAsync()).Encoding!.GetPreamble());
        }
        var text = File.ReadAllText(p.Full("Lib/Base.cs"));
        File.WriteAllText(p.Full("Lib/Base.cs"), text, new System.Text.UTF8Encoding(encoderShouldEmitUTF8Identifier: true));

        host.FilesChanged(["Lib/Base.cs"]);

        Assert.Equal(2, BaseDocuments(host).Count);
        foreach (var d in BaseDocuments(host))
        {
            Assert.Equal(3, (await d.GetTextAsync()).Encoding!.GetPreamble().Length);
        }
    }

    static List<Document> BaseDocuments(WorkspaceHost host) =>
        [.. host.Solution!.Projects.SelectMany(x => x.Documents).Where(d => d.Name == "Base.cs")]; // net8.0 と net10.0

    [Fact]
    public async Task ReadFileThatDidNotChangeIsNotReadIntoTheSolutionAgain()
    {
        using var p = DotnetProbe.Create();
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        foreach (var d in BaseDocuments(host))
        {
            await d.GetTextAsync();
        }
        var before = host.Solution;

        host.FilesChanged(["Lib/Base.cs"]);

        Assert.Same(before, host.Solution);
    }

    [Fact]
    public async Task ChangeOfAFileThatIsNotSourceDoesNotLoseTheOtherChanges()
    {
        // .editorconfig もソリューションの中ではパスを持つ(ソースのドキュメントではない)
        using var p = DotnetProbe.Create();
        p.Write(".editorconfig", "root = true\n");
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        Assert.NotEmpty(host.Solution!.GetDocumentIdsWithFilePath(p.Full(".editorconfig")));
        p.Write(".editorconfig", "root = true\n# edited\n");
        p.Write("Lib/Base.cs", "namespace Lib;\n\npublic class Base { public virtual void Walk() { } }\n");

        host.FilesChanged([".editorconfig", "Lib/Base.cs"]);

        foreach (var d in BaseDocuments(host))
        {
            Assert.Contains("Walk", (await d.GetTextAsync()).ToString(), StringComparison.Ordinal);
        }
    }

    [Fact]
    public void DeletedFileLeavesAndNewFileOfAProjectThatRemovesItemsWaitsForAReload()
    {
        using var p = DotnetProbe.Create();
        var host = new WorkspaceHost();
        host.LoadDotnet(p.Root, [DotnetProbe.Slnx]);
        File.Delete(p.Full("Tools/Tool.cs"));
        p.Write("Tools/Added.cs", "namespace Tools; public class Added {}");

        host.FilesChanged(["Tools/Tool.cs", "Tools/Added.cs"]);

        var files = host.Solution!.Projects.SelectMany(x => x.Documents).Select(d => d.Name).ToList();
        Assert.DoesNotContain("Tool.cs", files);
        // Tools は Compile Remove があるので、入るかは読み直し(MSBuild)に任せる
        Assert.DoesNotContain("Added.cs", files);
    }
}
