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
    string? _root;

    public async Task RunAsync()
    {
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
        }
    }

    void HandleNotification(string method, JsonObject parameters)
    {
        if (method == "reload")
        {
            // csproj や asmdef が変わった（Unity が作り直した）、または監視が取りこぼした。読み直す。
            var root = Volatile.Read(ref _root);
            if (root is null)
            {
                return;
            }
            _host.Enqueue(() =>
            {
                WriteStatusAsync(new LoadStatus("loading", 0, 0, 0, [])).GetAwaiter().GetResult();
                LoadStatus status;
                try
                {
                    status = _host.Load(root);
                }
                catch (Exception e)
                {
                    Console.Error.WriteLine($"csharp-mcp-worker: reload failed: {e}");
                    status = new LoadStatus("failed", 0, 0, 0, [], $"{e.GetType().Name}: {e.Message}");
                }
                WriteStatusAsync(status).GetAwaiter().GetResult();
            }, "reload");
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
        Volatile.Write(ref _root, root);
        // 読み込みは裏で進める（初回コンパイルは数秒かかる）。状態は status 通知で知らせる。
        _ = Task.Run(async () =>
        {
            await WriteStatusAsync(new LoadStatus("loading", 0, 0, 0, []));
            LoadStatus status;
            try
            {
                status = _host.Load(root);
            }
            catch (Exception e)
            {
                Console.Error.WriteLine($"csharp-mcp-worker: load failed: {e}");
                status = new LoadStatus("failed", 0, 0, 0, [], $"{e.GetType().Name}: {e.Message}");
            }
            await WriteStatusAsync(status);
        });
        return new { version = Version };
    }

    async Task<object> FindReferencesAsync(JsonObject parameters)
    {
        var path = GetString(parameters, "path")
            ?? throw new RpcException(RpcException.InvalidParams, "path is required");
        var line = GetInt(parameters, "line");
        var column = GetInt(parameters, "column");
        var kind = GetString(parameters, "kind") ?? "all";
        return await _host.FindReferencesAsync(path, line, column, kind, _stopping.Token);
    }

    static string? GetString(JsonObject obj, string name) =>
        obj[name] is JsonValue v && v.TryGetValue<string>(out var s) ? s : null;

    static int GetInt(JsonObject obj, string name) =>
        obj[name] is JsonValue v && v.TryGetValue<int>(out var n)
            ? n
            : throw new RpcException(RpcException.InvalidParams, $"{name} must be an integer");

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
