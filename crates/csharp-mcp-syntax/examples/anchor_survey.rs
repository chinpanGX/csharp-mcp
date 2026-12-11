//! コーパス全体でシンボルを抽出し、同じファイル内でアンカー ID が重複しないかを確認する。
//! 使い方: cargo run --release -p csharp-mcp-syntax --example anchor_survey -- <dir>
use std::collections::{HashMap, HashSet};
fn main() {
    let root = std::env::args().nth(1).unwrap();
    let mut p = csharp_mcp_syntax::new_parser();
    let defs: HashSet<String> = ["UNITY_EDITOR".to_string()].into();
    let (mut files, mut syms, mut dup_files) = (0, 0, 0);
    let t = std::time::Instant::now();
    for e in walkdir::WalkDir::new(&root)
        .into_iter()
        .filter_map(Result::ok)
    {
        if e.path().extension().is_none_or(|x| x != "cs") {
            continue;
        }
        let src = std::fs::read(e.path()).unwrap();
        let fs = csharp_mcp_syntax::symbols::extract(&mut p, &src, &defs);
        files += 1;
        syms += fs.symbols.len();
        let mut seen: HashMap<String, usize> = HashMap::new();
        for s in &fs.symbols {
            *seen.entry(s.anchor()).or_default() += 1;
        }
        let dups: Vec<_> = seen.iter().filter(|(_, c)| **c > 1).collect();
        if !dups.is_empty() {
            dup_files += 1;
            if dup_files <= 5 {
                println!(
                    "dup in {}: {:?}",
                    e.path().display(),
                    dups.iter().take(3).collect::<Vec<_>>()
                );
            }
        }
    }
    println!(
        "files={files} symbols={syms} files_with_duplicate_anchors={dup_files} {:.1}s",
        t.elapsed().as_secs_f64()
    );
}
