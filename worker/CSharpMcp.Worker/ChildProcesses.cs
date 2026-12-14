using System.Diagnostics;
using System.Runtime.InteropServices;

namespace CSharpMcp.Worker;

/// <summary>
/// ワーカーが終わるときに、子のプロセス(BuildHost と、リポジトリの target が動かすその子)も終わらせる。
/// 止まった design-time build の BuildHost は、親がいなくなっても target が終わるまで残るため(docs/dotnet-plan.md)。
/// </summary>
internal static class ChildProcesses
{
    /// <summary>
    /// 起動の最初に呼ぶ。Windows では、このプロセスを「最後のハンドルが閉じたら中のプロセスをすべて止める」Job Object に入れる。
    /// 子は Job を受け継ぐ。ハンドルはこのプロセスだけが持つので、強制終了されたときも閉じる。
    /// </summary>
    public static void TieToThisProcess()
    {
        if (!OperatingSystem.IsWindows())
        {
            return;
        }
        var job = CreateJobObjectW(IntPtr.Zero, null);
        var info = new JobObjectExtendedLimitInformation
        {
            // 離脱を求めるプロセス(CREATE_BREAKAWAY_FROM_JOB)は、許さないと起動に失敗する。BuildHost は求めない
            BasicLimitInformation = new JobObjectBasicLimitInformation { LimitFlags = JobObjectLimitKillOnJobClose | JobObjectLimitBreakawayOk },
        };
        if (job == IntPtr.Zero
            || !SetInformationJobObject(job, JobObjectExtendedLimitInformationClass, ref info, Marshal.SizeOf<JobObjectExtendedLimitInformation>())
            || !AssignProcessToJobObject(job, Process.GetCurrentProcess().Handle))
        {
            // 止められなくても検索はできる。BuildHost が残りうることだけを知らせる
            Console.Error.WriteLine($"csharp-mcp-worker: could not create a job object (error {Marshal.GetLastPInvokeError()}); a hung design-time build may outlive the worker");
        }
        // job は閉じない(閉じると、このプロセスごと止まる)
    }

    /// <summary>
    /// 終わる直前に呼ぶ。macOS では、子のプロセスの木を止める。
    /// shortcut: macOS で強制終了(SIGKILL)されたときは動かない。Rust は標準入力を閉じて終わらせるので、ふつうはこちらを通る
    /// </summary>
    public static void KillChildren()
    {
        if (!OperatingSystem.IsMacOS())
        {
            return; // Windows は Job Object が止める
        }
        var mode = Environment.GetEnvironmentVariable("CSMCP_DEBUG_MODE");
        Debug($"KillChildren start mode={mode} pgrp={getpgrp()} ppid={getppid()}");
        if (mode == "skip")
        {
            return;
        }
        if (mode is not null && mode.StartsWith("fast", StringComparison.Ordinal))
        {
            // 間を置かずに、止める(SIGSTOP)と、すべてのプロセスを調べる、のどちらが要るかを分けて確かめる
            Put($"{Environment.ProcessId}-1-before", Ps());
            foreach (var pid in ChildPids(Environment.ProcessId))
            {
                FastKill(pid, stop: mode.Contains("stop", StringComparison.Ordinal), enumerate: mode.Contains("enum", StringComparison.Ordinal));
            }
            Thread.Sleep(500);
            Put($"{Environment.ProcessId}-2-after", Ps());
            Debug($"KillChildren end ({mode})");
            return;
        }
        if (mode == "netkill")
        {
            // 子は自分でたどり、終わらせるのだけ .NET の Process.Kill()(木をたどらない)を使う
            foreach (var pid in ChildPids(Environment.ProcessId))
            {
                NetKill(pid);
            }
            Debug("KillChildren end (netkill)");
            return;
        }
        if (mode == "staged")
        {
            Pause();
            foreach (var pid in ChildPids(Environment.ProcessId))
            {
                StagedKill(pid);
            }
            Debug("KillChildren end (staged)");
            return;
        }
        foreach (var pid in ChildPids(Environment.ProcessId))
        {
            try
            {
                Debug($"child pid={pid} pgid={getpgid(pid)}; GetProcessById");
                using var child = Process.GetProcessById(pid);
                Debug($"child pid={pid}; Kill(entireProcessTree)");
                Put($"{Environment.ProcessId}-1-before", Ps());
                child.Kill(entireProcessTree: true);
                Debug($"child pid={pid}; killed");
                Put($"{Environment.ProcessId}-2-after", Ps());
            }
            catch (Exception e) when (e is ArgumentException or InvalidOperationException or System.ComponentModel.Win32Exception or AggregateException)
            {
                // もう終わっている(子孫の一部を止められないと AggregateException)
                Debug($"child pid={pid}; caught {e.GetType().Name}: {e.Message}");
            }
            catch (Exception e)
            {
                Debug($"child pid={pid}; UNCAUGHT {e}");
                throw;
            }
        }
        Debug("KillChildren end");
    }

    // 調査用(このブランチだけ)。止まる前の行が残るように、1 行ごとに書く
    static void Debug(string line)
    {
        if (Environment.GetEnvironmentVariable("CSMCP_DEBUG_KILL") is { } path)
        {
            File.AppendAllText(path, $"{DateTime.UtcNow:HH:mm:ss.fff} worker={Environment.ProcessId} {line}\n");
        }
    }

    // 調査用。Process.Kill(entireProcessTree: true) と同じ順(止める、すべてのプロセスを調べる、終わらせる、子へ)を、
    // 1 段ずつ記録して間を置く。どの段のあとにマシンが止まるかを見る
    static void StagedKill(int pid)
    {
        Debug($"[{pid}] before SIGSTOP");
        Pause();
        Debug($"[{pid}] SIGSTOP = {kill(pid, 17)}");
        Pause();
        Debug($"[{pid}] before enumerate");
        Pause();
        var all = Process.GetProcesses();
        var readable = 0;
        foreach (var p in all)
        {
            try
            {
                _ = p.StartTime; // proc_pidinfo(PROC_PIDTASKALLINFO)。.NET が親の PID を読むのと同じ呼び出し
                readable++;
            }
            catch (Exception e) when (e is InvalidOperationException or System.ComponentModel.Win32Exception)
            {
            }
            p.Dispose();
        }
        var children = ChildPids(pid);
        Debug($"[{pid}] enumerated {all.Length} processes ({readable} readable); children = {string.Join(",", children)}");
        Pause();
        Debug($"[{pid}] before SIGKILL");
        Pause();
        Debug($"[{pid}] SIGKILL = {kill(pid, 9)}");
        Pause();
        foreach (var child in children)
        {
            StagedKill(child);
        }
    }

    static void FastKill(int pid, bool stop, bool enumerate)
    {
        var stopped = stop ? kill(pid, 17) : -2;
        var count = enumerate ? EnumerateAll() : -1;
        var children = ChildPids(pid);
        var killed = kill(pid, 9);
        Debug($"[{pid}] SIGSTOP = {stopped}; enumerated {count}; children = {string.Join(",", children)}; SIGKILL = {killed}");
        foreach (var child in children)
        {
            FastKill(child, stop, enumerate);
        }
    }

    // .NET が子を探すときと同じ呼び出し(すべてのプロセスの proc_pidinfo)
    static int EnumerateAll()
    {
        var all = Process.GetProcesses();
        foreach (var p in all)
        {
            try
            {
                _ = p.StartTime;
            }
            catch (Exception e) when (e is InvalidOperationException or System.ComponentModel.Win32Exception)
            {
            }
            p.Dispose();
        }
        return all.Length;
    }

    static void NetKill(int pid)
    {
        var children = ChildPids(pid);
        try
        {
            using var p = Process.GetProcessById(pid);
            p.Kill();
            Debug($"[{pid}] Process.Kill(); children = {string.Join(",", children)}");
        }
        catch (ArgumentException e)
        {
            Debug($"[{pid}] {e.Message}");
        }
        foreach (var child in children)
        {
            NetKill(child);
        }
    }

    static string Ps()
    {
        if (Environment.GetEnvironmentVariable("CSMCP_DEBUG_PUT") is not { Length: > 0 })
        {
            return "";
        }
        using var ps = Process.Start(new ProcessStartInfo("ps", "-axo pid,ppid,pgid,sess,jobc,stat,etime,command") { RedirectStandardOutput = true })!;
        var text = ps.StandardOutput.ReadToEnd();
        ps.WaitForExit();
        return text;
    }

    // 調査用。止める直前と直後の状態を、ワーカー自身がリポジトリの別のブランチに書く(直後にマシンが止まっても残るように)
    static void Put(string name, string text)
    {
        if (Environment.GetEnvironmentVariable("CSMCP_DEBUG_PUT") is not { Length: > 0 } branch)
        {
            return;
        }
        try
        {
            using var http = new HttpClient { Timeout = TimeSpan.FromSeconds(15) };
            using var request = new HttpRequestMessage(HttpMethod.Put,
                $"https://api.github.com/repos/{Environment.GetEnvironmentVariable("GITHUB_REPOSITORY")}/contents/w/{name}.txt");
            request.Headers.Add("Authorization", "Bearer " + Environment.GetEnvironmentVariable("GITHUB_TOKEN"));
            request.Headers.Add("User-Agent", "csharp-mcp-debug");
            request.Headers.Add("Accept", "application/vnd.github+json");
            var body = new System.Text.Json.Nodes.JsonObject
            {
                ["message"] = name,
                ["branch"] = branch,
                ["content"] = Convert.ToBase64String(System.Text.Encoding.UTF8.GetBytes($"{DateTime.UtcNow:HH:mm:ss.fff}\n{text}")),
            };
            request.Content = new StringContent(body.ToJsonString());
            using var response = http.Send(request);
            Debug($"put {name}: {(int)response.StatusCode}");
        }
        catch (Exception e)
        {
            Debug($"put {name}: {e.GetType().Name} {e.Message}");
        }
    }

    static void Pause() => Thread.Sleep(4000);

    [DllImport("libc")]
    static extern int kill(int pid, int signal);

    [DllImport("libc")]
    static extern int getpgrp();

    [DllImport("libc")]
    static extern int getppid();

    [DllImport("libc")]
    static extern int getpgid(int pid);

    static int[] ChildPids(int parent)
    {
        for (var size = 64; ; size *= 2)
        {
            var buffer = new int[size];
            var count = proc_listchildpids(parent, buffer, size * sizeof(int));
            Debug($"proc_listchildpids({parent}, size={size}) = {count}; buffer[0..8] = {string.Join(",", buffer[..8])}");
            if (count < 0)
            {
                return [];
            }
            if (count < size)
            {
                return buffer[..count];
            }
        }
    }

    const uint JobObjectLimitKillOnJobClose = 0x2000;
    const uint JobObjectLimitBreakawayOk = 0x800;
    const int JobObjectExtendedLimitInformationClass = 9;

    [StructLayout(LayoutKind.Sequential)]
    struct JobObjectBasicLimitInformation
    {
        public long PerProcessUserTimeLimit;
        public long PerJobUserTimeLimit;
        public uint LimitFlags;
        public UIntPtr MinimumWorkingSetSize;
        public UIntPtr MaximumWorkingSetSize;
        public uint ActiveProcessLimit;
        public UIntPtr Affinity;
        public uint PriorityClass;
        public uint SchedulingClass;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct IoCounters
    {
        public ulong ReadOperationCount;
        public ulong WriteOperationCount;
        public ulong OtherOperationCount;
        public ulong ReadTransferCount;
        public ulong WriteTransferCount;
        public ulong OtherTransferCount;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct JobObjectExtendedLimitInformation
    {
        public JobObjectBasicLimitInformation BasicLimitInformation;
        public IoCounters IoInfo;
        public UIntPtr ProcessMemoryLimit;
        public UIntPtr JobMemoryLimit;
        public UIntPtr PeakProcessMemoryUsed;
        public UIntPtr PeakJobMemoryUsed;
    }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateJobObjectW(IntPtr attributes, string? name);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool SetInformationJobObject(IntPtr job, int infoClass, ref JobObjectExtendedLimitInformation info, int length);

    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);

    /// <summary>子のプロセスの ID を buffer に書き、その数を返す(失敗は -1)。<c>bufferSize</c> はバイト数。</summary>
    [DllImport("libproc", SetLastError = true)]
    static extern int proc_listchildpids(int ppid, [Out] int[] buffer, int bufferSize);
}
