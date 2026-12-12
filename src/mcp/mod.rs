//! `yrem mcp`: stdio MCP server (rmcp). One flat tool per CLI leaf command.

mod schema;
mod skill;

use std::sync::Arc;

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, ErrorData, GetSkillRequestParams, GetSkillResult, Implementation,
    ListResourcesResult, ListSkillsResult, PaginatedRequestParams, ReadResourceRequestParams,
    ReadResourceResponse, ServerCapabilities, ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde_json::Value;

pub use schema::{compact, compact_schema, compact_schema_with_aliases};

use crate::error::Result;
use crate::harness;
use crate::ops::{
    App, ConflictListArgs, ConflictResolveArgs, CorrectArgs, ForgetArgs, GraphRelateArgs,
    MemoryCurrentArgs, MemoryGetArgs, RecallArgs, RememberArgs, SessionCaptureArgs,
    SessionDigestArgs, ThinkArgs,
};

/// MCP server instructions (~170 tokens).
pub const INSTRUCTIONS: &str = include_str!("instructions.md");

type ToolResult = std::result::Result<CallToolResult, ErrorData>;

/// The MCP server: tools delegate to [`App`].
#[derive(Debug, Clone)]
pub struct Server {
    app: Arc<App>,
}

impl Server {
    #[must_use]
    pub fn new(app: App) -> Self {
        Self { app: Arc::new(app) }
    }

    /// The app a write goes through: it stamps the harness the connected client belongs to.
    ///
    /// A client of the discover era sends no `initialize`; its name comes in each request's
    /// `_meta` instead. Reading only the handshake left every row written from Claude Code in
    /// one week (2026-12) without a harness, while the CLI's rows kept theirs.
    fn writer(&self, ctx: &RequestContext<RoleServer>) -> App {
        let client = ctx
            .peer
            .peer_info()
            .map(|i| i.client_info.name.clone())
            .or_else(|| ctx.meta.client_info().map(|i| i.name));
        let harness = harness::for_mcp(&|k| std::env::var(k).ok(), client.as_deref());
        self.app.as_ref().clone().with_harness(harness)
    }

    /// Serves MCP on stdin / stdout until the client disconnects.
    ///
    /// # Errors
    /// Transport or protocol initialisation failures.
    pub async fn serve_stdio(self) -> anyhow::Result<()> {
        self.serve(rmcp::transport::stdio())
            .await?
            .waiting()
            .await?;
        Ok(())
    }
}

/// Runs `f` until it finishes or the request is cancelled. Cancelling drops the
/// future, which aborts the in-flight HTTP request.
async fn cancellable(
    ctx: &RequestContext<RoleServer>,
    f: impl AsyncFnOnce() -> Result<Value>,
) -> ToolResult {
    tokio::select! {
        () = ctx.ct.cancelled() => Err(ErrorData::internal_error("request cancelled", None)),
        r = f() => Ok(to_result(r)),
    }
}

/// Success → compact JSON text; library error → `isError` result with actionable text.
#[must_use]
pub fn to_result(r: Result<Value>) -> CallToolResult {
    match r {
        Ok(v) => CallToolResult::success(vec![ContentBlock::text(
            serde_json::to_string(&v).unwrap_or_default(),
        )]),
        Err(e) => CallToolResult::error(vec![ContentBlock::text(e.to_string())]),
    }
}

#[tool_router]
impl Server {
    #[tool(
        description = "Store a durable fact. Specific, self-contained text.",
        input_schema = compact_schema::<RememberArgs>(),
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    async fn remember(
        &self,
        Parameters(a): Parameters<RememberArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        let app = self.writer(&ctx);
        cancellable(&ctx, async || app.remember(a).await).await
    }

    #[tool(
        description = "Semantic search over memories. Ranked hits with 300-character snippets; memory_get for full text.",
        input_schema = compact_schema_with_aliases::<RecallArgs>(&[("limit", "top_k")]),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn recall(
        &self,
        Parameters(a): Parameters<RecallArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.recall_tool(a).await).await
    }

    #[tool(
        description = "Delete a memory by rid. Text stays on the server; cascade also forgets merge sources.",
        input_schema = compact_schema::<ForgetArgs>(),
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn forget(
        &self,
        Parameters(a): Parameters<ForgetArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.forget(a).await).await
    }

    #[tool(
        description = "Replace a changed fact. New record links the old rid and keeps created_at.",
        input_schema = compact_schema_with_aliases::<CorrectArgs>(&[("text", "new_text")]),
        annotations(read_only_hint = false, destructive_hint = true, open_world_hint = false)
    )]
    async fn correct(
        &self,
        Parameters(a): Parameters<CorrectArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        let app = self.writer(&ctx);
        cancellable(&ctx, async || app.correct(a).await).await
    }

    #[tool(
        description = "Detect conflicts between stored facts. Never merges memories.",
        input_schema = compact_schema::<ThinkArgs>(),
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    async fn think(
        &self,
        Parameters(a): Parameters<ThinkArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.think(a).await).await
    }

    #[tool(
        description = "Link two entities with a typed relation.",
        input_schema = compact_schema::<GraphRelateArgs>(),
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    async fn graph_relate(
        &self,
        Parameters(a): Parameters<GraphRelateArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.graph_relate(a).await).await
    }

    #[tool(
        description = "List open conflicts between stored facts.",
        input_schema = compact_schema::<ConflictListArgs>(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn conflict_list(
        &self,
        Parameters(a): Parameters<ConflictListArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.conflict_list(a).await).await
    }

    #[tool(
        description = "Resolve a conflict.",
        input_schema = compact_schema::<ConflictResolveArgs>(),
        annotations(read_only_hint = false, destructive_hint = true, idempotent_hint = true, open_world_hint = false)
    )]
    async fn conflict_resolve(
        &self,
        Parameters(a): Parameters<ConflictResolveArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.conflict_resolve(a).await).await
    }

    #[tool(
        description = "Session-start briefing: open decisions, conflicts, stale facts.",
        input_schema = compact_schema::<SessionDigestArgs>(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn session_digest(
        &self,
        Parameters(a): Parameters<SessionDigestArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.session_digest(a).await).await
    }

    #[tool(
        description = "Split a session summary into separate stored facts.",
        input_schema = compact_schema::<SessionCaptureArgs>(),
        annotations(read_only_hint = false, destructive_hint = false, open_world_hint = false)
    )]
    async fn session_capture(
        &self,
        Parameters(a): Parameters<SessionCaptureArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        let app = self.writer(&ctx);
        cancellable(&ctx, async || app.session_capture(a).await).await
    }

    #[tool(
        description = "Fetch one memory by rid.",
        input_schema = compact_schema::<MemoryGetArgs>(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn memory_get(
        &self,
        Parameters(a): Parameters<MemoryGetArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.memory_get(a).await).await
    }

    #[tool(
        description = "Latest value of a fact that changes over time.",
        input_schema = compact_schema::<MemoryCurrentArgs>(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn memory_current(
        &self,
        Parameters(a): Parameters<MemoryCurrentArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> ToolResult {
        cancellable(&ctx, async || self.app.memory_current(a).await).await
    }
}

#[tool_handler]
#[expect(clippy::unused_async_trait_impl, reason = "generated by rmcp macros")]
impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_skills()
                .build(),
        )
        .with_server_info(Implementation::new("yrem", env!("CARGO_PKG_VERSION")))
        .with_instructions(INSTRUCTIONS.to_owned())
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListSkillsResult, ErrorData> {
        Ok(skill::list_skills())
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetSkillResult, ErrorData> {
        skill::get_skill(&request.uri)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(skill::resources()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, ErrorData> {
        skill::read(&request.uri).map(Into::into)
    }
}
