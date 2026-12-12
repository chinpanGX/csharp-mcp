"""計測用の Unity プロジェクトを作る。

tests/fixtures/UnityProbeProject に、Unity エディターに入っている標準パッケージ(下の PACKAGES)のコードを
埋め込みパッケージとして足し、Unity をバッチモードで動かして csproj を作る。非公開のコードは含まない。

usage: python bench/make_unity_project.py --unity <エディターのフォルダ> --out <作る場所>
  例: --unity "C:/Program Files/Unity/Hub/Editor/6000.6.10f1/Editor"
"""
import argparse
import pathlib
import shutil
import subprocess
import sys
import time

REPO = pathlib.Path(__file__).resolve().parent.parent
FIXTURE = REPO / "tests" / "fixtures" / "UnityProbeProject"
# 結果が版で変わらないように、計測の結果には Unity の版を残す(docs/benchmark.md)
PACKAGES = [
    "com.unity.entities", "com.unity.render-pipelines.high-definition", "com.unity.shadergraph", "com.unity.visualeffectgraph",
    "com.unity.render-pipelines.core", "com.unity.render-pipelines.universal", "com.unity.netcode", "com.unity.test-framework",
    "com.unity.timeline", "com.unity.ugui", "com.unity.physics", "com.unity.cinemachine", "com.unity.collections",
    "com.unity.serialization", "com.unity.entities.graphics", "com.unity.2d.tilemap", "com.unity.animation.rigging",
    "com.unity.transport", "com.unity.adaptiveperformance", "com.unity.2d.sprite", "com.unity.test-framework.performance",
    "com.unity.shaderanalysis", "com.unity.multiplayer.center", "com.unity.ui.test-framework",
]
# コードとコンパイルに要るものだけ(シェーダーや画像は入れない)。*.additionalfile はソースジェネレーターが読む
KEEP = ("*.cs", "*.asmdef", "*.asmdef.meta", "*.asmref", "*.asmref.meta", "*.rsp", "*.dll", "*.dll.meta", "*.additionalfile", "package.json")


def copy_package(src, dst):
    for f in src.rglob("*"):
        rel = f.relative_to(src)
        # Unity が読まないフォルダ(~ で終わる)と、テストのフォルダは入れない
        if not f.is_file() or any(p.endswith("~") or p == "Tests" for p in rel.parts[:-1]):
            continue
        if any(f.match(k) for k in KEEP):
            (dst / rel).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(f, dst / rel)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--unity", required=True, help="Unity エディターのフォルダ(Unity.exe か Unity.app がある場所)")
    ap.add_argument("--out", required=True)
    a = ap.parse_args()
    editor, out = pathlib.Path(a.unity), pathlib.Path(a.out)
    if out.exists():
        sys.exit(f"{out} already exists; delete it first")
    builtin = editor / "Data" / "Resources" / "PackageManager" / "BuiltInPackages"
    exe = editor / "Unity.exe" if sys.platform == "win32" else editor / "Unity.app" / "Contents" / "MacOS" / "Unity"
    missing = [p for p in PACKAGES if not (builtin / p).is_dir()]
    if missing:
        sys.exit(f"this editor does not have these packages (the result would not be comparable): {missing}")
    for d in ("Assets", "Packages", "ProjectSettings"):
        shutil.copytree(FIXTURE / d, out / d)
    for p in PACKAGES:
        copy_package(builtin / p, out / "Packages" / p)
    (out / "Packages" / "packages-lock.json").unlink(missing_ok=True)
    cs = list((out / "Packages").rglob("*.cs"))
    print(f"copied: cs={len(cs)} MB={sum(f.stat().st_size for f in cs) / 2**20:.1f}", flush=True)

    t = time.monotonic()
    log = out.parent / f"{out.name}-unity.log"
    r = subprocess.run([str(exe), "-batchmode", "-quit", "-projectPath", str(out), "-logFile", str(log),
                        "-executeMethod", "Probe.Editor.ProjectFiles.Sync"])
    csproj = list(out.glob("*.csproj"))
    print(f"unity exit={r.returncode} sec={time.monotonic() - t:.0f} csproj={len(csproj)} log={log}")
    if r.returncode != 0 or not csproj:
        sys.exit("Unity did not generate the csproj files; see the log")


if __name__ == "__main__":
    main()
