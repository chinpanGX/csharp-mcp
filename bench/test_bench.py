import json
"""bench/compare.py と bench/run.py の、ツールを動かさずに確かめられる部分のテスト。

usage: python -m unittest discover -s bench -p "test_*.py"
"""
import math
import pathlib
import re
import sys
import time
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import compare  # noqa: E402
import run  # noqa: E402

REF = (("a.cs", 1),)


def row(t=1.0, got=REF, err=False, fallback=False, more=False, sha="s", since_start=None, degraded=False, head="", cut=None):
    r = {"name": "X", "t": t, "err": err, "fallback": fallback, "more": more, "cut": more if cut is None else cut, "degraded": degraded,
         "got": [list(g) for g in got], "sha": sha, "chars": 10, "head": head}
    if since_start is not None:
        r["since_start"] = since_start
    return r


def waited(seen=1.0, fallback=False, sha="w", undone=0.5):
    return {"seen": seen, "fallback": fallback, "sha": sha, "undone": undone, "call_seen": seen}


def sym(t=0.1, files=("a.cs",), more=False, sha="y", chars=100, name="N"):
    return {"name": name, "t": t, "chars": chars, "sha": sha, "files": list(files), "more": more, "head": ""}


def result(cold=(), pass1=(), pass2=(), label="x", tool="csharp-mcp", **warm):
    w = {"first": dict(row(sha="f"), since_start=5.0),
         "pass1": list(pass1), "pass2": list(pass2), "symbols": [sym(t=0.5, sha="a"), sym(sha="b")],
         "edit_seen": waited(), "edit_other_seen": waited(), "script_seen": waited(), "bulk_changed": waited(), "bulk_restored": waited()}
    w.update(warm)
    cold = list(cold)
    for i, c in enumerate(cold):
        c.setdefault("i", i)
    return {"meta": {"tools": 5, "tool_definition_chars": 1000, "label": label, "tool": tool, "symbols_sha": "abc", "unity": "6000.6.10f1"},
            "first_ever": 10.0, "cold": cold, "warm": [w], "kills": 0, "timeouts": 0}


def value(r, name):
    return compare.metrics(r)[name][0]


class Times(unittest.TestCase):
    def test_correct_answer_keeps_its_time(self):
        r = result(cold=[row(since_start=4.0)], pass1=[row(t=2.0)], pass2=[row(t=1.0)])
        self.assertEqual(value(r, "起動直後の検索 中央値"), 4.0)
        self.assertEqual(value(r, "1 巡目の検索 最大"), 2.0)
        self.assertEqual(value(r, "2 巡目の検索 最大"), 1.0)

    def test_approximate_answer_is_not_a_time(self):
        r = result(cold=[row(since_start=30.0, fallback=True, got=())], pass2=[row()])
        self.assertEqual(value(r, "起動直後の検索 中央値"), math.inf)
        self.assertEqual(value(r, "起動直後の検索 最大"), math.inf)

    def test_error_is_not_a_time(self):
        r = result(pass2=[row(t=1.0), row(t=2.0), row(t=0.1, err=True, got=())])
        self.assertEqual(value(r, "2 巡目の検索 中央値"), 2.0)
        self.assertEqual(value(r, "2 巡目の検索 最大"), math.inf)

    def test_approximate_first_result_is_not_a_time(self):
        r = result(first=row(since_start=30.0, fallback=True, got=()))
        self.assertEqual(value(r, "起動から最初の結果"), math.inf)

    def test_degraded_answer_is_not_a_time(self):
        r = result(pass2=[row(t=1.0, degraded=True)])
        self.assertEqual(value(r, "2 巡目の検索 最大"), math.inf)
        self.assertEqual(compare.counts(r)["読み込みが不完全な答え([WARN:DEGRADED])"], "1 (of 1)")

    def test_one_round_that_never_showed_up_makes_the_metric_never(self):
        a, b = result(), result(bulk_changed=waited(seen=None))
        self.assertEqual(value(compare.merge([a, b])[0], "一括変更が検索に出るまで"), math.inf)

    def test_answer_that_differs_from_second_pass_is_not_a_time(self):
        early = row(t=0.1, since_start=1.0, got=())  # 読み込みの途中で、参照が欠けた答え
        r = result(cold=[early], pass1=[early], pass2=[row()])
        self.assertEqual(value(r, "起動直後の検索 最大"), math.inf)
        self.assertEqual(value(r, "1 巡目の検索 最大"), math.inf)

    def test_truncated_answers_are_not_compared_with_second_pass(self):
        r = result(cold=[row(since_start=1.0, got=(), more=True)], pass2=[row()])
        self.assertEqual(value(r, "起動直後の検索 最大"), 1.0)

    def test_failed_symbol_search_is_not_a_time(self):
        r = result(symbols=[sym(t=None), sym()])
        self.assertEqual(value(r, "シンボル検索 1 回目"), math.inf)

    def test_bulk_change_also_reports_when_the_edited_file_showed_up(self):
        # Serena は足したファイルを見つけないので、書き換えたファイルの変更が出るまでの時間を別に出す
        r = result(bulk_changed=dict(waited(seen=None), call_seen=37.0))
        self.assertEqual(value(r, "一括変更が検索に出るまで"), math.inf)
        self.assertEqual(value(r, "一括変更のうち、足した呼び出しが出るまで"), 37.0)

    def test_change_that_never_showed_up_is_not_a_time(self):
        r = result(bulk_restored=waited(seen=None))
        self.assertEqual(value(r, "戻したのが検索に出るまで"), math.inf)


class Table(unittest.TestCase):
    def test_never_is_shown_as_such(self):
        self.assertEqual(compare.fmt(math.inf), "出なかった")

    def test_mark(self):
        self.assertEqual(compare.mark(3.0, 5.0), " ✓")
        self.assertEqual(compare.mark(6.0, 5.0), " ✗")
        self.assertEqual(compare.mark(math.inf, 5.0), " ✗")
        self.assertEqual(compare.mark(math.inf, math.inf), " ✗")  # どちらも出なかったのは、良いとは言えない
        self.assertEqual(compare.mark(3.0, math.inf), " ✓")
        self.assertEqual(compare.mark(math.nan, 5.0), "")
        self.assertEqual(compare.mark(None, 5.0), "")

    def test_counts_cover_first_result_and_first_pass(self):
        r = result(first=row(since_start=30.0, fallback=True, got=()),
                   pass1=[row(fallback=True, got=()), row(err=True, got=())], pass2=[row(), row()])
        c = compare.counts(r)
        self.assertEqual(c["起動から最初の結果の近似・エラー"], "1 / 0 (of 1)")
        self.assertEqual(c["1 巡目の近似・エラー"], "1 / 1 (of 2)")

    def test_counts_answers_that_differ_from_second_pass(self):
        r = result(cold=[row(since_start=1.0, got=()), row(since_start=1.0)], pass1=[row(got=()), row()], pass2=[row(), row()])
        c = compare.counts(r)
        self.assertEqual(c["起動直後の答えが 2 巡目と違う"], "1 (of 2)")
        self.assertEqual(c["1 巡目の答えが 2 巡目と違う"], "1 (of 2)")

    def test_counts_what_the_table_would_otherwise_hide(self):
        r = result(pass2=[row(more=True), row()], first=row(since_start=1.0, more=True),
                   edit_seen=waited(fallback=True), script_seen=waited(undone=None))
        r["kills"], r["timeouts"] = 2, 1
        c = compare.counts(r)
        self.assertEqual(c["省略された答え(2 巡目)"], "1 (of 2)")
        self.assertEqual(c["省略された答え(シンボル検索)"], "0 (of 2)")
        self.assertEqual(c["起動から最初の結果の省略"], "1 (of 1)")
        self.assertEqual(c["変更を待つ間に近似があった場面"], "1 (of 5)")
        self.assertEqual(c["戻したのが伝わらなかった場面"], "1 (of 3)")
        self.assertEqual((c["強制終了した回数"], c["時間切れ(120 秒)の回数"]), ("2", "1"))

    def test_sum_of_answer_sizes_is_blank_when_every_search_is_left_out(self):
        r = result(pass2=[row()])
        self.assertEqual(compare.fmt(compare.metrics(r, {0}, set())["参照検索の答えの合計"][0], "文字"), "—")

    def test_error_messages_are_listed_once(self):
        r = result(cold=[row(since_start=1.0, err=True, got=(), head="Error executing tool x: ValueError: Found multiple 4 symbols\nmore")],
                   pass2=[row(err=True, got=(), head="Error executing tool x: ValueError: Found multiple 4 symbols\nmore"), row()])
        self.assertEqual(compare.errors(r), ["Error executing tool x: ValueError: Found multiple 4 symbols"])


class OutputAgreement(unittest.TestCase):
    def test_compares_every_recorded_answer(self):
        a = result(cold=[row(since_start=1.0)], pass1=[row()], pass2=[row()], types=[sym(sha="t")])
        b = result(cold=[row(since_start=1.0, sha="other")], pass1=[row()], pass2=[row()], types=[sym(sha="t")],
                   symbols=[sym(sha="a"), sym(sha="changed")], edit_seen=waited(sha="changed"))
        self.assertEqual(compare.output_agreement(a, b), [
            ("起動直後", 0, 1), ("起動から最初の結果", 1, 1), ("1 巡目", 1, 1), ("2 巡目", 1, 1), ("シンボル検索", 1, 2), ("クラスの検索", 1, 1),
            ("編集のあと", 0, 1), ("別のファイルの編集のあと", 1, 1), ("スクリプトの追加のあと", 1, 1),
            ("一括変更のあと", 1, 1), ("戻したあと", 1, 1),
        ])


class Rounds(unittest.TestCase):
    """main と PR を交互に測った結果(ラベルごとに複数のファイル)をまとめる"""

    def test_files_with_the_same_label_are_merged(self):
        a1 = result(label="serena", cold=[row(since_start=1.0)], pass2=[row(t=1.0)])
        b1 = result(label="main", pass2=[row(t=5.0)])
        a2 = result(label="serena", cold=[row(since_start=2.0)], pass2=[row(t=3.0)])
        a2["first_ever"] = 99.0  # 2 回目からはキャッシュがあるので、初回のセッションではない
        merged = compare.merge([a1, b1, a2])
        self.assertEqual([r["meta"]["label"] for r in merged], ["serena", "main"])
        self.assertEqual(len(merged[0]["warm"]), 2)
        self.assertEqual([c["since_start"] for c in merged[0]["cold"]], [1.0, 2.0])
        self.assertEqual(merged[0]["first_ever"], 10.0)

    def test_merged_cold_answers_are_compared_with_their_own_symbol(self):
        a1 = result(cold=[row(since_start=1.0), row(since_start=1.0, got=(("b.cs", 2),))], pass2=[row(), row(got=(("b.cs", 2),))])
        a2 = result(cold=[row(since_start=1.0), row(since_start=1.0, got=())], pass2=[row(), row(got=(("b.cs", 2),))])
        self.assertEqual(compare.counts(compare.merge([a1, a2])[0])["起動直後の答えが 2 巡目と違う"], "1 (of 4)")

    def test_spread_is_the_range_over_rounds(self):
        r = compare.merge([result(cold=[row(since_start=4.0)], pass2=[row(t=1.0)]), result(pass2=[row(t=3.0)])])[0]
        s = compare.spread(r)
        self.assertEqual(s["2 巡目の検索 中央値"], (1.0, 3.0))
        self.assertNotIn("起動直後の検索 中央値", s)  # 起動直後は回ごとに分けない

    def test_one_round_has_no_spread(self):
        self.assertEqual(compare.spread(result(pass2=[row()])), {})


class Fairness(unittest.TestCase):
    def test_p95_needs_twenty_samples(self):
        few = result(cold=[row(since_start=float(i)) for i in range(12)], pass2=[row()] * 12)
        many = result(cold=[row(since_start=float(i)) for i in range(20)], pass2=[row()] * 20)
        self.assertIsNone(value(few, "起動直後の検索 p95"))
        self.assertEqual(value(many, "起動直後の検索 p95"), 18.0)

    def test_truncated_searches_are_left_out_of_the_answer_size_for_every_tool(self):
        a = result(pass2=[row(), row(more=True)], symbols=[sym(), sym(more=True)])
        b = result(pass2=[row(), row()])
        b["warm"][0]["pass2"][1]["chars"] = 5000
        b["warm"][0]["symbols"][1]["chars"] = 7000
        skip = compare.skipped([a, b])
        self.assertEqual(skip[:2], ({1}, {1}))
        m = compare.metrics(b, *skip)
        self.assertEqual(m["参照検索の答えの合計"][0], 10)
        self.assertEqual(m["シンボル検索の答え 1 回の中央値"][0], 100)

    def test_default_wait_approximations_are_counted(self):
        r = result()
        self.assertEqual(compare.counts(r)["起動直後の近似・エラー(待ち時間が既定)"], "—")
        r["cold_default"] = [row(fallback=True, got=()), row()]
        self.assertEqual(compare.counts(r)["起動直後の近似・エラー(待ち時間が既定)"], "1 / 0 (of 2)")

    def test_symbol_search_results_are_compared_by_file(self):
        a = result(symbols=[sym(files=("a.cs",)), sym(files=("a.cs", "b.cs"), name="Other"), sym(more=True)])
        b = result(symbols=[sym(files=("a.cs",)), sym(files=("a.cs",), name="Other"), sym(files=())])
        same, skipped, total, diffs = compare.symbol_agreement(a, b)
        self.assertEqual((same, skipped, total), (1, 1, 3))
        self.assertEqual(diffs, [("Other", ["b.cs"], [])])


class Sample(unittest.TestCase):
    TEXT = "namespace N\n{\n}"
    OUTLINE = """# Assets/A.cs (file_hash=ef9bdd57)
L6-L41 | T:N.Inv#fb97d7 | public class Inv : IDisposable
  L7-L7 | M:N.Inv..ctor()#aaaaaa | public Inv()
  L8-L8 | F:N.Inv._slots#e51d53 | private int _slots
  L23-L23 | M:N.Inv.Add(int)#4587e5 | public void Add(int id)
  L25-L25 | M:N.Inv.Add(int,int)#332fd3 | public override void Add(int id, int count)
  L27-L27 | M:N.Inv.Add(string)#cb3426 | public void Add(string name)
  L30-L30 | M:N.Inv.Put(int)#111111 | public void Put(int id)
  L31-L31 | M:N.Inv.Put<T>(T)#222222 | public void Put<T>(T value)
  L33-L33 | P:N.Inv.Size#333333 | public int Size [#if DEBUG]
  L35-L35 | M:N.Inv.Run()#444444 | public void Run()
  L36-L36 | M:N.Inv.IDisposable.Dispose()#bbbbbb | void IDisposable.Dispose()
  L37-L37 | M:N.Inv.operator +(Inv,Inv)#cccccc | public static Inv operator +(Inv a, Inv b)
  L38-L38 | P:N.Inv.this[int]#dddddd | public int this[int i]
  L39-L39 | E:N.Inv.Changed#eeeeee | public event Action Changed
  L40-L41 | T:N.Inv.Slot#ffffff | public struct Slot
    L41-L41 | F:N.Inv.Slot.Id#121212 | public int Id
L50-L60 | T:N.Box<T>#555555 | public class Box<T>
  L51-L51 | F:N.Box<T>.Value#666666 | public T Value
L62-L64 | T:N.Ed#131313 | public class Ed [#if UNITY_EDITOR]
  L63-L63 | M:N.Ed.Draw()#141414 | public void Draw()
L70-L71 | T:Global#777777 | public class Global
"""

    def test_overloads_get_their_index_among_all_overloads(self):
        got = {np: (line, kind, name) for line, kind, name, np in run.candidates(self.OUTLINE, self.TEXT)}
        self.assertEqual(got["Inv/Add[0]"], (23, "M", "Add"))
        self.assertEqual(got["Inv/Add[2]"], (27, "M", "Add"))
        self.assertNotIn("Inv/Add[1]", got)  # override

    def test_what_is_left_out(self):
        nps = {np for _, _, _, np in run.candidates(self.OUTLINE, self.TEXT)}
        # 外す: コンストラクタ、ジェネリックなメソッドと同じ名前、#if(親の型のものも)、明示的な実装、演算子、インデクサ、イベント、
        # ジェネリック型とそのメンバー、名前空間のない型
        self.assertEqual(nps, {"N/Inv", "Inv/_slots", "Inv/Add[0]", "Inv/Add[2]", "Inv/Run", "Inv/Slot", "Slot/Id"})

    def test_type_is_named_with_its_namespace_so_that_its_constructor_does_not_match(self):
        outline = "L3-L9 | T:A.B.T#111111 | public class T\n  L5-L5 | M:A.B.T..ctor()#222222 | public T()\n"
        self.assertEqual([np for *_, np in run.candidates(outline, "namespace A.B\n{\n")], ["A.B/T"])
        self.assertEqual([np for *_, np in run.candidates(outline, "namespace A.B;\n")], ["A.B/T"])
        # 入れ子で宣言した名前空間は、Serena での名前が分からないので選ばない
        self.assertEqual(run.candidates(outline, "namespace A { namespace B {"), [])

    def test_same_method_in_two_parts_of_a_partial_type_is_not_an_overload(self):
        outline = ("L1-L3 | T:N.Foo#111111 | public partial class Foo\n  L2-L2 | M:N.Foo.Add()#222222 | void Add()\n"
                   "L5-L7 | T:N.Foo#333333 | public partial class Foo\n  L6-L6 | M:N.Foo.Add(int)#444444 | void Add(int a)\n")
        self.assertEqual(run.candidates(outline, "namespace N {"), [])

    def test_bulk_plan_is_seeded_and_pairs_new_files_with_plain_files(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / "Packages/p").mkdir(parents=True)
            names = [f"Packages/p/F{i}.cs" for i in range(30)]
            for i, n in enumerate(names):
                (root / n).write_text("namespace P;\nclass A { }" if i % 2 else "namespace P { class A { } }", "utf-8")
            (root / "P.csproj").write_text("".join(f'<Compile Include="{n.replace("/", chr(92))}" />\n' for n in names + ["Assets/A.cs"]), "utf-8")
            plan = run.bulk_plan(root)
            self.assertEqual(plan, run.bulk_plan(root))
            self.assertEqual(sorted(plan["files"]), sorted(names))
            self.assertEqual(len(plan["pairs"]), 15)  # ファイルスコープの名前空間のファイルは、隣に選ばない
            self.assertTrue(all(int(f[len("Packages/p/F"):-3]) % 2 == 0 for f in plan["pairs"]))
            self.assertEqual(plan["csprojs"], {root / "P.csproj": [f"{f[:-3]}BenchBulkNew.cs" for f in plan["pairs"]]})

    def test_serena_folder_with_the_same_name_is_not_a_declaration(self):
        # Serena はフォルダもシンボル(Package)として返す
        t = json.dumps([{"name_path": "Profiling", "kind": "Package", "relative_path": "Packages\\p\\Profiling"},
                        {"name_path": "N/Profiling", "kind": "Class", "relative_path": "Packages\\p\\Profiling.cs"}])
        self.assertEqual(run.symbol_files("serena", t, "Profiling"), (["Packages/p/Profiling.cs"], False))

    def test_names_are_counted_by_file(self):
        n = run.name_files(["class A { int Count; }", "x.Count + y.Count", "nothing"])
        self.assertEqual((n["Count"], n["A"], n["Missing"]), (2, 1, 0))

    def test_layers_take_turns_so_that_the_first_symbols_cover_every_layer(self):
        picked = [("a", 1), ("a", 2), ("a", 3), ("b", 4), ("c", 5), ("b", 6)]
        self.assertEqual(run.take_turns(picked, key=lambda x: x[0]), [("a", 1), ("b", 4), ("c", 5), ("a", 2), ("b", 6), ("a", 3)])


class Edits(unittest.TestCase):
    def test_insert_after_returns_the_new_line_number(self):
        new, line = run.insert_after(b"\xef\xbb\xbfa\nmark here\nb\n", "mark", "added")
        self.assertEqual((new, line), (b"a\nmark here\nadded\nb\n", 3))

    def test_add_compile_puts_the_file_into_the_csproj(self):
        before = '<Project>\n  <ItemGroup>\n    <Compile Include="Assets\\A.cs" />\n  </ItemGroup>\n</Project>'
        after = run.add_compile(before, ["Assets/New 1.cs", "Assets/B.cs"])
        self.assertEqual(re.findall(r'<Compile Include="([^"]+)"', after), ["Assets\\New 1.cs", "Assets\\B.cs", "Assets\\A.cs"])

    def test_csharp_mcp_symbol_answer_lists_files_that_declare_the_exact_name(self):
        t = ("Assets/A.cs:23 | M:N.Inv.Add(int)#4587e5 | public void Add(int id)\n"
             "Assets/A.cs:25 | M:N.Inv.Add<T>(T)#332fd3 | public void Add<T>(T v)\n"
             "Library/PackageCache/x/J.cs:9 | M:J.Add(int)#111111 | void Add(int a)\n"
             "Assets/B.cs:7 | M:N.B.AddAll()#222222 | void AddAll()\n")
        self.assertEqual(run.symbol_files("csharp-mcp", t, "Add"), (["Assets/A.cs"], False))

    def test_truncated_symbol_answer_is_an_omission(self):
        t = "Assets/A.cs:23 | M:N.Inv.Add(int)#4587e5 | x\nAssets/B.cs:7 | M:N.B.AddAll()#222222 | y\n... (+3 more items omitted; refine filter or raise limit)\n"
        self.assertEqual(run.symbol_files("csharp-mcp", t, "Add"), (["Assets/A.cs"], True))

    def test_write_is_retried_while_another_process_holds_the_file(self):
        calls = []

        def write():
            calls.append(1)
            if len(calls) < 3:
                raise PermissionError("locked")
            return "done"

        self.assertEqual(run.retry(write, pause=0), "done")
        self.assertEqual(len(calls), 3)

    def test_leftovers_of_a_stopped_run_are_found(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            root = pathlib.Path(d)
            (root / "Assets/Scripts/Core").mkdir(parents=True)
            (root / "Assets/Scripts/Gameplay").mkdir(parents=True)
            (root / "Packages/p").mkdir(parents=True)
            (root / run.INV).write_text("class Inventory { }", "utf-8")
            (root / run.OTHER).write_text("class Player { }", "utf-8")
            (root / "Packages/p/A.cs").write_text("class A { }", "utf-8")
            self.assertEqual(run.leftovers(root, ["Packages/p/A.cs"]), [])
            (root / "Packages/p/A.cs").write_text("class A { }\nclass BenchBulk0 { }\n", "utf-8")
            (root / "Packages/p/ABenchBulkNew.cs").write_text("x", "utf-8")
            (root / run.INV).write_text("class Inventory { void BenchEdit() { } }", "utf-8")
            self.assertEqual(run.leftovers(root, ["Packages/p/A.cs"]),
                             [run.INV, "Packages/p/A.cs", "Packages/p/ABenchBulkNew.cs"])

    def test_results_measured_with_different_symbols_are_refused(self):
        a, b = result(label="serena"), result(label="main")
        b["meta"]["symbols_sha"] = "other"
        with self.assertRaises(SystemExit):
            compare.merge([a, b])

    def test_reference_agreement_skips_what_cannot_be_compared(self):
        a = result(pass2=[row(), row(got=(("a.cs", 1), ("a.cs", 2))), row(more=True), row(err=True, got=())])
        b = result(pass2=[row(), row(got=(("a.cs", 1), ("b.cs", 9))), row(), row()])
        same, skipped, total, both, only_a, only_b, diffs = compare.agreement(a, b)
        self.assertEqual((same, skipped, total, both, only_a, only_b), (1, 2, 4, 2, 1, 1))
        self.assertEqual(diffs, [("X", [("a.cs", 2)], [("b.cs", 9)], 1, 1)])

    def test_shortened_answer_is_compared_for_agreement_but_left_out_of_the_answer_size(self):
        a = result(pass2=[row(cut=True)])
        b = result(pass2=[row()])
        self.assertEqual(compare.agreement(a, b)[:3], (1, 0, 1))
        self.assertEqual(compare.skipped([a, b])[0], {0})

    def test_result_that_stopped_in_the_first_session_can_still_be_shown(self):
        r = result()
        del r["meta"]["tools"], r["meta"]["tool_definition_chars"]
        r.update(first_ever=None, warm=[], complete=False)
        self.assertEqual(compare.fmt(compare.metrics(r)["ツールの説明の大きさ"][0], "文字"), "—")
        self.assertEqual(compare.counts(r)["ツールの数"], "—")

    def test_failed_searches_are_left_out_of_the_answer_size(self):
        a = result(pass2=[row(err=True, got=()), row(fallback=True, got=()), row()], symbols=[sym(t=None), sym()])
        self.assertEqual(compare.skipped([a])[:2], ({0, 1}, {0}))

    def test_table_prints_for_a_csharp_mcp_baseline(self):
        import contextlib, io, json, tempfile
        with tempfile.TemporaryDirectory() as d:
            paths = []
            for label, sha in (("main", "s"), ("pr", "changed")):
                r = result(label=label, cold=[row(since_start=1.0, sha=sha)], pass1=[row()], pass2=[row()])
                r["meta"].update(os="W", machine="x", cores=8, dotnet="10", project_cs=1, csproj=1, symbols=1, tool_version="v", date="d")
                paths.append(str(pathlib.Path(d) / f"{label}.json"))
                pathlib.Path(paths[-1]).write_text(json.dumps(r), "utf-8")
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                compare.main(paths)
        self.assertIn("| 2 巡目の検索 最大 | 1.00 s | 1.00 s ✓ |", out.getvalue())
        self.assertIn("### 出力の一致(変更の前後): main と pr", out.getvalue())
        self.assertIn("- 起動直後: 0 / 1 が同じ文字列", out.getvalue())


def fake_count(messages, tools=()):
    """count_tokens の代わり。1 文字 1 トークン、メッセージの枠が 3 トークン、ツール 1 つが名前の長さ + 50 トークン"""
    assert all("input_schema" in t and "inputSchema" not in t for t in tools), tools  # API の形に直して渡す
    fake_count.calls += 1
    return 3 + len(messages[0]["content"]) + sum(len(t["name"]) + 50 for t in tools)


class Tokens(unittest.TestCase):
    """AI が読む量をトークン数で数える(count_tokens は呼ばずに確かめる)"""

    def setUp(self):
        fake_count.calls = 0

    def counted(self):
        r = result(pass2=[row(), row()], symbols=[sym(), sym()])
        r["meta"]["tool_definitions"] = [{"name": "find", "description": "d", "inputSchema": {"type": "object"}}]
        w = r["warm"][0]
        w["pass2"][0]["text"], w["pass2"][1]["text"] = "abcd", "abcd"
        w["symbols"][0]["text"], w["symbols"][1]["text"] = "xy", ""
        run.add_tokens(r, fake_count)
        return r

    def test_answer_tokens_leave_out_the_message_frame(self):
        w = self.counted()["warm"][0]
        self.assertEqual([q["tokens"] for q in w["pass2"]], [4, 4])
        self.assertEqual([q["tokens"] for q in w["symbols"]], [2, 0])

    def test_tool_definitions_are_counted_as_tools(self):
        self.assertEqual(self.counted()["meta"]["tool_definition_tokens"], 54)

    def test_the_model_is_recorded(self):
        self.assertEqual(self.counted()["meta"]["token_model"], run.TOKEN_MODEL)

    def test_the_same_text_is_counted_once(self):
        self.counted()
        self.assertEqual(fake_count.calls, 4)  # 枠、ツールあり、"abcd"、"xy"。空の答えは呼ばない。ツールなしは枠と同じ

    def test_only_the_texts_kept_for_the_table_are_stored(self):
        class Fake:
            def call(self, tool, **args):
                return "[CALL] a.cs:1 | x", False, 0.1
        q = {"name": "X", "path": "a.cs", "line": 1, "col": 1, "np": "X"}
        self.assertNotIn("text", run.refs("csharp-mcp", Fake(), q))
        self.assertEqual(run.refs("csharp-mcp", Fake(), q, keep_text=True)["text"], "[CALL] a.cs:1 | x")

    def test_table_shows_tokens_next_to_characters(self):
        r = self.counted()
        m = compare.metrics(r)
        self.assertEqual(m["ツールの説明の大きさ(トークン)"], (54, "トークン"))
        self.assertEqual(m["参照検索の答えの合計(トークン)"][0], 8)
        self.assertEqual(m["シンボル検索の答え 1 回の中央値(トークン)"][0], 1)

    def test_uncounted_results_show_no_tokens(self):
        m = compare.metrics(result(pass2=[row()]))
        self.assertIsNone(m["ツールの説明の大きさ(トークン)"][0])
        self.assertIsNone(m["参照検索の答えの合計(トークン)"][0])

    def test_results_counted_with_different_models_are_refused(self):
        a, b = result(label="a"), result(label="b")
        a["meta"]["token_model"], b["meta"]["token_model"] = "m1", "m2"
        with self.assertRaises(SystemExit):
            compare.merge([a, b])
        b["meta"].pop("token_model")
        compare.merge([a, b])  # 数えていない結果とは並べられる(その列は空になる)

    def test_merged_label_shows_tool_tokens_only_when_every_file_was_counted(self):
        a, b = self.counted(), result()
        m = compare.metrics(compare.merge([a, b])[0])
        self.assertIsNone(m["ツールの説明の大きさ(トークン)"][0])  # 答えの行と同じく、数えていないファイルがあれば出さない


class Answers(unittest.TestCase):
    """ツールの答えの読み取り"""

    def test_csharp_mcp_references(self):
        t = ('[NOTE:UNITY_IMPLICIT_REF symbol=A.speed reason="serialized field"]\n'
             "[WARN:DEGRADED unresolved_refs=3]\n"
             "[DEF] Assets/A.cs:14 | F:N.A.speed#2b7e10 | private float speed;\n"
             "[WRITE] Assets/A.cs:30 | M:N.A.Init()#91aa02 | speed = 1; // [STATUS:LOADING_FALLBACK] in a comment\n"
             "[READ] Assets/B.cs:52 | M:N.B.Move()#a3f91c | var v = speed;\n"
             "... (+14 more items omitted; refine filter or raise limit)\n")
        self.assertEqual(run.parse_refs("csharp-mcp", t), {"got": {("Assets/A.cs", 30), ("Assets/B.cs", 52)}, "fallback": False,
                                                           "degraded": True, "more": True, "cut": True, "bad": False})

    def test_csharp_mcp_approximation_has_no_references(self):
        t = "[STATUS:LOADING_FALLBACK layer=1 reason=loading]\nAssets/A.cs:5 | M:A.B()#3c1d2e | speed = 1;\n"
        r = run.parse_refs("csharp-mcp", t)
        self.assertEqual((r["got"], r["fallback"]), (set(), True))

    def test_serena_references_use_the_marked_line(self):
        t = ('{"Assets\\\\X.cs": {"Method": [{"name_path": "A/B", "body_location": {"start_line": 14, "end_line": 19}, '
             '"content_around_reference": "...  15:        {\\n  >  16:            if (a) goto x > 10: b;\\n...  17:"}]}}')
        self.assertEqual(run.parse_refs("serena", t), {"got": {("Assets/X.cs", 17)}, "fallback": False,
                                                       "degraded": False, "more": False, "cut": False, "bad": False})

    TOO_LONG = "The answer is too long (384434 characters). You can adjust your query or raise the max_answer_chars parameter."

    def test_serena_shortened_answer_still_lists_lines_but_is_smaller_than_the_full_one(self):
        # Serena 2.1.0 は、縮めた答えの前に必ず「The answer is too long」の行を付ける
        t = (self.TOO_LONG + '\nReferences without surrounding lines:\n{"Assets\\\\X.cs": {"Method": '
             '[{"name_path": "A/B", "reference_line": 16}, {"name_path": "A/C", "reference_line": 30}]}}')
        r = run.parse_refs("serena", t)
        self.assertEqual((r["got"], r["more"], r["cut"], r["bad"]), ({("Assets/X.cs", 17), ("Assets/X.cs", 31)}, False, True, False))

    def test_serena_answers_without_lines_are_omissions(self):
        for rest in ('\nReference counts per file:\n{"Assets\\\\X.cs": 300}', "\nFound 300 references.", ""):
            r = run.parse_refs("serena", self.TOO_LONG + rest)
            self.assertEqual((r["got"], r["more"], r["cut"], r["bad"]), (set(), True, True, False), rest)

    def test_serena_text_that_is_not_an_answer_is_an_error(self):
        self.assertTrue(run.parse_refs("serena", "Error executing tool: ValueError: No symbol matching 'A/B' found")["bad"])

    def test_serena_symbol_answer_lists_files_that_declare_the_exact_name(self):
        t = ('[{"name_path": "N/Inv/Add[0]", "kind": "Method", "relative_path": "Assets\\\\A.cs"}, '
             '{"name_path": "N/Inv/Add<T>", "kind": "Method", "relative_path": "Assets\\\\G.cs"}, '
             '{"name_path": "N/B/AddAll", "kind": "Method", "relative_path": "Assets\\\\B.cs"}, '
             '{"name_path": "J/Add", "kind": "Method", "relative_path": "Library\\\\P\\\\J.cs"}]')
        self.assertEqual(run.symbol_files("serena", t, "Add"), (["Assets/A.cs"], False))
        self.assertEqual(run.symbol_files("serena", "The answer is too long (9 characters).", "Add"), ([], True))


class Locate(unittest.TestCase):
    """宣言の名前の位置(行、UTF-16 の列。どちらも 1 始まり)"""

    def test_attribute_on_the_same_line(self):
        lines = ["    [SerializeField] private float speed;", "    void Move(float speed) { }"]
        self.assertEqual(run.locate_in(lines, "speed", "F", 1), (1, 36))

    def test_property_named_like_its_type(self):
        self.assertEqual(run.locate_in(["    public Color Color { get; set; }"], "Color", "P", 1), (1, 18))

    def test_method_below_an_attribute_that_mentions_its_name(self):
        lines = ['    [MenuItem("Add", false)]', "    public static Add Add(Add x)"]
        self.assertEqual(run.locate_in(lines, "Add", "M", 1), (2, 23))

    def test_type_with_its_own_name_in_the_base_list(self):
        self.assertEqual(run.locate_in(["public class Foo : IEquatable<Foo>"], "Foo", "T", 1), (1, 14))

    def test_enum_value(self):
        self.assertEqual(run.locate_in(["public enum Kind { Weapon, Item }"], "Item", "F", 1), (1, 28))

    def test_column_counts_utf16_units(self):
        self.assertEqual(run.locate_in(['    /* 𝒳 */ int x;'], "x", "F", 1), (1, 18))

    def test_only_the_declaration_line_is_searched(self):
        # 宣言の行で見つからないとき、下の行の使用箇所を拾わない
        self.assertIsNone(run.locate_in(["    public fixed byte data[8];", "    void F(int data) { x = data; }"], "data", "F", 1))
        self.assertIsNone(run.locate_in(["    Weapon,", "    Item // last", "    }", "    void F(int Item) { x = Item; }"], "Item", "F", 2))

    def test_attribute_and_comment_lines_above_the_declaration_are_skipped(self):
        lines = ["    /// <summary>speed;</summary>", "    [SerializeField]", "", "    private float speed;"]
        self.assertEqual(run.locate_in(lines, "speed", "F", 1), (4, 19))

    def test_same_name_inside_type_arguments_or_a_tuple(self):
        self.assertEqual(run.locate_in(["    Dictionary<Color, int> Color;"], "Color", "F", 1), (1, 28))
        self.assertEqual(run.locate_in(["    (Color, int) Color;"], "Color", "F", 1), (1, 18))

    def test_column_is_counted_on_the_original_line(self):
        self.assertEqual(run.locate_in(['    [Tooltip("𝒳")] int x;'], "x", "F", 1), (1, 25))

    def test_bracket_inside_an_attribute_string(self):
        self.assertEqual(run.locate_in(['    [MenuItem("A/B[1] Run()")] static void Run()'], "Run", "M", 1), (1, 44))

    def test_delegate_is_not_located(self):
        self.assertIsNone(run.locate_in(["public delegate void Done(int x);"], "Done", "T", 1))


class Listed(unittest.TestCase):
    def test_correct_answer_says_whether_the_call_is_there(self):
        self.assertIs(run.listed(row(got=(("a.cs", 1),)), ["a.cs", 1]), True)
        self.assertIs(run.listed(row(got=(("a.cs", 1),)), ["a.cs", 2]), False)

    def test_error_and_approximation_say_nothing(self):
        self.assertIsNone(run.listed(row(got=(), err=True), ["a.cs", 1]))
        self.assertIsNone(run.listed(row(got=(), fallback=True), ["a.cs", 1]))

    def test_truncated_answer_cannot_show_absence(self):
        self.assertIsNone(run.listed(row(got=(), more=True), ["a.cs", 1]))

    def test_incomplete_answer_says_nothing(self):
        self.assertIsNone(run.listed(row(got=(), degraded=True), ["a.cs", 1]))


class WaitFor(unittest.TestCase):
    def answers(self, *rows):
        it = iter(rows)
        return lambda: next(it)

    def test_error_does_not_count_as_gone(self):
        # 戻したあと: エラー → まだ残っている → 消えた。エラーの答えで「消えた」にしない
        ask = self.answers(row(got=(), err=True), row(), row(got=(), sha="gone"))
        w = run.wait_for(ask, ["a.cs", 1], False, pause=0)
        self.assertIsNotNone(w["seen"])
        self.assertEqual(w["sha"], "gone")

    def test_approximation_does_not_count_and_is_recorded(self):
        ask = self.answers(row(got=(), fallback=True), row(sha="seen"))
        w = run.wait_for(ask, ["a.cs", 1], True, pause=0)
        self.assertIsNotNone(w["seen"])
        self.assertTrue(w["fallback"])
        self.assertEqual(w["sha"], "seen")

    def test_clock_can_start_before_the_change_is_written(self):
        w = run.wait_for(lambda: row(), ["a.cs", 1], True, pause=0, t0=time.monotonic() - 5)
        self.assertGreaterEqual(w["seen"], 5)

    def test_gives_up_after_the_limit(self):
        w = run.wait_for(lambda: row(got=(), err=True), ["a.cs", 1], False, limit=0, pause=0)
        self.assertIsNone(w["seen"])
        self.assertFalse(w["fallback"])


SOURCE = b"class A\n{\n    [Test]\n    void F()\n    {\n    }\n}\n"
MEMBER = "    [Test]\n    void F()\n    {\n    }"


class FakeTool:
    """ツールの代わり。読む呼び出しには決まった答えを返し、書く呼び出しではファイルを本当に書き換える"""

    def __init__(self, root, crlf=False, fail=False):
        self.root, self.crlf, self.fail, self.calls = root, crlf, fail, []

    def call(self, tool, **args):
        self.calls.append((tool, args))
        if self.fail:
            return "Error executing tool: nothing found", True, 0.1
        if tool == "get_symbol_body":
            return ('[NOTE:PREPROCESSOR inactive_branches=1 path="A.cs"]\n# A.cs (file_hash=1)\n'
                    "--- M:N.A.F(ref int,int)#abc123 [L3-L6] (hash=abc123) ---\n" + MEMBER + "\n"), False, 0.1
        if tool == "find_symbol":
            return json.dumps([{"name_path": "N/A/F", "kind": "Method", "body": MEMBER.lstrip()}]), False, 0.1
        path = self.root / (args.get("path") or args["relative_path"])
        old, code = (MEMBER, args["new_code"]) if tool == "edit_symbol" else (MEMBER.lstrip(), args["body"])
        data = path.read_bytes().replace(old.encode(), code.encode())
        path.write_bytes(data.replace(b"\n", b"\r\n") if self.crlf else data)
        return "OK", False, 0.1


def rewritten(read=100, write=200, ok=True, exact=True, head=""):
    return {"name": "F", "read": {"chars": read}, "write": {"chars": write} if ok else None, "ok": ok, "exact": exact, "head": head}


class Rewrites(unittest.TestCase):
    """メンバーを読んで書き換える場面と、クラスだけの検索"""

    Q = {"path": "A.cs", "name": "F", "kind": "M", "np": "A/F"}

    def project(self):
        import tempfile
        d = tempfile.TemporaryDirectory()
        self.addCleanup(d.cleanup)
        root = pathlib.Path(d.name)
        (root / "A.cs").write_bytes(SOURCE)
        return root

    def test_mark_goes_below_the_first_line_with_the_indent_of_the_next_line(self):
        self.assertEqual(run.marked("[Test]\n    void F()\n    {\n    }"), "[Test]\n    // BenchRewrite\n    void F()\n    {\n    }")

    def test_mark_goes_below_a_declaration_of_one_line(self):
        self.assertEqual(run.marked("    void F();"), "    void F();\n    // BenchRewrite")

    def test_mark_keeps_the_line_ending_of_the_declaration(self):
        self.assertEqual(run.marked("void F()\r\n  {\r\n  }"), "void F()\r\n  // BenchRewrite\r\n  {\r\n  }")

    def test_csharp_mcp_declaration_comes_with_its_anchor_and_hash(self):
        t = FakeTool(None).call("get_symbol_body")[0]
        self.assertEqual(run.declaration("csharp-mcp", t), (MEMBER, "M:N.A.F(ref int,int)#abc123", "abc123"))
        self.assertIsNone(run.declaration("csharp-mcp", "no anchor resolved. F: ambiguous"))

    def test_serena_declaration_is_the_body_of_the_only_match(self):
        self.assertEqual(run.declaration("serena", '[{"name_path": "A/F", "body": "void F();"}]'), ("void F();", None, None))
        self.assertIsNone(run.declaration("serena", '[{"body": "void F();"}, {"body": "void F(int x);"}]'))
        self.assertIsNone(run.declaration("serena", "[]"))
        self.assertIsNone(run.declaration("serena", "Error executing tool: x"))

    def test_edit_that_adds_only_the_mark_is_exact(self):
        self.assertEqual(run.edit_check(b"a\nb\n", b"a\n  // BenchRewrite\nb\n"), (True, True))
        self.assertEqual(run.edit_check(b"a\r\nb\r\n", b"a\r\n// BenchRewrite\r\nb\r\n"), (True, True))

    def test_edit_that_also_changes_line_endings_is_applied_but_not_exact(self):
        self.assertEqual(run.edit_check(b"a\nb\n", b"a\r\n// BenchRewrite\r\nb\r\n"), (True, False))
        self.assertEqual(run.edit_check(b"a\r\nb\r\n", b"a\r\n// BenchRewrite\nb\r\n"), (True, False))

    def test_edit_that_changes_another_line_or_adds_no_mark_is_not_applied(self):
        self.assertEqual(run.edit_check(b"a\nb\n", b"a\n// BenchRewrite\nB\n"), (False, False))
        self.assertEqual(run.edit_check(b"a\nb\n", b"a\nb\n"), (False, False))
        self.assertEqual(run.edit_check(b"a\nb\n", b"a\n// BenchRewrite\n// BenchRewrite\nb\n"), (False, False))

    def test_csharp_mcp_reads_the_member_then_replaces_it_and_the_file_is_put_back(self):
        root = self.project()
        m = FakeTool(root)
        r = run.rewrite("csharp-mcp", m, self.Q, root)
        self.assertEqual(m.calls, [
            ("get_symbol_body", {"path": "A.cs", "anchors": ["F"]}),
            ("edit_symbol", {"path": "A.cs", "action": "replace_member", "anchor": "M:N.A.F(ref int,int)#abc123", "expected_hash": "abc123",
                             "new_code": "    [Test]\n    // BenchRewrite\n    void F()\n    {\n    }"})])
        self.assertEqual((r["ok"], r["exact"], r["name"]), (True, True, "F"))
        self.assertEqual((root / "A.cs").read_bytes(), SOURCE)

    def test_call_and_answer_are_both_kept_as_what_the_ai_writes_and_reads(self):
        root = self.project()
        r = run.rewrite("csharp-mcp", FakeTool(root), self.Q, root)
        self.assertEqual(r["read"]["text"], '{"path": "A.cs", "anchors": ["F"]}\n' + FakeTool(None).call("get_symbol_body")[0])
        self.assertEqual(r["read"]["chars"], len(r["read"]["text"]))
        self.assertTrue(r["write"]["text"].endswith("\nOK"))
        self.assertIn("// BenchRewrite", r["write"]["text"])

    def test_serena_reads_the_body_then_replaces_it(self):
        root = self.project()
        m = FakeTool(root, crlf=True)
        r = run.rewrite("serena", m, self.Q, root)
        self.assertEqual(m.calls, [
            ("find_symbol", {"name_path_pattern": "A/F", "relative_path": "A.cs", "include_body": True}),
            ("replace_symbol_body", {"name_path": "A/F", "relative_path": "A.cs", "body": "[Test]\n    // BenchRewrite\n    void F()\n    {\n    }"})])
        self.assertEqual((r["ok"], r["exact"]), (True, False))  # 改行が変わった
        self.assertEqual((root / "A.cs").read_bytes(), SOURCE)

    def test_member_that_cannot_be_read_is_not_written(self):
        root = self.project()
        m = FakeTool(root, fail=True)
        r = run.rewrite("serena", m, self.Q, root)
        self.assertEqual(len(m.calls), 1)
        self.assertEqual((r["ok"], r["exact"], r["write"]), (False, False, None))
        self.assertEqual(r["head"], "Error executing tool: nothing found")

    def test_rewritten_members_are_the_methods_without_overloads(self):
        qs = [{"kind": "T", "np": "N/A"}, {"kind": "M", "np": "A/F"}, {"kind": "M", "np": "A/G[1]"}, {"kind": "P", "np": "A/P"}]
        self.assertEqual(run.rewrite_targets(qs), [{"kind": "M", "np": "A/F"}])

    def test_class_search_asks_for_types_only(self):
        for tool, want in (("csharp-mcp", ("search_symbols", {"query": "A", "limit": 200, "kind": "type"})),
                           ("serena", ("find_symbol", {"name_path_pattern": "A", "substring_matching": True, "include_kinds": [5, 10, 11, 23]}))):
            m = FakeTool(None, fail=True)
            run.symbol_search(tool, m, "A", types=True)
            self.assertEqual(m.calls, [want])
            m = FakeTool(None, fail=True)
            run.symbol_search(tool, m, "A")
            self.assertNotIn("kind", m.calls[0][1])
            self.assertNotIn("include_kinds", m.calls[0][1])

    def test_mark_left_by_a_stopped_run_is_found(self):
        root = self.project()
        self.assertEqual(run.leftovers(root, [], ["A.cs"]), [])
        (root / "A.cs").write_bytes(SOURCE.replace(b"    void F()", b"    // BenchRewrite\n    void F()"))
        self.assertEqual(run.leftovers(root, [], ["A.cs"]), ["A.cs"])

    def test_tokens_are_counted_for_class_searches_and_for_reading_and_writing(self):
        r = result(types=[dict(sym(), text="abc")], rewrites=[dict(rewritten(), read={"chars": 2, "text": "ab"}, write={"chars": 5, "text": "abcde"}),
                                                              dict(rewritten(ok=False), read={"chars": 1, "text": "a"})])
        fake_count.calls = 0
        run.add_tokens(r, fake_count)
        w = r["warm"][0]
        self.assertEqual(w["types"][0]["tokens"], 3)
        self.assertEqual([(x["read"]["tokens"], x["write"] and x["write"]["tokens"]) for x in w["rewrites"]], [(2, 5), (1, None)])
        m = compare.metrics(r, frozenset(), frozenset(), frozenset(), {1})
        self.assertEqual(m["クラスの検索の答え 1 回の中央値(トークン)"], (3, "トークン"))
        self.assertEqual(m["メンバーを読む 1 回の中央値(トークン)"], (2, "トークン"))
        self.assertEqual(m["メンバーを書き換える 1 回の中央値(トークン)"], (5, "トークン"))

    def test_table_shows_the_size_of_class_searches_and_rewrites(self):
        r = result(types=[sym(chars=300), sym(chars=500)], rewrites=[rewritten(100, 200), rewritten(300, 400)])
        m = compare.metrics(r)
        self.assertEqual(m["クラスの検索の答え 1 回の中央値"], (400, "文字"))
        self.assertEqual(m["メンバーを読む 1 回の中央値"], (200, "文字"))
        self.assertEqual(m["メンバーを書き換える 1 回の中央値"], (300, "文字"))
        self.assertIsNone(m["クラスの検索の答え 1 回の中央値(トークン)"][0])  # 数えていない
        self.assertIsNone(m["メンバーを読む 1 回の中央値(トークン)"][0])

    def test_failed_rewrites_and_truncated_class_searches_are_left_out_for_every_tool(self):
        a = result(types=[sym(), sym(more=True)], rewrites=[rewritten(), rewritten(ok=False)])
        b = result(types=[sym(chars=300), sym(chars=9000)], rewrites=[rewritten(100, 200), rewritten(7000, 8000)])
        skip = compare.skipped([a, b])
        self.assertEqual(skip[2:], ({1}, {1}))
        m = compare.metrics(b, *skip)
        self.assertEqual((m["クラスの検索の答え 1 回の中央値"][0], m["メンバーを読む 1 回の中央値"][0], m["メンバーを書き換える 1 回の中央値"][0]), (300, 100, 200))

    def test_counts_rewrites_that_failed_or_changed_other_lines(self):
        r = result(types=[sym(), sym(more=True)], rewrites=[rewritten(), rewritten(exact=False), rewritten(ok=False, exact=False)])
        c = compare.counts(r)
        self.assertEqual(c["クラスの検索の省略・エラー"], "1 / 0 (of 2)")
        self.assertEqual(c["書き換えの失敗"], "1 (of 3)")
        self.assertEqual(c["書き換えで、足した行のほかも変わった"], "1 (of 3)")

    def test_failed_class_search_is_counted_as_an_error(self):
        r = result(types=[sym(), sym(t=None), sym(more=True)])
        self.assertEqual(compare.counts(r)["クラスの検索の省略・エラー"], "1 / 1 (of 3)")

    def test_file_is_put_back_when_the_write_is_interrupted(self):
        root = self.project()

        class Interrupted(FakeTool):
            def call(self, tool, **args):
                r = super().call(tool, **args)
                if tool == "edit_symbol":
                    raise KeyboardInterrupt
                return r

        with self.assertRaises(KeyboardInterrupt):
            run.rewrite("csharp-mcp", Interrupted(root), self.Q, root)
        self.assertEqual((root / "A.cs").read_bytes(), SOURCE)

    def test_write_that_lands_after_its_time_limit_is_undone_and_counted_as_a_failure(self):
        # 時間切れのあともサーバーは書き込みを続ける。終了を待ってから、もう一度元に戻す
        root = self.project()

        class Late(FakeTool):
            def call(self, tool, **args):
                if tool == "edit_symbol":
                    self.late = lambda: super(Late, self).call(tool, **args)
                    return "(no answer in 120s)", True, 120.0
                return super().call(tool, **args)

            def close(self):
                self.late()

        out = run.scenario_rewrite("csharp-mcp", None, [self.Q], root, start=lambda *a: Late(root))
        self.assertEqual((root / "A.cs").read_bytes(), SOURCE)
        self.assertEqual([(x["ok"], x["exact"]) for x in out], [(False, False)])

    def test_rewrites_that_worked_stay_ok_after_the_session(self):
        root = self.project()

        class Closing(FakeTool):
            def close(self):
                pass

        out = run.scenario_rewrite("csharp-mcp", None, [self.Q], root, start=lambda *a: Closing(root))
        self.assertEqual([(x["ok"], x["exact"]) for x in out], [(True, True)])

    def test_kept_counts_use_the_longest_list_when_the_baseline_was_measured_before_these_scenes(self):
        import contextlib, io, tempfile
        with tempfile.TemporaryDirectory() as d:
            paths = []
            for label, extra in (("serena", {}), ("main", {"types": [sym(), sym(more=True)], "rewrites": [rewritten()]})):
                r = result(label=label, cold=[row(since_start=1.0)], pass1=[row()], pass2=[row()], **extra)
                r["meta"].update(os="W", machine="x", cores=8, dotnet="10", project_cs=1, csproj=1, symbols=1, tool_version="v", date="d")
                paths.append(str(pathlib.Path(d) / f"{label}.json"))
                pathlib.Path(paths[-1]).write_text(json.dumps(r), "utf-8")
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                compare.main(paths)
        self.assertIn("クラスの検索 1 / 2 個、書き換え 1 / 1 個", out.getvalue())

    def test_output_agreement_leaves_out_class_searches_when_one_result_has_none(self):
        a, b = result(types=[sym(sha="1")]), result()
        self.assertNotIn("クラスの検索", [name for name, _, _ in compare.output_agreement(a, b)])

    def test_results_measured_before_these_scenes_show_blanks(self):
        r = result()
        self.assertEqual(compare.fmt(compare.metrics(r)["メンバーを読む 1 回の中央値"][0], "文字"), "—")
        self.assertEqual(compare.counts(r)["書き換えの失敗"], "0 (of 0)")
        self.assertEqual(compare.skipped([r])[2:], (set(), set()))

    def test_class_searches_are_compared_by_file(self):
        a = result(types=[sym(files=("a.cs",)), sym(files=("a.cs", "b.cs"), name="Other")])
        b = result(types=[sym(files=("a.cs",)), sym(files=("a.cs",), name="Other")])
        self.assertEqual(compare.symbol_agreement(a, b, "types"), (1, 0, 2, [("Other", ["b.cs"], [])]))

    def test_errors_of_rewrites_are_listed(self):
        r = result(rewrites=[rewritten(ok=False, head="Error executing tool: x\nmore")])
        self.assertEqual(compare.errors(r), ["Error executing tool: x"])

    def test_output_agreement_covers_class_searches(self):
        a, b = result(types=[sym(sha="1"), sym(sha="2")]), result(types=[sym(sha="1"), sym(sha="3")])
        self.assertIn(("クラスの検索", 1, 2), compare.output_agreement(a, b))


if __name__ == "__main__":
    unittest.main()
