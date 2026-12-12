//! 実際にバイナリを起動し、標準入出力で MCP の往復ができることを確かめる。

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

#[test]
fn initialize_list_and_call_tools() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("Assets")).unwrap();
    std::fs::write(
        dir.path().join("Assets/Hello.cs"),
        "namespace Demo { public class Hello { public void Say() { } } }\n",
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_csharp-mcp"))
        .env_remove("CSHARP_MCP_WORKER")
        .arg("--root")
        .arg(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |v: Value| {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || -> Value {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"))
    };

    send(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},
        "clientInfo":{"name":"test","version":"0"}}}),
    );
    let init = recv();
    assert_eq!(init["result"]["serverInfo"]["name"], "csharp-mcp", "{init}");
    send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));

    send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let list = recv();
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        [
            "get_outline",
            "get_symbol_body",
            "search_symbols",
            "search_pattern",
            "edit_symbol",
            "find_references"
        ]
        .iter()
        .all(|n| names.contains(n)),
        "{list}"
    );

    send(
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
        "name":"get_outline","arguments":{"path":"Assets"}}}),
    );
    let out = recv();
    let text = out["result"]["content"][0]["text"].as_str().unwrap();
    // csproj がないので最初の応答に警告が付く
    assert!(text.starts_with("[WARN:NO_CSPROJ"), "{text}");
    assert!(text.contains("M:Demo.Hello.Say()#"), "{text}");

    send(
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
        "name":"search_symbols","arguments":{"query":"say"}}}),
    );
    let found = recv();
    let text = found["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        text.starts_with("Assets/Hello.cs:1 | M:Demo.Hello.Say()#"),
        "{text}"
    );

    send(
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{
        "name":"search_pattern","arguments":{"pattern":"public void"}}}),
    );
    let grep = recv();
    let grep = grep["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        grep.starts_with("Assets/Hello.cs:1 | M:Demo.Hello.Say()#"),
        "{grep}"
    );

    // search_symbols の結果から anchor とハッシュを取り出して書き換える
    let anchor = text.split(" | ").nth(1).unwrap().to_string();
    let hash = anchor.rsplit('#').next().unwrap().to_string();
    send(
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{
        "name":"edit_symbol","arguments":{"path":"Assets/Hello.cs","action":"replace_body",
        "anchor":anchor,"expected_hash":hash,"new_code":"System.Console.WriteLine(1);"}}}),
    );
    let edited = recv();
    let edited = edited["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        edited.starts_with("OK | edit_symbol | action=replace_body | Assets/Hello.cs | new_anchor=M:Demo.Hello.Say()#"),
        "{edited}"
    );
    let written = std::fs::read_to_string(dir.path().join("Assets/Hello.cs")).unwrap();
    assert!(
        written.contains("System.Console.WriteLine(1);"),
        "{written}"
    );

    // ワーカーがないので、識別子の一致で近似する
    send(
        json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{
        "name":"find_references","arguments":{"path":"Assets/Hello.cs","anchor":"Say"}}}),
    );
    let refs = recv();
    let refs = refs["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        refs.starts_with("[STATUS:LOADING_FALLBACK layer=1"),
        "{refs}"
    );
    assert!(
        refs.contains("Assets/Hello.cs:1 | M:Demo.Hello.Say()#"),
        "{refs}"
    );

    send(
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
        "name":"get_symbol_body","arguments":{"path":"../outside.cs","anchors":["X"]}}}),
    );
    let err = recv();
    assert_eq!(err["result"]["isError"], true, "{err}");

    drop(stdin);
    child.wait().unwrap();
}

/// .NET のルート(Unity でない): リポジトリのコードが動くことを知らせてワーカーを起動し、
/// 入口の決め方を find_references には毎回、ほかには最初だけ知らせる。
#[test]
fn dotnet_root_warns_that_msbuild_runs_and_reports_how_the_entry_was_chosen() {
    let dir = tempfile::tempdir().unwrap();
    let write = |rel: &str, text: &str| {
        let p = dir.path().join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    };
    write(
        "A.slnx",
        r#"<Solution><Project Path="App/App.csproj" /></Solution>"#,
    );
    write(
        "B.slnx",
        r#"<Solution><Project Path="App/App.csproj" /></Solution>"#,
    );
    write(
        "App/App.csproj",
        r#"<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>"#,
    );
    write(
        "App/Hello.cs",
        "public class Hello { public void Say() { Say(); } }\n",
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_csharp-mcp"))
        .env_remove("CSHARP_MCP_WORKER")
        .arg("--root")
        .arg(dir.path())
        // ワーカーを指定しても .NET では起動しない(C2 まで)
        .arg("--worker")
        .arg(dir.path().join("no-such-worker"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut call = |id: u64, v: Value| -> String {
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
        if v.get("id").is_none() {
            return String::new(); // 通知
        }
        loop {
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            let m: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"));
            if m["id"] == id {
                return m["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
            }
        }
    };
    call(
        1,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}),
    );
    call(
        0,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    );
    let refs = |id: u64| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
        "name":"find_references","arguments":{"path":"App/Hello.cs","anchor":"Say"}}})
    };
    for id in [2, 3] {
        let out = call(id, refs(id));
        assert!(out.contains("[STATUS:LOADING_FALLBACK layer=1"), "{out}");
        assert!(
            out.contains("[WARN:SOLUTION_CHOSEN solution=A.slnx others=B.slnx"),
            "{id}: {out}"
        );
    }
    let out = call(
        4,
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
        "name":"search_symbols","arguments":{"query":"Say"}}}),
    );
    assert!(out.starts_with("App/Hello.cs:1 | M:Hello.Say()#"), "{out}");
    drop(call);
    drop(stdin);
    child.wait().unwrap();
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(stderr.contains("csharp-mcp: entry: A.slnx"), "{stderr}");
    assert!(
        stderr.contains("execute code from this repository's project files"),
        "{stderr}"
    );
    assert!(stderr.contains("cannot start worker"), "{stderr}");
}
