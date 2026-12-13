"""調査用(このブランチだけ)。コマンドを繰り返し動かし、時間内に終わらなければプロセスの状態を出して止める。"""
import os
import signal
import subprocess
import sys
import time

count, isolate, limit = int(sys.argv[1]), sys.argv[2] == "1", int(sys.argv[3])
command = sys.argv[4:]
PS = "ps -axo pid,ppid,pgid,stat,etime,command"
KILL_LOG = os.environ.get("CSMCP_DEBUG_KILL", "")


def sh(line):
    print(subprocess.run(line, shell=True, capture_output=True, text=True).stdout, flush=True)


print(f"watcher pid={os.getpid()} pgrp={os.getpgrp()} isolate={isolate}", flush=True)
sh(PS + " | awk 'NR==1 || /Runner|provisioner|hosted-compute|debug-watch/' | cut -c1-170")
hangs = 0
for i in range(count):
    log = f"/tmp/run{i}.log"
    started = time.time()
    with open(log, "wb") as out:
        p = subprocess.Popen(command, stdout=out, stderr=subprocess.STDOUT, start_new_session=isolate)
    print(f"=== iter {i}: started pid={p.pid} at {time.strftime('%H:%M:%S')}", flush=True)
    try:
        rc = p.wait(timeout=limit)
        print(f"=== iter {i}: rc={rc} {time.time() - started:.0f}s", flush=True)
    except subprocess.TimeoutExpired:
        hangs += 1
        print(f"=== iter {i}: HANG after {limit}s", flush=True)
        # 止まっている(T)プロセスと、テストに関わるプロセス
        sh(PS + " | awk 'NR==1 || $4 ~ /T/ || /dotnet|testhost|sleep|expr|csharp-mcp|MSBuild|Runner/' | cut -c1-200")
        if isolate:
            os.killpg(p.pid, signal.SIGKILL)
        else:
            p.kill()
        p.wait()
    with open(log, "rb") as f:
        print(f.read().decode(errors="replace")[-2500:], flush=True)
    if KILL_LOG and os.path.exists(KILL_LOG):
        with open(KILL_LOG) as f:
            print("--- kill log\n" + f.read(), flush=True)
        os.remove(KILL_LOG)
print(f"hangs: {hangs}/{count}", flush=True)
