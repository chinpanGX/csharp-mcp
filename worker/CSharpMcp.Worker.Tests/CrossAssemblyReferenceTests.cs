namespace CSharpMcp.Worker.Tests;

/// <summary>
/// 参照する側のプロジェクトに、参照先の参照がそろっていないとき（Unity の asmdef ではふつうに起きる）。
/// このとき Roslyn は、同じメソッドをプロジェクトごとに別のシンボルとして表す。
/// </summary>
public class CrossAssemblyReferenceTests : IDisposable
{
    const string WidgetPath = "Assets/Core/Widget.cs";
    const string HudPath = "Assets/Hud.cs";
    const string OtherPath = "Assets/Other/Widget.cs";

    const string Widget = """
        namespace Game.Core
        {
            public class Widget : Game.Base.IDraw
            {
                public Game.Base.Marker marker;
                public Ext.Dep dep;
                public virtual void Draw() {}
                public void Run() { Draw(); }
            }

            public class Panel : Widget
            {
                public override void Draw() {}
            }

            public class Baker<T>
            {
                public virtual void Bake(T value) {}
                public void Run(T value) { Bake(value); }
            }

            public class CoreView : Ext.View
            {
                public override void Show() {}
            }

            public class Runner : Game.Base.IRun
            {
                public void Go() {}
            }

            public class Drawer
            {
                public void Run(Ext.View view) { view.Show(); }
            }
        }
        """;

    const string Hud = """
        public class Hud : Game.Core.Widget
        {
            public override void Draw() {}
        }

        public class IntBaker : Game.Core.Baker<int>
        {
            public override void Bake(int value) {}
        }

        public class HudView : Game.Core.CoreView
        {
            public override void Show() {}
        }

        public class Caller
        {
            void Call(Game.Core.Panel panel) { panel.Draw(); }
            void Go(Game.Core.Runner runner) { runner.Go(); }
        }
        """;

    // Game.Core と同じ名前の型とメソッドを持ち、同じインターフェースを実装する、別のプロジェクト
    const string Other = """
        namespace Game.Core
        {
            public class Widget : Game.Base.IDraw
            {
                public virtual void Draw() {}
                public void RunOther() { Draw(); }
            }
        }
        """;

    static readonly Lazy<string> s_depDll = new(() =>
        FakeUnityProject.BuildDll("Dep", "namespace Ext { public class Dep {} }"));
    static readonly Lazy<string> s_extDll = new(() =>
        FakeUnityProject.BuildDll("Ext", "namespace Ext { public class View { public Dep dep; public virtual void Show() {} } }", s_depDll.Value));

    readonly FakeUnityProject _p = new();
    readonly WorkspaceHost _host = new();

    public CrossAssemblyReferenceTests()
    {
        _p.Write("Assets/Base/Marker.cs", "namespace Game.Base { public class Marker {} public interface IDraw { void Draw(); } public interface IRun { void Go(); } }");
        _p.Write(WidgetPath, Widget);
        _p.Write(HudPath, Hud);
        _p.Write(OtherPath, Other);
        _p.Csproj("Game.Base", ["Assets/Base/Marker.cs"]);
        _p.Csproj("Game.Core", [WidgetPath], projectReferences: ["Game.Base"], extraHintPaths: [s_extDll.Value, s_depDll.Value]);
        _p.Csproj("Game.Other", [OtherPath], projectReferences: ["Game.Base"]);
        _p.Csproj("Assembly-CSharp", [HudPath], projectReferences: ["Game.Core"], extraHintPaths: [s_extDll.Value]);
        _host.Load(_p.Root);
    }

    public void Dispose() => _p.Dispose();

    async Task<string> Calls(string path, string needle, int occurrence = 1)
    {
        var (line, column) = _p.Locate(path, needle, occurrence);
        var r = await _host.FindReferencesAsync(path, line, column, "calls", CancellationToken.None);
        return string.Join("\n", r.References.Select(x => $"{x.Kind} {x.Path}:{x.Line}:{x.Column}"));
    }

    string Call(string path, string line, string name)
    {
        var (l, c) = _p.Locate(path, line);
        return $"call {path}:{l}:{c + line.IndexOf(name, StringComparison.Ordinal)}";
    }

    [Fact]
    public async Task OverrideIncludesCallsToTheBaseMethod()
    {
        // 別の派生クラス（Panel）への呼び出しと、別のプロジェクトにある同じ名前の型への呼び出しは含めない。
        Assert.Equal(Call(WidgetPath, "{ Draw(); }", "Draw"), await Calls(HudPath, "Draw"));
    }

    [Fact]
    public async Task OverrideOfAGenericBaseIncludesCallsToTheBaseMethod()
    {
        Assert.Equal(Call(WidgetPath, "{ Bake(value); }", "Bake"), await Calls(HudPath, "Bake(int"));
    }

    [Fact]
    public async Task OverrideOfADllMethodIncludesCallsToTheBaseMethod()
    {
        Assert.Equal(Call(WidgetPath, "view.Show()", "Show"), await Calls(HudPath, "Show"));
    }

    [Fact]
    public async Task InterfaceMemberIncludesCallsInProjectsThatOnlyReferenceTheImplementation()
    {
        // Assembly-CSharp は、実装のある Game.Core だけを参照し、インターフェースのある Game.Base は参照しない。
        Assert.Equal(Call(HudPath, "{ runner.Go(); }", "Go"), await Calls("Assets/Base/Marker.cs", "Go"));
    }

    [Fact]
    public async Task SearchFromACallSiteEqualsSearchFromTheDeclaration()
    {
        var fromDeclaration = await Calls(WidgetPath, "Draw", 3);

        Assert.Contains(Call(HudPath, "panel.Draw()", "Draw"), fromDeclaration);
        Assert.Equal(fromDeclaration, await Calls(HudPath, "Draw", 2));
    }
}
