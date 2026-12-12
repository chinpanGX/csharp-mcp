"""csharp-mcp と Serena を同じ場面で測る。定義は docs/benchmark.md。

1. シンボルを選ぶ(固定シード。どちらのツールの結果も見ずに決まる):
   python bench/run.py sample --project P --csharp-mcp EXE --out symbols.json
2. ツールごとに測る(1 つずつ動かす。同時に動かさない):
   python bench/run.py measure --tool serena --project P --symbols symbols.json --label serena --out serena.json
   python bench/run.py measure --tool csharp-mcp --csharp-mcp EXE --worker WORKER --project P --symbols symbols.json --label main --out main.json
   measure は、検索の場面のあとに、メンバーを読んで書き換える場面も測る(終わったらファイルを元に戻す)。
3. AI が読む量をトークン数で数える(Anthropic の API の count_tokens。計測とは別に動かす):
   python bench/run.py tokens serena.json main.json
4. 比べる: python bench/compare.py serena.json main.json
"""
import argparse
import collections
import datetime
import hashlib
import json
import os
import pathlib
import platform
import random
import re
import shutil
import subprocess
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from mcp_client import Mcp  # noqa: E402

sys.stdout.reconfigure(encoding="utf-8")
say = lambda *a: print(*a, flush=True)  # noqa: E731

SEED = 20261212
# 起動から最初の結果までを測る検索(多くのプロジェクトから使われる型)
FIRST = {"path": "Packages/com.unity.ugui/Runtime/UGUI/UI/Core/Graphic.cs", "decl": "class Graphic", "name": "Graphic", "kind": "T",
         "np": "UnityEngine.UI/Graphic"}
SYMBOL_QUERIES = 10  # シンボル検索に使う名前の数(選んだシンボルの先頭から)
INV = "Assets/Scripts/Core/Inventory.cs"
ADD_DECL = "public void Add(int id) =>"
BULK_DECL = "public void Add(int id, int count) =>"  # 一括変更で呼び出しを足す場所。編集の場面とは別の行にして、古い答えで「出た」にならないようにする
OTHER = "Assets/Scripts/Gameplay/Player.cs"  # Add の宣言とは別のファイルで、別のアセンブリ
OTHER_CALL = "_inventory.Add(1);"
NEW_SCRIPT = "Assets/Scripts/NewScript.cs"
BULK_FILES = 2000
BULK_NEW = 20  # 一括変更で足すファイルの数
TYPE_KINDS = [5, 10, 11, 23]  # クラスの検索で Serena に渡す LSP の SymbolKind(Class, Enum, Interface, Struct)
REWRITE_MARK = "// BenchRewrite"  # 書き換えの場面で、宣言に足すコメントの行
TOKEN_MODEL = "claude-opus-5-5"  # トークン数はモデルの tokenizer で変わるので、結果に残す
HEAVY_FILES = 20  # 名前がこの数以上のファイルに現れるシンボルを「多い」層にする
WAIT_MS = 30000  # csharp-mcp の wait_for_ready_ms(最大)。既定(2500)での近似の数は別に測る
TOO_LONG = "The answer is too long"  # Serena は答えが長すぎると、この 1 行と、そのあとに縮めた答え(あれば)を返す
SHORT = "References without surrounding lines:"  # 縮めた答えのうち、参照の行が残る形
ATTRIBUTES = r'^\s*(?:\[(?:"(?:[^"\\]|\\.)*"|[^\]"])*\]\s*)+'  # 行頭の属性([SerializeField] など。文字列の中の ] は閉じにしない)
# 宣言の中で、宣言される名前が現れる場所。型の名前と同じ名前のプロパティ(public Color Color)などで、型のほうを指さないため
NAME_AT = {
    "T": r"\b(?:class|struct|interface|enum|record)\s+({})\b",
    "M": r"(?<![\w@.])({})\s*\(",
    "P": r"(?<![\w@.])({})(?=\s*(?:[{{=;,}}]|$))",
}
NAME_AT["F"] = NAME_AT["P"]


def read_lines(root, path):
    return (root / path).read_text("utf-8-sig", "replace").split("\n")  # splitlines は改ページなどでも分けるので使わない


def locate_in(lines, name, kind, decl_line):
    """宣言の最初のコードの行で、宣言される名前の位置(行と UTF-16 の列、1 始まり)。見つからなければ None。
    属性だけの行、コメントの行、空の行は飛ばす。その次の行だけを見る(さらに下を探すと、使っている場所を拾ってしまう)"""
    pattern = re.compile(NAME_AT[kind].format(re.escape(name)))
    for i in range(decl_line - 1, min(decl_line + 12, len(lines))):
        line = re.sub(ATTRIBUTES, lambda x: " " * len(x.group()), lines[i])  # 同じ長さの空白にするので、位置は元の行と同じ
        if not line.strip() or line.lstrip().startswith("//"):
            continue
        for x in pattern.finditer(line):
            before = line[:x.start(1)]
            if before.count("<") == before.count(">") and before.count("(") == before.count(")"):  # 型引数やタプルの中の同じ名前は飛ばす
                return i + 1, len(lines[i][:x.start(1)].encode("utf-16-le")) // 2 + 1
        return None
    return None


def with_position(root, q, decl):
    lines = read_lines(root, q["path"])
    line = next(i for i, l in enumerate(lines, 1) if decl in l)
    q["line"], q["col"] = locate_in(lines, q["name"], q["kind"], line)
    return q


# ---- ツールごとの起動と検索 ----

def start(tool, a, extra=()):
    """extra は csharp-mcp に足す引数(Serena には渡さない)"""
    root = pathlib.Path(a.project)
    if tool == "serena":
        env = dict(os.environ, SERENA_HOME=str(pathlib.Path(a.serena_home).resolve()), PYTHONIOENCODING="utf-8")
        cmd = [a.serena, "start-mcp-server", "--project", str(root), "--context", "claude-code", "--agent-interface", "tools",
               "--enable-web-dashboard", "false", "--open-web-dashboard", "false"]
        return Mcp(cmd, root, env)
    return Mcp([a.csharp_mcp, "--root", str(root), "--worker", a.worker, *extra], root, dict(os.environ))


def parse_refs(tool, t):
    """参照検索の答えの読み取り。got は参照(宣言と実装を除く)の (ファイル, 行) の集合、fallback は近似、
    degraded は読み込みが不完全、more は参照の一覧が欠けている、cut は答えが縮められた(一覧がそろっていても、大きさは比べられない)、
    bad は答えの形でない(エラー)"""
    r = {"got": set(), "fallback": False, "degraded": False, "more": False, "cut": False, "bad": False}
    if tool == "serena":
        r["cut"] = t.startswith(TOO_LONG)
        body = t.partition("\n")[2] if r["cut"] else t
        if r["cut"] and not body.startswith(SHORT):
            r["more"] = True  # 参照の行まで省かれた(ファイルごとの数だけ、数だけ、何もなし)
            return r
        try:
            for f, kinds in json.loads(body[len(SHORT):] if r["cut"] else body).items():
                for s in (x for v in kinds.values() for x in v):
                    lines = [int(x) for x in re.findall(r"^\s*>\s*(\d+):", s.get("content_around_reference", ""), re.M)]
                    lines += [s["reference_line"]] if "reference_line" in s else []
                    r["got"] |= {(f.replace("\\", "/"), n + 1) for n in lines}  # Serena の行は 0 始まり
        except (ValueError, AttributeError, TypeError):
            r["bad"] = True
    else:
        heads = re.findall(r"^\[(?:WARN|NOTE|STATUS):(\w+)", t, re.M)  # 見出し行だけを見る(本文の中の文字列は見ない)
        r["got"] = {(f, int(x)) for f, x in re.findall(r"^\[(?:CALL|READ|WRITE|REF)\] (.+?):(\d+) \|", t, re.M)}
        r["fallback"], r["degraded"] = "LOADING_FALLBACK" in heads, "DEGRADED" in heads
        r["more"] = r["cut"] = bool(re.search(r"^\.\.\. \(\+\d+ more items omitted", t, re.M))
    return r


def refs(tool, m, q, wait=WAIT_MS, keep_text=False):
    """参照を検索する。答えの読み取り(parse_refs)と、時間など。keep_text なら答えの文字列も残す(トークン数を数える答えだけ)"""
    if tool == "serena":
        t, e, dt = m.call("find_referencing_symbols", name_path=q["np"], relative_path=q["path"])
    else:
        args = {"wait_for_ready_ms": wait} if wait else {}  # wait がなければ既定の待ち時間
        t, e, dt = m.call("find_references", path=q["path"], line=q["line"], column=q["col"], limit=200, **args)
    p = parse_refs(tool, t)
    e = e or p["bad"]
    return {"name": q["name"], "t": round(dt, 4), "err": e, "fallback": p["fallback"], "degraded": p["degraded"], "more": p["more"], "cut": p["cut"],
            "got": sorted(p["got"]), "sha": hashlib.sha1(t.encode()).hexdigest(), "chars": len(t), "head": t[:300] if e else "",
            **({"text": t} if keep_text else {})}


def symbol_files(tool, t, name):
    """シンボル検索の答え t から、(名前がちょうど name の宣言があるファイル, 答えに省略があったか)。
    どちらも部分一致で探すが、大文字小文字の扱いなどが違うので、ちょうど一致するものだけを比べる。
    Serena は Library/ を見ないので、Library/ のファイルは数えない"""
    if tool == "serena":
        if t.startswith(TOO_LONG):
            return [], True
        found = [(x["relative_path"].replace("\\", "/"), re.sub(r"\[\d+\]$", "", x["name_path"].split("/")[-1])) for x in json.loads(t)]
        more = False
    else:
        found = [(f, fq.split("(")[0].split(".")[-1]) for f, fq in re.findall(r"^(.+?):\d+ \| [TMPFE]:([^#|]+)#", t, re.M)]
        more = bool(re.search(r"^\.\.\. \(\+\d+ more items omitted", t, re.M))
    return sorted({f for f, n in found if n == name and f.endswith(".cs") and not f.startswith("Library/")}), more  # .cs だけ(Serena はフォルダも返す)


def symbol_search(tool, m, name, types=False):
    """名前でシンボルを探す。t は秒(エラーなら None)。csharp-mcp は件数の上限を最大(200)にする(Serena に上限はない)。
    types なら、型(クラス、構造体、インターフェース、enum)だけを探す"""
    if tool == "serena":
        t, e, dt = m.call("find_symbol", name_path_pattern=name, substring_matching=True, **({"include_kinds": TYPE_KINDS} if types else {}))
    else:
        t, e, dt = m.call("search_symbols", query=name, limit=200, **({"kind": "type"} if types else {}))
    try:
        files, more = ([], False) if e else symbol_files(tool, t, name)
    except (ValueError, KeyError, TypeError, AttributeError):
        e = True
        files, more = [], False
    return {"name": name, "t": None if e else round(dt, 4), "chars": len(t), "sha": hashlib.sha1(t.encode()).hexdigest(),
            "files": files, "more": more, "head": t[:300] if e else "", "text": t}


def serena_project_yml(root):
    d = root / ".serena"
    d.mkdir(exist_ok=True)
    (d / "project.yml").write_text(
        'project_name: "bench"\nlanguage_servers: [csharp]\nencoding: "utf-8"\n'
        'ignore_all_files_in_gitignore: false\nignored_paths: ["Library/**", "Temp/**", "Logs/**", "UserSettings/**"]\n', "utf-8")


# ---- 場面 ----

def scenario_cold(tool, a, qs, wait=WAIT_MS):
    """起動直後の最初の検索。1 回ごとに起動し直し、プロセスを起動してから答えが返るまでを測る"""
    out = []
    for i, q in enumerate(qs):
        m = start(tool, a)
        try:
            r = refs(tool, m, q, wait)
            r["i"] = i  # シンボルの番号。compare.py が同じシンボルの 2 巡目の答えと比べる
            r["since_start"] = round(time.monotonic() - m.t0, 3)
            r["stats"] = m.stats()
        finally:
            m.close()
        say(f"  cold {q['kind']} {q['name']:30s} {r['since_start']:7.2f}s{' FALLBACK' if r['fallback'] else ''}{' ERR' if r['err'] else ''}")
        out.append(r)
    return out


def listed(x, where):
    """refs の答え x に、参照 where([ファイル, 行])があるか。
    エラー、近似、読み込みが不完全な答えからは分からないので None。省略のある答えは、ないことを示せないので None"""
    if x["err"] or x["fallback"] or x["degraded"]:
        return None
    if where in [list(g) for g in x["got"]]:
        return True
    return None if x["more"] else False


def wait_for(ask, where, want, limit=60, pause=0.1, t0=None):
    """ask() の答えで、where があるかどうかが want になるまで待つ。t0 は時計の始まり(なければ今)。
    seen はそれまでの秒(limit 秒たってもならなければ None)、fallback は待つ間に近似の答えがあったか、sha は最後の答え"""
    t0 = t0 or time.monotonic()
    fallback = False
    while True:
        x = ask()
        fallback = fallback or x["fallback"]
        dt = time.monotonic() - t0
        if listed(x, where) is want:
            return {"seen": round(dt, 3), "fallback": fallback, "sha": x["sha"]}
        if dt >= limit:
            return {"seen": None, "fallback": fallback, "sha": x["sha"]}
        time.sleep(pause)


def insert_after(original, marker, text):
    """marker のある最初の行のすぐ下に text の行を足す。(新しい中身, 足した行(1 始まり))"""
    lines = original.decode("utf-8-sig").split("\n")
    at = next(i for i, l in enumerate(lines) if marker in l) + 1
    lines.insert(at, text)
    return "\n".join(lines).encode("utf-8"), at + 1


def retry(fn, tries=40, pause=0.25):
    """Windows では、ツールが読んでいる最中のファイルに書けないことがある。書けるまで繰り返す"""
    for i in range(tries):
        try:
            return fn()
        except PermissionError:
            if i == tries - 1:
                raise
            time.sleep(pause)


def write(path, data):
    retry(lambda: path.write_bytes(data))


def add_compile(csproj, paths):
    """Unity が csproj を作り直すのと同じように、csproj の中身に <Compile> を足す"""
    items = "".join(f'<Compile Include="{p.replace("/", chr(92))}" />\n    ' for p in paths)
    return csproj.replace("<Compile Include=", items + "<Compile Include=", 1)


def compiled_by(root):
    """コンパイル対象の .cs(/ 区切り) → それを載せている csproj"""
    out = {}
    for f in sorted(root.glob("*.csproj")):
        for x in re.findall(r'<Compile Include="([^"]+)"', f.read_text("utf-8")):
            out.setdefault(x.replace("\\", "/"), f)
    return out


def bulk_plan(root):
    """一括変更の中身。シードで決まる。files は宣言を足すファイル(/ 区切り)、pairs はそのうち隣に新しいファイルを足すもの、
    added は足すファイル、csprojs は csproj → そこに載せる足すファイル"""
    owner = compiled_by(root)
    packages = sorted(p for p in owner if p.startswith("Packages/") and (root / p).is_file())
    files = random.Random(SEED).sample(packages, min(BULK_FILES, len(packages)))
    # 足すファイルは、隣のファイルに足したクラスを使う。ファイルスコープの名前空間のファイルは、足したクラスが名前空間に入るので隣に選ばない
    pairs = [f for f in files if not re.search(r"^\s*namespace\s+[\w.]+\s*;", (root / f).read_text("utf-8-sig", "replace"), re.M)][:BULK_NEW]
    added = [f"{f[:-3]}BenchBulkNew.cs" for f in pairs]
    csprojs = {}
    for f, n in zip(pairs, added):
        csprojs.setdefault(owner[f], []).append(n)
    return {"files": files, "pairs": pairs, "added": added, "csprojs": csprojs}


def leftovers(root, bulk_files, rewritten=()):
    """前の計測が途中で止まって残った書き換え(ファイルの相対パス)。残っていると、それを「元」として測ってしまう"""
    def has(path, *marks):
        return path.is_file() and any(m in path.read_text("utf-8-sig", "replace") for m in marks)

    found = [f for f, marks in ((INV, ("BenchEdit", "BenchBulk")), (OTHER, ("_inventory.Add(7);",))) if has(root / f, *marks)]
    found += [NEW_SCRIPT] if (root / NEW_SCRIPT).exists() else []
    found += [f for f in bulk_files if has(root / f, "class BenchBulk")]
    found += [f for f in rewritten if has(root / f, REWRITE_MARK)]
    found += [p.relative_to(root).as_posix() for p in (root / "Packages").rglob("*BenchBulkNew.cs")]
    found += [p.name for p in root.glob("*.csproj") if has(p, "BenchBulkNew.cs", "NewScript.cs")]
    return sorted(found)


def scenario_warm(tool, a, qs, root, plan):
    """1 つのプロセスで: 最初の検索 → 全シンボル 2 巡 → シンボル検索 → 編集 → 別のファイルの編集 → スクリプトの追加 → 一括変更 → クラスの検索"""
    first = with_position(root, dict(FIRST), FIRST["decl"])
    add = with_position(root, {"path": INV, "name": "Add", "kind": "M", "np": "Inventory/Add[0]"}, ADD_DECL)
    r = {}
    m = start(tool, a)
    ask = lambda: refs(tool, m, add)  # noqa: E731

    def undone(key, where):
        """元に戻したのが検索に伝わるのを待つ(次の場面を、前の場面の読み直しと重ねないため)。伝わるまでの秒を残す。伝わらなければ None"""
        r[key]["undone"] = wait_for(ask, where, False)["seen"]

    try:
        f = refs(tool, m, first)
        r["first"] = dict(f, since_start=round(time.monotonic() - m.t0, 3))
        r["pass1"] = [refs(tool, m, q) for q in qs]
        r["pass2"] = [refs(tool, m, q, keep_text=True) for q in qs]
        r["symbols"] = [symbol_search(tool, m, q["name"]) for q in qs[:SYMBOL_QUERIES]]
        r["stats_queries"] = m.stats()

        # 1. Add の宣言があるファイルを編集して呼び出しを足す → 新しい参照が見えるまで
        inv = root / INV
        original = inv.read_bytes()
        try:
            new, at = insert_after(original, ADD_DECL, "        public void BenchEdit() => Add(7);")
            write(inv, new)
            r["edit_seen"] = wait_for(ask, [INV, at], True)
        finally:
            write(inv, original)
        undone("edit_seen", [INV, at])

        # 2. 宣言とは別の、既存のファイルを編集して呼び出しを足す
        other = root / OTHER
        o = other.read_bytes()
        try:
            new, at = insert_after(o, OTHER_CALL, "            _inventory.Add(7);")
            write(other, new)
            r["edit_other_seen"] = wait_for(ask, [OTHER, at], True)
        finally:
            write(other, o)
        undone("edit_other_seen", [OTHER, at])

        # 3. スクリプトを足し、Unity と同じように csproj に載せる → 新しい参照が見えるまで
        script, csproj = root / NEW_SCRIPT, root / "Assembly-CSharp.csproj"
        o = csproj.read_bytes()
        try:
            write(script, b"public class NewScript\n{\n    Probe.Core.Inventory _inv;\n    void F() => _inv.Add(1);\n}\n")
            write(csproj, add_compile(o.decode("utf-8"), [NEW_SCRIPT]).encode("utf-8"))
            r["script_seen"] = wait_for(ask, [NEW_SCRIPT, 4], True)
        finally:
            retry(lambda: script.unlink(missing_ok=True))
            write(csproj, o)
        undone("script_seen", [NEW_SCRIPT, 4])

        # 4. ブランチの切り替えの代わり。シードで選んだ 2000 ファイルに宣言を足し、ファイルを足して csproj に載せ、
        #    同時に Add の呼び出しを 1 つ足す。「出た」は、Add の呼び出しと、足したファイルから書き換えたファイルへの参照の
        #    両方が検索に出たとき。戻して → 足した呼び出しが検索から消えるまで(足したファイルは消えるので、そちらは確かめられない)。
        #    時計は書き込む前から始める(write_s は書き込みにかかった秒で、seen に含まれる)
        files, pairs, added = plan["files"], plan["pairs"], plan["added"]
        saved = {root / f: (root / f).read_bytes() for f in files} | {c: c.read_bytes() for c in plan["csprojs"]}
        new_inv, at = insert_after(original, BULK_DECL, "        public void BenchBulk() => Add(8);")
        k = files.index(pairs[-1])  # 最後に足すファイルの相手
        probe = {"path": pairs[-1], "line": saved[root / pairs[-1]].count(b"\n") + 2, "col": 7, "name": f"BenchBulk{k}", "np": f"BenchBulk{k}"}

        def timed(change, steps):
            t0 = time.monotonic()
            change()
            out = {"write_s": round(time.monotonic() - t0, 3), "fallback": False}
            for question, where, want in steps:
                w = wait_for(question, where, want, 120, t0=t0)
                out.update(seen=w["seen"], fallback=out["fallback"] or w["fallback"])
                out.setdefault("sha", w["sha"])  # 出力の一致で比べるのは、Add の検索の答え
                out.setdefault("call_seen", w["seen"])  # Add の呼び出し(最初の確かめ)が出るまで
                if w["seen"] is None:
                    break
            return out

        def change():
            for i, f in enumerate(files):
                write(root / f, saved[root / f] + f"\nclass BenchBulk{i} {{ }}\n".encode())
            for f, n in zip(pairs, added):
                i = files.index(f)
                write(root / n, f"class BenchBulkNew{i} {{ BenchBulk{i} x; }}\n".encode())
            for c, new in plan["csprojs"].items():
                write(c, add_compile(saved[c].decode("utf-8"), new).encode("utf-8"))
            write(inv, new_inv)

        def restore():
            for p, b in saved.items():
                write(p, b)
            for n in added:
                retry(lambda: (root / n).unlink(missing_ok=True))
            write(inv, original)

        try:
            r["bulk_changed"] = timed(change, [(ask, [INV, at], True), (lambda: refs(tool, m, probe), [added[-1], 1], True)])
        except BaseException:
            restore()
            raise
        r["bulk_restored"] = timed(restore, [(ask, [INV, at], False)])
        r["stats_end"] = m.stats()
        # クラスだけの検索。使うのは答えの大きさだけなので、時間・メモリ・CPU の指標を変えないように、それらを測ったあとに置く
        r["types"] = [symbol_search(tool, m, q["name"], types=True) for q in qs if q["kind"] == "T"]
    finally:
        m.close()
    return r


def marked(body):
    """宣言 body の 1 行目のすぐ下に、目印のコメントの行を足す。字下げは次の行(なければ 1 行目)に、改行は 1 行目に合わせる"""
    lines = body.split("\n")
    like = next((l for l in lines[1:] if l.strip()), lines[0])
    mark = like[:len(like) - len(like.lstrip())] + REWRITE_MARK + ("\r" if len(lines) > 1 and lines[0].endswith("\r") else "")
    return "\n".join(lines[:1] + [mark] + lines[1:])


def declaration(tool, t):
    """メンバーを読んだ答え t から、(宣言の文字列, csharp-mcp の anchor, その hash)。読み取れなければ None"""
    if tool == "serena":
        try:
            found = json.loads(t)
            return (found[0]["body"], None, None) if len(found) == 1 else None
        except (ValueError, KeyError, TypeError):
            return None
    x = re.search(r"^--- (.+?) \[L\d+-L\d+\] \(hash=(\w+)\) ---\n", t, re.M)  # 見出し行([NOTE:...] など)は、この行より上
    return (t[x.end():].rstrip("\n"), x.group(1), x.group(2)) if x else None


def edit_check(original, new):
    """書き換えたあとのファイル new が、元の original に目印の行を 1 つ足しただけか。(足されたか, バイト列まで同じか)。
    足されたかは、改行の違い(LF と CRLF)を見ないで比べる。バイト列まで同じかは、足した行の改行も元のファイルと同じかを見る"""
    def without_mark(data):
        lines = data.split(b"\n")
        at = [i for i, l in enumerate(lines) if l.strip() == REWRITE_MARK.encode()]
        return (b"\n".join(lines[:at[0]] + lines[at[0] + 1:]), lines[at[0]].endswith(b"\r")) if len(at) == 1 else (None, False)

    rest, cr = without_mark(new)
    if rest is None or rest.replace(b"\r\n", b"\n") != original.replace(b"\r\n", b"\n"):
        return False, False
    return True, rest == original and cr == (b"\r\n" in original)


def rewrite_targets(qs):
    """書き換える場面で使うシンボル。メソッドだけ。オーバーロードは、csharp-mcp に名前だけでは指せないので外す"""
    return [q for q in qs if q["kind"] == "M" and not q["np"].endswith("]")]


def rewrite(tool, m, q, root):
    """メンバー q を読み、読んだ宣言に目印の行を足したもので、宣言の全体を置き換える。終わったらファイルを元に戻す。
    read と write は、AI が書く呼び出しの引数(JSON)と、AI が読む答えをつないだ文字列。write は、読めなければ None。
    ok は目印の行が足されたか、exact はファイルのほかのバイトが変わっていないか"""
    def said(args, answer):
        text = json.dumps(args, ensure_ascii=False) + "\n" + answer
        return {"chars": len(text), "text": text}

    path = root / q["path"]
    original = path.read_bytes()
    if tool == "serena":
        name, args = "find_symbol", {"name_path_pattern": q["np"], "relative_path": q["path"], "include_body": True}
    else:
        name, args = "get_symbol_body", {"path": q["path"], "anchors": [q["name"]]}
    t, e, _ = m.call(name, **args)
    out = {"name": q["name"], "read": said(args, t), "write": None, "ok": False, "exact": False, "head": ""}
    d = None if e else declaration(tool, t)
    if d:
        body, anchor, sha = d
        if tool == "serena":
            name, args = "replace_symbol_body", {"name_path": q["np"], "relative_path": q["path"], "body": marked(body)}
        else:
            name, args = "edit_symbol", {"path": q["path"], "action": "replace_member", "anchor": anchor, "expected_hash": sha, "new_code": marked(body)}
        try:
            t, e, _ = m.call(name, **args)
            out["write"] = said(args, t)
            out["ok"], out["exact"] = (False, False) if e else edit_check(original, path.read_bytes())
        finally:
            write(path, original)
    if not out["ok"]:
        out["head"] = t[:300] if e or not d else "the file is not the original plus the marked line"
    return out


def scenario_rewrite(tool, a, qs, root, start=start):
    """メンバーを読んで書き換える。選んだシンボルは Packages/ にあるので、csharp-mcp は Packages/ にも書けるようにして起動する。
    検索の場面の起動のしかたを変えないように、別のセッションで測る"""
    targets = rewrite_targets(qs)
    saved = [(root / q["path"]).read_bytes() for q in targets]
    out = []
    m = start(tool, a, ["--allow-write", "Packages"])
    try:
        out += [rewrite(tool, m, q, root) for q in targets]
    finally:
        m.close()
        # 時間切れになった書き込みを、サーバーがあとから済ませることがある。サーバーが終わってから、もう一度確かめて元に戻す
        for i, (q, original) in enumerate(zip(targets, saved)):
            if (root / q["path"]).read_bytes() != original:
                write(root / q["path"], original)
                if i < len(out):
                    out[i].update(ok=False, exact=False, head="the file changed after the edit was undone")
    return out


def name_files(texts):
    """名前 → その名前が単語として現れるファイルの数"""
    n = collections.Counter()
    for t in texts:
        n.update(set(re.findall(r"\w+", t)))
    return n


def candidates(outline, text):
    """get_outline の答えと、そのファイルの中身から、選べるシンボルの (宣言の行, 種類, 名前, Serena の name path)。
    name path は、親(型か名前空間)と名前。型を名前だけで指すと、Serena では同じ名前のコンストラクタにも当たってしまう。
    オーバーロードは、同じ名前の中での順番を付ける(Add[0])。外すものの一覧は docs/benchmark.md の「シンボル」"""
    entries = [(len(ind), int(l), k, fq.split("(")[0], d) for ind, l, k, fq, d in
               re.findall(r"^( *)L(\d+)-L\d+ \| ([TMPFE]):([^#|]+)#\w+ \| (.*)$", outline, re.M)]
    base = [e[3].split(".")[-1].split("<")[0] for e in entries]  # 型引数を除いた名前
    out, parents, hidden, stack = [], [], [], []  # parents は外側の型の番号、hidden は #if の中か、stack は今いる型の番号
    for i, (indent, line, kind, fq, decl) in enumerate(entries):
        name = base[i]
        while stack and entries[stack[-1]][0] >= indent:
            stack.pop()
        parent = stack[-1] if stack else None
        parents.append(parent)
        hidden.append("#if" in decl or (parent is not None and hidden[parent]))  # 親の型の #if は、メンバーの行には繰り返されない
        if kind == "T":
            stack.append(i)
        same = [j for j, b in enumerate(base) if b == name]  # ファイルの中で同じ名前のもの(この行より下も含む)
        # オーバーロードは、同じ型の同じ宣言の中のメソッドだけ。partial の別の部分にある同じ名前は、Serena では番号が付かない
        overloads = len(same) > 1 and all(entries[j][2] == "M" and entries[j][3] == fq for j in same) and \
            all(parent_of(entries, j) == parent for j in same)
        if kind == "E" or hidden[i] or "override" in decl or (len(same) > 1 and not overloads):
            continue
        if not all(re.fullmatch(r"\w+", p) for p in fq.split(".")):
            continue  # ジェネリック、コンストラクタ、演算子、インデクサ
        if parent is not None:
            if fq != f"{entries[parent][3]}.{name}":
                continue  # 明示的なインターフェース実装(IDisposable.Dispose)
            np = f"{base[parent]}/{name}" + (f"[{same.index(i)}]" if overloads else "")
        else:
            ns = fq[:-len(name) - 1]
            if kind != "T" or not ns or not re.search(rf"\bnamespace\s+{re.escape(ns)}\s*[{{;]", text):
                continue  # 名前空間がない、または入れ子で宣言した名前空間(Serena での名前が分からない)
            np = f"{ns}/{name}"
        out.append((line, kind, name, np))
    return out


def parent_of(entries, i):
    """get_outline の i 番目の行の、外側の型の番号(字下げで決まる)。なければ None"""
    return next((j for j in range(i - 1, -1, -1) if entries[j][0] < entries[i][0]), None)


def take_turns(items, key):
    """key が同じものの組から、順番に 1 つずつ取って並べ直す。先頭の何個かを使う場面で、どの層も入るようにする"""
    groups = {}
    for x in items:
        groups.setdefault(key(x), []).append(x)
    return [g[i] for i in range(max(map(len, groups.values()), default=0)) for g in groups.values() if i < len(g)]


# ---- コマンド ----

def cmd_sample(a):
    """コンパイル対象の .cs から、種類(T/M/P/F)と、名前が現れるファイルの数(多い・少ない)の組ごとに、同じ数だけ選ぶ"""
    root = pathlib.Path(a.project)
    files = sorted(f for f in compiled_by(root) if (root / f).is_file())
    counts = name_files((root / f).read_text("utf-8-sig", "replace") for f in files)
    rnd = random.Random(SEED)
    rnd.shuffle(files)
    layer = lambda k, n: (k, n >= HEAVY_FILES)  # noqa: E731
    want = {(k, heavy): a.count // 8 for k in "TMPF" for heavy in (True, False)}
    out = []
    m = Mcp([a.csharp_mcp, "--root", str(root)], root, dict(os.environ))  # 第1層だけで足りる
    try:
        for path in files:
            if not any(want.values()):
                break
            text = (root / path).read_text("utf-8-sig", "replace")
            c = candidates(m.call("get_outline", path=path, limit=1000)[0], text)
            rnd.shuffle(c)
            for line, k, nm, np in c:
                lc = want[layer(k, counts[nm])] and locate_in(text.split("\n"), nm, k, line)
                if lc:
                    out.append({"path": path, "line": lc[0], "col": lc[1], "kind": k, "name": nm, "np": np, "files": counts[nm]})
                    want[layer(k, counts[nm])] -= 1
                    break
    finally:
        m.close()
    if len(out) < a.count:
        sys.exit(f"only {len(out)} of {a.count} symbols could be sampled: {want}")
    out = take_turns(out, lambda q: layer(q["kind"], q["files"]))
    pathlib.Path(a.out).write_text(json.dumps({"seed": SEED, "heavy_files": HEAVY_FILES, "symbols": out}, indent=1), "utf-8")
    say(f"sampled {len(out)}: " + " ".join(f"{k}={sum(q['kind'] == k for q in out)}" for k in "TMPF")
        + f" heavy={sum(q['files'] >= HEAVY_FILES for q in out)} overloads={sum(q['np'].endswith(']') for q in out)}")


def version(cmd):
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=60).stdout.strip().splitlines()[0]
    except (OSError, IndexError, subprocess.TimeoutExpired):
        return None


def cmd_measure(a):
    root = pathlib.Path(a.project)
    symbols = pathlib.Path(a.symbols).read_bytes()
    qs = json.loads(symbols)["symbols"]
    plan = bulk_plan(root)
    left = leftovers(root, plan["files"], [q["path"] for q in rewrite_targets(qs)])
    if left:
        sys.exit(f"the project still has edits from a stopped run; create it again: {left[:5]} ({len(left)} files)")
    first = with_position(root, dict(FIRST), FIRST["decl"])
    if a.tool == "serena":
        serena_project_yml(root)
        if not (pathlib.Path(a.serena_home) / "language_servers").exists():
            # 新しい serena-home では、最初の起動で言語サーバーをダウンロードする。それを「最初のセッション」に入れない
            say("  installing the language server (not measured)")
            m = start(a.tool, a)
            try:
                refs(a.tool, m, first)
            finally:
                m.close()
            shutil.rmtree(root / ".serena" / "cache", ignore_errors=True)
    pv = (root / "ProjectSettings/ProjectVersion.txt")
    meta = {
        "tool": a.tool, "label": a.label, "date": datetime.datetime.now().isoformat(timespec="seconds"),
        "tool_version": version([a.serena, "--version"]) if a.tool == "serena" else version([a.csharp_mcp, "--version"]),
        "os": platform.platform(), "machine": platform.machine(), "cores": os.cpu_count(), "python": platform.python_version(),
        "dotnet": version(["dotnet", "--version"]),
        "unity": pv.read_text("utf-8").split("\n")[0] if pv.exists() else None,
        "project_cs": sum(1 for _ in root.rglob("*.cs")), "csproj": sum(1 for _ in root.glob("*.csproj")),
        "symbols": len(qs), "symbols_sha": hashlib.sha1(symbols).hexdigest(), "cold_count": a.cold, "warm_runs": a.runs,
    }
    say(f"== {a.label} ({a.tool} {meta['tool_version']})")
    # 途中で止まっても、そこまでの結果を残す(失敗も載せるため)。complete は最後まで測れたか
    res = {"meta": meta, "complete": False, "first_ever": None, "cold": [], "warm": []}

    def save():
        res["kills"], res["timeouts"] = Mcp.kills, Mcp.timeouts
        pathlib.Path(a.out).write_text(json.dumps(res), "utf-8")

    try:
        # キャッシュを作るための最初の 1 回。測るのは 2 回目からのセッション(利用者がふだん使う状態)
        t0 = time.monotonic()
        m = start(a.tool, a)
        try:
            meta["tool_definitions"] = m.tool_definitions()
            meta["tools"], meta["tool_definition_chars"] = len(meta["tool_definitions"]), len(json.dumps(meta["tool_definitions"], ensure_ascii=False))
            refs(a.tool, m, first)
        finally:
            m.close()
        res["first_ever"] = round(time.monotonic() - t0, 2)
        say(f"  first session (caches built): {res['first_ever']}s")
        res["cold"] = scenario_cold(a.tool, a, qs[:a.cold])
        save()
        if a.tool == "csharp-mcp":
            say("  with the default wait_for_ready_ms:")
            res["cold_default"] = scenario_cold(a.tool, a, qs[:a.cold], wait=None)
        for i in range(a.runs):
            w = scenario_warm(a.tool, a, qs, root, plan)
            res["warm"].append(w)
            save()  # 書き換えの場面で止まっても、ここまでの結果を残す
            w["rewrites"] = scenario_rewrite(a.tool, a, qs, root)
            say(f"  warm run{i + 1}: first={w['first']['since_start']}s " + " ".join(
                f"{k}={w[k]['seen']}{' FALLBACK' if w[k]['fallback'] else ''}"
                for k in ("edit_seen", "edit_other_seen", "script_seen", "bulk_changed", "bulk_restored")) + f" stats={w['stats_end']}"
                + f" rewrites={sum(x['ok'] for x in w['rewrites'])}/{len(w['rewrites'])}")
            save()
        res["complete"] = True
    finally:
        save()
        say(f"wrote {a.out} (kills={Mcp.kills} timeouts={Mcp.timeouts})")


def add_tokens(res, count):
    """結果 res に、AI が読む量のトークン数を書き足す。count(messages, tools) は count_tokens の input_tokens。
    答えは、1 文字のメッセージとの差に 1 を足して、メッセージの枠の分を除く。ツールの説明は、ツールのあり・なしの差。
    1 つの結果の中で、同じ文字列は 1 回だけ数える(2 巡目の答えは回ごとにほぼ同じなので)"""
    seen = {}

    def tokens(text, tools=()):
        key = (text, json.dumps(tools))
        if key not in seen:
            seen[key] = count([{"role": "user", "content": text}], tools)
        return seen[key]

    frame = tokens(".") - 1
    defs = res["meta"].get("tool_definitions")
    if defs is not None:
        api = [{"name": t["name"], "input_schema": t["inputSchema"], **({"description": t["description"]} if t.get("description") else {})} for t in defs]
        res["meta"]["tool_definition_tokens"] = tokens(".", api) - tokens(".")
    rewrites = lambda w: [x[k] for x in w.get("rewrites", []) for k in ("read", "write") if x[k]]  # noqa: E731
    for q in (q for w in res["warm"] for q in w["pass2"] + w["symbols"] + w.get("types", []) + rewrites(w) if "text" in q):
        q["tokens"] = tokens(q["text"]) - frame if q["text"] else 0
    res["meta"]["token_model"] = TOKEN_MODEL


def cmd_tokens(a):
    import anthropic  # 計測とテストには要らないので、ここで読む(pip install anthropic)

    client = anthropic.Anthropic(max_retries=10)  # count_tokens は 1 分あたりの回数に制限がある。429 は待って繰り返す

    def count(messages, tools):
        return client.messages.count_tokens(model=TOKEN_MODEL, messages=messages, **({"tools": tools} if tools else {})).input_tokens

    for path in map(pathlib.Path, a.results):
        res = json.loads(path.read_text("utf-8"))
        add_tokens(res, count)
        tmp = path.with_name(path.name + ".tmp")  # 書き込みの途中で止まっても、計測の結果を壊さない
        tmp.write_text(json.dumps(res), "utf-8")
        os.replace(tmp, path)
        say(f"{path}: tools={res['meta'].get('tool_definition_tokens')} tokens ({TOKEN_MODEL})")


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    s = sub.add_parser("sample")
    s.add_argument("--project", required=True)
    s.add_argument("--csharp-mcp", required=True)
    s.add_argument("--count", type=int, default=40)
    s.add_argument("--out", required=True)
    m = sub.add_parser("measure")
    m.add_argument("--tool", choices=["csharp-mcp", "serena"], required=True)
    m.add_argument("--project", required=True)
    m.add_argument("--symbols", required=True)
    m.add_argument("--label", required=True)
    m.add_argument("--out", required=True)
    m.add_argument("--csharp-mcp")
    m.add_argument("--worker")
    m.add_argument("--serena", default=shutil.which("serena") or os.path.expanduser("~/.local/bin/serena"))
    m.add_argument("--serena-home", help="Serena の設定とログの置き場所(普段の設定を使わない)。既定は --out と同じフォルダの serena-home")
    m.add_argument("--cold", type=int, default=12, help="起動直後の検索を測るシンボルの数(先頭から)")
    m.add_argument("--runs", type=int, default=1, help="続けて使う場面を繰り返す数。ふつうは 1 のまま、ツールを替えながら measure を 4 回ずつ動かす")
    t = sub.add_parser("tokens", help="measure の結果に、AI が読む量のトークン数を書き足す")
    t.add_argument("results", nargs="+")
    a = ap.parse_args()
    if a.cmd == "sample" and a.count % 8:
        ap.error("--count must be a multiple of 8 (4 kinds x 2 layers)")
    for k in ("csharp_mcp", "worker"):  # サーバーはプロジェクトのフォルダで起動するので、相対パスのままでは見つからない
        if getattr(a, k, None):
            setattr(a, k, str(pathlib.Path(getattr(a, k)).resolve()))
    if a.cmd == "measure" and not a.serena_home:
        a.serena_home = str(pathlib.Path(a.out).resolve().parent / "serena-home")
    if a.cmd == "measure" and a.tool == "csharp-mcp" and not (a.csharp_mcp and a.worker):
        ap.error("--csharp-mcp and --worker are required for csharp-mcp")
    {"sample": cmd_sample, "measure": cmd_measure, "tokens": cmd_tokens}[a.cmd](a)


if __name__ == "__main__":
    main()
