//! CI 用の E2E: 本物の C# ワーカーを使って find_references を通しで確かめる。
//!
//! 使い方: cargo run -p csharp-mcp --example worker_e2e -- <ワーカーのフォルダ> <csharp-mcp の実行ファイル>
//!
//! .NET ランタイムの DLL を参照する小さな Unity のプロジェクトを一時フォルダに作り、
//! csharp-mcp を `--worker` 付きで起動して、MCP でツールを呼ぶ。
//! 出力(見出し行を含む)は期待値のファイルと比べ、Unity での結果が変わらないことを確かめる。

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// BOM、CRLF、名前の前の日本語（UTF-8 と UTF-16 で列がずれる）で、Rust と Roslyn の位置の数え方が合うかを確かめる。
const A: &str = "\u{feff}// 日本語のコメント\r\npublic class A\r\n{\r\n    /* 体力 */ public void M() {}\r\n}\r\n";
const B: &str = "public class B\n{\n    void N()\n    {\n        new A().M();\n    }\n}\n";

/// UnityEngine の型は、DLL の代わりにソースで置く。
const ENGINE: &str = "namespace UnityEngine\n{\n    public class Object {}\n    public class MonoBehaviour : Object {}\n    public class ScriptableObject : Object {}\n    public sealed class SerializeField : System.Attribute {}\n}\n";

/// Unity 特有の見出し行(メッセージメソッド、シリアライズされるフィールド)、実装の検索、`#if` を出すためのコード。
const PLAYER: &str = "using UnityEngine;\n\npublic interface IThing { void Do(); }\n\npublic class Thing : IThing\n{\n    public void Do() {}\n}\n\npublic class Player : MonoBehaviour\n{\n    [SerializeField] int hp;\n    IThing thing;\n    public float speed;\n    [System.NonSerialized] public int cache;\n\n    void Update()\n    {\n        hp++;\n        thing.Do();\n        cache = (int)speed;\n#if UNITY_EDITOR\n        new Thing().Do();\n#endif\n    }\n\n#if UNITY_EDITOR\n    void EditorOnly() {}\n#endif\n#if UNITY_IOS\n    void IosOnly() {}\n#endif\n}\n";

/// 見出し行が付く場面と、付かない場面(Unity の型でないもの)。
const SETTINGS: &str = "using UnityEngine;\n\n[System.Serializable]\npublic class Stats\n{\n    public int level;\n}\n\npublic class Config : ScriptableObject\n{\n    void OnEnable() {}\n}\n\npublic class Plain\n{\n    public int value;\n    void Update() {}\n}\n";

/// (パス、中身、csproj に入れるか)。Packages と Library/PackageCache は検索に出て、
/// Temp、`~` で終わるフォルダ、`.` で始まるフォルダ、obj は出ない。
const FILES: &[(&str, &str, bool)] = &[
    ("Assets/A.cs", A, true),
    ("Assets/B.cs", B, true),
    ("Assets/Engine/Engine.cs", ENGINE, true),
    ("Assets/Player.cs", PLAYER, true),
    ("Assets/Settings.cs", SETTINGS, true),
    (
        "Packages/com.example.x/X.cs",
        "public class FromPackage { public void Do() {} }\n",
        false,
    ),
    (
        "Library/PackageCache/com.example.y@1.0.0/Y.cs",
        "public class FromCache { public void Do() {} }\n",
        false,
    ),
    (
        "Temp/T.cs",
        "public class InTemp { public void Do() {} }\n",
        false,
    ),
    (
        "Assets/Samples~/S.cs",
        "public class InSamples { public void Do() {} }\n",
        false,
    ),
    (
        "Assets/.hidden/H.cs",
        "public class InHidden { public void Do() {} }\n",
        false,
    ),
    (
        "obj/O.cs",
        "public class InObj { public void Do() {} }\n",
        false,
    ),
    (
        "ProjectSettings/ProjectVersion.txt",
        "m_EditorVersion: 6000.0.0f1\n",
        false,
    ),
];

/// 期待値に入れる呼び出し(ツール、引数)。最初のものは、起動時に 1 回だけ付く見出し行も含む。
const CALLS: &[(&str, &str)] = &[
    ("find_references", r#"{"path":"Assets/A.cs","anchor":"M"}"#),
    (
        "find_references",
        r#"{"path":"Assets/Player.cs","anchor":"Update"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Player.cs","anchor":"hp"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Player.cs","anchor":"speed"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Player.cs","anchor":"cache"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Player.cs","anchor":"thing"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Player.cs","anchor":"IThing","kind":"implementations"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Player.cs","line":7,"column":17}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Settings.cs","anchor":"level"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Settings.cs","anchor":"OnEnable"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Settings.cs","anchor":"value"}"#,
    ),
    (
        "find_references",
        r#"{"path":"Assets/Settings.cs","anchor":"Update"}"#,
    ),
    ("get_outline", r#"{"path":"Assets","include_fields":true}"#),
    ("get_outline", r#"{"path":"Packages"}"#),
    ("search_symbols", r#"{"query":"Do"}"#),
    ("search_symbols", r#"{"query":"Only"}"#),
    ("search_pattern", r#"{"pattern":"Do\\(\\)"}"#),
    ("search_pattern", r#"{"pattern":"NoSuchText"}"#),
];

/// Unity での出力(見出し行を含む)の期待値。.NET 対応で Unity の結果が変わらないことを確かめる。
/// 書き直すときは、環境変数 CSHARP_MCP_UPDATE_EXPECTED=1 を付けて実行する。
const EXPECTED: &str = "examples/worker_e2e_unity.txt";

fn main() -> ExitCode {
    match run() {
        Ok(()) => {
            println!("worker_e2e: OK");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("worker_e2e: FAILED: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let usage = "usage: worker_e2e <worker folder> <csharp-mcp executable>";
    let dir = std::env::args().nth(1).ok_or(usage)?;
    let server = std::env::args().nth(2).ok_or(usage)?;
    let name = if cfg!(windows) {
        "csharp-mcp-worker.exe"
    } else {
        "csharp-mcp-worker"
    };
    let worker = dunce::canonicalize(Path::new(&dir).join(name))
        .map_err(|e| format!("worker not found in {dir}: {e}"))?;

    let project = tempfile::tempdir().map_err(|e| e.to_string())?;
    let root = project.path();
    let mut compile = String::new();
    for (path, text, in_csproj) in FILES {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&file, text).map_err(|e| e.to_string())?;
        if *in_csproj {
            compile.push_str(&format!(
                "    <Compile Include=\"{}\" />\n",
                path.replace('/', "\\")
            ));
        }
    }
    let mut refs = String::new();
    for dll in runtime_dlls()? {
        refs.push_str(&format!(
            "    <Reference Include=\"{0}\"><HintPath>{1}</HintPath></Reference>\n",
            xml_escape(&dll.file_stem().unwrap().to_string_lossy()),
            xml_escape(&dll.display().to_string())
        ));
    }
    let csproj = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Project ToolsVersion=\"4.0\" xmlns=\"http://schemas.microsoft.com/developer/msbuild/2003\">\n  <PropertyGroup>\n    <LangVersion>9.0</LangVersion>\n    <AssemblyName>Assembly-CSharp</AssemblyName>\n    <DefineConstants>UNITY_EDITOR</DefineConstants>\n  </PropertyGroup>\n  <ItemGroup>\n{compile}  </ItemGroup>\n  <ItemGroup>\n{refs}  </ItemGroup>\n</Project>\n"
    );
    std::fs::write(root.join("Assembly-CSharp.csproj"), csproj).map_err(|e| e.to_string())?;

    let mut child = Command::new(&server)
        .arg("--root")
        .arg(root)
        .arg("--worker")
        .arg(&worker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start csharp-mcp: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let stderr = BufReader::new(child.stderr.take().unwrap());
    let log = Arc::new(Mutex::new(String::new()));
    let log_writer = Arc::clone(&log);
    std::thread::spawn(move || {
        for line in stderr.lines().map_while(Result::ok) {
            eprintln!("{line}");
            let mut log = log_writer.lock().unwrap();
            log.push_str(&line);
            log.push('\n');
        }
    });
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in stdout.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut send = |v: Value| {
        writeln!(stdin, "{v}").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())
    };
    // 指定した id の応答が来るまで読む（通知は飛ばす）。2 分で諦める。
    let recv = |id: u64| -> Result<Value, String> {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = rx
                .recv_timeout(left)
                .map_err(|e| format!("no reply for id {id}: {e}"))?;
            let v: Value = serde_json::from_str(&line).map_err(|e| format!("{e}: {line}"))?;
            if v["id"] == id {
                return Ok(v);
            }
        }
    };

    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},
        "clientInfo":{"name":"worker_e2e","version":"0"}}}),
    )?;
    recv(1)?;
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;

    let mut snapshot = String::new();
    let mut first = None;
    for (n, (tool, args)) in CALLS.iter().enumerate() {
        let id = 2 + n as u64;
        let mut arguments: Value = serde_json::from_str(args).map_err(|e| e.to_string())?;
        if *tool == "find_references" {
            arguments["wait_for_ready_ms"] = json!(30000);
        }
        let reply = send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":tool,"arguments":arguments}}))
        .and_then(|()| recv(id));
        let reply = match reply {
            Ok(v) => v,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        snapshot.push_str(&format!("### {tool} {args}\n{}\n", describe(&reply)));
        first.get_or_insert(reply);
    }
    let _ = child.kill();
    let _ = child.wait();

    let res = first.ok_or("no calls")?;
    let text = res["result"]["content"][0]["text"]
        .as_str()
        .ok_or_else(|| format!("unexpected reply: {res}"))?
        .to_string();
    println!("{text}");

    let expect = |cond: bool, what: &str| {
        if cond {
            Ok(())
        } else {
            Err(format!("{what}\n--- output ---\n{text}"))
        }
    };
    expect(
        log.lock().unwrap().contains(" unity=true "),
        "the fixture was not detected as a Unity project",
    )?;
    expect(
        !text.contains("LOADING_FALLBACK"),
        "the semantic layer was not used",
    )?;
    expect(
        text.lines()
            .any(|l| l.starts_with("[DEF] Assets/A.cs:4 | M:A.M()#")),
        "definition of A.M not found",
    )?;
    expect(
        text.lines().any(|l| {
            l.starts_with("[CALL] Assets/B.cs:5 | M:B.N()#") && l.ends_with("new A().M();")
        }),
        "call in B.N not found",
    )?;
    compare_snapshot(&snapshot)
}

/// 応答を期待値に書く形にする。エラーの印と、本文がいくつあるかも入れる。
fn describe(reply: &Value) -> String {
    let mut out = String::new();
    if reply["result"]["isError"] == true {
        out.push_str("(isError)\n");
    }
    let content = reply["result"]["content"].as_array();
    if content.is_none_or(|c| c.len() != 1) {
        out.push_str(&format!("(unexpected reply: {reply})\n"));
    }
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
    for line in text.lines() {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// 出力を期待値と比べる。違えば、両方を並べて失敗する。
fn compare_snapshot(actual: &str) -> Result<(), String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(EXPECTED);
    if std::env::var("CSHARP_MCP_UPDATE_EXPECTED").as_deref() == Ok("1") {
        std::fs::write(&path, actual).map_err(|e| e.to_string())?;
        println!("worker_e2e: wrote {}", path.display());
        return Ok(());
    }
    let expected = std::fs::read_to_string(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .replace("\r\n", "\n");
    // 末尾の空行は、エディターが消すことがあるので比べない
    if expected.trim_end() == actual.trim_end() {
        return Ok(());
    }
    let first = expected
        .lines()
        .zip(actual.lines())
        .position(|(a, b)| a != b)
        .unwrap_or(expected.lines().count().min(actual.lines().count()));
    Err(format!(
        "Unity output changed (first difference at line {}; rerun with CSHARP_MCP_UPDATE_EXPECTED=1 only if the change is intended)\n--- expected ---\n{expected}\n--- actual ---\n{actual}",
        first + 1
    ))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `dotnet --list-runtimes` から、最新の Microsoft.NETCore.App の DLL を集める。
fn runtime_dlls() -> Result<Vec<PathBuf>, String> {
    let out = Command::new("dotnet")
        .arg("--list-runtimes")
        .output()
        .map_err(|e| format!("cannot run dotnet: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    // 例: Microsoft.NETCore.App 10.0.1 [/usr/share/dotnet/shared/Microsoft.NETCore.App]
    let line = text
        .lines()
        .rfind(|l| l.starts_with("Microsoft.NETCore.App "))
        .ok_or("no Microsoft.NETCore.App runtime found")?;
    let mut parts = line.splitn(3, ' ');
    parts.next();
    let version = parts.next().ok_or("bad runtime line")?;
    let base = parts
        .next()
        .and_then(|s| s.strip_prefix('[')?.strip_suffix(']'))
        .ok_or("bad runtime line")?;
    let dir = Path::new(base).join(version);
    let mut dlls: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "dll"))
        // Windows の実行時のフォルダにはネイティブの DLL もある。OS で入力が変わらないよう、マネージドのものだけを使う
        .filter(|p| is_managed(p))
        .collect();
    dlls.sort();
    Ok(dlls)
}

/// PE の CLI ヘッダー(データディレクトリの 15 番目)があれば、マネージドのアセンブリ。
fn is_managed(path: &Path) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    let u16_at = |i: usize| {
        bytes
            .get(i..i + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |i: usize| {
        bytes
            .get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let Some(pe) = u32_at(0x3c).map(|v| v as usize) else {
        return false;
    };
    if bytes.get(pe..pe + 4) != Some(b"PE\0\0") {
        return false;
    }
    let optional = pe + 24;
    let directories = match u16_at(optional) {
        Some(0x10b) => optional + 96,
        Some(0x20b) => optional + 112,
        _ => return false,
    };
    u32_at(directories + 14 * 8).is_some_and(|rva| rva != 0)
}
