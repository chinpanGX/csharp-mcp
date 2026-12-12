//! CI 用の E2E: 本物の C# ワーカーを使って find_references を通しで確かめる。
//!
//! 使い方: cargo run -p csharp-mcp --example worker_e2e -- <ワーカーのフォルダ> <csharp-mcp の実行ファイル>
//!
//! .NET ランタイムの DLL を参照する小さな Unity 形式のプロジェクトを一時フォルダに作り、
//! csharp-mcp を `--worker` 付きで起動して、MCP で find_references を呼ぶ。

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// BOM、CRLF、名前の前の日本語（UTF-8 と UTF-16 で列がずれる）で、Rust と Roslyn の位置の数え方が合うかを確かめる。
const A: &str = "\u{feff}// 日本語のコメント\r\npublic class A\r\n{\r\n    /* 体力 */ public void M() {}\r\n}\r\n";
const B: &str = "public class B\n{\n    void N()\n    {\n        new A().M();\n    }\n}\n";

/// Unity 特有の見出し行(メッセージメソッド、シリアライズされるフィールド)と、実装の検索を出すためのコード。
/// UnityEngine の型は、DLL の代わりにソースで置く。
const ENGINE: &str = "namespace UnityEngine\n{\n    public class Object {}\n    public class MonoBehaviour : Object {}\n    public sealed class SerializeField : System.Attribute {}\n}\n";
const PLAYER: &str = "using UnityEngine;\n\npublic interface IThing { void Do(); }\n\npublic class Thing : IThing\n{\n    public void Do() {}\n}\n\npublic class Player : MonoBehaviour\n{\n    [SerializeField] int hp;\n    IThing thing;\n\n    void Update()\n    {\n        hp++;\n        thing.Do();\n#if UNITY_EDITOR\n        new Thing().Do();\n#endif\n    }\n}\n";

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
    std::fs::create_dir_all(root.join("Assets")).map_err(|e| e.to_string())?;
    std::fs::write(root.join("Assets/A.cs"), A).map_err(|e| e.to_string())?;
    std::fs::write(root.join("Assets/B.cs"), B).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(root.join("Assets/Engine")).map_err(|e| e.to_string())?;
    std::fs::write(root.join("Assets/Engine/Engine.cs"), ENGINE).map_err(|e| e.to_string())?;
    std::fs::write(root.join("Assets/Player.cs"), PLAYER).map_err(|e| e.to_string())?;
    let mut refs = String::new();
    for dll in runtime_dlls()? {
        refs.push_str(&format!(
            "    <Reference Include=\"{0}\"><HintPath>{1}</HintPath></Reference>\n",
            xml_escape(&dll.file_stem().unwrap().to_string_lossy()),
            xml_escape(&dll.display().to_string())
        ));
    }
    let csproj = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Project ToolsVersion=\"4.0\" xmlns=\"http://schemas.microsoft.com/developer/msbuild/2003\">\n  <PropertyGroup>\n    <LangVersion>9.0</LangVersion>\n    <AssemblyName>Assembly-CSharp</AssemblyName>\n    <DefineConstants>UNITY_EDITOR</DefineConstants>\n  </PropertyGroup>\n  <ItemGroup>\n    <Compile Include=\"Assets\\A.cs\" />\n    <Compile Include=\"Assets\\B.cs\" />\n    <Compile Include=\"Assets\\Engine\\Engine.cs\" />\n    <Compile Include=\"Assets\\Player.cs\" />\n  </ItemGroup>\n  <ItemGroup>\n{refs}  </ItemGroup>\n</Project>\n"
    );
    std::fs::write(root.join("Assembly-CSharp.csproj"), csproj).map_err(|e| e.to_string())?;

    let mut child = Command::new(&server)
        .arg("--root")
        .arg(root)
        .arg("--worker")
        .arg(&worker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start csharp-mcp: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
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
    send(
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"find_references","arguments":{
            "path":"Assets/A.cs","anchor":"M","wait_for_ready_ms":30000}}}),
    )?;
    let res = recv(2);
    let snapshot = res.as_ref().ok().map(|_| {
        // Unity の出力をまとめて取る
        let calls = [
            ("find_references", json!({"path":"Assets/Player.cs","anchor":"Update"})),
            ("find_references", json!({"path":"Assets/Player.cs","anchor":"hp"})),
            ("find_references", json!({"path":"Assets/Player.cs","anchor":"IThing","kind":"implementations"})),
            ("find_references", json!({"path":"Assets/Player.cs","line":7,"column":17})),
            ("get_outline", json!({"path":"Assets","include_fields":true})),
            ("search_symbols", json!({"query":"Do"})),
            ("search_pattern", json!({"pattern":"Do\\(\\)"})),
        ];
        let mut out = String::new();
        for (n, (tool, args)) in calls.into_iter().enumerate() {
            let id = 10 + n as u64;
            let mut args = args;
            if tool == "find_references" {
                args["wait_for_ready_ms"] = json!(30000);
            }
            out.push_str(&format!("### {tool} {args}\n"));
            let r = send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":args}}))
                .and_then(|()| recv(id));
            match r {
                Ok(v) => {
                    let text = v["result"]["content"][0]["text"].as_str().unwrap_or("(no text)");
                    // 参照する実行時の DLL のうちネイティブのもの(開けない)の数は OS ごとに違うので、この行は比べない
                    for line in text.lines().filter(|l| !l.starts_with("[WARN:DEGRADED ")) {
                        out.push_str(line);
                        out.push('\n');
                    }
                }
                Err(e) => out.push_str(&format!("(error: {e})")),
            }
            out.push('\n');
        }
        out
    });
    let _ = child.kill();
    let _ = child.wait();
    let res = res?;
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
    compare_snapshot(&snapshot.unwrap_or_default())
}

/// 出力を期待値と比べる。違えば、両方を並べて失敗する。
fn compare_snapshot(actual: &str) -> Result<(), String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(EXPECTED);
    if std::env::var_os("CSHARP_MCP_UPDATE_EXPECTED").is_some() {
        std::fs::write(&path, actual).map_err(|e| e.to_string())?;
        println!("worker_e2e: wrote {}", path.display());
        return Ok(());
    }
    let expected = std::fs::read_to_string(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .replace("\r\n", "\n");
    if expected == actual {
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
        .collect();
    dlls.sort();
    Ok(dlls)
}
