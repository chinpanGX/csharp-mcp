using System.Text;
using System.Text.Json.Nodes;
using System.Threading.Channels;

namespace CSharpMcp.Worker.Tests;

public class ProtocolTests
{
    static readonly TimeSpan Timeout = TimeSpan.FromSeconds(30);

    /// <summary>テストから 1 行ずつ渡す入力。</summary>
    sealed class LineInput : TextReader
    {
        readonly Channel<string?> _lines = Channel.CreateUnbounded<string?>();

        public void Send(string line) => _lines.Writer.TryWrite(line);

        public void EndInput() => _lines.Writer.TryWrite(null);

        public override async Task<string?> ReadLineAsync() => await _lines.Reader.ReadAsync();
    }

    /// <summary>書かれた行を 1 行ずつ取り出せる出力。</summary>
    sealed class LineOutput : TextWriter
    {
        readonly Channel<string> _lines = Channel.CreateUnbounded<string>();
        readonly StringBuilder _current = new();

        public override Encoding Encoding => Encoding.UTF8;

        public override void Write(char value)
        {
            lock (_current)
            {
                if (value == '\n')
                {
                    _lines.Writer.TryWrite(_current.ToString());
                    _current.Clear();
                }
                else
                {
                    _current.Append(value);
                }
            }
        }

        public override void Write(string? value)
        {
            foreach (var c in value ?? "")
            {
                Write(c);
            }
        }

        public override Task WriteAsync(string? value)
        {
            Write(value);
            return Task.CompletedTask;
        }

        public async Task<JsonNode> ReadAsync()
        {
            using var cts = new CancellationTokenSource(Timeout);
            var line = await _lines.Reader.ReadAsync(cts.Token);
            return JsonNode.Parse(line)!;
        }

        /// <summary>条件に合うメッセージが来るまで読む（通知と応答の順番は決まっていないため）。</summary>
        public async Task<JsonNode> ReadUntilAsync(Func<JsonNode, bool> match)
        {
            while (true)
            {
                var msg = await ReadAsync();
                if (match(msg))
                {
                    return msg;
                }
            }
        }
    }

    static (WorkerServer Server, LineInput Input, LineOutput Output, Task Run) Start()
    {
        var input = new LineInput();
        var output = new LineOutput();
        var server = new WorkerServer(input, output);
        return (server, input, output, Task.Run(server.RunAsync));
    }

    static bool IsResponse(JsonNode m, int id) => m["id"] is JsonValue v && v.TryGetValue<int>(out var n) && n == id;

    static string? State(JsonNode m) =>
        (string?)m["method"] == "status" ? (string?)m["params"]?["state"] : null;

    [Fact]
    public async Task InitializeAnswersAndReportsLoadingThenReady()
    {
        using var p = Sample.Create();
        var (_, input, output, run) = Start();
        var init = new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject { ["root"] = p.Root, ["clientVersion"] = "test" },
        };
        input.Send(init.ToJsonString());

        var states = new List<string>();
        var answered = false;
        while (!answered || !states.Contains("ready"))
        {
            var msg = await output.ReadAsync();
            Assert.Equal("2.0", (string?)msg["jsonrpc"]);
            if (IsResponse(msg, 1))
            {
                Assert.NotNull(msg["result"]?["version"]);
                answered = true;
            }
            else if (State(msg) is { } s)
            {
                states.Add(s);
                if (s == "ready")
                {
                    Assert.Equal(2, (int?)msg["params"]?["projects"]);
                }
            }
        }
        Assert.Equal(new[] { "loading", "ready" }, states);

        input.Send("""{"jsonrpc":"2.0","method":"exit"}""");
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task FindReferencesOverTheProtocol()
    {
        using var p = Sample.Create();
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject { ["root"] = p.Root },
        }.ToJsonString());
        await output.ReadUntilAsync(m => State(m) == "ready");

        var (line, column) = p.Locate(Sample.HealthPath, "Current");
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 2,
            ["method"] = "findReferences",
            ["params"] = new JsonObject
            {
                ["path"] = Sample.HealthPath,
                ["line"] = line,
                ["column"] = column,
                ["kind"] = "all",
            },
        }.ToJsonString());
        var res = await output.ReadUntilAsync(m => IsResponse(m, 2));

        Assert.Null(res["error"]);
        Assert.Equal("Current", (string?)res["result"]?["symbol"]?["name"]);
        var kinds = res["result"]!["references"]!.AsArray().Select(r => (string?)r!["kind"]).ToList();
        Assert.Contains("def", kinds);
        Assert.Contains("write", kinds);
        Assert.Contains("read", kinds);
        // Rust(C2)が見出し行に使う。名前を変えるときは Rust もそろえる
        Assert.Equal(0, (int?)res["result"]!["outsideRoot"]);
        Assert.Equal(0, (int?)res["result"]!["generatedExcluded"]);
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task ReloadReadsRegeneratedProjects()
    {
        using var p = Sample.Create();
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject { ["root"] = p.Root },
        }.ToJsonString());
        await output.ReadUntilAsync(m => State(m) == "ready");

        // Unity が csproj を作り直して、プロジェクトが 1 つ増えた
        p.Write("Assets/Tools/Tool.cs", "public class Tool {}");
        p.Csproj("Tools", ["Assets/Tools/Tool.cs"]);
        input.Send("""{"jsonrpc":"2.0","method":"reload"}""");

        Assert.Equal("loading", State(await output.ReadUntilAsync(m => State(m) is not null)));
        var ready = await output.ReadUntilAsync(m => State(m) is not null);
        Assert.Equal("ready", State(ready));
        Assert.Equal(3, (int?)ready["params"]?["projects"]);
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task InitializeListsTheSupportedKinds()
    {
        using var p = Sample.Create();
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject { ["root"] = p.Root },
        }.ToJsonString());

        var res = await output.ReadUntilAsync(m => IsResponse(m, 1));

        var kinds = res["result"]!["kinds"]!.AsArray().Select(k => (string?)k).ToList();
        Assert.Equal(["unity", "dotnet"], kinds);
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task DotnetKindLoadsTheEntriesAndReloadsThem()
    {
        using var p = DotnetProbe.Create();
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject
            {
                ["root"] = p.Root,
                ["kind"] = "dotnet",
                ["entries"] = new JsonArray(DotnetProbe.Slnx),
            },
        }.ToJsonString());
        var ready = await output.ReadUntilAsync(m => State(m) is "ready" or "degraded" or "failed");
        Assert.Equal("ready", State(ready));
        Assert.Equal(4, (int?)ready["params"]?["projects"]);

        var offset = File.ReadAllBytes(p.Full(DotnetProbe.SjisPath)).AsSpan().IndexOf("Name()"u8);
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 2,
            ["method"] = "findReferences",
            ["params"] = new JsonObject
            {
                ["path"] = DotnetProbe.SjisPath,
                ["line"] = 1,
                ["column"] = 1,
                ["byteOffset"] = offset,
            },
        }.ToJsonString());
        var found = await output.ReadUntilAsync(m => IsResponse(m, 2));
        Assert.Equal("Name", (string?)found["result"]?["symbol"]?["name"]);

        input.Send("""{"jsonrpc":"2.0","method":"reload"}""");

        // .NET の読み直しは検索を止めないので、loading にならない。差し替えたら projects と status を送る
        var projects = await output.ReadUntilAsync(m => (string?)m["method"] is "projects" or "status");
        Assert.Equal("projects", (string?)projects["method"]);
        var reloaded = await output.ReadUntilAsync(m => State(m) is not null);
        Assert.Equal("ready", State(reloaded));
        Assert.Equal(4, (int?)reloaded["params"]?["projects"]);
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task FileAddedToAProjectThatRemovesItemsMakesTheWorkerReload()
    {
        using var p = DotnetProbe.Create();
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject
            {
                ["root"] = p.Root,
                ["kind"] = "dotnet",
                ["entries"] = new JsonArray(DotnetProbe.Slnx),
            },
        }.ToJsonString());
        Assert.Equal("ready", State(await output.ReadUntilAsync(m => State(m) is "ready" or "degraded" or "failed")));
        p.Write("Tools/Added.cs", "namespace Tools;\npublic static class Added { public static int Use() => Tool.Twice(1); }\n");

        // Tools は Compile Remove があるので、ワーカーが自分で読み直す
        input.Send("""{"jsonrpc":"2.0","method":"filesChanged","params":{"paths":["Tools/Added.cs"]}}""");
        Assert.Equal("ready", State(await output.ReadUntilAsync(m => State(m) is not null)));
        input.Send("""{"jsonrpc":"2.0","id":2,"method":"findReferences","params":{"path":"Tools/Tool.cs","line":5,"column":23}}""");
        var found = await output.ReadUntilAsync(m => IsResponse(m, 2));

        Assert.Contains(found["result"]!["references"]!.AsArray(), r => (string?)r!["path"] == "Tools/Added.cs");
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task DotnetLoadSendsTheProjectsBeforeTheStatus()
    {
        using var p = DotnetProbe.Create();
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject
            {
                ["root"] = p.Root,
                ["kind"] = "dotnet",
                ["entries"] = new JsonArray(DotnetProbe.Slnx),
            },
        }.ToJsonString());

        var first = await output.ReadUntilAsync(m => (string?)m["method"] == "projects" || State(m) is "ready" or "degraded" or "failed");

        // Rust が ready を見たときには、#if のシンボルが届いている
        Assert.Equal("projects", (string?)first["method"]);
        var lib = first["params"]!["projects"]!.AsArray().Single(x => (string?)x!["name"] == "Lib(net8.0)")!;
        Assert.Equal("Lib/Lib.csproj", (string?)lib["csproj"]);
        Assert.Equal("net8.0", (string?)lib["target"]);
        Assert.Equal(0, (int?)lib["targetOrder"]);
        Assert.Contains("NET8_0", lib["symbols"]!.AsArray().Select(x => (string?)x));
        Assert.Contains("Lib/Base.cs", lib["documents"]!.AsArray().Select(x => (string?)x));
        Assert.EndsWith("project.assets.json", (string?)lib["assets"], StringComparison.Ordinal);
        Assert.Equal("ready", State(await output.ReadUntilAsync(m => State(m) is not null)));
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task UnityLoadSendsNoProjects()
    {
        using var p = Sample.Create();
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject { ["root"] = p.Root },
        }.ToJsonString());

        var first = await output.ReadUntilAsync(m => (string?)m["method"] == "projects" || State(m) is "ready" or "degraded" or "failed");

        Assert.Equal("status", (string?)first["method"]);
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task ReloadCancelsAReloadThatHangsWhileSearchesKeepUsingThePreviousProjects()
    {
        using var p = DotnetProbe.Create();
        p.WriteHangingProject();
        p.Write("Hang/go", ""); // 最初の読み込みは止めない
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject
            {
                ["root"] = p.Root,
                ["kind"] = "dotnet",
                ["entries"] = new JsonArray("App/App.csproj", DotnetProbe.HangPath),
            },
        }.ToJsonString());
        await output.ReadUntilAsync(m => State(m) is "ready" or "degraded" or "failed");
        File.Delete(p.Full("Hang/go"));
        File.Delete(p.Full("Hang/hung"));
        input.Send("""{"jsonrpc":"2.0","method":"reload"}""");
        await p.WaitUntilHungAsync();

        // 利用者が target を直した。止まっている読み直しを取り消して、読み直す(go は書かない)
        p.Write(DotnetProbe.HangPath, """<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>""");
        input.Send("""{"jsonrpc":"2.0","method":"reload"}""");

        var done = await output.ReadUntilAsync(m => State(m) is not null);
        Assert.Equal(4, (int?)done["params"]?["projects"]); // App、Lib の 2 ターゲット、Hang。取り消した読み直しは status を送らない
        input.Send("""{"jsonrpc":"2.0","id":2,"method":"findReferences","params":{"path":"App/Derived.cs","line":5,"column":26}}""");
        var found = await output.ReadUntilAsync(m => IsResponse(m, 2));
        Assert.Null(found["result"]!["reloading"]); // 止まった読み直しが残っていない
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task ReloadCancelsALoadThatHangs()
    {
        using var p = DotnetProbe.Create(restore: false);
        p.WriteHangingProject();
        var (_, input, output, run) = Start();
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = new JsonObject
            {
                ["root"] = p.Root,
                ["kind"] = "dotnet",
                ["entries"] = new JsonArray(DotnetProbe.HangPath),
            },
        }.ToJsonString());
        Assert.Equal("loading", State(await output.ReadUntilAsync(m => State(m) is not null)));
        await p.WaitUntilHungAsync();

        // 利用者が target を直した(csproj が変わって reload が届いた)。止まっている読み込みを待たずに、読み直す。
        // go は書かない(書くと、止まっている読み込みが自分で終わってしまい、取り消しを確かめられない)
        p.Write(DotnetProbe.HangPath, """<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>""");
        input.Send("""{"jsonrpc":"2.0","method":"reload"}""");

        var done = await output.ReadUntilAsync(m => State(m) is "ready" or "degraded" or "failed");
        Assert.Equal(1, (int?)done["params"]?["projects"]); // restore していないので degraded でもよい
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Theory]
    [InlineData("""{"kind":"vb"}""", "unknown kind")]
    [InlineData("""{"kind":"dotnet"}""", "entries")]
    [InlineData("""{"kind":"dotnet","entries":[]}""", "entries")]
    [InlineData("""{"kind":"dotnet","entries":["A.sln","B.csproj"]}""", "only entry")]
    public async Task InitializeRejectsBadKindsAndEntries(string extra, string reason)
    {
        using var p = Sample.Create();
        var (_, input, output, run) = Start();
        var parameters = JsonNode.Parse(extra)!.AsObject();
        parameters["root"] = p.Root;
        input.Send(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = 1,
            ["method"] = "initialize",
            ["params"] = parameters,
        }.ToJsonString());

        var res = await output.ReadUntilAsync(m => IsResponse(m, 1));

        Assert.Equal(RpcException.InvalidParams, (int?)res["error"]?["code"]);
        Assert.Contains(reason, (string?)res["error"]?["message"], StringComparison.Ordinal);
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task UnknownMethodIsAnError()
    {
        var (_, input, output, run) = Start();
        input.Send("""{"jsonrpc":"2.0","id":7,"method":"bogus","params":{}}""");

        var res = await output.ReadAsync();

        Assert.Equal(7, (int?)res["id"]);
        Assert.Equal(-32601, (int?)res["error"]?["code"]);
        Assert.Null(res["result"]);
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task RequestBeforeInitializeIsNotReady()
    {
        var (_, input, output, run) = Start();
        input.Send("""{"jsonrpc":"2.0","id":3,"method":"findReferences","params":{"path":"Assets/A.cs","line":1,"column":1}}""");

        var res = await output.ReadAsync();

        Assert.Equal(RpcException.NotReady, (int?)res["error"]?["code"]);
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task MalformedLinesAreAnsweredAndTheLoopContinues()
    {
        var (_, input, output, run) = Start();
        input.Send("not json");
        input.Send("");
        input.Send("""{"jsonrpc":"2.0","method":"filesChanged","params":{"paths":["Assets/A.cs"]}}""");
        input.Send("""{"jsonrpc":"2.0","id":9,"method":"bogus"}""");

        var parseError = await output.ReadAsync();
        Assert.Equal(-32700, (int?)parseError["error"]?["code"]);
        var next = await output.ReadAsync();
        Assert.Equal(9, (int?)next["id"]); // 通知には応答しない
        input.EndInput();
        await run.WaitAsync(Timeout);
    }

    [Fact]
    public async Task EndOfInputStopsTheLoop()
    {
        var (_, input, _, run) = Start();
        input.EndInput();
        await run.WaitAsync(Timeout);
    }
}
