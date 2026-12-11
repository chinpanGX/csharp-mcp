using System.Text;

namespace CSharpMcp.Worker.Tests;

/// <summary>
/// 継承の階層をたどる参照検索。期待する結果は、ソースの各行の末尾に //! で書く
/// （例: "//! foo=call" は、印 foo の検索で、その行が call として返ること）。
/// </summary>
public class HierarchySearchTests : IDisposable
{
    const string TypesPath = "Assets/Types.cs";
    const string UsesPath = "Assets/Uses.cs";

    const string Types = """
        using System;
        using System.ComponentModel;

        public interface IThing
        {
            void Dispose();
        }

        public class Foo : IThing, IDisposable
        {
            public void Dispose() {}
        }

        public class Unrelated : IDisposable
        {
            public void Dispose() {}
        }

        public class Base : IDisposable
        {
            public virtual void Dispose() {}
        }

        public class Derived : Base
        {
            public override void Dispose() { base.Dispose(); } //! derived=call
        }

        public class Explicit : IDisposable
        {
            void IDisposable.Dispose() {}
        }

        public class Failure : Exception
        {
            public override string Message { get { return ""; } }
        }

        public class OtherFailure : Exception
        {
            public override string Message { get { return ""; } }
        }

        public class Model : INotifyPropertyChanged
        {
            public event PropertyChangedEventHandler PropertyChanged;
            public void Raise() { PropertyChanged(this, null); } //! model=read
        }
        """;

    const string Uses = """
        using System;
        using System.ComponentModel;

        public class Uses
        {
            void Methods(IThing thing, Foo foo, Unrelated unrelated, IDisposable any, Base b, Derived derived)
            {
                thing.Dispose(); //! foo=call thing=call
                foo.Dispose(); //! foo=call thing=call
                foo?.Dispose(); //! foo=call thing=call
                foo.@Dispose(); //! foo=call thing=call
                Action group = foo.Dispose; //! foo=ref thing=ref
                var name = nameof(foo.Dispose); //! foo=ref thing=ref
                foo.Dispose(1); //! foo=call thing=call
                any.Dispose(); //! foo=call explicit=call
                unrelated.Dispose();
                b.Dispose(); //! derived=call
                derived.Dispose(); //! derived=call
                using (foo) {}
                // foo.Dispose();
                var text = "foo.Dispose()";
            }

            void Properties(Failure failure, OtherFailure other, Exception any)
            {
                var a = failure.Message; //! message=read
                var b = any.Message; //! message=read
                var c = other.Message;
                var d = failure is { Message: "x" }; //! message=read
            }

            void Events(Model model, INotifyPropertyChanged any)
            {
                model.PropertyChanged += null; //! model=write
                any.PropertyChanged -= null; //! model=write
            }
        }
        """;

    readonly FakeUnityProject _p = new();
    readonly WorkspaceHost _host = new();

    public HierarchySearchTests()
    {
        _p.Write(TypesPath, Types);
        _p.Write(UsesPath, Uses);
    }

    public void Dispose() => _p.Dispose();

    void Load(params string[] extra)
    {
        _p.Csproj("Assembly-CSharp", [TypesPath, UsesPath, .. extra]);
        _host.Load(_p.Root);
    }

    async Task<FindReferencesResult> Find(string path, string line, string name, CancellationToken ct = default)
    {
        var (l, c) = _p.Locate(path, line);
        return await _host.FindReferencesAsync(path, l, c + line.LastIndexOf(name, StringComparison.Ordinal), "all", ct);
    }

    static string Show(FindReferencesResult r) => string.Join("\n", r.References
        .Where(x => x.Kind is not ("def" or "impl"))
        .Select(x => $"{x.Path}:{x.Line} {x.Kind}"));

    string Expected(string mark) => string.Join("\n",
        from path in new[] { TypesPath, UsesPath }
        from x in _p.Read(path).Replace("\r\n", "\n").Split('\n').Select((text, i) => (text, line: i + 1))
        where x.text.Contains("//!", StringComparison.Ordinal)
        from e in x.text[(x.text.IndexOf("//!", StringComparison.Ordinal) + 3)..].Split(' ', StringSplitOptions.RemoveEmptyEntries)
        where e.StartsWith(mark + "=", StringComparison.Ordinal)
        select $"{path}:{x.line} {e[(mark.Length + 1)..]}");

    [Theory]
    [InlineData("foo", "public class Foo", "public void Dispose() {}", "Dispose")]
    [InlineData("thing", "public interface IThing", "void Dispose();", "Dispose")]
    [InlineData("derived", "public class Derived", "public override void Dispose()", "Dispose")]
    [InlineData("explicit", "public class Explicit", "void IDisposable.Dispose()", "Dispose")]
    [InlineData("message", "public class Failure", "public override string Message", "Message")]
    [InlineData("model", "public class Model", "PropertyChangedEventHandler PropertyChanged", "PropertyChanged")]
    public async Task FindsOnlyTheReferencesOfThatMember(string mark, string type, string declaration, string name)
    {
        Load();
        // 型の宣言より後ろで、最初に現れる宣言の位置
        var lines = _p.Read(TypesPath).Replace("\r\n", "\n").Split('\n');
        var typeLine = Array.FindIndex(lines, l => l.Contains(type, StringComparison.Ordinal));
        var line = Array.FindIndex(lines, typeLine, l => l.Contains(declaration, StringComparison.Ordinal));
        var column = lines[line].IndexOf(declaration, StringComparison.Ordinal) + declaration.LastIndexOf(name, StringComparison.Ordinal);

        var r = await _host.FindReferencesAsync(TypesPath, line + 1, column + 1, "all", CancellationToken.None);

        Assert.Equal(Expected(mark), Show(r));
    }

    [Fact]
    public async Task DllMemberIncludesEveryImplementation()
    {
        Load();

        var r = await Find(UsesPath, "any.Dispose()", "Dispose");

        // IDisposable.Dispose の実装すべてへの呼び出し。IThing.Dispose だけを通す呼び出しは含めない。
        var calls = Show(r).Split('\n');
        Assert.Contains($"{UsesPath}:{_p.Locate(UsesPath, "unrelated.Dispose();").Line} call", calls);
        Assert.Contains($"{UsesPath}:{_p.Locate(UsesPath, " b.Dispose();").Line} call", calls);
        Assert.DoesNotContain($"{UsesPath}:{_p.Locate(UsesPath, "thing.Dispose();").Line} call", calls);
    }

    [Fact]
    public async Task GlobalSuppressionIsAReference()
    {
        const string path = "Assets/GlobalSuppressions.cs";
        _p.Write(path, """
            using System.Diagnostics.CodeAnalysis;
            [assembly: SuppressMessage("Design", "CA1063", Scope = "member", Target = "~M:Foo.Dispose")]
            [assembly: SuppressMessage("Design", "CA1063", Scope = "member", Target = "~M:Unrelated.Dispose")]
            """);
        Load(path);

        var r = await Find(TypesPath, "public void Dispose() {}", "Dispose");

        var (line, column) = _p.Locate(path, "~M:Foo.Dispose");
        var item = Assert.Single(r.References, x => x.Path == path);
        Assert.Equal((line, column + "~M:Foo.".Length, "ref"), (item.Line, item.Column, item.Kind));
    }

    [Fact]
    public async Task WideHierarchyFinishesInTime()
    {
        // Object.GetHashCode をオーバーライドする型が、たくさんのプロジェクトにたくさんある（Unity のパッケージではふつう）。
        // 探す型への参照は 1 件だけなので、ほかの型の数にかかわらずすぐ終わるはず。
        for (var i = 0; i < 40; i++)
        {
            var sb = new StringBuilder();
            for (var j = 0; j < 100; j++)
            {
                sb.AppendLine($"public class W{i}_{j} {{ public override int GetHashCode() {{ return {j}; }} int Use(W{i}_{j} w) {{ return w.GetHashCode(); }} }}");
            }
            _p.Write($"Assets/P{i}/Wide.cs", sb.ToString());
            _p.Csproj($"P{i}", [$"Assets/P{i}/Wide.cs"], projectReferences: Enumerable.Range(0, i).Select(x => $"P{x}"));
        }
        _host.Load(_p.Root);
        // コンパイルの時間は含めない
        foreach (var project in _host.Solution!.Projects)
        {
            await project.GetCompilationAsync();
        }
        using var cts = new CancellationTokenSource(TimeSpan.FromSeconds(5));

        var r = await Find("Assets/P0/Wide.cs", "class W0_7 { public override int GetHashCode", "GetHashCode", cts.Token);

        Assert.Equal($"Assets/P0/Wide.cs:{_p.Locate("Assets/P0/Wide.cs", "class W0_7 ").Line} call", Show(r));
    }
}
