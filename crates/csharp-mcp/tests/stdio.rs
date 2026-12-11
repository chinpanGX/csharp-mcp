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
            "search_pattern"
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
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
        "name":"get_symbol_body","arguments":{"path":"../outside.cs","anchors":["X"]}}}),
    );
    let err = recv();
    assert_eq!(err["result"]["isError"], true, "{err}");

    drop(stdin);
    child.wait().unwrap();
}
