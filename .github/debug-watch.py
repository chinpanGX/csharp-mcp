"""調査用(このブランチだけ)。コマンドを CI と同じ形で繰り返し動かす。

別のセッションに置いた見張り役が、1 秒ごとにプロセスの状態を見る。止まった(T)プロセスが 3 秒続いたら、
直前の状態と記録をリポジトリの別のブランチに書き、止まったプロセスを再開させる(ランナーごと固まるとログが残らないため)。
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

# jobc: プロセスグループの「ジョブ制御に参加できるメンバーの数」(カーネルの pg_jobc)。sess: セッション
PS = "ps -axo pid,ppid,pgid,tty,stat,jobc,sess,etime,command"
KILL_LOG = os.environ.get("CSMCP_DEBUG_KILL", "")
REPO, TOKEN = os.environ["GITHUB_REPOSITORY"], os.environ["GITHUB_TOKEN"]
BRANCH = f"dbglog/{os.environ['GITHUB_RUN_ID']}-{os.environ['CASE']}"


def sh(line):
    # ps などが返らなくなっても、見張り役は止まらないようにする
    try:
        return subprocess.run(line, shell=True, capture_output=True, text=True, timeout=8).stdout
    except subprocess.TimeoutExpired:
        return f"TIMEOUT: {line}\n"


API_LOCK = threading.Lock()


def api(method, path, body):
    request = urllib.request.Request(
        f"https://api.github.com/repos/{REPO}/{path}", data=json.dumps(body).encode(), method=method,
        headers={"Authorization": f"Bearer {TOKEN}", "Accept": "application/vnd.github+json"})
    try:
        with API_LOCK:
            urllib.request.urlopen(request, timeout=20).read()
    except Exception as e:  # 記録できなくても、計測は続ける
        print(f"api {path}: {e}", flush=True)


def pulse():
    # プロセスを起動しない生存の印。ps が返らないのか、マシンごと止まったのかを見分ける
    while True:
        api("PUT", f"contents/pulse/{int(time.time())}.txt",
            {"message": "pulse", "branch": BRANCH, "content": base64.b64encode(str(os.getloadavg()).encode()).decode()})
        time.sleep(10)


def put(name, text):
    print(f"##### {name}\n{text}", flush=True)
    api("PUT", f"contents/samples/{name}.txt",
        {"message": name, "branch": BRANCH, "content": base64.b64encode(text.encode()).decode()})


def stopped(snapshot):
    return [line.split()[0] for line in snapshot.splitlines()[1:] if len(line.split()) > 4 and line.split()[4].startswith("T")]


def rescue():
    api("POST", "git/refs", {"ref": f"refs/heads/{BRANCH}", "sha": os.environ["GITHUB_SHA"]})
    api("POST", "git/refs", {"ref": f"refs/heads/{BRANCH}-w", "sha": os.environ["GITHUB_SHA"]})
    threading.Thread(target=pulse, daemon=True).start()
    history, streak, n, beat, kill_size, gone = [], 0, 0, time.time(), 0, False
    put("0000-start", f"rescuer pid={os.getpid()} pgrp={os.getpgrp()}\n" + sh(PS + " | cut -c1-200"))
    while True:
        snapshot = time.strftime("%H:%M:%S") + "\n" + sh(PS + " | cut -c1-220")
        history = (history + [snapshot])[-6:]
        streak = streak + 1 if stopped(snapshot) else 0
        if streak == 3:
            n += 1
            logs = sh("for f in /tmp/run*.log; do echo \"--- $f\"; tail -n 60 $f; done")
            kill = open(KILL_LOG).read() if KILL_LOG and os.path.exists(KILL_LOG) else ""
            put(f"{n:04d}-stopped", f"stopped pids: {stopped(snapshot)}\n\n" + "\n=====\n".join(history)
                + "\n===== kill log\n" + kill + "\n===== test logs\n" + logs)
            for pid in stopped(snapshot):
                try:
                    os.kill(int(pid), signal.SIGCONT)
                except OSError as e:
                    print(f"SIGCONT {pid}: {e}", flush=True)
            put(f"{n:04d}-resumed", sh(PS + " | cut -c1-200"))
            streak = 0
        # 子を止める処理の記録は、増えるたびに外へ書く(直後にマシンごと止まっても残るように)
        size = os.path.getsize(KILL_LOG) if KILL_LOG and os.path.exists(KILL_LOG) else 0
        if size != kill_size:
            kill_size = size
            if size:
                n += 1
                put(f"{n:04d}-klog", sh(f"tail -n 40 {KILL_LOG}"))
        if "Runner.Listener" not in snapshot and not gone:
            gone = True
            n += 1
            put(f"{n:04d}-runner-gone", "\n=====\n".join(history))
        # 10 秒ごとに、今の状態を外へ書く(生きている印も兼ねる)
        if time.time() - beat > 10:
            beat = time.time()
            live = (snapshot.splitlines()[0] + "\n"
                    + sh("sysctl -n vm.loadavg; memory_pressure -Q | tail -1")
                    + sh(PS + " | awk 'NR==1 || /dotnet|testhost|sleep|expr|csharp-mcp|MSBuild|sh / && !/awk/' | cut -c1-200")
                    + "--- test log\n" + sh("tail -n 12 $(ls -t /tmp/run*.log | head -1)"))
            api("PUT", f"contents/beat/{int(beat)}.txt",
                {"message": "beat", "branch": BRANCH, "content": base64.b64encode(live.encode()).decode()})
        time.sleep(1)


if sys.argv[1] == "rescue":
    rescue()

count, limit, command = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3:]
# root で動かす。利用者のプロセスすべてに届くシグナル(kill(-1))でも、見張り役は止まらない
subprocess.Popen(["sudo", "-E", sys.executable, __file__, "rescue"], start_new_session=True)
print(f"watcher pid={os.getpid()} pgrp={os.getpgrp()} branch={BRANCH}", flush=True)
time.sleep(5)
for i in range(count):
    log = f"/tmp/run{i}.log"
    started = time.time()
    with open(log, "wb") as out:
        p = subprocess.Popen(command, stdout=out, stderr=subprocess.STDOUT)
    print(f"=== iter {i}: started pid={p.pid} at {time.strftime('%H:%M:%S')}", flush=True)
    try:
        rc = p.wait(timeout=limit)
        print(f"=== iter {i}: rc={rc} {time.time() - started:.0f}s", flush=True)
    except subprocess.TimeoutExpired:
        print(f"=== iter {i}: HANG after {limit}s\n" + sh(PS + " | cut -c1-200"), flush=True)
        p.kill()
        p.wait()
    print(sh(f"grep -E 'Passed!|Failed!|\\[FAIL\\]|error' {log} | tail -8"), flush=True)
    if KILL_LOG and os.path.exists(KILL_LOG):
        print("--- kill log\n" + open(KILL_LOG).read(), flush=True)
        open(KILL_LOG, "w").close()
