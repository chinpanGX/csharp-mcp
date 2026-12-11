using System.Text;

namespace CSharpMcp.Worker;

/// <summary>
/// csharp-mcp の第2層ワーカー。標準入出力で 1 行 1 JSON（JSON-RPC 2.0）を話す。
/// 形式は docs/phase2-plan.md の「ワーカーとの通信」を参照。
/// </summary>
public static class Program
{
    public static async Task<int> Main(string[] args)
    {
        // 何よりも先に標準出力を確保し、Console.Out は標準エラーに向ける。
        // Roslyn やアナライザーが Console に書いても、プロトコルの流れを壊さない。
        var protocolOut = Console.OpenStandardOutput();
        Console.SetOut(Console.Error);

        if (args.Contains("--version"))
        {
            Console.Error.WriteLine($"csharp-mcp-worker {WorkerServer.Version}");
            return 0;
        }

        var utf8 = new UTF8Encoding(encoderShouldEmitUTF8Identifier: false);
        using var input = new StreamReader(Console.OpenStandardInput(), utf8);
        await using var output = new StreamWriter(protocolOut, utf8) { AutoFlush = true, NewLine = "\n" };
        var server = new WorkerServer(input, output);
        await server.RunAsync();
        return 0;
    }
}
