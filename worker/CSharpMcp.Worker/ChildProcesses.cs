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
        foreach (var pid in ChildPids(Environment.ProcessId))
        {
            try
            {
                using var child = Process.GetProcessById(pid);
                child.Kill(entireProcessTree: true);
            }
            catch (Exception e) when (e is ArgumentException or InvalidOperationException or System.ComponentModel.Win32Exception or AggregateException)
            {
                // もう終わっている(子孫の一部を止められないと AggregateException)
            }
        }
    }

    static int[] ChildPids(int parent)
    {
        for (var size = 64; ; size *= 2)
        {
            var buffer = new int[size];
            var count = proc_listchildpids(parent, buffer, size * sizeof(int));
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
