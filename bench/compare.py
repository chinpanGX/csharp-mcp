"""bench/run.py の結果を比べて、Markdown の表にする。最初のファイルが基準線(Serena)。
同じラベルのファイルは、同じツールを別の回に測ったものとして 1 つにまとめる。

usage: python bench/compare.py serena-1.json main-1.json [pr-1.json] serena-2.json main-2.json ...
"""
import json
import math
import pathlib
import statistics as st
import sys

sys.stdout.reconfigure(encoding="utf-8")

NEVER = math.inf  # 正しい答えが返らなかった(エラー、近似、不完全、2 巡目と違う答え、時間切れ)。時間の指標では「出なかった」


def p95(xs):
    """順位で取る。20 個に満たないと最大と同じになるので、出さない"""
    xs = sorted(xs)
    return xs[math.ceil(0.95 * len(xs)) - 1] if len(xs) >= 20 else None


def med(xs):
    return st.median(xs) if xs else float("nan")


def fmt(x, unit="s"):
    if x is None or (isinstance(x, float) and math.isnan(x)):
        return "—"
    if x == NEVER:
        return "出なかった"
    if unit == "s":
        return f"{x * 1000:.0f} ms" if x < 1 else f"{x:.2f} s"
    return f"{x:.0f} {unit}"


def mark(v, base):
    """基準線以下なら ✓、悪いか、正しい答えが出なかったなら ✗。どちらかの値がなければ空"""
    if v is None or base is None or math.isnan(v) or math.isnan(base):
        return ""
    return " ✓" if v <= base and v != NEVER else " ✗"


def merge(files):
    """同じラベルの結果を 1 つにまとめる(最初に出た順)。初回のセッションとツールの情報は、最初のファイルのものを使う。
    シンボルの一覧か Unity の版が違う結果は、位置で突き合わせられないので受け付けない"""
    for key in ("symbols_sha", "unity", "token_model"):
        values = {r["meta"].get(key) for r in files} - ({None} if key == "token_model" else set())  # トークンを数えていない結果は、その列が空になるだけ
        if len(values) > 1:
            sys.exit(f"the results were measured with different {key}: " + ", ".join(f"{r['meta']['label']}={r['meta'].get(key)}" for r in files))
    out = {}
    for r in files:
        m = out.setdefault(r["meta"]["label"], {**r, "cold": [], "cold_default": [], "warm": [], "kills": 0, "timeouts": 0, "complete": True})
        m["cold"] += r["cold"]
        m["cold_default"] += r.get("cold_default", [])
        m["warm"] += r["warm"]
        m["kills"] += r.get("kills", 0)
        m["timeouts"] += r.get("timeouts", 0)
        m["complete"] = m["complete"] and r.get("complete", True)
        if "tool_definition_tokens" not in r["meta"]:  # 答えの行と同じく、数えていないファイルが 1 つでもあれば出さない
            m["meta"] = {k: v for k, v in m["meta"].items() if k != "tool_definition_tokens"}
    return list(out.values())


def wrong(q, steady=None):
    """答え q が正しくない理由(err / fallback / degraded / differs)。正しければ None。
    steady は同じツールの 2 巡目の同じシンボルの答え。読み込みの途中で返した、参照の欠けた答えを見つける。
    どちらかがエラー・近似・省略なら比べない"""
    if q["err"]:
        return "err"
    if q["fallback"]:
        return "fallback"
    if q["degraded"]:
        return "degraded"  # [WARN:DEGRADED]: 読み込みが不完全で、参照が欠けているかもしれない
    if steady and not (wrong(steady) or steady["more"] or q["more"]) and q["got"] != steady["got"]:
        return "differs"
    return None


def answers(r):
    """起動直後、1 巡目、2 巡目の (答え, 比べる 2 巡目の答え) の組。起動直後は最初の回の 2 巡目と比べる"""
    w = r["warm"]
    steady = w[0]["pass2"] if w else []
    cold = [(c, steady[c["i"]] if c["i"] < len(steady) else None) for c in r["cold"]]
    p1 = [(q, s) for x in w for q, s in zip(x["pass1"], x["pass2"])]
    p2 = [(q, None) for x in w for q in x["pass2"]]
    return cold, p1, p2


def skipped(runs):
    """答えの大きさを比べるときに外す検索の番号 (参照検索, シンボル検索, クラスの検索, 書き換え)。
    どれかのツールで省略・近似・エラーになった検索と、失敗した書き換えは、すべてのツールで外す(切れた答えは小さく見えるため)"""
    ref = {i for r in runs for x in r["warm"] for i, q in enumerate(x["pass2"]) if q["cut"] or wrong(q)}
    sym, types = ({i for r in runs for x in r["warm"] for i, q in enumerate(x.get(key, [])) if q["more"] or q["t"] is None} for key in ("symbols", "types"))
    rewrites = {i for r in runs for x in r["warm"] for i, q in enumerate(x.get("rewrites", [])) if not q["ok"]}
    return ref, sym, types, rewrites


def metrics(r, skip_refs=frozenset(), skip_symbols=frozenset(), skip_types=frozenset(), skip_rewrites=frozenset()):
    """指標の名前 → (値, 単位)。複数回の計測は中央値(メモリは最大)。正しい答えが返らなかった時間は NEVER"""
    def times(pairs, key="t"):
        return [NEVER if wrong(q, s) else q[key] for q, s in pairs]

    def never(t):
        return NEVER if t is None else t

    w = r["warm"]
    cold_answers, p1_answers, p2_answers = answers(r)
    cold, p1, p2 = times(cold_answers, "since_start"), times(p1_answers), times(p2_answers)
    first = [NEVER if wrong(x["first"]) else x["first"]["since_start"] for x in w]
    sym = [never(q["t"]) for x in w for q in x["symbols"][1:]]  # 1 回目は名前の一覧を作る時間を含むので別に出す
    stats = [x["stats_end"] for x in w if x.get("stats_end")]
    ref_chars = [[q["chars"] for i, q in enumerate(x["pass2"]) if i not in skip_refs] for x in w]
    ref_tokens = [[q.get("tokens") for i, q in enumerate(x["pass2"]) if i not in skip_refs] for x in w]
    sym_tokens = [q.get("tokens") for x in w for i, q in enumerate(x["symbols"]) if i not in skip_symbols]

    uncounted = any(None in x for x in ref_tokens) or None in sym_tokens  # トークンを数えていない答えが 1 つでもあれば出さない

    types = [q for x in w for i, q in enumerate(x.get("types", [])) if i not in skip_types]
    reads, writes = ([q[k] for x in w for i, q in enumerate(x.get("rewrites", [])) if i not in skip_rewrites and q[k]] for k in ("read", "write"))

    def size(rows, key):
        """1 回の中央値。トークンは、数えていない答えが 1 つでもあれば出さない"""
        v = [q.get(key) for q in rows]
        return None if None in v else med(v)

    def seen(key, part="seen"):
        v = [never(x[key][part]) for x in w]
        return NEVER if NEVER in v else med(v)  # 1 回でも出なければ「出なかった」

    return {
        "初回のセッション(キャッシュなし)": (r["first_ever"], "s"),
        "起動直後の検索 中央値": (med(cold), "s"),
        "起動直後の検索 p95": (p95(cold), "s"),
        "起動直後の検索 最大": (max(cold) if cold else None, "s"),
        "起動から最初の結果": (med(first), "s"),
        "1 巡目の検索 中央値": (med(p1), "s"),
        "1 巡目の検索 最大": (max(p1) if p1 else None, "s"),
        "2 巡目の検索 中央値": (med(p2), "s"),
        "2 巡目の検索 p95": (p95(p2), "s"),
        "2 巡目の検索 最大": (max(p2) if p2 else None, "s"),
        "シンボル検索 1 回目": (med([never(x["symbols"][0]["t"]) for x in w]), "s"),
        "シンボル検索 2 回目から": (med(sym), "s"),
        "編集が検索に出るまで": (seen("edit_seen"), "s"),
        "別のファイルの編集が検索に出るまで": (seen("edit_other_seen"), "s"),
        "スクリプトの追加が検索に出るまで": (seen("script_seen"), "s"),
        "一括変更が検索に出るまで": (seen("bulk_changed"), "s"),
        "一括変更のうち、足した呼び出しが出るまで": (seen("bulk_changed", "call_seen"), "s"),
        "戻したのが検索に出るまで": (seen("bulk_restored"), "s"),
        "最大メモリ": (max(s["peak_mb"] for s in stats) if stats else None, "MB"),
        "検索のあとのメモリ": (med([x["stats_queries"]["ws_mb"] for x in w if x.get("stats_queries")]), "MB"),
        "CPU 時間(1 セッション)": (med([s["cpu_s"] for s in stats]), "CPU s"),
        # AI が読む量(トークンの代わりに文字数)。ツールの説明は会話のたびに毎回送られる
        "ツールの説明の大きさ": (r["meta"].get("tool_definition_chars"), "文字"),
        "参照検索の答え 1 回の中央値": (med([c for x in ref_chars for c in x]), "文字"),
        "参照検索の答えの合計": (med([sum(x) for x in ref_chars if x]), "文字"),
        "シンボル検索の答え 1 回の中央値": (med([q["chars"] for x in w for i, q in enumerate(x["symbols"]) if i not in skip_symbols]), "文字"),
        "クラスの検索の答え 1 回の中央値": (size(types, "chars"), "文字"),
        # 書き換えは、AI が書く呼び出しの引数と、AI が読む答えの合計
        "メンバーを読む 1 回の中央値": (size(reads, "chars"), "文字"),
        "メンバーを書き換える 1 回の中央値": (size(writes, "chars"), "文字"),
        # 同じものを、Claude の tokenizer で数えたトークン数で(run.py tokens で書き足した結果だけ)
        "ツールの説明の大きさ(トークン)": (r["meta"].get("tool_definition_tokens"), "トークン"),
        "参照検索の答え 1 回の中央値(トークン)": (None if uncounted else med([c for x in ref_tokens for c in x]), "トークン"),
        "参照検索の答えの合計(トークン)": (None if uncounted else med([sum(x) for x in ref_tokens if x]), "トークン"),
        "シンボル検索の答え 1 回の中央値(トークン)": (None if uncounted else med(sym_tokens), "トークン"),
        "クラスの検索の答え 1 回の中央値(トークン)": (size(types, "tokens"), "トークン"),
        "メンバーを読む 1 回の中央値(トークン)": (size(reads, "tokens"), "トークン"),
        "メンバーを書き換える 1 回の中央値(トークン)": (size(writes, "tokens"), "トークン"),
    }


def spread(r, *skip):
    """回ごとに値が出る指標の (最小, 最大)。1 回しか測っていなければ空。起動直後の検索は回ごとに分けない"""
    if len(r["warm"]) < 2:
        return {}
    per = [metrics({**r, "cold": [], "warm": [x]}, *skip) for x in r["warm"]]
    out = {}
    for name in per[0]:
        v = [p[name][0] for p in per]
        if all(x is not None and not math.isnan(x) for x in v) and min(v) != max(v):
            out[name] = (min(v), max(v))
    return out


def counts(r):
    cold, p1, p2 = answers(r)
    w = r["warm"]
    changes = [x[k] for x in w for k in ("edit_seen", "edit_other_seen", "script_seen", "bulk_changed", "bulk_restored")]
    undone = [x[k]["undone"] for x in w for k in ("edit_seen", "edit_other_seen", "script_seen")]  # 一括変更は、戻すところも測る
    every = [q for q, _ in cold + p1 + p2]
    searches = [q for x in w for q in x["symbols"]]
    types = [q for x in w for q in x.get("types", [])]
    rewrites = [q for x in w for q in x.get("rewrites", [])]
    default = r.get("cold_default")
    write = [x["bulk_changed"]["write_s"] for x in w if "write_s" in x["bulk_changed"]]

    def failed(rows):
        return f"{sum(q['fallback'] for q in rows)} / {sum(q['err'] for q in rows)} (of {len(rows)})"

    def differs(pairs):
        return f"{sum(wrong(q, s) == 'differs' for q, s in pairs)} (of {len(pairs)})"

    return {
        "ツールの数": str(r["meta"].get("tools", "—")),
        "起動直後の近似・エラー": failed([q for q, _ in cold]),
        "起動直後の答えが 2 巡目と違う": differs(cold),
        "起動直後の近似・エラー(待ち時間が既定)": failed(default) if default else "—",
        "起動から最初の結果の近似・エラー": failed([x["first"] for x in w]),
        "起動から最初の結果の省略": f"{sum(x['first']['cut'] for x in w)} (of {len(w)})",
        "1 巡目の近似・エラー": failed([q for q, _ in p1]),
        "1 巡目の答えが 2 巡目と違う": differs(p1),
        "2 巡目の近似・エラー": failed([q for q, _ in p2]),
        "省略された答え(2 巡目)": f"{sum(q['cut'] for q, _ in p2)} (of {len(p2)})",
        "省略された答え(シンボル検索)": f"{sum(q['more'] for q in searches)} (of {len(searches)})",
        "クラスの検索の省略・エラー": f"{sum(q['more'] for q in types)} / {sum(q['t'] is None for q in types)} (of {len(types)})",
        "書き換えの失敗": f"{sum(not q['ok'] for q in rewrites)} (of {len(rewrites)})",
        "書き換えで、足した行のほかも変わった": f"{sum(q['ok'] and not q['exact'] for q in rewrites)} (of {len(rewrites)})",
        "読み込みが不完全な答え([WARN:DEGRADED])": f"{sum(q['degraded'] for q in every)} (of {len(every)})",
        "変更を待つ間に近似があった場面": f"{sum(c['fallback'] for c in changes)} (of {len(changes)})",
        "戻したのが伝わらなかった場面": f"{sum(u is None for u in undone)} (of {len(undone)})",
        "強制終了した回数": str(r.get("kills", 0)),
        "時間切れ(120 秒)の回数": str(r.get("timeouts", 0)),
        "一括変更の書き込み(上の時間に含む)": fmt(med(write)),
    }


def errors(r):
    """エラーになった答えの中身(1 行目)。同じものは 1 回だけ"""
    rows = r["cold"] + [q for x in r["warm"] for q in [x["first"]] + x["pass1"] + x["pass2"] + x["symbols"] + x.get("types", []) + x.get("rewrites", [])]
    return list(dict.fromkeys(q["head"].split("\n")[0] for q in rows if q.get("head")))


def output_agreement(a, b):
    """csharp-mcp の変更の前後で、答えの文字列が同じ件数。[(場面, 同じ件数, 全件数)]"""
    def shas(r):
        w = r["warm"]
        out = {"起動直後": [c["sha"] for c in r["cold"]], "起動から最初の結果": [x["first"]["sha"] for x in w]}
        for name, key in (("1 巡目", "pass1"), ("2 巡目", "pass2"), ("シンボル検索", "symbols"), ("クラスの検索", "types")):
            if key != "types" or any("types" in x for x in w):  # この場面より前に測った結果には、クラスの検索がない
                out[name] = [q["sha"] for x in w for q in x[key]]
        for name, key in (("編集のあと", "edit_seen"), ("別のファイルの編集のあと", "edit_other_seen"), ("スクリプトの追加のあと", "script_seen"),
                          ("一括変更のあと", "bulk_changed"), ("戻したあと", "bulk_restored")):
            out[name] = [x[key]["sha"] for x in w]
        return out

    x, y = shas(a), shas(b)
    return [(k, sum(p == q for p, q in zip(x[k], y[k])), len(x[k])) for k in x if k in y]


def last(r, key):
    """最後の回の答え。続けて使う場面まで測れていなければ空"""
    return r["warm"][-1].get(key, []) if r["warm"] else []


def agreement(line, other):
    """最後の計測の 2 巡目で、参照の集合が一致するか。どちらかがエラー・近似・省略なら比べない"""
    a, b = last(line, "pass2"), last(other, "pass2")
    same = skipped = both = only_line = only_other = 0
    diffs = []
    for x, y in zip(a, b):
        if wrong(x) or wrong(y) or x["more"] or y["more"]:
            skipped += 1
            continue
        gx, gy = {tuple(g) for g in x["got"]}, {tuple(g) for g in y["got"]}
        both += len(gx & gy)
        only_line += len(gx - gy)
        only_other += len(gy - gx)
        if gx == gy:
            same += 1
        else:
            diffs.append((y["name"], sorted(gx - gy)[:3], sorted(gy - gx)[:3], len(gx - gy), len(gy - gx)))
    return same, skipped, len(a), both, only_line, only_other, diffs


def symbol_agreement(line, other, key="symbols"):
    """最後の計測のシンボル検索(key が types なら、クラスの検索)で、ちょうどその名前の宣言があるファイルの集合が一致するか。
    (一致, 比べなかった, 全部, [(名前, 基準線だけにあるファイル, 相手だけにあるファイル)])。どちらかがエラー・省略なら比べない"""
    a, b = last(line, key), last(other, key)
    same = skipped = 0
    diffs = []
    for x, y in zip(a, b):
        if x["more"] or y["more"] or x["t"] is None or y["t"] is None:
            skipped += 1
        elif x["files"] == y["files"]:
            same += 1
        else:
            diffs.append((x["name"], sorted(set(x["files"]) - set(y["files"])), sorted(set(y["files"]) - set(x["files"]))))
    return same, skipped, len(a), diffs


def main(argv=None):
    runs = merge([json.loads(pathlib.Path(p).read_text("utf-8")) for p in (sys.argv[1:] if argv is None else argv)])
    if len(runs) < 2:
        sys.exit(__doc__)
    line = runs[0]
    labels = [r["meta"]["label"] for r in runs]
    m0 = line["meta"]
    print(f"環境: {m0['os']} / {m0['machine']} / {m0['cores']} コア / .NET {m0['dotnet']} / {m0['unity']} / "
          f".cs {m0['project_cs']} 個 / csproj {m0['csproj']} 個 / シンボル {m0['symbols']} 個")
    models = {r["meta"].get("token_model") for r in runs} - {None}
    if models:
        print(f"トークン数: {models.pop()} の count_tokens で数えた")
    print("ツール: " + ", ".join(f"{r['meta']['label']} = {r['meta']['tool']} {r['meta']['tool_version']} "
                               f"({r['meta']['date']}、{len(r['warm'])} 回)" for r in runs))
    print()
    print("| 指標 | " + " | ".join(labels) + " |")
    print("| :--- |" + " ---: |" * len(runs))
    skip = skipped(runs)
    ms = [metrics(r, *skip) for r in runs]
    ranges = [spread(r, *skip) for r in runs]
    for name, (base, unit) in ms[0].items():
        cells = []
        for i, m in enumerate(ms):
            cell = fmt(m[name][0], unit) + (mark(m[name][0], base) if i else "")
            if name in ranges[i]:
                cell += " ({}〜{})".format(*(fmt(x, unit) for x in ranges[i][name]))
            cells.append(cell)
        print(f"| {name} | " + " | ".join(cells) + " |")
    for name in counts(line):
        print(f"| {name} | " + " | ".join(counts(r)[name] for r in runs) + " |")
    print()
    print(f"✓ は基準線({labels[0]})以下、✗ は基準線より悪い、または正しい答えが出なかった。かっこの中は、回ごとの値の最小〜最大。")
    print("「出なかった」は、エラー、近似、読み込みが不完全([WARN:DEGRADED])、同じツールの 2 巡目と違う答え、時間切れのどれか。その時間は数えていない。")
    total = lambda key: max(len(last(r, key)) for r in runs)  # noqa: E731  新しい場面のない結果や、途中で止まった結果が基準線のこともある
    kept = "、".join(f"{name} {total(key) - len(s)} / {total(key)} 個" for name, key, s in zip(
        ("参照検索", "シンボル検索", "クラスの検索", "書き換え"), ("pass2", "symbols", "types", "rewrites"), skip))
    print(f"答えの大きさは、どのツールでも省略・近似・エラーのなかった検索と、どのツールでも失敗しなかった書き換えだけで比べた({kept})。")
    print("書き換えの大きさは、呼び出しの引数(JSON)と答えの合計。")
    for r in runs[1:]:
        same, skipped_, total, both, ol, oo, diffs = agreement(line, r)
        print()
        print(f"### 結果の一致: {r['meta']['label']} と {labels[0]}")
        print(f"参照検索: 一致 {same} / 比べなかった {skipped_} / 全 {total}。両方にある参照 {both}、{labels[0]} だけ {ol}、{r['meta']['label']} だけ {oo}")
        for name, x, y, nx, ny in diffs:
            print(f"- {name}: {labels[0]} だけ {nx} 件 {x}、{r['meta']['label']} だけ {ny} 件 {y}")
        same, skipped_, total, diffs = symbol_agreement(line, r)
        print(f"シンボル検索(ちょうどその名前の宣言があるファイル): 一致 {same} / 比べなかった {skipped_} / 全 {total}")
        for name, x, y in diffs:
            print(f"- {name}: {labels[0]} だけ {len(x)} 件 {x[:3]}、{r['meta']['label']} だけ {len(y)} 件 {y[:3]}")
        same, skipped_, total, diffs = symbol_agreement(line, r, "types")
        print(f"クラスの検索(ちょうどその名前の宣言があるファイル): 一致 {same} / 比べなかった {skipped_} / 全 {total}")
        for name, x, y in diffs:
            print(f"- {name}: {labels[0]} だけ {len(x)} 件 {x[:3]}、{r['meta']['label']} だけ {len(y)} 件 {y[:3]}")
    for r in runs:
        if errors(r) or not r["complete"]:
            print()
            print(f"### エラーの内容: {r['meta']['label']}" + ("" if r["complete"] else "(計測が途中で止まった)"))
            for e in errors(r):
                print(f"- {e[:200]}")
    same_tool = [r for r in runs if r["meta"]["tool"] == "csharp-mcp"]
    for a, b in zip(same_tool, same_tool[1:]):
        print()
        print(f"### 出力の一致(変更の前後): {a['meta']['label']} と {b['meta']['label']}")
        for name, same, total in output_agreement(a, b):
            print(f"- {name}: {same} / {total} が同じ文字列")


if __name__ == "__main__":
    main()
