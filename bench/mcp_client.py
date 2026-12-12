"""MCP の stdio クライアント。csharp-mcp と Serena の両方を同じ方法で動かす。"""
import json
import queue
import subprocess
import sys
import threading
import time


class Mcp:
    """MCP サーバーを 1 つ起動し、initialize まで済ませる。t0 はプロセスを起動した時刻。"""

    kills = 0  # 終了を待っても終わらず、強制終了した回数(Serena は終了のときにキャッシュを保存するので、結果に残す)
    timeouts = 0  # 答えが制限の時間内に返らなかった回数。サーバーは前の検索を続けているので、次の検索の時間にも響く

    def __init__(self, cmd, cwd, env=None, init_timeout=120):
        self.t0 = time.monotonic()
        self.p = subprocess.Popen(cmd, cwd=cwd, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.log, self.waiting, self.lock, self.n = [], {}, threading.Lock(), 0
        threading.Thread(target=self._out, daemon=True).start()
        threading.Thread(target=self._err, daemon=True).start()
        try:
            self.req("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                    "clientInfo": {"name": "csharp-mcp-bench", "version": "1"}}, init_timeout)
            self._write({"jsonrpc": "2.0", "method": "notifications/initialized"})
        except BaseException:
            self.close()  # 初期化に失敗したプロセスを残さない(次の計測を乱す)
            raise

    def _out(self):
        for raw in self.p.stdout:
            try:
                m = json.loads(raw)
            except ValueError:
                continue
            q = self.waiting.pop(m.get("id"), None)
            if q:
                q.put(m)

    def _err(self):
        for raw in self.p.stderr:
            self.log.append((time.monotonic() - self.t0, raw.decode("utf-8", "replace").rstrip()))

    def _write(self, m):
        with self.lock:
            self.p.stdin.write((json.dumps(m) + "\n").encode())
            self.p.stdin.flush()

    def req(self, method, params, timeout=120):
        q = queue.Queue()
        with self.lock:
            self.n += 1
            i = self.n
            self.waiting[i] = q
        self._write({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
        return q.get(timeout=timeout)

    def call(self, tool, timeout=120, **args):
        """ツールを呼ぶ。(本文, エラーか, 秒)"""
        t = time.monotonic()
        try:
            m = self.req("tools/call", {"name": tool, "arguments": args}, timeout)
        except queue.Empty:
            Mcp.timeouts += 1
            return f"(no answer in {timeout}s)", True, time.monotonic() - t
        dt = time.monotonic() - t
        if "error" in m:
            return json.dumps(m["error"], ensure_ascii=False), True, dt
        r = m["result"]
        return "\n".join(c.get("text", "") for c in r["content"]), bool(r.get("isError")), dt

    def tool_definitions(self):
        """AI に毎回渡るツールの説明(tools/list の tools)"""
        return self.req("tools/list", {})["result"]["tools"]

    def stats(self):
        """プロセスの木(サーバーと子プロセス)の {ws_mb, peak_mb, cpu_s}。Windows だけ。ほかは None。
        peak_mb はプロセスごとの最大ワーキングセットの合計(同時でなくても足すので、木の最大より少し大きめに出る)。"""
        if sys.platform != "win32":
            return None
        ps = (f"$a=Get-CimInstance Win32_Process; $ids=@({self.p.pid}); "
              "do { $n=$ids.Count; $ids=@($a|?{$ids -contains $_.ParentProcessId -or $ids -contains $_.ProcessId}|% ProcessId) } while ($ids.Count -ne $n); "
              "$p=$a|?{$ids -contains $_.ProcessId}; "
              "'{0} {1} {2}' -f (($p|measure WorkingSetSize -Sum).Sum/1MB), (($p|measure PeakWorkingSetSize -Sum).Sum/1KB), "
              "((($p|measure KernelModeTime -Sum).Sum + ($p|measure UserModeTime -Sum).Sum)/1e7)")
        out = subprocess.run(["pwsh", "-NoProfile", "-Command", ps], capture_output=True, text=True).stdout.split()
        if len(out) != 3:
            return None
        ws, peak, cpu = (float(x) for x in out)
        return {"ws_mb": round(ws), "peak_mb": round(peak), "cpu_s": round(cpu, 1)}

    def close(self):
        try:
            self.p.stdin.close()
        except OSError:
            pass  # サーバーが先に落ちている
        try:
            self.p.wait(15)
        except subprocess.TimeoutExpired:
            Mcp.kills += 1
            # 自分が起動したプロセスとその子だけを止める
            if sys.platform == "win32":
                subprocess.run(["taskkill", "/T", "/F", "/PID", str(self.p.pid)], capture_output=True)
            else:
                self.p.kill()
