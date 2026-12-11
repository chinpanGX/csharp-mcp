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
    let mut refs = String::new();
    for dll in runtime_dlls()? {
        refs.push_str(&format!(
            "    <Reference Include=\"{0}\"><HintPath>{1}</HintPath></Reference>\n",
            xml_escape(&dll.file_stem().unwrap().to_string_lossy()),
            xml_escape(&dll.display().to_string())
        ));
    }
    let csproj = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Project ToolsVersion=\"4.0\" xmlns=\"http://schemas.microsoft.com/developer/msbuild/2003\">\n  <PropertyGroup>\n    <LangVersion>9.0</LangVersion>\n    <AssemblyName>Assembly-CSharp</AssemblyName>\n    <DefineConstants>UNITY_EDITOR</DefineConstants>\n  </PropertyGroup>\n  <ItemGroup>\n    <Compile Include=\"Assets\\A.cs\" />\n    <Compile Include=\"Assets\\B.cs\" />\n  </ItemGroup>\n  <ItemGroup>\n{refs}  </ItemGroup>\n</Project>\n"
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
    )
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
