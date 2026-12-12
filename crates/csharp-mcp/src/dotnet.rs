//! .NET のプロジェクト(Unity でないルート)向けの、入口の決め方と `#if` のシンボルの推測(`docs/dotnet-plan.md`)。
//!
//! ワーカーから `projects` が届くまでは、SDK 形式の csproj から推測する。`Directory.Build.props` や条件は見ないので、外れることがある。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use quick_xml::Reader;
use quick_xml::events::Event;

use crate::format::header;
use crate::paths;

/// 走査しないフォルダ(`.` で始まる名前も)。Unity 用の名前(Library、Temp など)は入れない。ワーカーと同じく大文字小文字を区別する。
const EXCLUDED_DIRS: &[&str] = &["bin", "obj", "node_modules"];

/// .NET で走査・書き込みをしないフォルダの名前か。
pub fn is_excluded_dir(name: &str) -> bool {
    name.starts_with('.') || EXCLUDED_DIRS.contains(&name)
}

/// 入口(ワーカーに渡すもの)と、シンボルの推測に使う csproj。
#[derive(Debug, Default)]
pub struct Entries {
    /// ソリューション 1 つ、または csproj のいくつか(絶対パス)。
    pub paths: Vec<PathBuf>,
    /// シンボルの推測に使う csproj(絶対パス、入口の順)。
    pub csprojs: Vec<PathBuf>,
    /// 入口の決め方の見出し行(`find_references` には毎回、ほかの応答には最初の 1 回だけ付ける)。
    pub headers: Vec<String>,
    /// 起動時の注意。
    pub warnings: Vec<String>,
}

/// 入口を決める。`solution` は `--solution`(ルートからの相対)。
pub fn find_entries(root: &Path, solution: Option<&Path>) -> Entries {
    let mut e = Entries::default();
    let chosen = match solution {
        Some(s) => Some(paths::normalize(&root.join(s))),
        None => {
            let solutions = root_solutions(root);
            if solutions.len() > 1 {
                let others: Vec<String> = solutions[1..].iter().map(|p| file_name(p)).collect();
                e.headers.push(header(
                    "WARN",
                    "SOLUTION_CHOSEN",
                    &[
                        ("solution", file_name(&solutions[0])),
                        ("others", others.join(",")),
                        (
                            "note",
                            "several solutions in the root; projects only in the others are not loaded. Choose one with --solution".to_string(),
                        ),
                    ],
                ));
            }
            solutions.into_iter().next()
        }
    };
    match chosen {
        Some(path) if has_extension(&path, "csproj") => {
            e.csprojs = vec![path.clone()];
            e.paths = vec![path];
        }
        Some(path) => {
            match solution_projects(&path) {
                Ok(p) => e.csprojs = p,
                Err(err) => e
                    .warnings
                    .push(format!("failed to read {}: {err}", file_name(&path))),
            }
            e.paths = vec![path];
        }
        None => {
            find_csproj(root, &mut e.paths, &mut e.warnings);
            e.csprojs = e.paths.clone();
            if !e.paths.is_empty() {
                e.headers.push(header(
                    "NOTE",
                    "NO_SOLUTION",
                    &[
                        ("csproj", e.paths.len().to_string()),
                        (
                            "note",
                            "no .sln or .slnx in the root; every .csproj under it is used"
                                .to_string(),
                        ),
                    ],
                ));
            }
        }
    }
    e
}

/// ルート直下の `.sln` と `.slnx`(名前順)。同じ名前の `.sln` と `.slnx` が並んでいれば `.slnx` だけ。
fn root_solutions(root: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file() && (has_extension(p, "sln") || has_extension(p, "slnx")))
        .collect();
    // 名前(拡張子なし)を大文字小文字を区別せずに比べる。同じ名前なら .slnx が先
    let stem = |p: &PathBuf| p.with_extension("").to_string_lossy().to_lowercase();
    found.sort_by_key(|p| (stem(p), !has_extension(p, "slnx")));
    found.dedup_by(|later, first| stem(later) == stem(first));
    found
}

/// `dir` の下の全 csproj(深さの制限なし、名前順)。除外するフォルダと、中にある Unity のプロジェクトは飛ばす。
fn find_csproj(dir: &Path, out: &mut Vec<PathBuf>, warnings: &mut Vec<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    let mut subdirs = Vec::new();
    for e in entries {
        let Ok(ft) = e.file_type() else { continue };
        let path = e.path();
        if ft.is_dir() {
            if !is_excluded_dir(&e.file_name().to_string_lossy()) {
                subdirs.push(path);
            }
        } else if ft.is_file() && has_extension(&path, "csproj") {
            out.push(path);
        }
    }
    for d in subdirs {
        if crate::workspace::is_unity_root(&d) {
            warnings.push(format!(
                "{} looks like a Unity project; its .csproj files are not loaded. Open it as its own root",
                d.display()
            ));
        } else {
            find_csproj(&d, out, warnings);
        }
    }
}

fn has_extension(path: &Path, ext: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// ソリューションに書かれたパス(区切りは `\` のことがある)を、`dir` からの絶対パスにする。
fn join_written(dir: &Path, written: &str) -> PathBuf {
    paths::normalize(&dir.join(written.replace('\\', "/")))
}

/// `.sln`、`.slnx`、`.slnf` に載っている csproj(絶対パス、載っている順)。
pub fn solution_projects(path: &Path) -> Result<Vec<PathBuf>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let text = text.trim_start_matches('\u{feff}'); // Visual Studio は BOM を付けて保存する
    let dir = path.parent().unwrap_or(Path::new("."));
    let written: Vec<String> = if has_extension(path, "slnf") {
        let json: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let sln = json["solution"]["path"]
            .as_str()
            .ok_or("no solution.path in the .slnf")?;
        // .slnf のプロジェクトは、元のソリューションのフォルダからのパス
        let sln_dir = join_written(dir, sln)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        return Ok(json["solution"]["projects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.as_str())
            .filter(|p| p.to_ascii_lowercase().ends_with(".csproj"))
            .map(|p| join_written(&sln_dir, p))
            .collect());
    } else if has_extension(path, "slnx") {
        let mut reader = Reader::from_str(text);
        let mut found = Vec::new();
        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) | Ok(Event::Empty(e))
                    if e.local_name().as_ref() == "Project" =>
                {
                    for a in e.attributes().flatten() {
                        if a.key.local_name().as_ref() == "Path" {
                            let v = a
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .map_err(|e| e.to_string())?;
                            found.push(v.into_owned());
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(e) => return Err(e.to_string()),
                _ => {}
            }
        }
        found
    } else {
        // Project("{型}") = "名前", "パス", "{ID}"
        text.lines()
            .filter_map(|l| l.trim_start().strip_prefix("Project(")?.split_once('='))
            // 引用符で囲まれた 2 つ目の値(名前にカンマがあってもよい)
            .filter_map(|(_, rest)| rest.split('"').nth(3).map(str::to_string))
            .collect()
    };
    Ok(written
        .iter()
        .filter(|p| p.to_ascii_lowercase().ends_with(".csproj"))
        .map(|p| join_written(dir, p))
        .collect())
}

/// ターゲット(`net8.0` など)から MSBuild が作るシンボル。
pub fn target_symbols(target: &str) -> Vec<String> {
    let (framework, platform) = target.split_once('-').unwrap_or((target, ""));
    let framework = framework.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    let mut or_greater = |prefix: &str, versions: &[&str], upto: &str| {
        for v in versions.iter().take_while(|v| version_le(v, upto)) {
            out.push(format!("{prefix}{}_OR_GREATER", v.replace('.', "_")));
        }
    };
    const CORE: &[&str] = &["1.0", "1.1", "2.0", "2.1", "2.2", "3.0", "3.1"];
    const STANDARD: &[&str] = &[
        "1.0", "1.1", "1.2", "1.3", "1.4", "1.5", "1.6", "2.0", "2.1",
    ];
    const FRAMEWORK: &[&str] = &[
        "20", "30", "35", "40", "45", "451", "452", "46", "461", "462", "47", "471", "472", "48",
        "481",
    ];
    let mut symbols = Vec::new();
    if let Some(v) = framework.strip_prefix("netstandard") {
        or_greater("NETSTANDARD", STANDARD, v);
        symbols = vec![
            "NETSTANDARD".to_string(),
            format!("NETSTANDARD{}", v.replace('.', "_")),
        ];
    } else if let Some(v) = framework.strip_prefix("netcoreapp") {
        or_greater("NETCOREAPP", CORE, v);
        symbols = vec![
            "NETCOREAPP".to_string(),
            format!("NETCOREAPP{}", v.replace('.', "_")),
        ];
    } else if let Some(v) = framework.strip_prefix("net") {
        if v.contains('.') {
            // .NET 5 以降
            let major: u32 = v
                .split('.')
                .next()
                .and_then(|m| m.parse().ok())
                .unwrap_or(0);
            if major >= 5 {
                or_greater("NETCOREAPP", CORE, "3.1");
                for m in 5..=major {
                    out.push(format!("NET{m}_0_OR_GREATER"));
                }
                symbols = vec![
                    "NET".to_string(),
                    "NETCOREAPP".to_string(),
                    format!("NET{}", v.replace('.', "_")),
                ];
            }
        } else if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
            or_greater("NET", FRAMEWORK, v);
            symbols = vec!["NETFRAMEWORK".to_string(), format!("NET{v}")];
        }
    }
    if symbols.is_empty() {
        return Vec::new(); // 読めないターゲット($(...) など)
    }
    out.extend(symbols);
    // shortcut: OS の名前だけを立てる(WINDOWS7_0_OR_GREATER などの版のシンボルは作らない)。projects が届けば正しくなる
    let os: String = platform
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if !os.is_empty() {
        out.push(os.to_ascii_uppercase());
    }
    out
}

/// `a <= b`。`2.1` と `3.0` のような点区切り、`461` と `472` のような .NET Framework の数字のどちらも比べる。
fn version_le(a: &str, b: &str) -> bool {
    let parts = |s: &str| -> Vec<u32> {
        if s.contains('.') {
            s.split('.').map(|p| p.parse().unwrap_or(0)).collect()
        } else {
            s.chars().map(|c| c.to_digit(10).unwrap_or(0)).collect()
        }
    };
    parts(a) <= parts(b)
}

/// csproj から推測したシンボル(最初のターゲット、`DefineConstants`、`DEBUG`、`TRACE`)。
pub fn guess_defines(csproj: &Path) -> Result<HashSet<String>, String> {
    let xml = std::fs::read_to_string(csproj).map_err(|e| e.to_string())?;
    let mut reader = Reader::from_str(&xml);
    let mut defines: HashSet<String> = ["DEBUG", "TRACE"].iter().map(|s| s.to_string()).collect();
    let mut target: Option<String> = None;
    let mut current: Option<String> = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => current = Some(e.local_name().as_ref().to_string()),
            Ok(Event::End(_)) => current = None,
            Ok(Event::Text(t)) => {
                let text = t.xml10_content();
                match current.as_deref() {
                    Some("DefineConstants") => defines.extend(
                        text.split(';')
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !s.contains("$("))
                            .map(str::to_string),
                    ),
                    // 書かれた順で最初のターゲット(条件は見ない)
                    Some("TargetFrameworks" | "TargetFramework") if target.is_none() => {
                        target = text
                            .split(';')
                            .map(str::trim)
                            .find(|s| !s.is_empty() && !s.contains("$("))
                            .map(str::to_string);
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
    }
    if let Some(t) = target {
        defines.extend(target_symbols(&t));
    }
    Ok(defines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn names(paths: &[PathBuf], root: &Path) -> Vec<String> {
        paths
            .iter()
            .map(|p| {
                p.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect()
    }

    const SDK: &str = r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>"#;

    #[test]
    fn excluded_names_are_the_dotnet_ones() {
        for n in [
            "bin",
            "obj",
            "node_modules",
            ".git",
            ".vs",
            ".idea",
            ".hidden",
        ] {
            assert!(is_excluded_dir(n), "{n}");
        }
        // Unity 用の名前は外さない。ワーカーと同じく大文字小文字を区別する
        for n in [
            "Library", "Temp", "Logs", "Builds", "Samples~", "src", "Bin",
        ] {
            assert!(!is_excluded_dir(n), "{n}");
        }
    }

    #[test]
    fn solution_option_wins() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "A.sln", "");
        write(d.path(), "src/App/App.csproj", SDK);
        let e = find_entries(d.path(), Some(Path::new("src/App/App.csproj")));
        assert_eq!(names(&e.paths, d.path()), ["src/App/App.csproj"]);
        assert_eq!(names(&e.csprojs, d.path()), ["src/App/App.csproj"]);
        assert!(e.headers.is_empty());
    }

    #[test]
    fn slnx_is_preferred_to_the_sln_of_the_same_name() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            "App.sln",
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Old\", \"Old\\Old.csproj\", \"{1}\"\nEndProject\n",
        );
        write(
            d.path(),
            "App.slnx",
            r#"<Solution><Folder Name="/src/"><Project Path="src/App/App.csproj" /></Folder></Solution>"#,
        );
        let e = find_entries(d.path(), None);
        assert_eq!(names(&e.paths, d.path()), ["App.slnx"]);
        assert_eq!(names(&e.csprojs, d.path()), ["src/App/App.csproj"]);
        assert!(e.headers.is_empty(), "{:?}", e.headers);
    }

    #[test]
    fn solution_names_are_ordered_without_case() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "App.Tests.slnx", r#"<Solution />"#);
        write(d.path(), "app.SLN", "");
        write(d.path(), "App.slnx", r#"<Solution />"#);
        let e = find_entries(d.path(), None);
        // app.SLN と App.slnx は同じ名前なので .slnx だけ。App は App.Tests より先
        assert_eq!(names(&e.paths, d.path()), ["App.slnx"]);
        assert!(
            e.headers[0].contains("others=App.Tests.slnx"),
            "{:?}",
            e.headers
        );
    }

    #[test]
    fn several_solutions_use_the_first_by_name_and_say_so() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            "B.slnx",
            r#"<Solution><Project Path="B/B.csproj" /></Solution>"#,
        );
        write(
            d.path(),
            "A.slnx",
            r#"<Solution><Project Path="A/A.csproj" /></Solution>"#,
        );
        let e = find_entries(d.path(), None);
        assert_eq!(names(&e.paths, d.path()), ["A.slnx"]);
        assert_eq!(e.headers.len(), 1);
        assert!(
            e.headers[0].starts_with("[WARN:SOLUTION_CHOSEN solution=A.slnx others=B.slnx"),
            "{:?}",
            e.headers
        );
    }

    #[test]
    fn without_a_solution_every_csproj_is_used_except_excluded_folders_and_unity_projects() {
        let d = tempfile::tempdir().unwrap();
        write(d.path(), "src/App/App.csproj", SDK);
        write(d.path(), "src/deep/er/and/deeper/Lib/Lib.csproj", SDK);
        write(d.path(), "src/App/bin/Copy.csproj", SDK);
        write(d.path(), "node_modules/x/X.csproj", SDK);
        write(d.path(), ".hidden/H.csproj", SDK);
        write(d.path(), "Game/Assets/A.cs", "");
        write(d.path(), "Game/ProjectSettings/ProjectVersion.txt", "");
        write(d.path(), "Game/Assembly-CSharp.csproj", SDK);
        let e = find_entries(d.path(), None);
        assert_eq!(
            names(&e.paths, d.path()),
            [
                "src/App/App.csproj",
                "src/deep/er/and/deeper/Lib/Lib.csproj"
            ]
        );
        assert_eq!(e.csprojs, e.paths);
        assert_eq!(e.headers.len(), 1);
        assert!(
            e.headers[0].starts_with("[NOTE:NO_SOLUTION csproj=2"),
            "{:?}",
            e.headers
        );
        assert!(
            e.warnings.iter().any(|w| w.contains("Game")),
            "{:?}",
            e.warnings
        );
    }

    #[test]
    fn reads_the_projects_of_sln_slnx_and_slnf() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            "All.sln",
            "Microsoft Visual Studio Solution File, Format Version 12.00\n\
             Project(\"{2150E333-8FDC-42A3-9474-1A3956D46DE8}\") = \"src\", \"src\", \"{0}\"\nEndProject\n\
             Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"src\\App\\App.csproj\", \"{1}\"\nEndProject\n\
             Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"Lib\", \"src\\Lib\\Lib.csproj\", \"{2}\"\nEndProject\n\
             Project(\"{F2A71F9B-5D33-465A-A702-920D77279786}\") = \"F\", \"src\\F\\F.fsproj\", \"{3}\"\nEndProject\n",
        );
        write(
            d.path(),
            "All.slnx",
            r#"<Solution><Folder Name="/a/"><Project Path="src/App/App.csproj" /></Folder><Project Path="src\Lib\Lib.csproj" Type="Classic C#" /><Project Path="src/F/F.fsproj" /></Solution>"#,
        );
        write(
            d.path(),
            "filters/App.slnf",
            // Visual Studio は BOM を付けて保存する
            "\u{feff}{ \"solution\": { \"path\": \"..\\\\All.sln\", \"projects\": [ \"src\\\\App\\\\App.csproj\" ] } }",
        );
        write(
            d.path(),
            "Comma.sln",
            "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"My, App\", \"src\\My\\My.csproj\", \"{1}\"\nEndProject\n",
        );
        let p = solution_projects(&d.path().join("Comma.sln")).unwrap();
        assert_eq!(names(&p, d.path()), ["src/My/My.csproj"]);
        for sln in ["All.sln", "All.slnx"] {
            let p = solution_projects(&d.path().join(sln)).unwrap();
            assert_eq!(
                names(&p, d.path()),
                ["src/App/App.csproj", "src/Lib/Lib.csproj"],
                "{sln}"
            );
        }
        let p = solution_projects(&d.path().join("filters/App.slnf")).unwrap();
        assert_eq!(names(&p, d.path()), ["src/App/App.csproj"]);
    }

    #[test]
    fn target_symbols_match_the_sdk() {
        // dotnet SDK 10.0.404 の design-time build で確かめた値(DEBUG、TRACE は guess_defines が足す)
        let mut net8 = target_symbols("net8.0");
        net8.sort();
        assert_eq!(
            net8,
            [
                "NET",
                "NET5_0_OR_GREATER",
                "NET6_0_OR_GREATER",
                "NET7_0_OR_GREATER",
                "NET8_0",
                "NET8_0_OR_GREATER",
                "NETCOREAPP",
                "NETCOREAPP1_0_OR_GREATER",
                "NETCOREAPP1_1_OR_GREATER",
                "NETCOREAPP2_0_OR_GREATER",
                "NETCOREAPP2_1_OR_GREATER",
                "NETCOREAPP2_2_OR_GREATER",
                "NETCOREAPP3_0_OR_GREATER",
                "NETCOREAPP3_1_OR_GREATER",
            ]
        );
        let net10 = target_symbols("net10.0");
        assert!(net10.contains(&"NET10_0".to_string()));
        assert!(net10.contains(&"NET9_0_OR_GREATER".to_string()));
        assert!(!net10.contains(&"NET8_0".to_string()));

        let mut std20 = target_symbols("netstandard2.0");
        std20.sort();
        assert_eq!(
            std20,
            [
                "NETSTANDARD",
                "NETSTANDARD1_0_OR_GREATER",
                "NETSTANDARD1_1_OR_GREATER",
                "NETSTANDARD1_2_OR_GREATER",
                "NETSTANDARD1_3_OR_GREATER",
                "NETSTANDARD1_4_OR_GREATER",
                "NETSTANDARD1_5_OR_GREATER",
                "NETSTANDARD1_6_OR_GREATER",
                "NETSTANDARD2_0",
                "NETSTANDARD2_0_OR_GREATER",
            ]
        );
        let net472 = target_symbols("net472");
        assert!(net472.contains(&"NETFRAMEWORK".to_string()));
        assert!(net472.contains(&"NET472".to_string()));
        assert!(net472.contains(&"NET462_OR_GREATER".to_string()));
        assert!(!net472.contains(&"NET48_OR_GREATER".to_string()));
        assert!(!net472.contains(&"NET".to_string()));
        let core31 = target_symbols("netcoreapp3.1");
        assert!(core31.contains(&"NETCOREAPP3_1".to_string()));
        assert!(!core31.contains(&"NET5_0_OR_GREATER".to_string()));
        // OS の付いたターゲットは OS の名前も立てる
        let win = target_symbols("net8.0-windows10.0.19041.0");
        assert!(win.contains(&"NET8_0".to_string()));
        assert!(win.contains(&"WINDOWS".to_string()));
        assert!(target_symbols("$(Tfm)").is_empty());
    }

    #[test]
    fn guess_uses_the_first_written_target_and_define_constants() {
        let d = tempfile::tempdir().unwrap();
        write(
            d.path(),
            "Lib.csproj",
            r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFrameworks>net10.0; net8.0</TargetFrameworks>
    <DefineConstants>$(DefineConstants);MY_FLAG</DefineConstants>
  </PropertyGroup>
</Project>"#,
        );
        let defs = guess_defines(&d.path().join("Lib.csproj")).unwrap();
        for s in ["NET10_0", "MY_FLAG", "DEBUG", "TRACE"] {
            assert!(defs.contains(s), "{s}");
        }
        assert!(!defs.contains("NET8_0"));
        assert!(!defs.iter().any(|s| s.starts_with("$(")));

        write(
            d.path(),
            "Old.csproj",
            r#"<Project ToolsVersion="15.0" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <PropertyGroup><TargetFrameworkVersion>v4.7.2</TargetFrameworkVersion></PropertyGroup>
</Project>"#,
        );
        // SDK 形式でない csproj には、ターゲットのシンボルは立たない(Microsoft.NET.Sdk のターゲットが作るもの)
        let defs = guess_defines(&d.path().join("Old.csproj")).unwrap();
        assert!(!defs.contains("NET472") && !defs.contains("NETFRAMEWORK"));
        assert!(defs.contains("DEBUG"));
        assert!(guess_defines(&d.path().join("Missing.csproj")).is_err());
    }
}
