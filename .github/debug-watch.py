"""調査用(このブランチだけ)。コマンドを繰り返し動かし、メモリとプロセスの状態を記録する。

ランナーごと落ちるとログが残らないので、記録は 15 秒ごとに、リポジトリの別のブランチにも書く。
"""
import base64
import json
import os
import signal
import subprocess
import sys
import threading
import time
import urllib.request

count, isolate, limit = int(sys.argv[1]), sys.argv[2] == "1", int(sys.argv[3])
command = sys.argv[4:]
PS = "ps -axo pid,ppid,pgid,stat,rss,etime,command"
KILL_LOG = os.environ.get("CSMCP_DEBUG_KILL", "")
REPO, TOKEN = os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_TOKEN"]
BRANCH = f"dbglog/{os.environ['GITHUB_RUN_ID']}-{os.environ['CASE']}"
state = {"iter": -1, "log": "", "n": 0}


def sh(line):
    return subprocess.run(line, shell=True, capture_output=True, text=True).stdout


def api(method, path, body):
    request = urllib.request.Request(
        f"https://api.github.com/repos/{REPO}/{path}", data=json.dumps(body).encode(), method=method,
        headers={"Authorization": f"Bearer {TOKEN}", "Accept": "application/vnd.github+json"})
    try:
        urllib.request.urlopen(request, timeout=20).read()
    except Exception as e:  # 記録できなくても、計測は続ける
        print(f"api {path}: {e}", flush=True)


def sample():
    tail = sh(f"tail -n 12 {state['log']}") if state["log"] else ""
    kill = sh(f"tail -n 8 {KILL_LOG}") if KILL_LOG and os.path.exists(KILL_LOG) else ""
    return (
        f"{time.strftime('%H:%M:%S')} iter={state['iter']} isolate={isolate}\n"
        + sh("sysctl -n hw.ncpu hw.memsize vm.loadavg vm.swapusage; memory_pressure -Q | tail -1; vm_stat | sed -n 2,9p")
        + "stopped(T): " + sh("ps -axo stat | grep -c T")
        + sh(PS + " -m | head -14 | cut -c1-190")
        + "--- stopped\n" + sh(PS + " | awk '$4 ~ /T/' | cut -c1-190")
        + "--- test log\n" + tail + "--- kill log\n" + kill)


def sampler():
    while True:
        text = sample()
        state["n"] += 1
        head = text.splitlines()
        print("SAMPLE " + " | ".join(x.strip() for x in head[:6]), flush=True)
        api("PUT", f"contents/samples/{state['n']:04d}.txt",
            {"message": f"sample {state['n']}", "branch": BRANCH, "content": base64.b64encode(text.encode()).decode()})
        time.sleep(15)


api("POST", "git/refs", {"ref": f"refs/heads/{BRANCH}", "sha": os.environ["GITHUB_SHA"]})
print(f"watcher pid={os.getpid()} pgrp={os.getpgrp()} isolate={isolate} branch={BRANCH}", flush=True)
threading.Thread(target=sampler, daemon=True).start()
hangs = 0
for i in range(count):
    log = f"/tmp/run{i}.log"
    state.update(iter=i, log=log)
    started = time.time()
    with open(log, "wb") as out:
        p = subprocess.Popen(command, stdout=out, stderr=subprocess.STDOUT, start_new_session=isolate)
    print(f"=== iter {i}: started pid={p.pid} at {time.strftime('%H:%M:%S')}", flush=True)
    try:
        rc = p.wait(timeout=limit)
        print(f"=== iter {i}: rc={rc} {time.time() - started:.0f}s", flush=True)
    except subprocess.TimeoutExpired:
        hangs += 1
        print(f"=== iter {i}: HANG after {limit}s\n" + sample(), flush=True)
        print(sh(PS + " | awk 'NR==1 || /dotnet|testhost|sleep|expr|csharp-mcp|MSBuild|Runner/' | cut -c1-200"), flush=True)
        if isolate:
            os.killpg(p.pid, signal.SIGKILL)
        else:
            p.kill()
        p.wait()
    print(sh(f"grep -E 'Passed!|Failed!|\\[FAIL\\]|error' {log} | tail -8"), flush=True)
    if KILL_LOG and os.path.exists(KILL_LOG):
        print("--- kill log\n" + open(KILL_LOG).read(), flush=True)
        os.remove(KILL_LOG)
print(f"hangs: {hangs}/{count}", flush=True)
