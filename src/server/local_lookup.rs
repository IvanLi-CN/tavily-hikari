use tavily_hikari::McpSessionBinding;

/// Local-only lookup result for a research request affinity record.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct HaResearchRequestLookup {
    pub key_id: String,
    pub token_id: String,
    pub expires_at: i64,
}

/// Resolve an MCP session binding owned by this node.
///
/// The dual-active peer fan-out was retired with the HA sync plane, so a miss
/// here is a real miss rather than a hint to query another node.
async fn lookup_active_mcp_session_local_or_peer(
    state: &Arc<AppState>,
    proxy_session_id: &str,
    token_id: Option<&str>,
) -> Result<Option<McpSessionBinding>, ProxyError> {
    state
        .proxy
        .get_active_mcp_session(proxy_session_id, token_id)
        .await
}

/// Resolve the research-request affinity record owned by this node.
async fn lookup_research_request_local_or_peer(
    state: &Arc<AppState>,
    request_id: &str,
) -> Result<Option<HaResearchRequestLookup>, ProxyError> {
    let affinity = state.proxy.get_research_request_affinity(request_id).await?;
    Ok(affinity.map(|(key_id, token_id, expires_at)| HaResearchRequestLookup {
        key_id,
        token_id,
        expires_at,
    }))
}
