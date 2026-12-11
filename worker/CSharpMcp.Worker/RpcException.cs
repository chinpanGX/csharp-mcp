namespace CSharpMcp.Worker;

/// <summary>JSON-RPC のエラー応答にする例外。</summary>
public sealed class RpcException(int code, string message) : Exception(message)
{
    public const int ParseError = -32700;
    public const int InvalidParams = -32602;
    public const int MethodNotFound = -32601;
    public const int InternalError = -32603;

    /// <summary>ワークスペースがまだ読み込まれていない。</summary>
    public const int NotReady = -32002;

    /// <summary>要求は正しいが答えられない（ファイルがプロジェクトにない、その位置にシンボルがない など）。</summary>
    public const int RequestFailed = -32001;

    public int Code { get; } = code;
}
