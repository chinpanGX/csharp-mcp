using System.Collections.Concurrent;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.FindSymbols;
using Microsoft.CodeAnalysis.Text;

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

/// <param name="OutsideRoot">ルートの外の文書にあったので外した位置の数。</param>
/// <param name="GeneratedExcluded">.NET で、<c>obj/</c> の下の生成ファイルにあったので外した位置の数。</param>
/// <param name="Reloading">.NET で、読み直しの組み立て中なので前の中身で答えたなら true。そうでなければ null。</param>
/// <param name="NotSearched">.NET で、検索していないので参照が漏れうるものの種類(generators、xaml、razor、cshtml)。なければ null。</param>
public sealed record FindReferencesResult(
    SymbolSummary Symbol,
    IReadOnlyList<ReferenceItem> References,
    int OutsideRoot = 0,
    int GeneratedExcluded = 0,
    IReadOnlyList<string>? NotSearched = null,
    bool? Reloading = null);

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

    /// <param name="dotnet">.NET のプロジェクトなら true。起点をすべてのターゲットで探し、<c>obj/</c> の下の生成ファイルの中の位置を外す。</param>
    public static async Task<FindReferencesResult> FindAsync(
        string root, Solution solution, string path, int line, int column, string kind, CancellationToken ct, bool dotnet = false)
    {
        if (!s_kinds.Contains(kind))
        {
            throw new RpcException(RpcException.InvalidParams, $"unknown kind: {kind} (use all, implementations, calls or writes)");
        }
        // ターゲットが複数のプロジェクトでは、同じファイルがターゲットごとのドキュメントになる。
        // Unity でも "Player projects" を有効にすると同じファイルが 2 つのプロジェクトに入るが、結果が変わるので、
        // 実規模で比べるまでは今までどおり最初のドキュメントだけを使う
        var documents = WorkspaceHost.FindDocuments(solution, WorkspaceHost.FullPath(root, path)).Take(dotnet ? int.MaxValue : 1).ToList();
        if (documents.Count == 0)
        {
            throw new RpcException(RpcException.RequestFailed, $"{path} is not in any loaded project");
        }
        var text = await documents[0].GetTextAsync(ct);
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
        // ドキュメントごとにシンボルを探し、見つかったものをすべて起点にする。#if で一部のターゲットにしかないシンボルも見つかり、
        // 階層をたどる API(FindOverridesAsync など)がほかのターゲットに広がらない分も補える
        var symbols = new List<ISymbol>();
        foreach (var document in documents)
        {
            if (await SymbolFinder.FindSymbolAtPositionAsync(document, position, ct) is { } found)
            {
                symbols.Add(found);
            }
        }
        if (symbols.Count == 0)
        {
            throw new RpcException(RpcException.RequestFailed, $"no symbol at {path}:{line}:{column}");
        }
        var symbol = symbols[0];

        // 同じ位置は 1 件にまとめる（例: new Enemy() は型の参照でもコンストラクタの呼び出しでもある）。
        var results = new Dictionary<(string Path, int Line, int Column), string>();
        var outsideRoot = new HashSet<(string, int, int)>();
        var generated = new HashSet<(string, int, int)>();
        void Add(Location location, string k)
        {
            // ソースジェネレーターの出力は、プロジェクトのドキュメントではない(ディスクにないこともある)ので返さない
            if (!location.IsInSource || location.SourceTree?.FilePath is not { } file || !solution.GetDocumentIdsWithFilePath(file).Any())
            {
                return;
            }
            var start = location.GetLineSpan().StartLinePosition;
            if (WorkspaceHost.RelativePath(root, file) is not { } rel)
            {
                outsideRoot.Add((file, start.Line, start.Character));
                return;
            }
            // 構文の層と同じく、obj/ の下の生成物(GlobalUsings.g.cs など)は返さない。Unity では今のまま
            if (dotnet && rel.Split('/').SkipLast(1).Contains("obj", StringComparer.Ordinal))
            {
                generated.Add((rel, start.Line, start.Character));
                return;
            }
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
            foreach (var location in symbols.SelectMany(s => s.Locations))
            {
                Add(location, "def");
            }
        }

        if (kind != "implementations")
        {
            // 関連するシンボルは起点ごとに求めて合わせる。参照の検索はもともとほかのターゲットにも広がるので、
            // 名前で探すときは合わせた集まりで 1 回だけ行う。Roslyn で探すときは、キーの違う起点ごとに行う
            // (ターゲットごとにオーバーロードの解決が違うなど、同じ位置が別のシンボルになることがある)
            var related = new Dictionary<object, ISymbol>();
            foreach (var s in symbols)
            {
                foreach (var (key, r) in await RelatedSymbolsAsync(s, solution, ct))
                {
                    related.TryAdd(key, r);
                }
            }
            var references = symbols.Any(s => SpreadsThroughHierarchy(s, related))
                ? await FindByNameAsync(symbol, related, solution, ct)
                : await FindEachWithRoslynAsync(symbols, related, solution, ct);
            foreach (var (location, k) in references)
            {
                if (Wanted(k))
                {
                    Add(location, k);
                }
            }
        }

        if (kind is "all" or "implementations")
        {
            foreach (var s in symbols)
            {
                foreach (var impl in await FindImplementationsAsync(s, solution, ct))
                {
                    foreach (var location in impl.Locations)
                    {
                        Add(location, "impl");
                    }
                }
            }
        }

        var sorted = results
            .Select(kv => new ReferenceItem(kv.Key.Path, kv.Key.Line, kv.Key.Column, kv.Value))
            .OrderBy(r => r.Path, StringComparer.Ordinal)
            .ThenBy(r => r.Line)
            .ThenBy(r => r.Column)
            .ToList();
        return new FindReferencesResult(Summarize(symbol), sorted, outsideRoot.Count, generated.Count);
    }

    static async Task<IReadOnlyCollection<(Location Location, string Kind)>> FindEachWithRoslynAsync(
        List<ISymbol> symbols, Dictionary<object, ISymbol> related, Solution solution, CancellationToken ct)
    {
        var found = new List<(Location, string)>();
        foreach (var s in symbols.DistinctBy(Key))
        {
            found.AddRange(await FindWithRoslynAsync(s, related, solution, ct));
        }
        return found;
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

    internal static async Task<IReadOnlyCollection<(Location Location, string Kind)>> FindWithRoslynAsync(
        ISymbol symbol, Dictionary<object, ISymbol> related, Solution solution, CancellationToken ct)
    {
        var found = new List<(Location, string)>();
        foreach (var referenced in await SymbolFinder.FindReferencesAsync(symbol, solution, ct))
        {
            // FindReferencesAsync は階層を上下にたどる（同じインターフェースの別の実装なども含む）。
            // 元のシンボルと、その上（実装・オーバーライド元）と下（実装・オーバーライド先）だけを残す。
            if (!related.ContainsKey(Key(referenced.Definition)))
            {
                continue;
            }
            foreach (var location in referenced.Locations)
            {
                if (location.IsImplicit)
                {
                    continue;
                }
                var root = await location.Document.GetSyntaxRootAsync(ct);
                var node = root?.FindNode(location.Location.SourceSpan, getInnermostNodeForTie: true);
                found.Add((location.Location, Classify(referenced.Definition, node)));
            }
        }
        return found;
    }

    /// <summary>
    /// FindReferencesAsync が、<paramref name="symbol"/> から継承の階層全体に広がるか。object.ToString() や
    /// IDisposable.Dispose() まで上がると、そこからすべての実装に下るので、大きなプロジェクトでは何分もかかる。
    /// </summary>
    internal static bool SpreadsThroughHierarchy(ISymbol symbol, Dictionary<object, ISymbol> related) =>
        related.Count > 1 && symbol is
            IMethodSymbol { MethodKind: MethodKind.Ordinary or MethodKind.ExplicitInterfaceImplementation }
            or IPropertySymbol { IsIndexer: false }
            or IEventSymbol;

    /// <summary>
    /// <paramref name="related"/> への参照だけを、名前が同じ識別子を 1 つずつ調べて探す。
    /// shortcut: \u でエスケープした識別子は見つからない。C# 9 のコードで使われていたら、文字列での絞り込みをやめる。
    /// </summary>
    internal static async Task<IReadOnlyCollection<(Location Location, string Kind)>> FindByNameAsync(
        ISymbol symbol, Dictionary<object, ISymbol> related, Solution solution, CancellationToken ct)
    {
        // 明示的な実装の名前は「System.IDisposable.Dispose」の形
        var names = related.Values.Select(s => s.Name[(s.Name.LastIndexOf('.') + 1)..]).ToHashSet(StringComparer.Ordinal);
        // Roslyn は、抑制の文字列をイベントと明示的な実装では探さない
        var ids = related.Values
            .Where(s => s is IPropertySymbol or IMethodSymbol { MethodKind: MethodKind.Ordinary })
            .Select(s => s.OriginalDefinition.GetDocumentationCommentId())
            .ToHashSet(StringComparer.Ordinal);
        bool Matches(ISymbol? s) => s is not null && related.ContainsKey(Key(s));

        var found = new ConcurrentBag<(Location, string)>();
        await Parallel.ForEachAsync(solution.Projects.SelectMany(p => p.Documents), ct, async (document, token) =>
        {
            var text = (await document.GetTextAsync(token)).ToString();
            if (!names.Any(n => text.Contains(n, StringComparison.Ordinal)))
            {
                return;
            }
            var root = await document.GetSyntaxRootAsync(token);
            SemanticModel? model = null;
            foreach (var t in root!.DescendantTokens())
            {
                if (t.IsKind(SyntaxKind.IdentifierToken) && names.Contains(t.ValueText) && t.Parent is SimpleNameSyntax name)
                {
                    model ??= await document.GetSemanticModelAsync(token);
                    var info = model!.GetSymbolInfo(name, token);
                    // 引数の型が合わないときなどは Symbol がなく、候補だけがある
                    if (Matches(info.Symbol) || info.CandidateSymbols.Any(Matches))
                    {
                        found.Add((t.GetLocation(), Classify(symbol, name)));
                    }
                }
                else if (SuppressionTarget(t, ids) is { } start)
                {
                    found.Add((Location.Create(root.SyntaxTree, new TextSpan(start, 0)), Classify(symbol, t.Parent)));
                }
            }
        });
        return found;
    }

    /// <summary>[assembly: SuppressMessage(..., Target = "~M:Foo.Bar")] の文字列が指すシンボルの名前の位置。</summary>
    static int? SuppressionTarget(SyntaxToken token, HashSet<string?> ids)
    {
        if (!token.IsKind(SyntaxKind.StringLiteralToken)
            || token.Parent?.Parent is not AttributeArgumentSyntax
            {
                NameEquals.Name.Identifier.ValueText: "Target",
                Parent.Parent: AttributeSyntax { Parent: AttributeListSyntax { Target.Identifier.ValueText: "assembly" or "module" } } attribute,
            }
            || !attribute.Name.ToString().Contains("SuppressMessage", StringComparison.Ordinal))
        {
            return null;
        }
        var target = token.ValueText.TrimStart('~');
        if (!ids.Contains(target))
        {
            return null;
        }
        return token.SpanStart + token.Text.IndexOf(target, StringComparison.Ordinal) + target.Split('(')[0].LastIndexOf('.') + 1;
    }

    /// <summary>
    /// 参照を返すシンボルの集まり。型ならその型とコンストラクタ（new の位置はコンストラクタの参照として返るため）。
    /// メンバーなら、それ自身、オーバーライド元・実装しているインターフェースのメンバー、実装・オーバーライド先。
    /// </summary>
    internal static async Task<Dictionary<object, ISymbol>> RelatedSymbolsAsync(ISymbol symbol, Solution solution, CancellationToken ct)
    {
        var set = new Dictionary<object, ISymbol> { [Key(symbol)] = symbol };
        if (symbol is INamedTypeSymbol type)
        {
            foreach (var ctor in type.OriginalDefinition.Constructors)
            {
                set.TryAdd(Key(ctor), ctor);
            }
            return set;
        }
        if (symbol is not (IMethodSymbol or IPropertySymbol or IEventSymbol))
        {
            return set;
        }
        for (var s = Overridden(symbol); s is not null; s = Overridden(s))
        {
            set.TryAdd(Key(s), s);
        }
        foreach (var s in await SymbolFinder.FindImplementedInterfaceMembersAsync(symbol, solution, cancellationToken: ct))
        {
            set.TryAdd(Key(s), s);
        }
        foreach (var s in await FindImplementationsAsync(symbol, solution, ct))
        {
            set.TryAdd(Key(s), s);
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

    static string Classify(ISymbol definition, SyntaxNode? node)
    {
        if (definition is not (IMethodSymbol or IFieldSymbol or IPropertySymbol or IEventSymbol or ILocalSymbol or IParameterSymbol))
        {
            return "ref";
        }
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
