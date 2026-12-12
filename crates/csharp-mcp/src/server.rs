//! MCP サーバー（rmcp）。ツールの引数を受け取り、`tools` を呼んで文字列を返す。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::edit::{self, EditAction, EditRequest};
use crate::format::header;
use crate::refs;
use crate::search::{self, KindFilter, PatternQuery, SymbolQuery};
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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchSymbolsParams {
    /// Symbol name, case-insensitive. Substring match, or wildcards (* and ?). A dotted query such as "Player.Move" matches qualified names.
    pub query: String,
    /// "all" (default), "type", "method", "property", "field" or "event".
    pub kind: Option<String>,
    /// Glob on the path relative to the project root, e.g. "Assets/Scripts/**" (default: every .cs file).
    pub path_glob: Option<String>,
    /// Maximum number of results (default 50, max 200).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchPatternParams {
    /// Regular expression (Rust regex syntax), matched line by line.
    pub pattern: String,
    /// Glob on the path relative to the project root (default "**/*.cs"). Use e.g. "**/*.asmdef" to search other text files.
    pub path_glob: Option<String>,
    /// Case-sensitive match (default false).
    pub case_sensitive: Option<bool>,
    /// Lines of context before and after each match (default 0, max 5).
    pub context_lines: Option<usize>,
    /// Maximum number of matching lines (default 50, max 200).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditParams {
    /// .cs file relative to the project root. Writable: Assets/ in Unity projects, the whole root in .NET projects, and folders given with --allow-write.
    pub path: String,
    /// "replace_body", "replace_member", "insert_after", "insert_before", "delete_member" or "add_usings".
    pub action: String,
    /// Anchor of the target member from get_outline / search_symbols (not needed for add_usings).
    pub anchor: Option<String>,
    /// Optimistic lock: the 6-hex hash at the end of the anchor; may be left out when the anchor ends with #hash.
    /// After an edit, use the hash= (or new_anchor=) it returned.
    /// For add_usings, the file_hash from get_outline (required).
    pub expected_hash: Option<String>,
    /// Code to insert or replace with. For replace_body, the statements without braces (or a full { } block).
    /// For add_usings, namespaces separated by newlines or commas. Not needed for delete_member.
    pub new_code: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindReferencesParams {
    /// File that contains the symbol, relative to the project root.
    pub path: String,
    /// Anchor of the symbol from get_outline / search_symbols (or a simple name unique in the file).
    pub anchor: Option<String>,
    /// 1-based line, used with column instead of anchor.
    pub line: Option<usize>,
    /// 1-based column (UTF-16 code units), used with line instead of anchor.
    pub column: Option<usize>,
    /// "all" (default), "implementations", "calls" or "writes".
    pub kind: Option<String>,
    /// Maximum number of results (default 50, max 200).
    pub limit: Option<usize>,
    /// How long to wait for the semantic layer to finish loading (default 2500, max 30000).
    /// After that, approximate identifier matches are returned instead.
    pub wait_for_ready_ms: Option<u64>,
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

    pub fn context(&self) -> Arc<Context> {
        self.ctx.clone()
    }

    /// 起動時の警告を、最初に成功した応答の先頭に付ける。
    fn with_startup_notes(&self, body: String) -> String {
        self.with_notes(body, false)
    }

    /// `entries_every_time` なら、.NET の入口の決め方の見出し行を毎回付ける(`find_references` 用)。
    fn with_notes(&self, body: String, entries_every_time: bool) -> String {
        let first = !self.startup_reported.swap(true, Ordering::Relaxed);
        let ws = self.ctx.workspace();
        let mut head = String::new();
        if first || entries_every_time {
            for h in &ws.entry_headers {
                head.push_str(h);
                head.push('\n');
            }
        }
        if !first {
            return head + &body;
        }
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

    #[tool(
        name = "search_symbols",
        description = "Find types and members by name across the project. Results are ranked exact > prefix > substring, then Assets/ first in Unity projects, and each line gives path:line, the anchor and the one-line declaration."
    )]
    async fn search_symbols(
        &self,
        Parameters(p): Parameters<SearchSymbolsParams>,
    ) -> Result<String, String> {
        let q = SymbolQuery {
            query: p.query,
            kind: KindFilter::parse(p.kind.as_deref())?,
            path_glob: p.path_glob,
            limit: p.limit.unwrap_or(50),
        };
        let ctx = self.ctx.clone();
        let out = tokio::task::spawn_blocking(move || search::search_symbols(&ctx, &q))
            .await
            .map_err(|e| e.to_string())??;
        Ok(self.with_startup_notes(out))
    }

    #[tool(
        name = "search_pattern",
        description = "Search file contents with a regular expression (like grep). Each matching line gives path:line, the anchor of the member that contains it (or -) and the line text. Use for string literals, comments, or code that is not a declaration."
    )]
    async fn search_pattern(
        &self,
        Parameters(p): Parameters<SearchPatternParams>,
    ) -> Result<String, String> {
        let q = PatternQuery {
            pattern: p.pattern,
            path_glob: p.path_glob,
            case_sensitive: p.case_sensitive.unwrap_or(false),
            context_lines: p.context_lines.unwrap_or(0),
            limit: p.limit.unwrap_or(50),
        };
        let ctx = self.ctx.clone();
        let out = tokio::task::spawn_blocking(move || search::search_pattern(&ctx, &q))
            .await
            .map_err(|e| e.to_string())??;
        Ok(self.with_startup_notes(out))
    }

    #[tool(
        name = "edit_symbol",
        description = "Edit one member safely: replace its body or the whole declaration, insert a member before/after it, delete it, or add using directives. Line endings, BOM and indentation follow the file. The edit is refused if expected_hash is stale or if it would add a syntax error, and the file is then left untouched. Success returns hash=<new hash> for the next edit of the same member, or new_anchor= when the name, kind or parameters changed or a member was inserted."
    )]
    async fn edit_symbol(&self, Parameters(p): Parameters<EditParams>) -> Result<String, String> {
        let req = EditRequest {
            path: p.path,
            action: EditAction::parse(&p.action)?,
            anchor: p.anchor,
            expected_hash: p.expected_hash,
            new_code: p.new_code,
        };
        let ctx = self.ctx.clone();
        let path = req.path.clone();
        let out = tokio::task::spawn_blocking(move || edit::edit_symbol(&ctx, &req))
            .await
            .map_err(|e| e.to_string())??;
        // 第2層にも書き換えを知らせる（ファイル監視を待たずに参照検索へ反映する）。
        if let Some(w) = &self.ctx.worker
            && let Ok(abs) = self.ctx.guard.resolve_read(&path)
        {
            let display = self.ctx.guard.display(&abs);
            w.notify("filesChanged", serde_json::json!({ "paths": [display] }));
            self.ctx.refresh_baseline([abs]);
        }
        Ok(self.with_startup_notes(out))
    }

    #[tool(
        name = "find_references",
        description = "Find references to a symbol across the project with the semantic (Roslyn) layer: definitions, reads, writes, calls and implementations. Each line gives [KIND] path:line, the anchor of the containing member and the line text. Unity message methods and serialized fields get a note, since scenes and prefabs can use them without code references. While the semantic layer is loading, approximate identifier matches are returned with a [STATUS:LOADING_FALLBACK] header."
    )]
    async fn find_references(
        &self,
        Parameters(p): Parameters<FindReferencesParams>,
    ) -> Result<String, String> {
        let q = refs::RefQuery {
            path: p.path,
            anchor: p.anchor,
            line: p.line,
            column: p.column,
            kind: refs::RefKind::parse(p.kind.as_deref())?,
            limit: p.limit.unwrap_or(50),
            wait_for_ready: std::time::Duration::from_millis(
                p.wait_for_ready_ms
                    .unwrap_or(2500)
                    .min(refs::MAX_WAIT_FOR_READY_MS),
            ),
        };
        let out = refs::find_references(self.ctx.clone(), q).await?;
        Ok(self.with_notes(out, true))
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "csharp-mcp",
    instructions = "Fast, token-light C# code navigation for Unity and .NET projects. Use search_symbols to find a type or member by name, search_pattern for text such as string literals, get_outline to list the types and members of a file or folder with their anchors (e.g. M:Game.Player.Move(Vector2)#a1b2c3), then get_symbol_body to read only the members you need, and edit_symbol to change one member using its anchor and hash. Use find_references to find callers, writes and implementations of a symbol. Output is one entry per line; lines starting with [WARN:...], [NOTE:...] or [STATUS:...] describe problems or caveats."
)]
impl ServerHandler for Server {}
