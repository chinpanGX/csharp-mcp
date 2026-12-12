//! ワークスペースの検出と、ファイルごとのプリプロセッサシンボル（仕様 2.1 / 3.1）。
//!
//! Unity が生成した `.csproj` から `<Compile Include>` と `<DefineConstants>` だけを読み、
//! 「ファイル → 適用するシンボル」の対応を作る。MSBuild は使わない。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::format::header;
use crate::{dotnet, paths};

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
    /// csproj がないときに使うシンボル。
    fallback: Arc<HashSet<String>>,
    /// 起動時の注意（最初の応答の見出し行に出す）。
    pub warnings: Vec<String>,
    /// .NET: ワーカーに渡す入口(絶対パス)。Unity では空。
    pub entries: Vec<PathBuf>,
    /// .NET: 入口の決め方の見出し行。
    pub entry_headers: Vec<String>,
    /// .NET: `#if` のシンボルを csproj から推測している。
    pub symbols_guessed: bool,
    /// .NET: csproj のフォルダ(`file_key`)と `projects` の添字。深いものが先。
    project_dirs: Vec<(String, usize)>,
    /// シンボルとファイルの対応の世代。変わったら、キャッシュのファイルを解析し直す。
    pub generation: u64,
    /// .NET: ワーカーから届いた `projects` から作った対応。届くまでは None(推測)。
    confirmed: Option<Confirmed>,
    root: PathBuf,
}

/// シンボルと、ターゲットが複数の csproj なら最初のターゲット。
type Symbols = (Arc<HashSet<String>>, Option<String>);

/// `projects` から作った、ファイルとシンボルの対応。
#[derive(Debug, Clone, Default, PartialEq)]
struct Confirmed {
    /// `file_key` → シンボルと、ターゲットが複数の csproj なら最初のターゲット。
    by_file: HashMap<String, Symbols>,
    /// 読み込んだときに csproj のフォルダの下にあったのに、どのプロジェクトにも入っていないファイル(`Compile Remove` など)。
    removed: HashSet<String>,
    /// csproj のフォルダ(深い順)と、その最初のターゲットのシンボル。あとで足されたファイルに使う。
    folders: Vec<(String, Symbols)>,
}

impl Confirmed {
    fn folder_of(&self, key: &str) -> Option<&Symbols> {
        self.folders
            .iter()
            .find(|(dir, _)| is_under(key, dir))
            .map(|(_, s)| s)
    }

    /// シンボルと最初のターゲット。どのプロジェクトにもないファイルは None。
    fn lookup(&self, key: &str) -> Option<(&Arc<HashSet<String>>, &Option<String>)> {
        if let Some((d, t)) = self.by_file.get(key) {
            return Some((d, t));
        }
        if self.removed.contains(key) {
            return None;
        }
        self.folder_of(key).map(|(d, t)| (d, t))
    }
}

/// `key`(`file_key`)が `dir` の下か。
fn is_under(key: &str, dir: &str) -> bool {
    key.len() > dir.len() && key.starts_with(dir) && key.as_bytes()[dir.len()] == b'/'
}

/// `Assets/` と `ProjectSettings/ProjectVersion.txt` があれば Unity のプロジェクト。
pub fn is_unity_root(root: &Path) -> bool {
    root.join("Assets").is_dir()
        && root
            .join("ProjectSettings")
            .join("ProjectVersion.txt")
            .is_file()
}

/// 走査しないフォルダの名前か。Unity は今までどおり、.NET は bin、obj、node_modules と `.` で始まる名前。
pub fn is_excluded_dir(unity: bool, name: &str) -> bool {
    if unity {
        // 末尾が `~` のフォルダ（`Samples~` など）は Unity がコンパイルしない。
        name.starts_with('.') || name.ends_with('~') || EXCLUDED_DIRS.contains(&name)
    } else {
        dotnet::is_excluded_dir(name)
    }
}

impl Workspace {
    /// `root` を調べる。`solution` が指定されていれば、その `.csproj`（または `.sln` と同じフォルダの `.csproj` 群）を使う。
    pub fn load(root: &Path, solution: Option<&Path>) -> Self {
        let is_unity = is_unity_root(root);
        if !is_unity {
            return Self::load_dotnet(root, solution);
        }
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
            if is_unity {
                let version = read_editor_version(root);
                let defines = editor_defines(version.as_deref());
                ws.warnings.push(format!(
                    "no .csproj found; assuming UNITY_EDITOR and version symbols for Unity {}. For exact symbols, open Unity and use Preferences > External Tools > Regenerate project files",
                    version.as_deref().unwrap_or("(unknown version)")
                ));
                ws.fallback = Arc::new(defines);
            } else {
                ws.warnings
                    .push("no .csproj found; preprocessor symbols are unknown".to_string());
            }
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

    /// .NET: 入口を決め、csproj ごとにシンボルを推測する。ファイルは、いちばん深い csproj のフォルダのプロジェクトのもの。
    fn load_dotnet(root: &Path, solution: Option<&Path>) -> Self {
        let entries = dotnet::find_entries(root, solution);
        let mut ws = Workspace {
            root: root.to_path_buf(),
            entries: entries.paths,
            entry_headers: entries.headers,
            warnings: entries.warnings,
            symbols_guessed: true,
            ..Default::default()
        };
        for csproj in &entries.csprojs {
            let name = csproj
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            match dotnet::guess_defines(csproj) {
                Ok(defines) => {
                    ws.project_dirs
                        .push((file_key(csproj.parent().unwrap_or(root)), ws.projects.len()));
                    ws.projects.push(Project {
                        name,
                        defines: Arc::new(defines),
                        compile: Vec::new(),
                    });
                }
                Err(e) => ws
                    .warnings
                    .push(format!("failed to read {name}.csproj: {e}")),
            }
        }
        if ws.projects.is_empty() && ws.warnings.is_empty() {
            ws.warnings
                .push("no .csproj found; preprocessor symbols are unknown".to_string());
        }
        // 祖先のフォルダは子より短いので、長い順に並べれば最初に当たったものがいちばん深い(同じフォルダは入口の順)
        ws.project_dirs
            .sort_by_key(|(dir, _)| std::cmp::Reverse(dir.len()));
        ws
    }

    /// ワーカーから届いた `projects` で、推測を置き換えた Workspace。`sources` は今ある .cs(外されたファイルを見分ける)。
    pub fn with_projects(
        &self,
        root: &Path,
        projects: &[crate::worker::WorkerProject],
        sources: &[PathBuf],
    ) -> Workspace {
        let path_of = |p: &str| {
            let path = Path::new(p);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                root.join(p)
            }
        };
        // csproj ごとにまとめ、ターゲットを csproj に書かれた順に並べる
        let mut groups: Vec<(&str, Vec<&crate::worker::WorkerProject>)> = Vec::new();
        for p in projects {
            let key = p.csproj.as_deref().unwrap_or(&p.name);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, g)) => g.push(p),
                None => groups.push((key, vec![p])),
            }
        }
        let mut c = Confirmed::default();
        // ファイルを最初に入れた csproj(groups の添字)と、各 csproj の最初のプロジェクトの名前
        let mut owner: HashMap<String, usize> = HashMap::new();
        for (_, g) in &mut groups {
            g.sort_by_key(|p| p.target_order);
        }
        let first_name: Vec<String> = groups
            .iter()
            .map(|(_, g)| g[0].target.clone().unwrap_or_else(|| g[0].name.clone()))
            .collect();
        for (group, (_, g)) in groups.iter().enumerate() {
            let several = g.len() > 1;
            let mut first = None;
            for p in g.iter() {
                let defines: Arc<HashSet<String>> = Arc::new(p.symbols.iter().cloned().collect());
                let target = several.then(|| p.target.clone().unwrap_or_else(|| p.name.clone()));
                for d in &p.documents {
                    match c.by_file.entry(file_key(&path_of(d))) {
                        std::collections::hash_map::Entry::Vacant(v) => {
                            v.insert((defines.clone(), target.clone()));
                            owner.insert(file_key(&path_of(d)), group);
                        }
                        // 別の csproj にも入るファイル(リンクしたファイル)は、最初の csproj で評価したと知らせる
                        std::collections::hash_map::Entry::Occupied(mut o)
                            if owner.get(o.key()) != Some(&group) && o.get().1.is_none() =>
                        {
                            o.get_mut().1 = Some(first_name[owner[o.key()]].clone());
                        }
                        std::collections::hash_map::Entry::Occupied(_) => {}
                    }
                }
                first.get_or_insert((defines, target));
            }
            if let (Some(csproj), Some((defines, target))) = (&g[0].csproj, first)
                && let Some(dir) = path_of(csproj).parent()
            {
                c.folders.push((file_key(dir), (defines, target)));
            }
        }
        c.folders
            .sort_by_key(|(dir, _)| std::cmp::Reverse(dir.len()));
        for s in sources {
            let key = file_key(s);
            if !c.by_file.contains_key(&key) && c.folder_of(&key).is_some() {
                c.removed.insert(key);
            }
        }
        let mut ws = self.clone();
        ws.symbols_guessed = false;
        if self.confirmed.as_ref() != Some(&c) {
            ws.generation = self.generation + 1;
        }
        ws.confirmed = Some(c);
        ws
    }

    /// .NET で、`#if` のあるファイル(`display` はルートからの相対)に付ける見出し行:
    /// 推測したシンボルで評価した、最初のターゲットで評価した、どのプロジェクトにもないのでシンボルなしで評価した。
    pub fn note_for(&self, display: &str) -> Option<String> {
        if self.is_unity {
            return None;
        }
        let Some(c) = &self.confirmed else {
            return Some(header(
                "WARN",
                "SYMBOLS_GUESSED",
                &[(
                    "note",
                    "#if was evaluated with symbols guessed from the .csproj files (first target, DefineConstants, DEBUG, TRACE); Directory.Build.props and conditions are not read, and files outside every .csproj folder get no symbols".to_string(),
                )],
            ));
        };
        match c.lookup(&file_key(&self.root.join(display))) {
            Some((_, Some(target))) => Some(header(
                "NOTE",
                "FIRST_TARGET",
                &[
                    ("target", target.clone()),
                    (
                        "note",
                        "#if was evaluated for the first target of the project; other targets may differ".to_string(),
                    ),
                ],
            )),
            Some((_, None)) => None,
            None => Some(header(
                "NOTE",
                "NOT_IN_PROJECT",
                &[
                    ("path", display.to_string()),
                    (
                        "note",
                        "no loaded project compiles this file; #if was evaluated without symbols".to_string(),
                    ),
                ],
            )),
        }
    }

    /// このファイルに適用するシンボル。
    pub fn defines_for(&self, file: &Path) -> Arc<HashSet<String>> {
        if let Some(c) = &self.confirmed {
            return c
                .lookup(&file_key(file))
                .map(|(d, _)| d.clone())
                .unwrap_or_else(|| self.fallback.clone());
        }
        if !self.is_unity {
            let key = file_key(file);
            return self
                .project_dirs
                .iter()
                .find(|(dir, _)| is_under(&key, dir))
                .map(|&(_, i)| self.projects[i].defines.clone())
                .unwrap_or_else(|| self.fallback.clone());
        }
        self.by_file
            .get(&file_key(file))
            .or(self.default_project.as_ref())
            .map(|&i| self.projects[i].defines.clone())
            .unwrap_or_else(|| self.fallback.clone())
    }
}

/// `ProjectSettings/ProjectVersion.txt` の `m_EditorVersion`（例: `2022.3.10f1`）。
fn read_editor_version(root: &Path) -> Option<String> {
    let text =
        std::fs::read_to_string(root.join("ProjectSettings").join("ProjectVersion.txt")).ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("m_EditorVersion:"))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// csproj がない Unity プロジェクト向けの推定シンボル。
/// エディター上の解析なので `UNITY_EDITOR` を立て、バージョンの `UNITY_X_Y_OR_NEWER` 群を作る。
fn editor_defines(version: Option<&str>) -> HashSet<String> {
    let mut d: HashSet<String> = ["UNITY_EDITOR", "DEBUG", "TRACE"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let mut parts = version.unwrap_or("").split('.');
    let major: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    if major == 0 {
        return d;
    }
    for m in 3..=6 {
        d.insert(format!("UNITY_5_{m}_OR_NEWER"));
    }
    // 年号のバージョン（2017〜2023）は各年 1〜4 まで。Unity 6 以降は 6000 以上。
    for year in 2017..=2023u32.min(major) {
        let last = if year == major { minor } else { 4 };
        for m in 1..=last {
            d.insert(format!("UNITY_{year}_{m}_OR_NEWER"));
        }
        d.insert(format!("UNITY_{year}_1_OR_NEWER"));
    }
    if major >= 6000 {
        for m in 0..=minor {
            d.insert(format!("UNITY_{major}_{m}_OR_NEWER"));
        }
    }
    d.insert(format!("UNITY_{major}"));
    d.insert(format!("UNITY_{major}_{minor}"));
    d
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
    use crate::worker::WorkerProject;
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
    fn falls_back_to_editor_symbols_without_csproj() {
        let d = unity_root();
        let ws = Workspace::load(d.path(), None);
        assert!(ws.projects.is_empty());
        assert_eq!(ws.warnings.len(), 1);
        assert!(ws.warnings[0].contains("6000.0.0f1"), "{:?}", ws.warnings);
        let defs = ws.defines_for(&d.path().join("Assets/A.cs"));
        for s in [
            "UNITY_EDITOR",
            "UNITY_2021_3_OR_NEWER",
            "UNITY_2023_2_OR_NEWER",
            "UNITY_6000_0_OR_NEWER",
        ] {
            assert!(defs.contains(s), "{s}");
        }
        assert!(!defs.contains("UNITY_6000_1_OR_NEWER"));
    }

    #[test]
    fn editor_defines_for_year_versions() {
        let d = editor_defines(Some("2022.3.10f1"));
        assert!(d.contains("UNITY_2022_3_OR_NEWER"));
        assert!(d.contains("UNITY_2019_4_OR_NEWER"));
        assert!(!d.contains("UNITY_2023_1_OR_NEWER"));
        assert!(d.contains("UNITY_2022_3"));
        assert_eq!(editor_defines(None).len(), 3);
    }

    #[test]
    fn dotnet_files_use_the_guess_of_the_deepest_csproj_folder() {
        let d = tempfile::tempdir().unwrap();
        let sdk = |tfm: &str, define: &str| {
            format!(
                r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>{tfm}</TargetFramework><DefineConstants>{define}</DefineConstants></PropertyGroup></Project>"#
            )
        };
        fs::create_dir_all(d.path().join("src/Outer/Inner")).unwrap();
        fs::write(
            d.path().join("src/Outer/Outer.csproj"),
            sdk("net8.0", "OUTER"),
        )
        .unwrap();
        fs::write(
            d.path().join("src/Outer/Inner/Inner.csproj"),
            sdk("net10.0", "INNER"),
        )
        .unwrap();
        fs::write(
            d.path().join("All.slnx"),
            r#"<Solution><Project Path="src/Outer/Outer.csproj" /><Project Path="src/Outer/Inner/Inner.csproj" /></Solution>"#,
        )
        .unwrap();
        let ws = Workspace::load(d.path(), None);
        assert!(!ws.is_unity);
        assert!(ws.symbols_guessed);
        assert_eq!(ws.entries, vec![d.path().join("All.slnx")]);
        let outer = ws.defines_for(&d.path().join("src/Outer/A.cs"));
        assert!(outer.contains("OUTER") && outer.contains("NET8_0") && outer.contains("DEBUG"));
        let inner = ws.defines_for(&d.path().join("src/Outer/Inner/Sub/B.cs"));
        assert!(inner.contains("INNER") && inner.contains("NET10_0") && !inner.contains("OUTER"));
        // どの csproj のフォルダにも入らないファイルはシンボルなし
        assert!(ws.defines_for(&d.path().join("tools/C.cs")).is_empty());
    }

    fn project(
        name: &str,
        csproj: &str,
        target: Option<&str>,
        order: u32,
        symbols: &[&str],
        documents: &[&str],
    ) -> WorkerProject {
        WorkerProject {
            name: name.to_string(),
            csproj: Some(csproj.to_string()),
            target: target.map(str::to_string),
            target_order: order,
            symbols: symbols.iter().map(|s| s.to_string()).collect(),
            documents: documents.iter().map(|s| s.to_string()).collect(),
            assets: None,
        }
    }

    #[test]
    fn projects_replace_the_guess_and_bump_the_generation_only_when_the_mapping_changes() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        fs::create_dir_all(root.join("Lib/Removed")).unwrap();
        fs::write(
            root.join("Lib/Lib.csproj"),
            r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFrameworks>net8.0;net10.0</TargetFrameworks></PropertyGroup></Project>"#,
        )
        .unwrap();
        fs::write(root.join("Lib/A.cs"), "").unwrap();
        fs::write(root.join("Lib/Removed/R.cs"), "").unwrap();
        fs::create_dir_all(root.join("Shared")).unwrap();
        let ws = Workspace::load(root, None);
        assert!(ws.symbols_guessed);
        let g0 = ws.generation;
        // 最初のターゲットが net10.0 でも、targetOrder 0 の net8.0 を使う(並びは csproj に書いた順)
        let projects = vec![
            project(
                "Lib(net10.0)",
                "Lib/Lib.csproj",
                Some("net10.0"),
                1,
                &["NET10_0", "FROM_PROPS"],
                &["Lib/A.cs"],
            ),
            project(
                "Lib(net8.0)",
                "Lib/Lib.csproj",
                Some("net8.0"),
                0,
                &["NET8_0", "FROM_PROPS"],
                &["Lib/A.cs"],
            ),
            // Shared/S.cs は 2 つの csproj に入る(リンクしたファイル)
            project(
                "Tool",
                "Tool/Tool.csproj",
                None,
                0,
                &["TOOL"],
                &["Shared/S.cs", "Tool/T.cs"],
            ),
            project(
                "Other",
                "Other2/Other2.csproj",
                None,
                0,
                &["O"],
                &["Shared/S.cs"],
            ),
        ];
        let sources = vec![root.join("Lib/A.cs"), root.join("Lib/Removed/R.cs")];
        let ws = ws.with_projects(root, &projects, &sources);
        assert!(!ws.symbols_guessed);
        assert_ne!(ws.generation, g0);
        let a = ws.defines_for(&root.join("Lib/A.cs"));
        assert!(a.contains("NET8_0") && a.contains("FROM_PROPS") && !a.contains("NET10_0"));
        assert!(
            ws.note_for("Lib/A.cs")
                .unwrap()
                .starts_with("[NOTE:FIRST_TARGET target=net8.0")
        );
        // 読み込んだときにあったのにプロジェクトにないファイルは、外されたもの(Compile Remove)
        assert!(ws.defines_for(&root.join("Lib/Removed/R.cs")).is_empty());
        assert!(
            ws.note_for("Lib/Removed/R.cs")
                .unwrap()
                .starts_with("[NOTE:NOT_IN_PROJECT")
        );
        // 別の csproj にも入るファイルは、最初の csproj で評価したと知らせる
        assert!(ws.defines_for(&root.join("Shared/S.cs")).contains("TOOL"));
        assert!(
            ws.note_for("Shared/S.cs")
                .unwrap()
                .starts_with("[NOTE:FIRST_TARGET target=Tool")
        );
        assert_eq!(ws.note_for("Tool/T.cs"), None);
        // あとで足されたファイルは、csproj のフォルダの規則で
        assert!(ws.defines_for(&root.join("Lib/New.cs")).contains("NET8_0"));
        assert!(
            ws.note_for("Lib/New.cs")
                .unwrap()
                .starts_with("[NOTE:FIRST_TARGET")
        );
        // どの csproj のフォルダにも入らない
        assert!(ws.defines_for(&root.join("Other/O.cs")).is_empty());
        assert!(
            ws.note_for("Other/O.cs")
                .unwrap()
                .starts_with("[NOTE:NOT_IN_PROJECT")
        );
        // 同じ対応なら世代は上げない(読み直しのたびに全ファイルを解析し直さない)
        let g1 = ws.generation;
        let again = ws.with_projects(root, &projects, &sources);
        assert_eq!(again.generation, g1);
        let mut changed = projects.clone();
        changed[1].symbols.push("NEW_FLAG".to_string());
        assert_ne!(again.with_projects(root, &changed, &sources).generation, g1);
    }

    #[test]
    fn single_target_projects_have_no_first_target_note() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let ws = Workspace::load(root, None).with_projects(
            root,
            &[project(
                "App",
                "App/App.csproj",
                None,
                0,
                &["NET10_0"],
                &["App/P.cs"],
            )],
            &[root.join("App/P.cs")],
        );
        assert!(ws.defines_for(&root.join("App/P.cs")).contains("NET10_0"));
        assert_eq!(ws.note_for("App/P.cs"), None);
    }

    #[test]
    fn unity_is_not_guessed_and_has_no_entries() {
        let d = unity_root();
        fs::write(d.path().join("Assembly-CSharp.csproj"), OLD_STYLE).unwrap();
        let ws = Workspace::load(d.path(), None);
        assert!(!ws.symbols_guessed);
        assert!(ws.entries.is_empty() && ws.entry_headers.is_empty());
    }

    #[test]
    fn non_unity_without_csproj_has_no_symbols() {
        let d = tempfile::tempdir().unwrap();
        let ws = Workspace::load(d.path(), None);
        assert!(ws.defines_for(&d.path().join("A.cs")).is_empty());
    }
}
