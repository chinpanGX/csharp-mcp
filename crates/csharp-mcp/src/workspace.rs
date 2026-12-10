//! ワークスペースの検出と、ファイルごとのプリプロセッサシンボル（仕様 2.1 / 3.1）。
//!
//! Unity が生成した `.csproj` から `<Compile Include>` と `<DefineConstants>` だけを読み、
//! 「ファイル → 適用するシンボル」の対応を作る。MSBuild は使わない。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::paths;

/// 走査しないディレクトリ（仕様 3.3 の監視除外と同じ）。
pub const EXCLUDED_DIRS: &[&str] = &[
    "bin",
    "obj",
    ".git",
    "Library",
    "Temp",
    "Logs",
    "UserSettings",
    "Builds",
    ".vs",
    ".idea",
];

#[derive(Debug, Clone)]
pub struct Project {
    pub name: String,
    pub defines: Arc<HashSet<String>>,
    pub compile: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct Workspace {
    pub is_unity: bool,
    pub projects: Vec<Project>,
    /// 正規化したファイルパス → `projects` の添字。
    by_file: HashMap<String, usize>,
    /// どの csproj にも載っていないファイルに使うプロジェクト（`Assembly-CSharp` を優先）。
    default_project: Option<usize>,
    /// 起動時の注意（最初の応答の見出し行に出す）。
    pub warnings: Vec<String>,
}

impl Workspace {
    /// `root` を調べる。`solution` が指定されていれば、その `.csproj`（または `.sln` と同じフォルダの `.csproj` 群）を使う。
    pub fn load(root: &Path, solution: Option<&Path>) -> Self {
        let is_unity = root.join("Assets").is_dir()
            && root
                .join("ProjectSettings")
                .join("ProjectVersion.txt")
                .is_file();
        let mut ws = Workspace {
            is_unity,
            ..Default::default()
        };

        let csprojs: Vec<PathBuf> = match solution {
            Some(s)
                if s.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("csproj")) =>
            {
                vec![root.join(s)]
            }
            Some(s) => list_csproj(root.join(s).parent().unwrap_or(root)),
            None => {
                let mut found = list_csproj(root);
                if found.is_empty() {
                    // 非 Unity のレイアウト向けに、浅く探す。
                    found = find_csproj_recursive(root, 3);
                }
                found
            }
        };

        for path in csprojs {
            match parse_csproj(&path) {
                Ok(p) => ws.projects.push(p),
                Err(e) => ws.warnings.push(format!(
                    "failed to read {}: {e}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )),
            }
        }

        if ws.projects.is_empty() {
            ws.warnings.push(if is_unity {
                "no .csproj found; open Unity and use Preferences > External Tools > Regenerate project files. Preprocessor symbols are unknown, so #if branches are treated as inactive".to_string()
            } else {
                "no .csproj found; preprocessor symbols are unknown".to_string()
            });
        }

        for (i, p) in ws.projects.iter().enumerate() {
            for f in &p.compile {
                ws.by_file.entry(file_key(f)).or_insert(i);
            }
        }
        ws.default_project = ws
            .projects
            .iter()
            .position(|p| p.name.eq_ignore_ascii_case("Assembly-CSharp"))
            .or(if ws.projects.is_empty() {
                None
            } else {
                Some(0)
            });
        ws
    }

    /// このファイルに適用するシンボル。
    pub fn defines_for(&self, file: &Path) -> Arc<HashSet<String>> {
        self.by_file
            .get(&file_key(file))
            .or(self.default_project.as_ref())
            .map(|&i| self.projects[i].defines.clone())
            .unwrap_or_default()
    }
}

/// 大文字小文字を区別しない OS ではキーを小文字にそろえる。
fn file_key(path: &Path) -> String {
    let s = paths::normalize(path).to_string_lossy().replace('\\', "/");
    if cfg!(any(windows, target_os = "macos")) {
        s.to_lowercase()
    } else {
        s
    }
}

fn list_csproj(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("csproj"))
        })
        .collect();
    v.sort();
    v
}

fn find_csproj_recursive(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut out = list_csproj(dir);
    if depth == 0 {
        return out;
    }
    let mut subdirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| !EXCLUDED_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
        .map(|e| e.path())
        .collect();
    subdirs.sort();
    for d in subdirs {
        out.extend(find_csproj_recursive(&d, depth - 1));
    }
    out
}

/// `.csproj` から `<Compile Include>` と `<DefineConstants>` を読む。
/// 複数の PropertyGroup にある DefineConstants は、Condition を見ずにすべてまとめる。
pub fn parse_csproj(path: &Path) -> Result<Project, String> {
    let xml = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut reader = Reader::from_str(&xml);
    let mut defines = HashSet::new();
    let mut compile = Vec::new();
    let mut in_define = false;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "DefineConstants" => in_define = true,
            Ok(Event::End(e)) if e.local_name().as_ref() == "DefineConstants" => in_define = false,
            Ok(Event::Text(t)) if in_define => {
                let text = t.xml10_content();
                for sym in text.split(';').map(str::trim) {
                    if !sym.is_empty() && !sym.starts_with("$(") {
                        defines.insert(sym.to_string());
                    }
                }
            }
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) if e.local_name().as_ref() == "Compile" => {
                for a in e.attributes().flatten() {
                    if a.key.local_name().as_ref() == "Include" {
                        let v = a
                            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                            .map_err(|e| e.to_string())?;
                        let rel = v.replace('\\', std::path::MAIN_SEPARATOR_STR);
                        compile.push(paths::normalize(&dir.join(rel)));
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
    }

    Ok(Project {
        name: path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        defines: Arc::new(defines),
        compile,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const OLD_STYLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="4.0" DefaultTargets="Build" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <PropertyGroup>
    <LangVersion>9.0</LangVersion>
  </PropertyGroup>
  <PropertyGroup Condition=" '$(Configuration)|$(Platform)' == 'Debug|AnyCPU' ">
    <DefineConstants>UNITY_6000_0_OR_NEWER;UNITY_EDITOR;DEBUG;$(DefineConstants)</DefineConstants>
  </PropertyGroup>
  <ItemGroup>
    <Compile Include="Assets\Scripts\Player.cs" />
    <Compile Include="Assets\Scripts\Enemy.cs" />
  </ItemGroup>
</Project>
"#;

    fn unity_root() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("Assets/Scripts")).unwrap();
        fs::create_dir_all(d.path().join("ProjectSettings")).unwrap();
        fs::write(
            d.path().join("ProjectSettings/ProjectVersion.txt"),
            "m_EditorVersion: 6000.0.0f1",
        )
        .unwrap();
        d
    }

    #[test]
    fn reads_defines_and_compile_items() {
        let d = unity_root();
        fs::write(d.path().join("Assembly-CSharp.csproj"), OLD_STYLE).unwrap();
        let ws = Workspace::load(d.path(), None);
        assert!(ws.is_unity);
        assert_eq!(ws.projects.len(), 1);
        let p = &ws.projects[0];
        assert!(p.defines.contains("UNITY_EDITOR"));
        assert!(p.defines.contains("DEBUG"));
        assert!(!p.defines.iter().any(|s| s.starts_with("$(")));
        assert_eq!(p.compile.len(), 2);
        let defs = ws.defines_for(&d.path().join("Assets/Scripts/Player.cs"));
        assert!(defs.contains("UNITY_6000_0_OR_NEWER"));
        assert!(ws.warnings.is_empty());
    }

    #[test]
    fn files_in_other_projects_get_their_own_defines() {
        let d = unity_root();
        fs::write(d.path().join("Assembly-CSharp.csproj"), OLD_STYLE).unwrap();
        let editor = OLD_STYLE
            .replace("UNITY_EDITOR;DEBUG", "UNITY_EDITOR;EDITOR_ONLY")
            .replace("Assets\\Scripts\\Player.cs", "Assets\\Editor\\Tool.cs");
        fs::write(d.path().join("Game.Editor.csproj"), editor).unwrap();
        let ws = Workspace::load(d.path(), None);
        assert!(
            ws.defines_for(&d.path().join("Assets/Editor/Tool.cs"))
                .contains("EDITOR_ONLY")
        );
        // どこにも載っていないファイルは Assembly-CSharp のシンボルを使う
        assert!(
            ws.defines_for(&d.path().join("Assets/New.cs"))
                .contains("DEBUG")
        );
    }

    #[test]
    fn warns_when_no_csproj() {
        let d = unity_root();
        let ws = Workspace::load(d.path(), None);
        assert!(ws.projects.is_empty());
        assert_eq!(ws.warnings.len(), 1);
        assert!(ws.defines_for(&d.path().join("Assets/A.cs")).is_empty());
    }
}
