using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.FindSymbols;

namespace CSharpMcp.Worker;

/// <summary>参照されているシンボルの情報。</summary>
public sealed record SymbolSummary(
    string Name,
    string Kind,
    string Display,
    bool UnityMessage,
    bool SerializedField);

/// <summary>
/// 参照 1 件。行と列は 1 始まり（列は UTF-16 のコード単位）。
/// Kind: def（宣言）/ read / write / call / impl（実装・派生・オーバーライド）/ ref（型などへの参照）。
/// </summary>
public sealed record ReferenceItem(string Path, int Line, int Column, string Kind);

public sealed record FindReferencesResult(SymbolSummary Symbol, IReadOnlyList<ReferenceItem> References);

internal static class ReferenceFinder
{
    static readonly HashSet<string> s_kinds = ["all", "implementations", "calls", "writes"];

    /// <summary>Unity がリフレクションで呼ぶ MonoBehaviour / ScriptableObject のメソッド。</summary>
    static readonly HashSet<string> s_unityMessages =
    [
        "Awake", "Start", "Update", "FixedUpdate", "LateUpdate", "OnEnable", "OnDisable", "OnDestroy",
        "OnValidate", "Reset", "OnGUI", "OnApplicationFocus", "OnApplicationPause", "OnApplicationQuit",
        "OnBecameVisible", "OnBecameInvisible", "OnDrawGizmos", "OnDrawGizmosSelected",
        "OnTriggerEnter", "OnTriggerExit", "OnTriggerStay", "OnTriggerEnter2D", "OnTriggerExit2D", "OnTriggerStay2D",
        "OnCollisionEnter", "OnCollisionExit", "OnCollisionStay", "OnCollisionEnter2D", "OnCollisionExit2D", "OnCollisionStay2D",
        "OnControllerColliderHit", "OnJointBreak", "OnJointBreak2D", "OnParticleCollision", "OnParticleTrigger",
        "OnMouseDown", "OnMouseUp", "OnMouseUpAsButton", "OnMouseEnter", "OnMouseExit", "OnMouseOver", "OnMouseDrag",
        "OnAnimatorMove", "OnAnimatorIK", "OnAudioFilterRead", "OnRenderObject", "OnWillRenderObject",
        "OnPreCull", "OnPreRender", "OnPostRender", "OnRenderImage", "OnTransformChildrenChanged",
        "OnTransformParentChanged", "OnRectTransformDimensionsChange", "OnCanvasGroupChanged",
        "OnBeforeTransformParentChanged", "OnDidApplyAnimationProperties",
    ];

    public static async Task<FindReferencesResult> FindAsync(
        string root, Solution solution, string path, int line, int column, string kind, CancellationToken ct)
    {
        if (!s_kinds.Contains(kind))
        {
            throw new RpcException(RpcException.InvalidParams, $"unknown kind: {kind} (use all, implementations, calls or writes)");
        }
        var document = WorkspaceHost.FindDocuments(solution, WorkspaceHost.FullPath(root, path)).FirstOrDefault()
            ?? throw new RpcException(RpcException.RequestFailed, $"{path} is not in any loaded project");
        var text = await document.GetTextAsync(ct);
        if (line < 1 || line > text.Lines.Count)
        {
            throw new RpcException(RpcException.InvalidParams, $"line {line} is out of range (1-{text.Lines.Count})");
        }
        var textLine = text.Lines[line - 1];
        if (column < 1 || column - 1 > textLine.Span.Length)
        {
            throw new RpcException(RpcException.InvalidParams, $"column {column} is out of range on line {line}");
        }
        var position = textLine.Start + column - 1;
        var symbol = await SymbolFinder.FindSymbolAtPositionAsync(document, position, ct)
            ?? throw new RpcException(RpcException.RequestFailed, $"no symbol at {path}:{line}:{column}");

        // 同じ位置は 1 件にまとめる（例: new Enemy() は型の参照でもコンストラクタの呼び出しでもある）。
        var results = new Dictionary<(string Path, int Line, int Column), string>();
        void Add(Location location, string k)
        {
            if (!location.IsInSource || WorkspaceHost.RelativePath(root, location.SourceTree?.FilePath) is not { } rel)
            {
                return; // ソースジェネレーターの出力などは返さない
            }
            var start = location.GetLineSpan().StartLinePosition;
            var key = (rel, start.Line + 1, start.Character + 1);
            if (!results.TryGetValue(key, out var existing) || Priority(k) < Priority(existing))
            {
                results[key] = k;
            }
        }
        bool Wanted(string k) => kind switch
        {
            "implementations" => k == "impl",
            "calls" => k == "call",
            "writes" => k == "write",
            _ => true,
        };

        if (kind == "all")
        {
            foreach (var location in symbol.Locations)
            {
                Add(location, "def");
            }
        }

        if (kind != "implementations")
        {
            var related = await RelatedSymbolsAsync(symbol, solution, ct);
            foreach (var referenced in await SymbolFinder.FindReferencesAsync(symbol, solution, ct))
            {
                // FindReferencesAsync は階層を上下にたどる（同じインターフェースの別の実装なども含む）。
                // 元のシンボルと、その上（実装・オーバーライド元）と下（実装・オーバーライド先）だけを残す。
                if (!related.Contains(Key(referenced.Definition)))
                {
                    continue;
                }
                foreach (var location in referenced.Locations)
                {
                    if (location.IsImplicit)
                    {
                        continue;
                    }
                    var k = await ClassifyAsync(referenced.Definition, location, ct);
                    if (Wanted(k))
                    {
                        Add(location.Location, k);
                    }
                }
            }
        }

        if (kind is "all" or "implementations")
        {
            foreach (var impl in await FindImplementationsAsync(symbol, solution, ct))
            {
                foreach (var location in impl.Locations)
                {
                    Add(location, "impl");
                }
            }
        }

        var sorted = results
            .Select(kv => new ReferenceItem(kv.Key.Path, kv.Key.Line, kv.Key.Column, kv.Value))
            .OrderBy(r => r.Path, StringComparer.Ordinal)
            .ThenBy(r => r.Line)
            .ThenBy(r => r.Column)
            .ToList();
        return new FindReferencesResult(Summarize(symbol), sorted);
    }

    /// <summary>同じ位置に複数の種類があるとき、小さいほうを残す。</summary>
    static int Priority(string kind) => kind switch
    {
        "def" => 0,
        "impl" => 1,
        "write" => 2,
        "call" => 3,
        "read" => 4,
        _ => 5,
    };

    /// <summary>
    /// 参照を返すシンボルの集まり。型ならその型とコンストラクタ（new の位置はコンストラクタの参照として返るため）。
    /// メンバーなら、それ自身、オーバーライド元・実装しているインターフェースのメンバー、実装・オーバーライド先。
    /// </summary>
    static async Task<HashSet<object>> RelatedSymbolsAsync(ISymbol symbol, Solution solution, CancellationToken ct)
    {
        var set = new HashSet<object> { Key(symbol) };
        if (symbol is INamedTypeSymbol type)
        {
            foreach (var ctor in type.OriginalDefinition.Constructors)
            {
                set.Add(Key(ctor));
            }
            return set;
        }
        if (symbol is not (IMethodSymbol or IPropertySymbol or IEventSymbol))
        {
            return set;
        }
        for (var s = Overridden(symbol); s is not null; s = Overridden(s))
        {
            set.Add(Key(s));
        }
        foreach (var s in await SymbolFinder.FindImplementedInterfaceMembersAsync(symbol, solution, cancellationToken: ct))
        {
            set.Add(Key(s));
        }
        foreach (var s in await FindImplementationsAsync(symbol, solution, ct))
        {
            set.Add(Key(s));
        }
        return set;
    }

    /// <summary>
    /// 同じシンボルかを比べるためのキー。参照のそろい方がプロジェクトごとに違うと、Roslyn は同じメンバーを
    /// プロジェクトごとに別のシンボルとして表すので、シンボルそのものではなく ID で比べる。
    /// </summary>
    static object Key(ISymbol symbol)
    {
        // value.Method() の形で呼んだ拡張メソッドは、宣言とは別のシンボルになる
        var s = ((symbol as IMethodSymbol)?.ReducedFrom ?? symbol).OriginalDefinition;
        if (s.GetDocumentationCommentId() is not { Length: > 0 } id)
        {
            return s; // ローカル変数など。プロジェクトをまたがない
        }
        // ソースの型は、名前が同じ別プロジェクトの型と区別する。DLL の型はアセンブリ名が参照のしかたで変わる
        // （object は mscorlib にも netstandard にもある）ので、名前だけで比べる
        return (s.Locations.Any(l => l.IsInSource) ? s.ContainingAssembly?.Name : null, id);
    }

    static ISymbol? Overridden(ISymbol symbol) => symbol switch
    {
        IMethodSymbol m => m.OverriddenMethod,
        IPropertySymbol p => p.OverriddenProperty,
        IEventSymbol e => e.OverriddenEvent,
        _ => null,
    };

    static async Task<IEnumerable<ISymbol>> FindImplementationsAsync(ISymbol symbol, Solution solution, CancellationToken ct)
    {
        switch (symbol)
        {
            case INamedTypeSymbol { TypeKind: TypeKind.Interface } type:
                return await SymbolFinder.FindImplementationsAsync(type, solution, transitive: true, cancellationToken: ct);
            case INamedTypeSymbol { TypeKind: TypeKind.Class } type:
                return await SymbolFinder.FindDerivedClassesAsync(type, solution, transitive: true, cancellationToken: ct);
            case IMethodSymbol or IPropertySymbol or IEventSymbol:
                var implementations = await SymbolFinder.FindImplementationsAsync(symbol, solution, cancellationToken: ct);
                var overrides = await SymbolFinder.FindOverridesAsync(symbol, solution, cancellationToken: ct);
                return implementations.Concat(overrides);
            default:
                return [];
        }
    }

    static async Task<string> ClassifyAsync(ISymbol definition, ReferenceLocation location, CancellationToken ct)
    {
        if (definition is not (IMethodSymbol or IFieldSymbol or IPropertySymbol or IEventSymbol or ILocalSymbol or IParameterSymbol))
        {
            return "ref";
        }
        var root = await location.Document.GetSyntaxRootAsync(ct);
        var node = root?.FindNode(location.Location.SourceSpan, getInnermostNodeForTie: true);
        if (node is null)
        {
            return definition is IMethodSymbol ? "call" : "read";
        }
        if (definition is IMethodSymbol)
        {
            return IsCalled(node) ? "call" : "ref";
        }
        return IsWrittenTo(node) ? "write" : "read";
    }

    /// <summary>a.b.Name や this.Name、a?.Name は、いちばん外側の式にする。</summary>
    static SyntaxNode Outermost(SyntaxNode node)
    {
        var expr = node;
        while (expr.Parent is MemberAccessExpressionSyntax ma && ma.Name == expr
            || expr.Parent is MemberBindingExpressionSyntax
            || expr.Parent is ConditionalAccessExpressionSyntax ca && ca.WhenNotNull == expr)
        {
            expr = expr.Parent;
        }
        return expr;
    }

    /// <summary>呼び出し、new、コンストラクタ初期化子（: base(...)）なら呼び出し。メソッドグループや nameof は呼び出しではない。</summary>
    static bool IsCalled(SyntaxNode node)
    {
        if (node is ConstructorInitializerSyntax || node.Parent is ConstructorInitializerSyntax)
        {
            return true;
        }
        var expr = Outermost(node);
        return expr.Parent switch
        {
            InvocationExpressionSyntax inv => inv.Expression == expr,
            ObjectCreationExpressionSyntax creation => creation.Type == expr,
            _ => expr is BaseObjectCreationExpressionSyntax || expr.Parent is QualifiedNameSyntax { Parent: ObjectCreationExpressionSyntax },
        };
    }

    /// <summary>代入の左辺、++ / --、out / ref 引数なら書き込み。</summary>
    static bool IsWrittenTo(SyntaxNode node)
    {
        var expr = Outermost(node);
        return expr.Parent switch
        {
            AssignmentExpressionSyntax a => a.Left == expr,
            PrefixUnaryExpressionSyntax p => p.IsKind(SyntaxKind.PreIncrementExpression) || p.IsKind(SyntaxKind.PreDecrementExpression),
            PostfixUnaryExpressionSyntax p => p.IsKind(SyntaxKind.PostIncrementExpression) || p.IsKind(SyntaxKind.PostDecrementExpression),
            ArgumentSyntax arg => arg.RefKindKeyword.IsKind(SyntaxKind.OutKeyword) || arg.RefKindKeyword.IsKind(SyntaxKind.RefKeyword),
            _ => false,
        };
    }

    static SymbolSummary Summarize(ISymbol symbol) => new(
        symbol.Name,
        symbol.Kind.ToString(),
        symbol.ToDisplayString(SymbolDisplayFormat.CSharpShortErrorMessageFormat),
        IsUnityMessage(symbol),
        IsSerializedField(symbol));

    static bool IsUnityMessage(ISymbol symbol) =>
        symbol is IMethodSymbol { MethodKind: MethodKind.Ordinary, IsStatic: false } method
        && s_unityMessages.Contains(method.Name)
        && (DerivesFrom(method.ContainingType, "UnityEngine.MonoBehaviour")
            || DerivesFrom(method.ContainingType, "UnityEngine.ScriptableObject"));

    /// <summary>Unity がシリアライズするフィールド（シーンやプレハブから値が入る）。</summary>
    static bool IsSerializedField(ISymbol symbol)
    {
        if (symbol is not IFieldSymbol { IsStatic: false, IsConst: false, IsReadOnly: false } field)
        {
            return false;
        }
        var attributes = field.GetAttributes().Select(a => a.AttributeClass?.ToDisplayString()).ToList();
        if (attributes.Contains("System.NonSerializedAttribute"))
        {
            return false;
        }
        var type = field.ContainingType;
        var serializableType = DerivesFrom(type, "UnityEngine.Object")
            || type.GetAttributes().Any(a => a.AttributeClass?.ToDisplayString() == "System.SerializableAttribute");
        if (!serializableType)
        {
            return false;
        }
        return field.DeclaredAccessibility == Accessibility.Public
            || attributes.Contains("UnityEngine.SerializeField")
            || attributes.Contains("UnityEngine.SerializeReference");
    }

    static bool DerivesFrom(INamedTypeSymbol? type, string fullName)
    {
        for (var t = type; t is not null; t = t.BaseType)
        {
            if (t.ToDisplayString() == fullName)
            {
                return true;
            }
        }
        return false;
    }
}
