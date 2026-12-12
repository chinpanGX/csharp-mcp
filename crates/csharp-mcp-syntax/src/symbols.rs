//! 構文木からシンボル（型・メンバー）を取り出し、決定的なアンカー ID を付ける。
//!
//! アンカー ID: `<kind>:<完全修飾名(引数の型)>#<短縮ハッシュ>`
//! - kind: `T`（型）/ `M`（メソッド・コンストラクタ・演算子）/ `P`（プロパティ・インデクサ）/ `F`（フィールド・enum 値）/ `E`（イベント）
//! - 型名はソースに書かれた表記のまま（第1層では名前解決しない）。空白は取り除く。
//! - 短縮ハッシュ: 宣言テキスト（改行を LF に統一し前後の空白を除いたもの）の SHA-256 先頭 6 桁。

use std::collections::HashSet;
use std::ops::Range;

use sha2::{Digest, Sha256};
use tree_sitter::Node;

use crate::preprocessor::{Issue, Masked};

/// シンボルの種類（アンカー ID の先頭文字）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Type,
    Method,
    Property,
    Field,
    Event,
}

impl SymbolKind {
    pub fn prefix(self) -> char {
        match self {
            SymbolKind::Type => 'T',
            SymbolKind::Method => 'M',
            SymbolKind::Property => 'P',
            SymbolKind::Field => 'F',
            SymbolKind::Event => 'E',
        }
    }
}

/// アクセス修飾子（`protected internal` は Protected、`private protected` は Private として扱う）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Public,
    Protected,
    Internal,
    Private,
}

/// 取り出したシンボル 1 件。
#[derive(Debug, Clone)]
pub struct Symbol {
    pub kind: SymbolKind,
    /// 完全修飾名。メソッドなどは引数の型を含む（例: `Game.Player.Move(Vector2,float)`）。
    pub fq_name: String,
    /// 単純名（例: `Move`）。
    pub name: String,
    /// 1 行に縮めた宣言（属性・本体を除く。例: `public void Move(Vector2 dir, float speed)`）。
    pub signature: String,
    /// 表示する重要な属性（例: `[SerializeField]`）。
    pub attributes: Vec<String>,
    /// 1 始まりの行範囲（両端を含む）。
    pub start_line: usize,
    pub end_line: usize,
    /// 宣言全体（属性を含む）のバイト範囲。元ソースと一致する。
    pub byte_range: Range<usize>,
    /// 宣言している名前（識別子）の先頭バイト。インデクサは `this`、演算子などは None。
    pub name_byte: Option<usize>,
    /// 宣言テキストの短縮ハッシュ（6 桁）。
    pub hash: String,
    /// `#if` の中にあれば、その注記（例: `#if UNITY_EDITOR`）。
    pub condition: Option<String>,
    pub visibility: Visibility,
    /// 型の入れ子の深さ。トップレベルの型が 0、そのメンバーが 1。
    pub depth: usize,
    /// 親の型（`FileSymbols::symbols` の添字）。
    pub parent: Option<usize>,
}

impl Symbol {
    pub fn anchor(&self) -> String {
        format!("{}:{}#{}", self.kind.prefix(), self.fq_name, self.hash)
    }

    /// `#` より前の部分（ハッシュを除いたアンカー）。
    pub fn anchor_key(&self) -> String {
        format!("{}:{}", self.kind.prefix(), self.fq_name)
    }
}

/// 1 ファイル分の解析結果。
#[derive(Debug, Clone)]
pub struct FileSymbols {
    /// 出現順（親が子より先）。
    pub symbols: Vec<Symbol>,
    /// `using` ディレクティブの対象（例: `UnityEngine`）。
    pub usings: Vec<String>,
    /// ファイル全体の短縮ハッシュ（8 桁）。
    pub file_hash: String,
    pub inactive_branches: usize,
    /// `#if` を評価したか(採用しなかった分岐か、採用した分岐がある)。
    pub has_conditions: bool,
    pub preprocessor_issues: Vec<Issue>,
    /// パース後の構文木に ERROR / MISSING があるか。
    pub has_syntax_errors: bool,
}

/// 表示する属性（`Attribute` 接尾辞は省いた名前）。
const IMPORTANT_ATTRIBUTES: &[&str] = &[
    "SerializeField",
    "SerializeReference",
    "RequireComponent",
    "DisallowMultipleComponent",
    "CreateAssetMenu",
    "ExecuteAlways",
    "ExecuteInEditMode",
    "InitializeOnLoad",
    "InitializeOnLoadMethod",
    "RuntimeInitializeOnLoadMethod",
    "MenuItem",
    "ContextMenu",
    "Obsolete",
];

/// 文字列の短縮ハッシュ（SHA-256 の先頭 `len` 桁、小文字 16 進）。
pub fn short_hash(bytes: &[u8], len: usize) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest.iter() {
        s.push_str(&format!("{b:02x}"));
    }
    s.truncate(len);
    s
}

/// 宣言テキストのハッシュ。改行を LF に統一し、前後の空白を除いてから計算する。
/// バイト列のまま扱うので、UTF-8 でないファイルでも変更はハッシュに反映される。
pub fn declaration_hash(text: &[u8]) -> String {
    let mut normalized = Vec::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        if text[i] == b'\r' && text.get(i + 1) == Some(&b'\n') {
            i += 1;
            continue;
        }
        normalized.push(text[i]);
        i += 1;
    }
    short_hash(normalized.trim_ascii(), 6)
}

/// ファイル全体のハッシュ（8 桁）。
pub fn file_hash(source: &[u8]) -> String {
    short_hash(source, 8)
}

/// ソースを解析してシンボルを取り出す。
pub fn extract(
    parser: &mut tree_sitter::Parser,
    source: &[u8],
    defines: &HashSet<String>,
) -> FileSymbols {
    let (tree, masked) = crate::parse(parser, source, defines);
    let mut ex = Extractor {
        src: source,
        masked: &masked,
        symbols: Vec::new(),
        usings: Vec::new(),
    };
    ex.visit_container(tree.root_node(), "", None, 0, ContainerKind::Namespace);
    FileSymbols {
        symbols: ex.symbols,
        usings: ex.usings,
        file_hash: file_hash(source),
        inactive_branches: masked.inactive_branches,
        has_conditions: masked.inactive_branches > 0 || !masked.regions.is_empty(),
        preprocessor_issues: masked.issues.clone(),
        has_syntax_errors: tree.root_node().has_error(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Namespace,
    Class,
    Interface,
    Enum,
}

struct Extractor<'a> {
    src: &'a [u8],
    masked: &'a Masked,
    symbols: Vec<Symbol>,
    usings: Vec<String>,
}

impl Extractor<'_> {
    fn text(&self, node: Node) -> String {
        String::from_utf8_lossy(&self.src[node.byte_range()]).into_owned()
    }

    /// 名前空間・型の本体の子を順に見る。`prefix` はこの中での完全修飾名の接頭辞。
    fn visit_container(
        &mut self,
        node: Node,
        prefix: &str,
        parent: Option<usize>,
        depth: usize,
        kind: ContainerKind,
    ) {
        let mut prefix = prefix.to_string();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "using_directive" => {
                    if kind == ContainerKind::Namespace {
                        let t = self.text(child);
                        let t = t.trim().trim_start_matches("global").trim();
                        let t = t.trim_start_matches("using").trim().trim_end_matches(';');
                        self.usings.push(collapse_ws(t));
                    }
                }
                "namespace_declaration" => {
                    let name = field_text(self, child, "name");
                    let ns = join(&prefix, &strip_ws(&name));
                    if let Some(body) = child.child_by_field_name("body") {
                        self.visit_container(body, &ns, parent, depth, ContainerKind::Namespace);
                    }
                }
                "file_scoped_namespace_declaration" => {
                    let name = field_text(self, child, "name");
                    prefix = join(&prefix, &strip_ws(&name));
                }
                "class_declaration"
                | "struct_declaration"
                | "record_declaration"
                | "interface_declaration"
                | "enum_declaration" => {
                    self.visit_type(child, &prefix, parent, depth, kind);
                }
                "delegate_declaration" => {
                    self.push_type_like(child, &prefix, parent, depth, kind);
                }
                // `#if` の中の宣言などは子をたどる（塗りつぶし後は通常あまり現れない）。
                "declaration_list" | "preproc_if" | "preproc_else" | "preproc_elif" => {
                    self.visit_container(child, &prefix, parent, depth, kind);
                }
                _ if kind != ContainerKind::Namespace => {
                    self.visit_member(child, &prefix, parent, depth, kind);
                }
                _ => {}
            }
        }
    }

    fn visit_type(
        &mut self,
        node: Node,
        prefix: &str,
        parent: Option<usize>,
        depth: usize,
        container: ContainerKind,
    ) {
        let idx = self.push_type_like(node, prefix, parent, depth, container);
        let fq = self.symbols[idx].fq_name.clone();
        let inner = match node.kind() {
            "interface_declaration" => ContainerKind::Interface,
            "enum_declaration" => ContainerKind::Enum,
            _ => ContainerKind::Class,
        };
        if let Some(body) = node.child_by_field_name("body") {
            self.visit_container(body, &fq, Some(idx), depth + 1, inner);
        }
    }

    /// 型（またはデリゲート）を 1 件登録して添字を返す。
    fn push_type_like(
        &mut self,
        node: Node,
        prefix: &str,
        parent: Option<usize>,
        depth: usize,
        container: ContainerKind,
    ) -> usize {
        let name = field_text(self, node, "name");
        let type_params = child_of_kind(node, "type_parameter_list")
            .or_else(|| node.child_by_field_name("type_parameters"))
            .map(|n| strip_ws(&self.text(n)))
            .unwrap_or_default();
        let mut fq = join(prefix, &format!("{name}{type_params}"));
        if node.kind() == "delegate_declaration" {
            let params = node
                .child_by_field_name("parameters")
                .map(|p| self.param_types(p))
                .unwrap_or_default();
            fq = format!("{fq}({params})");
        }
        let default_vis = if container == ContainerKind::Namespace {
            Visibility::Internal
        } else if container == ContainerKind::Interface {
            Visibility::Public
        } else {
            Visibility::Private
        };
        let body_start = node
            .child_by_field_name("body")
            .map(|b| b.start_byte())
            .unwrap_or(node.end_byte());
        self.push(
            node,
            SymbolKind::Type,
            fq,
            name,
            self.signature(node, body_start),
            parent,
            depth,
            default_vis,
        )
    }

    fn visit_member(
        &mut self,
        node: Node,
        type_fq: &str,
        parent: Option<usize>,
        depth: usize,
        container: ContainerKind,
    ) {
        let default_vis = match container {
            ContainerKind::Interface | ContainerKind::Enum => Visibility::Public,
            _ => Visibility::Private,
        };
        let explicit = child_of_kind(node, "explicit_interface_specifier")
            .map(|n| {
                let t = strip_ws(&self.text(n));
                if t.ends_with('.') { t } else { format!("{t}.") }
            })
            .unwrap_or_default();
        let is_static = self.modifiers(node).iter().any(|m| m == "static");

        let (kind, member, name, sig_end) = match node.kind() {
            "method_declaration" => {
                let name = field_text(self, node, "name");
                let tps = node
                    .child_by_field_name("type_parameters")
                    .map(|n| strip_ws(&self.text(n)))
                    .unwrap_or_default();
                let params = self.params_of(node);
                (
                    SymbolKind::Method,
                    format!("{explicit}{name}{tps}({params})"),
                    name,
                    body_or_end(node),
                )
            }
            "constructor_declaration" => {
                let ctor = if is_static { ".cctor" } else { ".ctor" };
                let params = self.params_of(node);
                let name = field_text(self, node, "name");
                (
                    SymbolKind::Method,
                    format!("{ctor}({params})"),
                    name,
                    body_or_end(node),
                )
            }
            "destructor_declaration" => (
                SymbolKind::Method,
                "Finalize()".to_string(),
                format!("~{}", field_text(self, node, "name")),
                body_or_end(node),
            ),
            "operator_declaration" => {
                let op = node
                    .child_by_field_name("operator")
                    .map(|n| self.text(n))
                    .unwrap_or_default();
                let params = self.params_of(node);
                (
                    SymbolKind::Method,
                    format!("{explicit}operator{op}({params})"),
                    format!("operator {op}"),
                    body_or_end(node),
                )
            }
            "conversion_operator_declaration" => {
                let ty = field_text(self, node, "type");
                let which = if self.text(node).contains("implicit") {
                    "implicit"
                } else {
                    "explicit"
                };
                let params = self.params_of(node);
                (
                    SymbolKind::Method,
                    format!("{explicit}{which}operator{}({params})", strip_ws(&ty)),
                    format!("{which} operator {}", strip_ws(&ty)),
                    body_or_end(node),
                )
            }
            "property_declaration" => {
                let name = field_text(self, node, "name");
                let end = node
                    .child_by_field_name("accessors")
                    .or_else(|| node.child_by_field_name("value"))
                    .map(|n| n.start_byte())
                    .unwrap_or(node.end_byte());
                (SymbolKind::Property, format!("{explicit}{name}"), name, end)
            }
            "indexer_declaration" => {
                let params = node
                    .child_by_field_name("parameters")
                    .map(|p| self.param_types(p))
                    .unwrap_or_default();
                let end = node
                    .child_by_field_name("accessors")
                    .or_else(|| node.child_by_field_name("value"))
                    .map(|n| n.start_byte())
                    .unwrap_or(node.end_byte());
                (
                    SymbolKind::Property,
                    format!("{explicit}this[{params}]"),
                    "this[]".to_string(),
                    end,
                )
            }
            "event_declaration" => {
                let name = field_text(self, node, "name");
                let end = node
                    .child_by_field_name("accessors")
                    .map(|n| n.start_byte())
                    .unwrap_or(node.end_byte());
                (SymbolKind::Event, format!("{explicit}{name}"), name, end)
            }
            "field_declaration" | "event_field_declaration" => {
                self.visit_field(node, type_fq, parent, depth, default_vis);
                return;
            }
            "enum_member_declaration" => {
                let name = field_text(self, node, "name");
                let sig = name.clone();
                self.push(
                    node,
                    SymbolKind::Field,
                    join(type_fq, &name),
                    name,
                    sig,
                    parent,
                    depth,
                    default_vis,
                );
                return;
            }
            "class_declaration"
            | "struct_declaration"
            | "record_declaration"
            | "interface_declaration"
            | "enum_declaration" => {
                self.visit_type(node, type_fq, parent, depth, container);
                return;
            }
            "delegate_declaration" => {
                self.push_type_like(node, type_fq, parent, depth, container);
                return;
            }
            _ => return,
        };
        let sig = self.signature(node, sig_end);
        self.push(
            node,
            kind,
            join(type_fq, &member),
            name,
            sig,
            parent,
            depth,
            default_vis,
        );
    }

    /// フィールド宣言は宣言子（`int a, b;` の a と b）ごとに 1 件にする。
    fn visit_field(
        &mut self,
        node: Node,
        type_fq: &str,
        parent: Option<usize>,
        depth: usize,
        default_vis: Visibility,
    ) {
        let kind = if node.kind() == "event_field_declaration" {
            SymbolKind::Event
        } else {
            SymbolKind::Field
        };
        let Some(decl) = child_of_kind(node, "variable_declaration") else {
            return;
        };
        let ty = field_text(self, decl, "type");
        let mut mods = self.modifiers(node).join(" ");
        if kind == SymbolKind::Event {
            mods = if mods.is_empty() {
                "event".to_string()
            } else {
                format!("{mods} event")
            };
        }
        let mut cursor = decl.walk();
        let declarators: Vec<Node> = decl
            .named_children(&mut cursor)
            .filter(|c| c.kind() == "variable_declarator")
            .collect();
        for d in declarators {
            let name = field_text(self, d, "name");
            let sig = collapse_ws(&format!("{mods} {} {name}", collapse_ws(&ty)));
            let name_byte = d.child_by_field_name("name").map(|n| n.start_byte());
            let i = self.push(
                node,
                kind,
                join(type_fq, &name),
                name,
                sig.trim().to_string(),
                parent,
                depth,
                default_vis,
            );
            self.symbols[i].name_byte = name_byte;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        node: Node,
        kind: SymbolKind,
        fq_name: String,
        name: String,
        signature: String,
        parent: Option<usize>,
        depth: usize,
        default_vis: Visibility,
    ) -> usize {
        let mods = self.modifiers(node);
        let visibility = visibility_of(&mods).unwrap_or(default_vis);
        let start_line = node.start_position().row;
        self.symbols.push(Symbol {
            kind,
            fq_name,
            name,
            signature,
            attributes: self.important_attributes(node),
            start_line: start_line + 1,
            end_line: node.end_position().row + 1,
            byte_range: node.byte_range(),
            name_byte: name_node(node).map(|n| n.start_byte()),
            hash: declaration_hash(&self.src[node.byte_range()]),
            condition: self.masked.condition_at(start_line),
            visibility,
            depth,
            parent,
        });
        self.symbols.len() - 1
    }

    fn modifiers(&self, node: Node) -> Vec<String> {
        let mut cursor = node.walk();
        node.children(&mut cursor)
            .filter(|c| c.kind() == "modifier")
            .map(|c| self.text(c).trim().to_string())
            .collect()
    }

    fn important_attributes(&self, node: Node) -> Vec<String> {
        let mut out = Vec::new();
        let mut cursor = node.walk();
        for list in node.children(&mut cursor) {
            if list.kind() != "attribute_list" {
                continue;
            }
            let mut c2 = list.walk();
            for attr in list.named_children(&mut c2) {
                if attr.kind() != "attribute" {
                    continue;
                }
                let name = field_text(self, attr, "name");
                let short = name.rsplit('.').next().unwrap_or(&name);
                let short = short.strip_suffix("Attribute").unwrap_or(short);
                if IMPORTANT_ATTRIBUTES.contains(&short) {
                    out.push(format!("[{}]", collapse_ws(&self.text(attr))));
                }
            }
        }
        out
    }

    /// 属性の後ろから `end` までを 1 行にした宣言。末尾の `;` は落とす。
    fn signature(&self, node: Node, end: usize) -> String {
        let mut cursor = node.walk();
        let start = node
            .children(&mut cursor)
            .find(|c| !matches!(c.kind(), "attribute_list" | "preproc_if_in_attribute_list"))
            .map(|c| c.start_byte())
            .unwrap_or(node.start_byte());
        let end = end.max(start);
        let text = String::from_utf8_lossy(&self.src[start..end]);
        collapse_ws(text.trim().trim_end_matches(';').trim())
    }

    fn params_of(&self, node: Node) -> String {
        node.child_by_field_name("parameters")
            .map(|p| self.param_types(p))
            .unwrap_or_default()
    }

    /// 引数リストを `Vector2,float` や `ref int,params string[]` の形にする。
    fn param_types(&self, list: Node) -> String {
        let mut cursor = list.walk();
        list.named_children(&mut cursor)
            .filter(|p| p.kind() == "parameter")
            .map(|p| {
                let ty = p
                    .child_by_field_name("type")
                    .map(|t| strip_ws(&self.text(t)))
                    .unwrap_or_default();
                let mods = self.modifiers(p);
                let mods: Vec<&str> = mods
                    .iter()
                    .map(String::as_str)
                    .filter(|m| matches!(*m, "ref" | "out" | "in" | "params" | "this"))
                    .collect();
                if mods.is_empty() {
                    ty
                } else {
                    format!("{} {ty}", mods.join(" "))
                }
            })
            .chain(
                // `params T[] x` は parameter ノードではなく、parameter_list 直下の type/name になる。
                list.child_by_field_name("type")
                    .map(|t| format!("params {}", strip_ws(&self.text(t)))),
            )
            .collect::<Vec<_>>()
            .join(",")
    }
}

fn field_text(ex: &Extractor, node: Node, field: &str) -> String {
    node.child_by_field_name(field)
        .map(|n| ex.text(n))
        .unwrap_or_default()
}

fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut cursor = node.walk();
    node.children(&mut cursor).find(|c| c.kind() == kind)
}

fn body_or_end(node: Node) -> usize {
    node.child_by_field_name("body")
        .map(|b| b.start_byte())
        .unwrap_or(node.end_byte())
}

fn visibility_of(mods: &[String]) -> Option<Visibility> {
    let has = |m: &str| mods.iter().any(|x| x == m);
    if has("public") {
        Some(Visibility::Public)
    } else if has("private") {
        Some(Visibility::Private)
    } else if has("protected") {
        Some(Visibility::Protected)
    } else if has("internal") {
        Some(Visibility::Internal)
    } else {
        None
    }
}

/// 宣言の名前のノード。インデクサは `this` キーワード。
fn name_node(node: Node) -> Option<Node> {
    if let Some(n) = node.child_by_field_name("name") {
        return Some(n);
    }
    if node.kind() != "indexer_declaration" {
        return None;
    }
    (0..node.child_count()).find_map(|i| node.child(i).filter(|c| c.kind() == "this"))
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

fn strip_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYER: &str = r#"using UnityEngine;
using Game.Input;

namespace Game
{
    [DisallowMultipleComponent]
    public class PlayerController : MonoBehaviour
    {
        [SerializeField] private float _speed;
        private Rigidbody2D _rb, _rb2;

        private void Awake()
        {
            _rb = GetComponent<Rigidbody2D>();
        }

        public void Move(Vector2 dir, float speed)
        {
            _rb.linearVelocity = dir * speed;
        }

        public void Move(Vector3 dir) => Move((Vector2)dir, _speed);

#if UNITY_EDITOR
        private void DrawDebugGizmos() { }
#endif

        public int Count { get; private set; }
        public event System.Action Moved;

        class Nested
        {
            void Inner(ref int x, params string[] rest) { }
        }
    }

    interface IFoo { void Bar(); }

    partial class Impl : IFoo
    {
        void IFoo.Bar() { }
        public Impl(int a) { }
        static Impl() { }
        public static Impl operator +(Impl a, Impl b) => a;
        public int this[int i] => i;
    }

    enum Kind { A, B = 2 }
}
"#;

    fn run(src: &str, defines: &[&str]) -> FileSymbols {
        let mut p = crate::new_parser();
        let d = defines.iter().map(|s| s.to_string()).collect();
        extract(&mut p, src.as_bytes(), &d)
    }

    fn anchors(fs: &FileSymbols) -> Vec<String> {
        fs.symbols.iter().map(|s| s.anchor_key()).collect()
    }

    #[test]
    fn name_byte_points_at_the_declared_identifier() {
        let src = "namespace N {\n  [Obsolete] public class Health : Health.Base {\n    public Health Health;\n    int a, b;\n    public Health() {}\n    public int this[int i] => i;\n    void Move<T>(T t) {}\n    enum E { One }\n    public int Hp { get; set; }\n    event System.Action Hit;\n  }\n}\n";
        let fs = run(src, &[]);
        let at = |anchor_key: &str| {
            let s = fs
                .symbols
                .iter()
                .find(|s| s.anchor_key() == anchor_key)
                .unwrap_or_else(|| panic!("{anchor_key} not in {:?}", anchors(&fs)));
            let b = s
                .name_byte
                .unwrap_or_else(|| panic!("{anchor_key} has no name_byte"));
            src[b..].chars().take(6).collect::<String>()
        };
        assert_eq!(at("T:N.Health"), "Health");
        // 型名と同じ名前のフィールド: 型ではなくフィールド名を指す
        let field = fs
            .symbols
            .iter()
            .find(|s| s.anchor_key() == "F:N.Health.Health")
            .unwrap();
        assert_eq!(
            &src[field.name_byte.unwrap()..field.name_byte.unwrap() + 7],
            "Health;"
        );
        assert_eq!(at("F:N.Health.b"), "b;\n   ");
        assert_eq!(at("M:N.Health..ctor()"), "Health");
        assert_eq!(at("P:N.Health.this[int]"), "this[i");
        assert_eq!(at("M:N.Health.Move<T>(T)"), "Move<T");
        assert_eq!(at("F:N.Health.E.One"), "One }\n");
        assert_eq!(at("P:N.Health.Hp"), "Hp { g");
        assert_eq!(at("E:N.Health.Hit"), "Hit;\n ");
    }

    #[test]
    fn extracts_types_and_members_with_fq_names() {
        let fs = run(PLAYER, &["UNITY_EDITOR"]);
        let a = anchors(&fs);
        for expected in [
            "T:Game.PlayerController",
            "F:Game.PlayerController._speed",
            "F:Game.PlayerController._rb",
            "F:Game.PlayerController._rb2",
            "M:Game.PlayerController.Awake()",
            "M:Game.PlayerController.Move(Vector2,float)",
            "M:Game.PlayerController.Move(Vector3)",
            "M:Game.PlayerController.DrawDebugGizmos()",
            "P:Game.PlayerController.Count",
            "E:Game.PlayerController.Moved",
            "T:Game.PlayerController.Nested",
            "M:Game.PlayerController.Nested.Inner(ref int,params string[])",
            "T:Game.IFoo",
            "M:Game.IFoo.Bar()",
            "T:Game.Impl",
            "M:Game.Impl.IFoo.Bar()",
            "M:Game.Impl..ctor(int)",
            "M:Game.Impl..cctor()",
            "M:Game.Impl.operator+(Impl,Impl)",
            "P:Game.Impl.this[int]",
            "T:Game.Kind",
            "F:Game.Kind.A",
            "F:Game.Kind.B",
        ] {
            assert!(
                a.contains(&expected.to_string()),
                "missing {expected}\n{a:#?}"
            );
        }
        assert_eq!(fs.usings, ["UnityEngine", "Game.Input"]);
        assert!(!fs.has_syntax_errors);
    }

    #[test]
    fn anchors_are_unique_within_a_file() {
        let fs = run(PLAYER, &["UNITY_EDITOR"]);
        let all: Vec<String> = fs.symbols.iter().map(Symbol::anchor).collect();
        let unique: HashSet<&String> = all.iter().collect();
        // _rb と _rb2 は同じ宣言から来るのでハッシュは同じだが、名前で区別される。
        assert_eq!(unique.len(), all.len());
    }

    #[test]
    fn signatures_attributes_lines_and_conditions() {
        let fs = run(PLAYER, &["UNITY_EDITOR"]);
        let get = |k: &str| fs.symbols.iter().find(|s| s.anchor_key() == k).unwrap();

        let ty = get("T:Game.PlayerController");
        assert_eq!(
            ty.signature,
            "public class PlayerController : MonoBehaviour"
        );
        assert_eq!(ty.attributes, ["[DisallowMultipleComponent]"]);
        assert_eq!(ty.visibility, Visibility::Public);
        assert_eq!(ty.depth, 0);

        let speed = get("F:Game.PlayerController._speed");
        assert_eq!(speed.signature, "private float _speed");
        assert_eq!(speed.attributes, ["[SerializeField]"]);
        assert_eq!((speed.start_line, speed.end_line), (9, 9));
        assert_eq!(speed.depth, 1);

        let mv = get("M:Game.PlayerController.Move(Vector2,float)");
        assert_eq!(mv.signature, "public void Move(Vector2 dir, float speed)");
        assert_eq!((mv.start_line, mv.end_line), (17, 20));
        assert_eq!(mv.hash.len(), 6);

        let gizmos = get("M:Game.PlayerController.DrawDebugGizmos()");
        assert_eq!(gizmos.condition.as_deref(), Some("#if UNITY_EDITOR"));
        assert_eq!(gizmos.visibility, Visibility::Private);

        assert_eq!(get("M:Game.IFoo.Bar()").visibility, Visibility::Public);
        assert_eq!(get("T:Game.Impl").visibility, Visibility::Internal);
        assert_eq!(
            get("T:Game.PlayerController.Nested").visibility,
            Visibility::Private
        );
    }

    #[test]
    fn inactive_branches_are_left_out() {
        let fs = run(PLAYER, &[]);
        assert!(!anchors(&fs).contains(&"M:Game.PlayerController.DrawDebugGizmos()".to_string()));
        assert_eq!(fs.inactive_branches, 1);
    }

    #[test]
    fn hash_ignores_line_endings_and_changes_with_body() {
        let lf = run(PLAYER, &[]);
        let crlf = run(&PLAYER.replace('\n', "\r\n"), &[]);
        let key = "M:Game.PlayerController.Awake()";
        let h = |fs: &FileSymbols| {
            fs.symbols
                .iter()
                .find(|s| s.anchor_key() == key)
                .unwrap()
                .hash
                .clone()
        };
        assert_eq!(h(&lf), h(&crlf));
        let edited = run(&PLAYER.replace("GetComponent<Rigidbody2D>()", "null"), &[]);
        assert_ne!(h(&lf), h(&edited));
        assert_ne!(lf.file_hash, crlf.file_hash);
    }

    #[test]
    fn file_scoped_namespace_and_generics() {
        let src = "namespace A.B;\npublic class Box<T> where T : class { public T Get<U>(Dictionary<string, U> map) => default; }\npublic delegate void Handler(int x);\n";
        let fs = run(src, &[]);
        let a = anchors(&fs);
        assert!(a.contains(&"T:A.B.Box<T>".to_string()), "{a:?}");
        assert!(
            a.contains(&"M:A.B.Box<T>.Get<U>(Dictionary<string,U>)".to_string()),
            "{a:?}"
        );
        assert!(a.contains(&"T:A.B.Handler(int)".to_string()), "{a:?}");
    }
}
