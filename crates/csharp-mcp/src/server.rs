//! MCP サーバー（rmcp）。ツールの引数を受け取り、`tools` を呼んで文字列を返す。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::format::header;
use crate::tools::{self, Context, OutlineOptions, VisibilityFilter};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OutlineParams {
    /// File or folder, relative to the project root (e.g. "Assets/Scripts/Player.cs" or "Assets/Scripts").
    pub path: String,
    /// Include fields and enum members (default true).
    pub include_fields: Option<bool>,
    /// "all" (default), "public" or "non_private".
    pub visibility: Option<String>,
    /// Maximum nesting depth to show; 1 = top-level types only (default 3).
    pub max_depth: Option<usize>,
    /// Maximum number of lines (default 200).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BodyParams {
    /// File relative to the project root.
    pub path: String,
    /// Up to 10 anchors from get_outline. A simple name (e.g. "Move") is accepted when it is unique in the file.
    pub anchors: Vec<String>,
    /// Also return the file's using directives and the fields of the containing type (default false).
    pub include_context: Option<bool>,
}

#[derive(Clone)]
pub struct Server {
    ctx: Arc<Context>,
    /// 起動時の注意を最初の応答で一度だけ出すためのフラグ。
    startup_reported: Arc<AtomicBool>,
    tool_router: ToolRouter<Self>,
}

#[tool_router]
impl Server {
    pub fn new(ctx: Context) -> Self {
        Self {
            ctx: Arc::new(ctx),
            startup_reported: Arc::new(AtomicBool::new(false)),
            tool_router: Self::tool_router(),
        }
    }

    /// 起動時の警告を、最初に成功した応答の先頭に付ける。
    fn with_startup_notes(&self, body: String) -> String {
        if self.startup_reported.swap(true, Ordering::Relaxed) {
            return body;
        }
        let ws = &self.ctx.workspace;
        let mut head = String::new();
        for w in &ws.warnings {
            let code = if ws.projects.is_empty() {
                "NO_CSPROJ"
            } else {
                "CSPROJ"
            };
            head.push_str(&header("WARN", code, &[("note", w.clone())]));
            head.push('\n');
        }
        head + &body
    }

    #[tool(
        name = "get_outline",
        description = "List types and members (with line ranges, anchors and one-line signatures) of a C# file or of every .cs file under a folder. Library/Temp/obj and similar folders are skipped."
    )]
    async fn get_outline(
        &self,
        Parameters(p): Parameters<OutlineParams>,
    ) -> Result<String, String> {
        let opt = OutlineOptions {
            include_fields: p.include_fields.unwrap_or(true),
            visibility: VisibilityFilter::parse(p.visibility.as_deref())?,
            max_depth: p.max_depth.unwrap_or(3),
            limit: p.limit.unwrap_or(200).max(1),
        };
        let ctx = self.ctx.clone();
        let out = tokio::task::spawn_blocking(move || tools::get_outline(&ctx, &p.path, &opt))
            .await
            .map_err(|e| e.to_string())??;
        Ok(self.with_startup_notes(out))
    }

    #[tool(
        name = "get_symbol_body",
        description = "Return the source text of up to 10 members or types of one file, selected by anchor from get_outline. A stale anchor (the declaration changed) is reported with the current anchor."
    )]
    async fn get_symbol_body(
        &self,
        Parameters(p): Parameters<BodyParams>,
    ) -> Result<String, String> {
        let ctx = self.ctx.clone();
        let include = p.include_context.unwrap_or(false);
        let out = tokio::task::spawn_blocking(move || {
            tools::get_symbol_body(&ctx, &p.path, &p.anchors, include)
        })
        .await
        .map_err(|e| e.to_string())??;
        Ok(self.with_startup_notes(out))
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "csharp-mcp",
    instructions = "Fast, token-light C# code navigation for Unity projects. Use get_outline to list the types and members of a file or folder with their anchors (e.g. M:Game.Player.Move(Vector2)#a1b2c3), then get_symbol_body to read only the members you need. Output is one entry per line; lines starting with [WARN:...] or [NOTE:...] describe problems or caveats."
)]
impl ServerHandler for Server {}
