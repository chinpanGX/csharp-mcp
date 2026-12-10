//! Phase 0 検証ツール: C# コーパスを tree-sitter-c-sharp でパースし、
//! `ERROR` / `MISSING` ノードの発生状況と速度を集計する。
//!
//! 使い方: `cargo run --release -p parse-survey -- <dir> [--raw] [--define SYM]...`
//! 既定では UNITY_EDITOR と UNITY_*_OR_NEWER を有効とみなして無効分岐を塗りつぶす。

use std::collections::HashSet;
use std::time::Instant;
use tree_sitter::Node;

#[derive(Default)]
struct Stats {
    files: usize,
    bytes: usize,
    files_with_error: usize,
    error_nodes: usize,
    member_level_errors: usize,
    max_ms: f64,
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut root = None;
    let mut raw = false;
    let mut extra = HashSet::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--raw" => raw = true,
            "--define" => {
                extra.insert(args.next().expect("--define needs a symbol"));
            }
            _ => root = Some(a),
        }
    }
    let root = root.expect("usage: parse-survey <dir> [--raw] [--define SYM]...");

    let mut parser = csharp_mcp_syntax::new_parser();
    let mut st = Stats::default();
    let mut samples = Vec::new();
    let started = Instant::now();

    for entry in walkdir::WalkDir::new(&root)
        .into_iter()
        .filter_map(Result::ok)
    {
        if entry.path().extension().is_none_or(|x| x != "cs") {
            continue;
        }
        let src = std::fs::read(entry.path()).expect("read file");
        let defines = unity_like_defines(&src, &extra);
        let t = Instant::now();
        let tree = if raw {
            parser.parse(&src, None).expect("parse")
        } else {
            csharp_mcp_syntax::parse(&mut parser, &src, &defines).0
        };
        st.max_ms = st.max_ms.max(t.elapsed().as_secs_f64() * 1000.0);
        st.files += 1;
        st.bytes += src.len();
        if tree.root_node().has_error() {
            st.files_with_error += 1;
            let rel = entry
                .path()
                .strip_prefix(&root)
                .unwrap_or(entry.path())
                .display()
                .to_string();
            collect_errors(tree.root_node(), &src, &rel, &mut st, &mut samples);
        }
    }

    let secs = started.elapsed().as_secs_f64();
    println!("root={root} mode={}", if raw { "raw" } else { "masked" });
    println!(
        "files={} size={:.1}MB total={:.2}s ({:.1}MB/s) max_file={:.1}ms",
        st.files,
        st.bytes as f64 / 1e6,
        secs,
        st.bytes as f64 / 1e6 / secs,
        st.max_ms
    );
    println!(
        "files_with_error={} ({:.2}%) error_nodes={} outside_member_bodies={}",
        st.files_with_error,
        100.0 * st.files_with_error as f64 / st.files.max(1) as f64,
        st.error_nodes,
        st.member_level_errors
    );
    for s in samples.iter().take(30) {
        println!("  {s}");
    }
}

/// ファイル中に現れる UNITY_* / *_OR_NEWER 系シンボルのうち、典型的なエディタ環境で真になるものを有効にする。
fn unity_like_defines(src: &[u8], extra: &HashSet<String>) -> HashSet<String> {
    let text = String::from_utf8_lossy(src);
    let mut d: HashSet<String> = extra.clone();
    d.insert("UNITY_EDITOR".into());
    for word in text.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if word.starts_with("UNITY_") && word.ends_with("_OR_NEWER") {
            d.insert(word.to_string());
        }
    }
    d
}

fn collect_errors(node: Node, src: &[u8], path: &str, st: &mut Stats, samples: &mut Vec<String>) {
    if node.is_error() || node.is_missing() {
        st.error_nodes += 1;
        if !inside_member_body(node) {
            st.member_level_errors += 1;
        }
        if samples.len() < 30 {
            let text: String = node
                .utf8_text(src)
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(60)
                .collect();
            let kind = if node.is_error() { "ERROR" } else { "MISSING" };
            samples.push(format!(
                "{path}:{} {kind} | {text}",
                node.start_position().row + 1
            ));
        }
        if node.is_error() {
            return;
        }
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_errors(child, src, path, st, samples);
    }
}

/// エラーがメソッド本体などの内側にあるか（＝アウトライン抽出には影響しにくいか）。
fn inside_member_body(mut node: Node) -> bool {
    while let Some(parent) = node.parent() {
        match parent.kind() {
            "block" | "arrow_expression_clause" | "accessor_list" => return true,
            "declaration_list" | "compilation_unit" | "enum_member_declaration_list" => {
                return false;
            }
            _ => node = parent,
        }
    }
    false
}
