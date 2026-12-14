"""調査用(このブランチだけ)。孤立したプロセスグループの扱いを、別のプロセスグループの中で再現する。

グループ G を作る(A がリーダー)。A の孫 C を launchd の子にする(親 B を終わらせる)。G のメンバー D を止めて(SIGSTOP)から
C を終わらせると、カーネルが G の全員に SIGHUP を送るかを見る。D を止めない場合と比べる。ランナーのグループには触らない。
"""
import os
import signal
import subprocess
import time


def ps(pids):
    out = subprocess.run(["ps", "-o", "pid,ppid,pgid,sess,jobc,stat,command", "-p", ",".join(map(str, pids))],
                         capture_output=True, text=True).stdout
    print(out, flush=True)


def trial(stop):
    r, w = os.pipe()
    a = os.fork()
    if a == 0:
        os.setpgid(0, 0)
        d = subprocess.Popen(["sleep", "60"])
        b = os.fork()
        if b == 0:
            c = subprocess.Popen(["sleep", "61"])
            os.write(w, f"{d.pid} {c.pid}\n".encode())
            os._exit(0)  # B が終わると、C の親は launchd になる
        os.waitpid(b, 0)
        time.sleep(120)
        os._exit(0)
    d, c = (int(x) for x in os.read(r, 100).decode().split())
    time.sleep(1)
    print(f"--- stop={stop}: before (A={a} D={d} C={c})", flush=True)
    ps([1, os.getpid(), a, d, c])
    if stop:
        os.kill(d, signal.SIGSTOP)
        time.sleep(0.2)
    os.kill(c, signal.SIGKILL)
    time.sleep(1)
    pid, status = os.waitpid(a, os.WNOHANG)
    result = "alive" if pid == 0 else f"died, signal={os.WTERMSIG(status) if os.WIFSIGNALED(status) else None}"
    print(f"--- stop={stop}: after the orphan C exited: A is {result}", flush=True)
    ps([a, d])
    for x in (d, a):
        try:
            os.kill(x, signal.SIGKILL)
        except ProcessLookupError:
            pass
    if pid == 0:
        os.waitpid(a, 0)


trial(stop=False)
trial(stop=True)
