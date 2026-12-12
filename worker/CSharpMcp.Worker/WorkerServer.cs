using System.Text.Json;
using System.Text.Json.Nodes;
using System.Text.Json.Serialization;

namespace CSharpMcp.Worker;

/// <summary>
/// 1 行 1 JSON（JSON-RPC 2.0）のメッセージを読み、要求に答える。
/// 要求は並行に処理し、書き込みは 1 つずつ行う。入力が閉じるか <c>exit</c> が来たら終わる。
/// </summary>
public sealed class WorkerServer(TextReader input, TextWriter output)
{
    public const string Version = "0.0.1";

    static readonly JsonSerializerOptions s_json = new(JsonSerializerDefaults.Web)
    {
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
    };

    readonly SemaphoreSlim _writeLock = new(1, 1);
    readonly WorkspaceHost _host = new();
    readonly CancellationTokenSource _stopping = new();

    /// <summary><c>initialize</c> で決めた読み込み方。<c>reload</c> でも同じものを使う。</summary>
    Func<CancellationToken, LoadStatus>? _load;

    /// <summary>.NET の、検索を止めない読み直し(読み込み済みのときに <see cref="_load"/> の代わりに使う)。Unity では null。</summary>
    Func<CancellationToken, Task<LoadStatus>>? _reload;

    /// <summary>いちばん新しい読み込み(列で待っているものを含む)の取り消し。新しい読み込みが来たら、前のものは取り消す。</summary>
    CancellationTokenSource? _loading;

    /// <summary>このワーカーが読めるプロジェクトの種類。Rust はこれを見て、古いワーカーと組み合わせていないかを確かめる。</summary>
    static readonly string[] s_kinds = ["unity", "dotnet"];

    public async Task RunAsync()
    {
        _host.ReloadRequested += OnReloadRequested;
        try
        {
            while (await input.ReadLineAsync() is { } line)
            {
                if (string.IsNullOrWhiteSpace(line))
                {
                    continue;
                }
                JsonNode? msg;
                try
                {
                    msg = JsonNode.Parse(line);
                }
                catch (JsonException e)
                {
                    await WriteErrorAsync(null, RpcException.ParseError, $"invalid JSON: {e.Message}");
                    continue;
                }
                if (msg is not JsonObject obj || GetString(obj, "method") is not { } method)
                {
                    await WriteErrorAsync(null, RpcException.ParseError, "not a JSON-RPC request");
                    continue;
                }
                if (method == "exit")
                {
                    break;
                }
                var parameters = obj["params"] as JsonObject ?? new JsonObject();
                if (obj["id"] is not { } id)
                {
                    HandleNotification(method, parameters);
                    continue;
                }
                var requestId = id.DeepClone();
                _ = Task.Run(() => HandleRequestAsync(requestId, method, parameters));
            }
        }
        finally
        {
            await _stopping.CancelAsync();
            Volatile.Read(ref _loading)?.Cancel();
        }
    }

    /// <summary>.NET で、足されたファイルがプロジェクトに入るかを MSBuild に聞き直す。</summary>
    void OnReloadRequested(string reason)
    {
        Console.Error.WriteLine($"csharp-mcp-worker: reloading because {reason}");
        if (Volatile.Read(ref _load) is { } load)
        {
            EnqueueLoad(load);
        }
    }

    void HandleNotification(string method, JsonObject parameters)
    {
        if (method == "reload")
        {
            // csproj や asmdef が変わった（Unity が作り直した）、または監視が取りこぼした。読み直す。
            if (Volatile.Read(ref _load) is { } load)
            {
                EnqueueLoad(load);
            }
            return;
        }
        if (method != "filesChanged")
        {
            return;
        }
        var paths = (parameters["paths"] as JsonArray ?? new JsonArray())
            .Select(p => p is JsonValue v && v.TryGetValue<string>(out var s) ? s : null)
            .OfType<string>()
            .ToList();
        // 受け取った順に反映する。後から来た要求は、それまでの変更が反映されてから答える
        // （WorkspaceHost.FindReferencesAsync が待つ）。入力の読み取りは止めない。
        _host.EnqueueFilesChanged(paths);
    }

    async Task HandleRequestAsync(JsonNode id, string method, JsonObject parameters)
    {
        try
        {
            object result = method switch
            {
                "initialize" => Initialize(parameters),
                "findReferences" => await FindReferencesAsync(parameters),
                _ => throw new RpcException(RpcException.MethodNotFound, $"method not found: {method}"),
            };
            var response = new JsonObject
            {
                ["jsonrpc"] = "2.0",
                ["id"] = id.DeepClone(),
                ["result"] = JsonSerializer.SerializeToNode(result, result.GetType(), s_json),
            };
            await WriteAsync(response);
        }
        catch (RpcException e)
        {
            await WriteErrorAsync(id, e.Code, e.Message);
        }
        catch (OperationCanceledException)
        {
            await WriteErrorAsync(id, RpcException.RequestFailed, "cancelled");
        }
        catch (Exception e)
        {
            Console.Error.WriteLine($"csharp-mcp-worker: {method} failed: {e}");
            await WriteErrorAsync(id, RpcException.InternalError, $"{e.GetType().Name}: {e.Message}");
        }
    }

    object Initialize(JsonObject parameters)
    {
        var root = GetString(parameters, "root")
            ?? throw new RpcException(RpcException.InvalidParams, "root is required");
        if (!Directory.Exists(root))
        {
            throw new RpcException(RpcException.InvalidParams, $"root does not exist: {root}");
        }
        var kind = GetString(parameters, "kind") ?? "unity"; // kind のない古い Rust は Unity
        Func<CancellationToken, LoadStatus> load = kind switch
        {
            "unity" => UnityLoad(root),
            "dotnet" => DotnetLoad(root, parameters),
            _ => throw new RpcException(RpcException.InvalidParams, $"unknown kind: {kind} (use {string.Join(" or ", s_kinds)})"),
        };
        Volatile.Write(ref _load, load);
        // 読み込みは裏で進める（初回コンパイルは数秒かかる）。状態は status 通知で知らせる。
        // 読み込みも変更と同じ列に並べる（読み込み中に届いた filesChanged や reload は、その後に行う）。
        EnqueueLoad(load);
        return new { version = Version, kinds = s_kinds };
    }

    Func<CancellationToken, LoadStatus> UnityLoad(string root)
    {
        Volatile.Write(ref _reload, null); // Unity の読み直しは列の中で行う
        return _ => _host.Load(root);
    }

    /// <summary>入口は Rust が決める。ソリューションなら 1 つだけ、そうでなければ csproj のいくつか。</summary>
    Func<CancellationToken, LoadStatus> DotnetLoad(string root, JsonObject parameters)
    {
        var entries = (parameters["entries"] as JsonArray ?? [])
            .Select(e => e is JsonValue v && v.TryGetValue<string>(out var s) ? s : null)
            .ToList();
        if (entries.Count == 0 || entries.Any(e => string.IsNullOrEmpty(e)))
        {
            throw new RpcException(RpcException.InvalidParams, "entries must be a non-empty array of paths for kind dotnet");
        }
        if (entries.Count > 1 && entries.Any(e => DotnetLoader.IsSolution(e!)))
        {
            throw new RpcException(RpcException.InvalidParams, "a solution must be the only entry");
        }
        var paths = entries.Select(e => e!).ToList();
        Volatile.Write(ref _reload, ct => _host.ReloadDotnetAsync(root, paths, ct));
        return ct => _host.LoadDotnet(root, paths, ct);
    }

    /// <summary>
    /// 読み込みを列に並べる。前の読み込みがまだ終わっていなければ取り消す(リポジトリの target が止まっていても、
    /// csproj を直して reload が届けば抜け出せるように。IDE でプロジェクトを開き直すのと同じ)。
    /// 取り消した読み込みは状態を変えず、status も送らない。
    /// </summary>
    void EnqueueLoad(Func<CancellationToken, LoadStatus> load)
    {
        var cts = new CancellationTokenSource();
        Interlocked.Exchange(ref _loading, cts)?.Cancel();
        if (Volatile.Read(ref _reload) is { } reload && _host.Solution is not null)
        {
            // .NET の読み直しは、組み立ての間も前の中身で答える。状態は ready のままにし、loading は送らない。
            // 直後の検索にも reloading が付くよう、読み直しはここで始める(最初の await までは軽い)
            var reloading = reload(cts.Token);
            _ = Task.Run(async () =>
            {
                LoadStatus status;
                try
                {
                    status = await reloading;
                }
                catch (OperationCanceledException) when (cts.IsCancellationRequested)
                {
                    return;
                }
                catch (Exception e)
                {
                    // 前の中身のまま答える。古いままだと分かるよう、degraded で知らせる
                    Console.Error.WriteLine($"csharp-mcp-worker: reload failed: {e}");
                    var solution = _host.Solution;
                    status = new LoadStatus(
                        "degraded",
                        solution?.ProjectIds.Count ?? 0,
                        solution is null ? 0 : DotnetLoader.CountFiles(solution),
                        0,
                        [$"reload failed ({e.GetType().Name}: {e.Message}); still using the previous projects"]);
                }
                if (!_stopping.IsCancellationRequested)
                {
                    await WriteProjectsAsync();
                    await WriteStatusAsync(status);
                }
            });
            return;
        }
        _host.Enqueue(() =>
        {
            if (cts.IsCancellationRequested || _stopping.IsCancellationRequested)
            {
                return;
            }
            WriteStatusAsync(new LoadStatus("loading", 0, 0, 0, [])).GetAwaiter().GetResult();
            LoadStatus status;
            try
            {
                status = load(cts.Token);
            }
            catch (OperationCanceledException) when (cts.IsCancellationRequested)
            {
                return;
            }
            catch (Exception e)
            {
                Console.Error.WriteLine($"csharp-mcp-worker: load failed: {e}");
                status = new LoadStatus("failed", 0, 0, 0, [], $"{e.GetType().Name}: {e.Message}");
            }
            WriteProjectsAsync().GetAwaiter().GetResult();
            WriteStatusAsync(status).GetAwaiter().GetResult();
        }, "load");
    }

    async Task<object> FindReferencesAsync(JsonObject parameters)
    {
        var path = GetString(parameters, "path")
            ?? throw new RpcException(RpcException.InvalidParams, "path is required");
        var line = GetInt(parameters, "line");
        var column = GetInt(parameters, "column");
        var kind = GetString(parameters, "kind") ?? "all";
        // .NET では Rust がファイル先頭からのバイト位置も送る（Shift_JIS などで列がずれないように）
        int? byteOffset = parameters["byteOffset"] is null ? null : GetInt(parameters, "byteOffset");
        return await _host.FindReferencesAsync(path, line, column, kind, _stopping.Token, byteOffset);
    }

    static string? GetString(JsonObject obj, string name) =>
        obj[name] is JsonValue v && v.TryGetValue<string>(out var s) ? s : null;

    static int GetInt(JsonObject obj, string name) =>
        obj[name] is JsonValue v && v.TryGetValue<int>(out var n)
            ? n
            : throw new RpcException(RpcException.InvalidParams, $"{name} must be an integer");

    /// <summary>.NET なら、読み込んだプロジェクトを <c>projects</c> 通知で送る(status より先。Rust が ready を見たときには届いている)。</summary>
    Task WriteProjectsAsync() =>
        _host.DescribeProjects() is { } projects
            ? WriteAsync(new JsonObject
            {
                ["jsonrpc"] = "2.0",
                ["method"] = "projects",
                ["params"] = new JsonObject { ["projects"] = JsonSerializer.SerializeToNode(projects, s_json) },
            })
            : Task.CompletedTask;

    Task WriteStatusAsync(LoadStatus status) =>
        WriteAsync(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["method"] = "status",
            ["params"] = JsonSerializer.SerializeToNode(status, s_json),
        });

    Task WriteErrorAsync(JsonNode? id, int code, string message) =>
        WriteAsync(new JsonObject
        {
            ["jsonrpc"] = "2.0",
            ["id"] = id?.DeepClone(),
            ["error"] = new JsonObject { ["code"] = code, ["message"] = message },
        });

    async Task WriteAsync(JsonObject message)
    {
        var line = message.ToJsonString(s_json);
        await _writeLock.WaitAsync();
        try
        {
            await output.WriteAsync(line + "\n");
            await output.FlushAsync();
        }
        finally
        {
            _writeLock.Release();
        }
    }
}
