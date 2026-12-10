//! csharp-mcp: Unity / C# 向け MCP サーバー（Rust フロント、第1層）。
//!
//! 標準入出力で MCP を話す。ログは標準エラーに出す（標準出力はプロトコル専用）。

mod cli;
// 書き込み系（resolve_write など）と message() は edit_symbol / get_diagnostics で使う。
#[allow(dead_code)]
mod format;
#[allow(dead_code)]
mod paths;
mod server;
mod tools;
mod workspace;

use std::process::ExitCode;

use rmcp::ServiceExt;

use crate::cli::Command;
use crate::paths::PathGuard;
use crate::tools::Context;
use crate::workspace::Workspace;

#[tokio::main]
async fn main() -> ExitCode {
    let opts = match cli::parse(std::env::args().skip(1)) {
        Ok(Command::Run(o)) => o,
        Ok(Command::Help) => {
            print!("{}", cli::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("csharp-mcp {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };

    let guard = match PathGuard::new(&opts.root, &opts.write_roots(), opts.read_only) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("csharp-mcp: cannot open root {}: {e}", opts.root.display());
            return ExitCode::from(2);
        }
    };
    let workspace = Workspace::load(guard.root(), opts.solution.as_deref());
    eprintln!(
        "csharp-mcp {}: root={} unity={} csproj={}",
        env!("CARGO_PKG_VERSION"),
        guard.root().display(),
        workspace.is_unity,
        workspace.projects.len()
    );
    for w in &workspace.warnings {
        eprintln!("csharp-mcp: warning: {w}");
    }

    let server = server::Server::new(Context { guard, workspace });
    let service = match server.serve(rmcp::transport::stdio()).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("csharp-mcp: failed to start MCP session: {e}");
            return ExitCode::FAILURE;
        }
    };
    match service.waiting().await {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("csharp-mcp: {e}");
            ExitCode::FAILURE
        }
    }
}
