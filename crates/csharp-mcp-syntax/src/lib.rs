//! csharp-mcp の第1層（構文解析層）。
//!
//! - [`preprocessor`]: `#if` 分岐の評価と無効分岐の塗りつぶし
//! - [`parse`]: tree-sitter-c-sharp によるパース

pub mod preprocessor;
pub mod symbols;

use std::collections::HashSet;

/// C# 文法を設定済みの tree-sitter パーサーを作る。
pub fn new_parser() -> tree_sitter::Parser {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
        .expect("tree-sitter-c-sharp grammar is incompatible with the tree-sitter runtime");
    parser
}

/// 無効分岐を塗りつぶしてからパースする。戻り値の木のオフセットは元ソースと一致する。
pub fn parse(
    parser: &mut tree_sitter::Parser,
    source: &[u8],
    defines: &HashSet<String>,
) -> (tree_sitter::Tree, preprocessor::Masked) {
    let masked = preprocessor::mask_inactive(source, defines);
    let tree = parser
        .parse(&masked.source, None)
        .expect("parser has a language and no timeout");
    (tree, masked)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_that_splits_an_expression_parses_cleanly_after_masking() {
        // UniTask の PlayerLoopHelper.cs と同じ形: #if が enum 値の途中を分断する。
        let src = b"enum T {\n  A = 1,\n  B = A\n#if X\n  | C\n#endif\n  ,\n  C = 4,\n}\n";
        let mut p = new_parser();
        let raw = p.parse(src, None).unwrap();
        assert!(raw.root_node().has_error(), "raw parse is expected to fail");

        let (tree, _) = parse(&mut p, src, &HashSet::new());
        assert!(!tree.root_node().has_error());
    }
}
