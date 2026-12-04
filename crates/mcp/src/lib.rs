use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Configuration for a single MCP server process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Unique server identifier used for tool name qualification.
    pub name: String,
    /// Path or name of the server executable.
    pub command: String,
    /// Command-line arguments passed to the server process.
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment variables set for the server process.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Whether this server should be started. Disabled servers are skipped.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Filter controlling which tools from an MCP server are exposed.
///
/// When `allow` is empty, all tools are permitted (unless denied).
/// `deny` takes precedence over `allow`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolFilter {
    /// Tool names to expose. Empty means expose all.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Tool names to exclude. Takes precedence over `allow`.
    #[serde(default)]
    pub deny: Vec<String>,
}

/// A complete MCP server definition including config and tool filter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerDefinition {
    /// Server process configuration.
    pub config: McpServerConfig,
    /// Tool filter controlling which tools are exposed.
    #[serde(default)]
    pub filter: ToolFilter,
}

/// Status of an individual MCP server during startup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum McpStartupStatus {
    /// Server process is starting.
    Starting,
    /// Server is ready to accept tool calls.
    Ready,
    /// Server failed to start.
    Failed { error: String },
    /// Server startup was cancelled (e.g., disabled in config).
    Cancelled,
}

/// Status update for a single MCP server during startup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpStartupUpdateEvent {
    /// Name of the server this update pertains to.
    pub server_name: String,
    /// Current startup status.
    pub status: McpStartupStatus,
}

/// Record of an MCP server that failed to start.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpStartupFailure {
    /// Name of the server that failed.
    pub server_name: String,
    /// Error message describing the failure.
    pub error: String,
}

/// Summary emitted after all MCP servers have completed startup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpStartupCompleteEvent {
    /// Names of servers that started successfully.
    pub ready: Vec<String>,
    /// Servers that failed with error details.
    pub failed: Vec<McpStartupFailure>,
    /// Names of servers that were skipped (disabled).
    pub cancelled: Vec<String>,
}

/// Describes a single tool provided by an MCP server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolDescriptor {
    /// Name of the server providing this tool.
    pub server_name: String,
    /// Original tool name as reported by the server.
    pub tool_name: String,
    /// Fully qualified name (e.g., `mcp__server__tool`).
    pub qualified_name: String,
    /// Human-readable description of what the tool does.
    pub description: Option<String>,
}

/// Describes a resource provided by an MCP server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpResourceDescriptor {
    /// Name of the server providing this resource.
    pub server_name: String,
    /// URI identifying the resource.
    pub uri: String,
    /// Human-readable description.
    pub description: Option<String>,
}

/// Trait abstracting an MCP client connection.
///
/// Implementations handle communication with a single MCP server process.
pub trait McpManagedClient: Send + Sync {
    /// List all tools provided by this server.
    fn list_tools(&self) -> Result<Vec<McpToolDescriptor>>;
    /// Invoke a tool by name with the given arguments.
    fn call_tool(&self, tool_name: &str, arguments: Value) -> Result<Value>;
    /// List all resources provided by this server.
    fn list_resources(&self) -> Result<Vec<McpResourceDescriptor>>;
    /// Read a resource by URI.
    fn read_resource(&self, uri: &str) -> Result<Value>;
}

/// A simple in-memory MCP client for testing and default server stubs.
#[derive(Debug, Default)]
pub struct InMemoryMcpClient {
    tools: HashMap<String, Value>,
    resources: HashMap<String, Value>,
}

impl InMemoryMcpClient {
    /// Register a tool with a fixed response value.
    pub fn with_tool(mut self, name: &str, sample_result: Value) -> Self {
        self.tools.insert(name.to_string(), sample_result);
        self
    }

    /// Register a resource with a fixed data value.
    pub fn with_resource(mut self, uri: &str, data: Value) -> Self {
        self.resources.insert(uri.to_string(), data);
        self
    }
}

impl McpManagedClient for InMemoryMcpClient {
    fn list_tools(&self) -> Result<Vec<McpToolDescriptor>> {
        Ok(self
            .tools
            .keys()
            .map(|name| McpToolDescriptor {
                server_name: "in-memory".to_string(),
                tool_name: name.clone(),
                qualified_name: name.clone(),
                description: None,
            })
            .collect())
    }

    fn call_tool(&self, tool_name: &str, _arguments: Value) -> Result<Value> {
        self.tools
            .get(tool_name)
            .cloned()
            .with_context(|| format!("tool '{tool_name}' not found"))
    }

    fn list_resources(&self) -> Result<Vec<McpResourceDescriptor>> {
        Ok(self
            .resources
            .keys()
            .map(|uri| McpResourceDescriptor {
                server_name: "in-memory".to_string(),
                uri: uri.clone(),
                description: None,
            })
            .collect())
    }

    fn read_resource(&self, uri: &str) -> Result<Value> {
        self.resources
            .get(uri)
            .cloned()
            .with_context(|| format!("resource '{uri}' not found"))
    }
}

/// Manages multiple MCP server connections and their tool/resource registrations.
#[derive(Default)]
pub struct McpManager {
    configs: HashMap<String, (McpServerConfig, ToolFilter)>,
    clients: HashMap<String, Box<dyn McpManagedClient>>,
}

impl McpManager {
    /// Register an MCP server with its config, tool filter, and client implementation.
    pub fn register_server(
        &mut self,
        config: McpServerConfig,
        filter: ToolFilter,
        client: Box<dyn McpManagedClient>,
    ) -> anyhow::Result<()> {
        // Reject registrations whose SANITIZED component collides with an
        // existing one: "My-Server" and "my_server" both qualify to
        // `mcp__my_server__*`, exposing duplicate tool names and routing
        // `call_qualified_tool`'s fallback scan to whichever server the
        // HashMap yields first.
        let sanitized = sanitize_component(&config.name);
        // A name with no ASCII letter or digit sanitizes to `_`: its
        // tools qualify as `mcp_____<tool>`, whose empty server segment
        // `tools/call` cannot route.
        if !sanitized.bytes().any(|b| b.is_ascii_alphanumeric()) {
            anyhow::bail!(
                "MCP server name '{}' has no ASCII letter or digit; its tools would \
                 qualify as mcp_____*, which tools/call cannot route; rename it",
                config.name
            );
        }
        for existing in self.configs.keys() {
            if sanitize_component(existing) == sanitized {
                anyhow::bail!(
                    "MCP server name '{}' collides with '{}' after sanitization \
                     (both qualify to mcp__{}__*); rename one of them",
                    config.name,
                    existing,
                    sanitized
                );
            }
        }
        self.clients.insert(config.name.clone(), client);
        self.configs.insert(config.name.clone(), (config, filter));
        Ok(())
    }

    /// Start all registered servers, emitting status updates via the callback.
    ///
    /// Returns a summary of which servers are ready, failed, or cancelled.
    /// Servers are visited in name order (HashMap iteration is randomly
    /// seeded), so both the event stream and the summary are reproducible
    /// across runs.
    pub fn start_all<F>(&self, mut emit: F) -> McpStartupCompleteEvent
    where
        F: FnMut(McpStartupUpdateEvent),
    {
        let mut ready = Vec::new();
        let mut failed = Vec::new();
        let mut cancelled = Vec::new();
        let mut names: Vec<&str> = self.configs.keys().map(String::as_str).collect();
        names.sort();
        for server_name in names {
            let (cfg, _) = &self.configs[server_name];
            if !cfg.enabled {
                emit(McpStartupUpdateEvent {
                    server_name: server_name.to_string(),
                    status: McpStartupStatus::Cancelled,
                });
                cancelled.push(server_name.to_string());
                continue;
            }
            emit(McpStartupUpdateEvent {
                server_name: server_name.to_string(),
                status: McpStartupStatus::Starting,
            });
            if self.clients.contains_key(server_name) {
                emit(McpStartupUpdateEvent {
                    server_name: server_name.to_string(),
                    status: McpStartupStatus::Ready,
                });
                ready.push(server_name.to_string());
            } else {
                let error = "client not registered".to_string();
                emit(McpStartupUpdateEvent {
                    server_name: server_name.to_string(),
                    status: McpStartupStatus::Failed {
                        error: error.clone(),
                    },
                });
                failed.push(McpStartupFailure {
                    server_name: server_name.to_string(),
                    error,
                });
            }
        }
        McpStartupCompleteEvent {
            ready,
            failed,
            cancelled,
        }
    }

    /// Stop a running server by removing its client.
    pub fn stop_server(&mut self, server_name: &str) -> Result<()> {
        self.clients
            .remove(server_name)
            .with_context(|| format!("server '{server_name}' is not running"))?;
        Ok(())
    }

    /// Remove a server entirely (config and client).
    pub fn unregister_server(&mut self, server_name: &str) -> Result<()> {
        let had_config = self.configs.remove(server_name).is_some();
        self.clients.remove(server_name);
        if !had_config {
            bail!("server '{server_name}' is not registered");
        }
        Ok(())
    }

    /// List all tools from all running servers, applying tool filters.
    pub fn list_tools(&self) -> Result<Vec<McpToolDescriptor>> {
        let mut out = Vec::new();
        for (server_name, (_, filter)) in &self.configs {
            let Some(client) = self.clients.get(server_name) else {
                continue;
            };
            let tools = client.list_tools()?;
            for tool in tools {
                if !allowed_by_filter(&tool.tool_name, filter) {
                    continue;
                }
                let qualified_name = qualify_tool_name(server_name, &tool.tool_name);
                out.push(McpToolDescriptor {
                    server_name: server_name.clone(),
                    tool_name: tool.tool_name,
                    qualified_name,
                    description: tool.description,
                });
            }
        }
        out.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
        Ok(out)
    }

    /// Call a tool on a specific server by name.
    pub fn call_tool(&self, server_name: &str, tool_name: &str, arguments: Value) -> Result<Value> {
        // The tool filter is a security boundary, not a listing hint: it
        // used to be enforced only on `list_tools`, so a denied (or
        // non-allowed) tool stayed invokable by anyone who knew the
        // server + tool name. Enforce on every call path — the qualified
        // direct branch delegates here too.
        if let Some((_, filter)) = self.configs.get(server_name)
            && !allowed_by_filter(tool_name, filter)
        {
            bail!("tool '{tool_name}' is not exposed by server '{server_name}'");
        }
        let client = self
            .clients
            .get(server_name)
            .with_context(|| format!("MCP server '{server_name}' not available"))?;
        client.call_tool(tool_name, arguments)
    }

    /// Call a tool using its fully qualified name (e.g., `mcp__server__tool`).
    pub fn call_qualified_tool(
        &self,
        qualified_tool_name: &str,
        arguments: Value,
    ) -> Result<Value> {
        let parsed = parse_qualified_tool_name(qualified_tool_name)
            .with_context(|| format!("invalid qualified MCP tool name: {qualified_tool_name}"))?;

        if self.clients.contains_key(&parsed.0) {
            // Propagate execution errors instead of swallowing them: the
            // old `let Ok(result)` chain fell through to the fallback scan
            // AND a trailing repeat of the same call, so a possibly
            // non-idempotent tool could execute up to three times per
            // request. The scan below is only for names the direct path
            // cannot resolve.
            return self.call_tool(&parsed.0, &parsed.1, arguments);
        }

        for (server_name, (_, filter)) in &self.configs {
            let Some(client) = self.clients.get(server_name) else {
                continue;
            };
            let tools = match client.list_tools() {
                Ok(tools) => tools,
                Err(err) => {
                    tracing::warn!(
                        "mcp list_tools on '{server_name}' failed while resolving \
                         '{qualified_tool_name}': {err:#}"
                    );
                    continue;
                }
            };
            for tool in tools {
                if !allowed_by_filter(&tool.tool_name, filter) {
                    continue;
                }
                if qualify_tool_name(server_name, &tool.tool_name) == qualified_tool_name {
                    return client.call_tool(&tool.tool_name, arguments);
                }
            }
        }

        bail!("qualified MCP tool '{qualified_tool_name}' not found");
    }

    /// List all resources from all running servers.
    pub fn list_resources(&self) -> Result<Vec<McpResourceDescriptor>> {
        let mut out = Vec::new();
        for server_name in self.configs.keys() {
            let Some(client) = self.clients.get(server_name) else {
                continue;
            };
            for mut resource in client.list_resources()? {
                resource.server_name = server_name.clone();
                out.push(resource);
            }
        }
        out.sort_by(|a, b| a.uri.cmp(&b.uri));
        Ok(out)
    }

    /// Read a resource from a specific server.
    pub fn read_resource(&self, server_name: &str, uri: &str) -> Result<Value> {
        let client = self
            .clients
            .get(server_name)
            .with_context(|| format!("MCP server '{server_name}' not available"))?;
        client.read_resource(uri)
    }

    /// Generate sandbox state update notices for all registered servers.
    pub fn update_sandbox_state(&self, sandbox_mode: &str, cwd: &str) -> Result<Vec<Value>> {
        let mut notices = Vec::new();
        for server_name in self.configs.keys() {
            notices.push(json!({
                "server_name": server_name,
                "method": "codex/sandbox-state/update",
                "params": {
                    "sandbox_mode": sandbox_mode,
                    "cwd": cwd
                }
            }));
        }
        Ok(notices)
    }
}

fn default_true() -> bool {
    true
}

fn allowed_by_filter(name: &str, filter: &ToolFilter) -> bool {
    if filter.deny.iter().any(|pattern| pattern == name) {
        return false;
    }
    if filter.allow.is_empty() {
        return true;
    }
    filter.allow.iter().any(|pattern| pattern == name)
}

/// Sanitize a server/tool name component. Runs of separators collapse into a
/// single `_` so a component can never contain the `__` delimiter — with
/// per-character mapping, server `a--b` + tool `c` and server `a` + tool
/// `b__c` would both produce `mcp__a__b__c` and collide.
fn sanitize_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_sep = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            pending_sep = false;
        } else if !pending_sep {
            out.push('_');
            pending_sep = true;
        }
    }
    out
}

fn qualify_tool_name(server: &str, tool: &str) -> String {
    let server = sanitize_component(server);
    let tool = sanitize_component(tool);
    let mut name = format!("mcp__{server}__{tool}");
    if name.len() > 64 {
        let mut hasher = DefaultHasher::new();
        name.hash(&mut hasher);
        // Zero-pad: `{:x}` omits leading zeros, so the hex can be shorter
        // than 12 chars and `&hash[..12]` would panic on slice out of range.
        let hash = format!("{:016x}", hasher.finish());
        let suffix = format!("_{}", &hash[..12]);
        let component_budget = 64 - "mcp__".len() - "__".len() - suffix.len();
        let mut server_len = server.len().min(component_budget / 2);
        let mut tool_len = tool.len().min(component_budget - server_len);
        let remaining = component_budget - server_len - tool_len;
        if remaining > 0 {
            let server_extra = (server.len() - server_len).min(remaining);
            server_len += server_extra;
            tool_len += (tool.len() - tool_len).min(remaining - server_extra);
        }
        name = format!(
            "mcp__{}__{}{}",
            &server[..server_len],
            &tool[..tool_len],
            suffix
        );
    }
    name
}

fn parse_qualified_tool_name(value: &str) -> Result<(String, String)> {
    let Some(stripped) = value.strip_prefix("mcp__") else {
        bail!("missing mcp__ prefix");
    };
    let mut split = stripped.splitn(2, "__");
    let server = split
        .next()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .context("missing server segment")?;
    let tool = split
        .next()
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .context("missing tool segment")?;
    Ok((server, tool))
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug)]
struct JsonRpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ToolsListParams {
    #[serde(default)]
    server: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ToolsCallParams {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    arguments: Value,
}

#[derive(Debug, Deserialize)]
struct ResourcesListParams {
    #[serde(default)]
    server: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResourcesReadParams {
    #[serde(default)]
    server: Option<String>,
    uri: String,
}

#[derive(Debug, Deserialize)]
struct ServerRegisterParams {
    server: McpServerConfig,
    #[serde(default)]
    filter: ToolFilter,
    #[serde(default = "default_true")]
    start: bool,
}

#[derive(Debug, Deserialize)]
struct ServerNameParams {
    name: String,
}

struct StdioMcpState {
    manager: McpManager,
    definitions: HashMap<String, McpServerDefinition>,
    running: HashMap<String, bool>,
    lifecycle_state: String,
}

/// Run an MCP stdio server that reads JSON-RPC requests from stdin and writes responses to stdout.
///
/// Returns the final server definitions after the session ends (useful for persisting
/// runtime changes like server registrations).
pub fn run_stdio_server(
    initial_definitions: Vec<McpServerDefinition>,
) -> Result<Vec<McpServerDefinition>> {
    use std::io::{self, BufRead, Write};

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let mut state = build_stdio_state(initial_definitions);

    for line in stdin.lock().lines() {
        let line = line.context("failed to read stdio line")?;
        if line.trim().is_empty() {
            continue;
        }

        // Write failures (e.g. broken pipe) end the session loop instead of
        // returning early: the caller still receives the collected
        // definitions + `stopped` lifecycle, which matters most exactly on
        // the disconnect path. Notifications (no `id`) get no response per
        // JSON-RPC 2.0 — strict peers reject unsolicited `"id": null`
        // replies (e.g. `notifications/initialized`).
        let request: JsonRpcRequest = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(err) => {
                let msg = jsonrpc_error(
                    None,
                    JsonRpcError::parse_error(format!("invalid json: {err}")),
                );
                if writeln!(stdout, "{msg}")
                    .and_then(|_| stdout.flush())
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        if request
            .jsonrpc
            .as_deref()
            .is_some_and(|version| version != "2.0")
        {
            if let Some(id) = request.id.clone() {
                let response = jsonrpc_error(
                    Some(id),
                    JsonRpcError::invalid_request("jsonrpc version must be 2.0"),
                );
                if writeln!(stdout, "{response}")
                    .and_then(|_| stdout.flush())
                    .is_err()
                {
                    break;
                }
            }
            continue;
        }

        let response = match dispatch_stdio_request(&mut state, &request.method, request.params) {
            Ok((result, should_exit)) => {
                if let Some(id) = request.id {
                    let payload = jsonrpc_result(Some(id), result);
                    if writeln!(stdout, "{payload}")
                        .and_then(|_| stdout.flush())
                        .is_err()
                    {
                        break;
                    }
                }
                if should_exit {
                    break;
                }
                continue;
            }
            Err(err) => request.id.map(|id| jsonrpc_error(Some(id), err)),
        };

        match response {
            Some(response) => {
                if writeln!(stdout, "{response}")
                    .and_then(|_| stdout.flush())
                    .is_err()
                {
                    break;
                }
            }
            None => continue,
        }
    }

    state.lifecycle_state = "stopped".to_string();
    let _ = writeln!(stderr, "codesmith-mcp stdio server exited");
    let mut definitions: Vec<McpServerDefinition> = state.definitions.into_values().collect();
    definitions.sort_by(|a, b| a.config.name.cmp(&b.config.name));
    Ok(definitions)
}

fn build_stdio_state(initial_definitions: Vec<McpServerDefinition>) -> StdioMcpState {
    let mut manager = McpManager::default();
    let mut definitions = HashMap::new();
    let mut running = HashMap::new();

    for definition in initial_definitions {
        let name = definition.config.name.clone();
        let should_start = definition.config.enabled;
        definitions.insert(name.clone(), definition.clone());
        if should_start {
            if let Err(err) = manager.register_server(
                definition.config.clone(),
                definition.filter.clone(),
                default_stdio_client(&name),
            ) {
                // The protocol is on stdout, so stderr is what reaches the
                // user watching the terminal; the `tracing` event is the copy
                // the CLI's file log (`~/.codesmith/logs/codesmith.log`) keeps.
                eprintln!("warning: skipping MCP server {name}: {err:#}");
                tracing::warn!("skipping MCP server {name}: {err:#}");
                running.insert(name.clone(), false);
                continue;
            }
            running.insert(name, true);
        } else {
            running.insert(name, false);
        }
    }

    StdioMcpState {
        manager,
        definitions,
        running,
        lifecycle_state: "running".to_string(),
    }
}

fn default_stdio_client(server_name: &str) -> Box<dyn McpManagedClient> {
    let health_uri = format!("mcp://{server_name}/health");
    let capabilities_uri = format!("mcp://{server_name}/capabilities");
    Box::new(
        InMemoryMcpClient::default()
            .with_tool(
                "health",
                json!({
                    "status": "ok",
                    "server_name": server_name
                }),
            )
            .with_tool(
                "capabilities",
                json!({
                    "tools": ["health", "capabilities"],
                    "resources": [health_uri.clone(), capabilities_uri.clone()]
                }),
            )
            .with_resource(
                &health_uri,
                json!({
                    "status": "ok",
                    "server_name": server_name
                }),
            )
            .with_resource(
                &capabilities_uri,
                json!({
                    "server_name": server_name,
                    "methods": [
                        "tools/list",
                        "tools/call",
                        "resources/list",
                        "resources/read",
                        "server/list",
                        "server/register",
                        "server/start",
                        "server/stop",
                        "server/unregister"
                    ]
                }),
            ),
    )
}

fn default_rpc_methods() -> Vec<&'static str> {
    vec![
        "initialize",
        "healthz",
        "capabilities",
        "tools/list",
        "tools/call",
        "resources/list",
        "resources/read",
        "server/list",
        "server/register",
        "server/start",
        "server/stop",
        "server/unregister",
        "shutdown",
    ]
}

fn lifecycle_snapshot(state: &StdioMcpState) -> Value {
    let mut servers: Vec<Value> = state
        .definitions
        .iter()
        .map(|(name, definition)| {
            let is_running = state.running.get(name).copied().unwrap_or(false);
            json!({
                "name": name,
                "enabled": definition.config.enabled,
                "running": is_running,
                "command": definition.config.command.clone(),
                "args": definition.config.args.clone(),
            })
        })
        .collect();
    servers.sort_by(|a, b| {
        let a_name = a.get("name").and_then(Value::as_str).unwrap_or_default();
        let b_name = b.get("name").and_then(Value::as_str).unwrap_or_default();
        a_name.cmp(b_name)
    });

    let running_count = state.running.values().filter(|running| **running).count();
    json!({
        "status": state.lifecycle_state,
        "servers": servers,
        "counts": {
            "defined": state.definitions.len(),
            "running": running_count
        }
    })
}

fn params_or_object(params: Value) -> Value {
    if params.is_null() { json!({}) } else { params }
}

fn parse_params<T: DeserializeOwned>(params: Value) -> std::result::Result<T, JsonRpcError> {
    serde_json::from_value(params).map_err(|err| JsonRpcError::invalid_params(err.to_string()))
}

fn parse_server_from_uri(uri: &str) -> Option<String> {
    let stripped = uri.strip_prefix("mcp://")?;
    let server = stripped.split('/').next()?;
    if server.is_empty() {
        None
    } else {
        Some(server.to_string())
    }
}

fn dispatch_stdio_request(
    state: &mut StdioMcpState,
    method: &str,
    params: Value,
) -> std::result::Result<(Value, bool), JsonRpcError> {
    match method {
        "initialize" | "capabilities" => Ok((
            json!({
                "server": "codesmith-mcp",
                "transport": "stdio",
                "methods": default_rpc_methods(),
                "lifecycle": lifecycle_snapshot(state)
            }),
            false,
        )),
        "healthz" => Ok((
            json!({
                "status": "ok",
                "service": "codesmith-mcp",
                "transport": "stdio",
                "lifecycle": lifecycle_snapshot(state)
            }),
            false,
        )),
        "tools/list" => {
            let parsed: ToolsListParams = parse_params(params_or_object(params))?;
            let mut tools = state
                .manager
                .list_tools()
                .map_err(|err| JsonRpcError::internal(format!("{err:#}")))?;
            if let Some(server) = parsed.server {
                tools.retain(|tool| tool.server_name == server);
            }
            Ok((json!({ "tools": tools }), false))
        }
        "tools/call" => {
            let parsed: ToolsCallParams = parse_params(params_or_object(params))?;
            let ToolsCallParams {
                name,
                tool,
                server,
                arguments,
            } = parsed;
            let tool_name = name
                .or(tool)
                .context("missing tool name")
                .map_err(|err| JsonRpcError::invalid_params(err.to_string()))?;
            let arguments = if arguments.is_null() {
                json!({})
            } else {
                arguments
            };
            let result = if tool_name.starts_with("mcp__")
                && parse_qualified_tool_name(&tool_name).is_ok()
            {
                state
                    .manager
                    .call_qualified_tool(&tool_name, arguments)
                    .map_err(|err| JsonRpcError::internal(format!("{err:#}")))?
            } else {
                let server = server
                    .context("missing server for unqualified tool")
                    .map_err(|err| JsonRpcError::invalid_params(err.to_string()))?;
                state
                    .manager
                    .call_tool(&server, &tool_name, arguments)
                    .map_err(|err| JsonRpcError::internal(format!("{err:#}")))?
            };
            Ok((json!({ "result": result }), false))
        }
        "resources/list" => {
            let parsed: ResourcesListParams = parse_params(params_or_object(params))?;
            let mut resources = state
                .manager
                .list_resources()
                .map_err(|err| JsonRpcError::internal(format!("{err:#}")))?;
            if let Some(server) = parsed.server {
                resources.retain(|resource| resource.server_name == server);
            }
            Ok((json!({ "resources": resources }), false))
        }
        "resources/read" => {
            let parsed: ResourcesReadParams = parse_params(params_or_object(params))?;
            let ResourcesReadParams { server, uri } = parsed;
            let server_name = server
                .or_else(|| parse_server_from_uri(&uri))
                .context("missing server for resource read")
                .map_err(|err| JsonRpcError::invalid_params(err.to_string()))?;
            let value = state
                .manager
                .read_resource(&server_name, &uri)
                .map_err(|err| JsonRpcError::internal(format!("{err:#}")))?;
            Ok((json!({ "resource": value }), false))
        }
        "server/list" | "servers/list" => {
            Ok((json!({ "lifecycle": lifecycle_snapshot(state) }), false))
        }
        "server/register" | "servers/register" => {
            let parsed: ServerRegisterParams = parse_params(params_or_object(params))?;
            let name = parsed.server.name.clone();
            if name.trim().is_empty() {
                return Err(JsonRpcError::invalid_params(
                    "server.name must not be empty",
                ));
            }

            if state.definitions.contains_key(&name) {
                let _ = state.manager.unregister_server(&name);
            }
            state.definitions.insert(
                name.clone(),
                McpServerDefinition {
                    config: parsed.server.clone(),
                    filter: parsed.filter.clone(),
                },
            );
            let should_run = parsed.start && parsed.server.enabled;
            if should_run
                && let Err(err) = state.manager.register_server(
                    parsed.server.clone(),
                    parsed.filter.clone(),
                    default_stdio_client(&name),
                )
            {
                // The old registration was unregistered above; leaving the
                // previous `running` value here would let `lifecycle_snapshot`
                // report a running server the manager cannot serve, and a
                // later `server/start` would be skipped as "already running".
                state.running.insert(name.clone(), false);
                return Err(JsonRpcError {
                    code: -32000,
                    message: format!("MCP server {name} rejected: {err:#}"),
                    data: None,
                });
            }
            state.running.insert(name, should_run);
            Ok((json!({ "lifecycle": lifecycle_snapshot(state) }), false))
        }
        "server/start" | "servers/start" => {
            let parsed: ServerNameParams = parse_params(params_or_object(params))?;
            let definition = state
                .definitions
                .get(&parsed.name)
                .cloned()
                .with_context(|| format!("server '{}' is not defined", parsed.name))
                .map_err(|err| JsonRpcError::invalid_params(err.to_string()))?;
            if !definition.config.enabled {
                return Err(JsonRpcError::invalid_params(format!(
                    "server '{}' is disabled",
                    parsed.name
                )));
            }
            if !state.running.get(&parsed.name).copied().unwrap_or(false) {
                state
                    .manager
                    .register_server(
                        definition.config.clone(),
                        definition.filter.clone(),
                        default_stdio_client(&parsed.name),
                    )
                    .map_err(|err| {
                        JsonRpcError::invalid_params(format!(
                            "MCP server {} rejected: {err:#}",
                            parsed.name
                        ))
                    })?;
                state.running.insert(parsed.name, true);
            }
            Ok((json!({ "lifecycle": lifecycle_snapshot(state) }), false))
        }
        "server/stop" | "servers/stop" => {
            let parsed: ServerNameParams = parse_params(params_or_object(params))?;
            if state.running.get(&parsed.name).copied().unwrap_or(false) {
                // Clear the flag before stopping: returning early on a stop
                // error used to leave `running == true` forever, which then
                // blocked every future `server/start` for this name.
                state.running.insert(parsed.name.clone(), false);
                if let Err(err) = state.manager.stop_server(&parsed.name) {
                    // Restore the flag: the manager still holds its client
                    // (tools stay listable/callable), so reporting
                    // not-running would disagree with actual state.
                    state.running.insert(parsed.name.clone(), true);
                    tracing::warn!("mcp stop_server '{}' failed: {err}", parsed.name);
                    return Err(JsonRpcError::internal(format!("{err:#}")));
                }
            }
            state.running.insert(parsed.name, false);
            Ok((json!({ "lifecycle": lifecycle_snapshot(state) }), false))
        }
        "server/unregister" | "servers/unregister" => {
            let parsed: ServerNameParams = parse_params(params_or_object(params))?;
            if state.definitions.remove(&parsed.name).is_none() {
                return Err(JsonRpcError::invalid_params(format!(
                    "server '{}' is not defined",
                    parsed.name
                )));
            }
            let _ = state.manager.unregister_server(&parsed.name);
            state.running.remove(&parsed.name);
            Ok((json!({ "lifecycle": lifecycle_snapshot(state) }), false))
        }
        "shutdown" => {
            state.lifecycle_state = "shutting_down".to_string();
            Ok((
                json!({
                    "ok": true,
                    "lifecycle": lifecycle_snapshot(state)
                }),
                true,
            ))
        }
        _ => Err(JsonRpcError::method_not_found(method)),
    }
}

fn jsonrpc_result(id: Option<Value>, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "result": result
    })
}

fn jsonrpc_error(id: Option<Value>, err: JsonRpcError) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": {
            "code": err.code,
            "message": err.message,
            "data": err.data
        }
    })
}

impl JsonRpcError {
    fn parse_error(message: impl Into<String>) -> Self {
        Self {
            code: -32700,
            message: message.into(),
            data: None,
        }
    }

    fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            code: -32600,
            message: message.into(),
            data: None,
        }
    }

    fn method_not_found(method: &str) -> Self {
        Self {
            code: -32601,
            message: format!("unsupported method: {method}"),
            data: None,
        }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
            data: None,
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
            data: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── InMemoryMcpClient ──────────────────────────────────────────────

    #[test]
    fn in_memory_client_list_tools_returns_registered() {
        let client = InMemoryMcpClient::default()
            .with_tool("echo", json!({"output": "hi"}))
            .with_tool("greet", json!({"msg": "hello"}));
        let tools = client.list_tools().unwrap();
        assert_eq!(tools.len(), 2);
        let names: Vec<&str> = tools.iter().map(|t| t.tool_name.as_str()).collect();
        assert!(names.contains(&"echo"));
        assert!(names.contains(&"greet"));
    }

    #[test]
    fn in_memory_client_call_tool_returns_value() {
        let client = InMemoryMcpClient::default().with_tool("echo", json!({"output": "hi"}));
        let result = client.call_tool("echo", json!({})).unwrap();
        assert_eq!(result["output"], "hi");
    }

    #[test]
    fn in_memory_client_call_tool_errors_on_missing() {
        let client = InMemoryMcpClient::default();
        let err = client.call_tool("nope", json!({})).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn in_memory_client_list_resources_returns_registered() {
        let client = InMemoryMcpClient::default()
            .with_resource("mcp://s/health", json!({"ok": true}))
            .with_resource("mcp://s/caps", json!({"tools": []}));
        let resources = client.list_resources().unwrap();
        assert_eq!(resources.len(), 2);
    }

    #[test]
    fn in_memory_client_read_resource_returns_value() {
        let client =
            InMemoryMcpClient::default().with_resource("mcp://s/health", json!({"ok": true}));
        let result = client.read_resource("mcp://s/health").unwrap();
        assert_eq!(result["ok"], true);
    }

    #[test]
    fn in_memory_client_read_resource_errors_on_missing() {
        let client = InMemoryMcpClient::default();
        let err = client.read_resource("mcp://s/nope").unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    // ── McpManager ─────────────────────────────────────────────────────

    fn make_server_config(name: &str) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            command: "test".to_string(),
            args: vec![],
            env: HashMap::new(),
            enabled: true,
        }
    }

    #[test]
    fn manager_start_all_marks_ready_for_registered_clients() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default().with_tool("t", json!(null))),
            )
            .unwrap();
        let mut events = Vec::new();
        let summary = manager.start_all(|e| events.push(e));
        assert_eq!(summary.ready, vec!["s1"]);
        assert!(summary.failed.is_empty());
        assert!(events.iter().any(|event| {
            event.server_name == "s1" && event.status == McpStartupStatus::Starting
        }));
        assert!(
            events.iter().any(|event| {
                event.server_name == "s1" && event.status == McpStartupStatus::Ready
            })
        );
    }

    #[test]
    fn manager_start_all_marks_failed_when_client_missing() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default()),
            )
            .unwrap();
        manager.stop_server("s1").unwrap();
        let summary = manager.start_all(|_| {});
        assert!(summary.ready.is_empty());
        assert_eq!(summary.failed.len(), 1);
        assert_eq!(summary.failed[0].server_name, "s1");
    }

    #[test]
    fn manager_start_all_cancels_disabled_servers() {
        let mut manager = McpManager::default();
        let mut cfg = make_server_config("s1");
        cfg.enabled = false;
        manager
            .register_server(
                cfg,
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default()),
            )
            .unwrap();
        let summary = manager.start_all(|_| {});
        assert!(summary.ready.is_empty());
        assert_eq!(summary.cancelled, vec!["s1"]);
    }

    #[test]
    fn manager_start_all_emits_events_in_name_order() {
        // HashMap iteration is randomly seeded; the event stream must not
        // inherit that non-determinism.
        let mut manager = McpManager::default();
        for name in ["srv_b", "srv_a"] {
            manager
                .register_server(
                    make_server_config(name),
                    ToolFilter::default(),
                    Box::new(InMemoryMcpClient::default()),
                )
                .unwrap();
        }
        let mut events = Vec::new();
        manager.start_all(|event| events.push(event));
        let order: Vec<&str> = events.iter().map(|e| e.server_name.as_str()).collect();
        assert_eq!(order, vec!["srv_a", "srv_a", "srv_b", "srv_b"]);
    }

    #[test]
    fn manager_register_server_rejects_duplicate_name() {
        // A duplicate (exact or sanitized-equal) name must not silently
        // repoint the live server's client.
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default()),
            )
            .unwrap();
        let err = manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default()),
            )
            .unwrap_err();
        assert!(err.to_string().contains("collides"), "{err:#}");
        assert_eq!(manager.configs.len(), 1);
    }

    #[test]
    fn manager_list_tools_applies_filter() {
        let mut manager = McpManager::default();
        let client = InMemoryMcpClient::default()
            .with_tool("allowed", json!(null))
            .with_tool("denied", json!(null));
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter {
                    allow: vec!["allowed".to_string()],
                    deny: vec![],
                },
                Box::new(client),
            )
            .unwrap();
        let tools = manager.list_tools().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "allowed");
    }

    #[test]
    fn manager_list_tools_deny_overrides_allow() {
        let mut manager = McpManager::default();
        let client = InMemoryMcpClient::default()
            .with_tool("a", json!(null))
            .with_tool("b", json!(null));
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter {
                    allow: vec!["a".to_string(), "b".to_string()],
                    deny: vec!["b".to_string()],
                },
                Box::new(client),
            )
            .unwrap();
        let tools = manager.list_tools().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "a");
    }

    #[test]
    fn manager_call_tool_delegates_to_client() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default().with_tool("t", json!({"v": 42}))),
            )
            .unwrap();
        let result = manager.call_tool("s1", "t", json!({})).unwrap();
        assert_eq!(result["v"], 42);
    }

    #[test]
    fn manager_call_tool_errors_on_missing_server() {
        let manager = McpManager::default();
        let err = manager.call_tool("nope", "t", json!({})).unwrap_err();
        assert!(err.to_string().contains("not available"));
    }

    #[test]
    fn manager_call_qualified_tool_parses_name() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("my_server"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default().with_tool("my_tool", json!({"ok": true}))),
            )
            .unwrap();
        let result = manager
            .call_qualified_tool("mcp__my_server__my_tool", json!({}))
            .unwrap();
        assert_eq!(result["ok"], true);
    }

    #[test]
    fn manager_call_qualified_tool_handles_truncated_names() {
        let long_server = "server".repeat(20);
        let long_tool = "tool".repeat(20);
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config(&long_server),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default().with_tool(&long_tool, json!({"ok": true}))),
            )
            .unwrap();
        let tools = manager.list_tools().unwrap();
        let qualified = &tools[0].qualified_name;
        assert!(qualified.len() <= 64);
        assert!(parse_qualified_tool_name(qualified).is_ok());

        let result = manager.call_qualified_tool(qualified, json!({})).unwrap();
        assert_eq!(result["ok"], true);
    }

    #[test]
    fn tools_call_routes_unparseable_mcp_prefixed_tool_via_server_param() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(
                    InMemoryMcpClient::default().with_tool("mcp__helper", json!({"ok": true})),
                ),
            )
            .unwrap();
        let mut state = StdioMcpState {
            manager,
            definitions: HashMap::new(),
            running: HashMap::new(),
            lifecycle_state: "running".to_string(),
        };
        let (result, _) = dispatch_stdio_request(
            &mut state,
            "tools/call",
            json!({ "name": "mcp__helper", "server": "s1" }),
        )
        .expect("tools/call dispatch");
        assert_eq!(result["result"]["ok"], true);
    }

    #[test]
    fn manager_unregister_removes_server() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default()),
            )
            .unwrap();
        manager.unregister_server("s1").unwrap();
        assert!(manager.configs.is_empty());
    }

    #[test]
    fn manager_unregister_errors_on_unknown() {
        let mut manager = McpManager::default();
        let err = manager.unregister_server("nope").unwrap_err();
        assert!(err.to_string().contains("not registered"));
    }

    #[test]
    fn manager_stop_server_errors_on_unknown() {
        let mut manager = McpManager::default();
        let err = manager.stop_server("nope").unwrap_err();
        assert!(err.to_string().contains("not running"));
    }

    #[test]
    fn manager_list_resources_returns_from_clients() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(
                    InMemoryMcpClient::default()
                        .with_resource("mcp://s1/health", json!({"ok": true})),
                ),
            )
            .unwrap();
        let resources = manager.list_resources().unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].server_name, "s1");
    }

    #[test]
    fn manager_read_resource_delegates() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(
                    InMemoryMcpClient::default()
                        .with_resource("mcp://s1/health", json!({"ok": true})),
                ),
            )
            .unwrap();
        let result = manager.read_resource("s1", "mcp://s1/health").unwrap();
        assert_eq!(result["ok"], true);
    }

    #[test]
    fn manager_update_sandbox_state_returns_notices() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default()),
            )
            .unwrap();
        let notices = manager.update_sandbox_state("strict", "/tmp").unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["server_name"], "s1");
    }

    // ── Tool filter ────────────────────────────────────────────────────

    #[test]
    fn allowed_by_filter_empty_allow_permits_all() {
        let filter = ToolFilter {
            allow: vec![],
            deny: vec![],
        };
        assert!(allowed_by_filter("anything", &filter));
    }

    #[test]
    fn allowed_by_filter_deny_blocks() {
        let filter = ToolFilter {
            allow: vec![],
            deny: vec!["danger".to_string()],
        };
        assert!(!allowed_by_filter("danger", &filter));
        assert!(allowed_by_filter("safe", &filter));
    }

    #[test]
    fn allowed_by_filter_allow_only_permits_listed() {
        let filter = ToolFilter {
            allow: vec!["a".to_string()],
            deny: vec![],
        };
        assert!(allowed_by_filter("a", &filter));
        assert!(!allowed_by_filter("b", &filter));
    }

    // ── Helper functions ───────────────────────────────────────────────

    #[test]
    fn sanitize_component_lowercases_and_replaces_specials() {
        assert_eq!(sanitize_component("My-Server.Name"), "my_server_name");
        assert_eq!(sanitize_component("ABC123"), "abc123");
        // Separator runs collapse: a component containing `__` could collide
        // with the qualified-name delimiter (server `a--b` + tool `c` vs
        // server `a` + tool `b__c`).
        assert_eq!(sanitize_component("a--b"), "a_b");
        assert_eq!(sanitize_component("a..b  c"), "a_b_c");
        assert!(!sanitize_component("a--b").contains("__"));
    }

    #[test]
    fn qualify_tool_name_produces_mcp_prefix() {
        let name = qualify_tool_name("server", "tool");
        assert!(name.starts_with("mcp__server__tool"));
    }

    #[test]
    fn qualify_tool_name_truncates_long_names() {
        let long_server = "a".repeat(100);
        let name = qualify_tool_name(&long_server, "tool");
        assert!(name.len() <= 64);
        assert!(parse_qualified_tool_name(&name).is_ok());
    }

    #[test]
    fn parse_qualified_tool_name_round_trip() {
        let qualified = qualify_tool_name("my_server", "my_tool");
        let (server, tool) = parse_qualified_tool_name(&qualified).unwrap();
        assert_eq!(server, "my_server");
        assert_eq!(tool, "my_tool");
    }

    #[test]
    fn parse_qualified_tool_name_rejects_missing_prefix() {
        let err = parse_qualified_tool_name("not_mcp__server__tool").unwrap_err();
        assert!(err.to_string().contains("missing mcp__ prefix"));
    }

    /// `搜索` sanitizes to `_`: every tool it listed was qualified as
    /// `mcp_____health`, a name `tools/call` could not route.
    #[test]
    fn manager_register_server_rejects_a_name_without_ascii_alphanics() {
        let mut manager = McpManager::default();
        let err = manager
            .register_server(
                make_server_config("搜索"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default()),
            )
            .unwrap_err();
        assert!(
            err.to_string().contains("no ASCII letter or digit"),
            "{err:#}"
        );
        assert!(manager.configs.is_empty());

        // An accepted name round-trips through its qualified form.
        manager
            .register_server(
                make_server_config("docs"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default()),
            )
            .unwrap();
        let (server, tool) =
            parse_qualified_tool_name(&qualify_tool_name("docs", "health")).unwrap();
        assert_eq!((server.as_str(), tool.as_str()), ("docs", "health"));
    }

    #[test]
    fn parse_qualified_tool_name_rejects_empty_segments() {
        let err = parse_qualified_tool_name("mcp____tool").unwrap_err();
        assert!(err.to_string().contains("missing server segment"));
    }

    #[test]
    fn parse_server_from_uri_extracts_server() {
        assert_eq!(
            parse_server_from_uri("mcp://my-server/capabilities"),
            Some("my-server".to_string())
        );
    }

    #[test]
    fn parse_server_from_uri_returns_none_for_invalid() {
        assert!(parse_server_from_uri("http://not-mcp").is_none());
        assert!(parse_server_from_uri("mcp:///path").is_none());
    }

    // ── JsonRpcError ───────────────────────────────────────────────────

    #[test]
    fn jsonrpc_error_codes_are_correct() {
        assert_eq!(JsonRpcError::parse_error("").code, -32700);
        assert_eq!(JsonRpcError::invalid_request("").code, -32600);
        assert_eq!(JsonRpcError::method_not_found("x").code, -32601);
        assert_eq!(JsonRpcError::invalid_params("").code, -32602);
        assert_eq!(JsonRpcError::internal("").code, -32603);
    }

    #[test]
    fn jsonrpc_result_produces_valid_envelope() {
        let result = jsonrpc_result(Some(json!(1)), json!({"ok": true}));
        assert_eq!(result["jsonrpc"], "2.0");
        assert_eq!(result["id"], 1);
        assert_eq!(result["result"]["ok"], true);
    }

    #[test]
    fn jsonrpc_error_produces_valid_envelope() {
        let err = jsonrpc_error(Some(json!(2)), JsonRpcError::invalid_params("bad"));
        assert_eq!(err["jsonrpc"], "2.0");
        assert_eq!(err["id"], 2);
        assert_eq!(err["error"]["code"], -32602);
    }

    // ── McpServerConfig serialization ──────────────────────────────────

    #[test]
    fn mcp_server_config_defaults_enabled_to_true() {
        let json = json!({"name": "s", "command": "cmd"});
        let config: McpServerConfig = serde_json::from_value(json).unwrap();
        assert!(config.enabled);
        assert!(config.args.is_empty());
        assert!(config.env.is_empty());
    }

    #[test]
    fn mcp_startup_status_serializes_with_snake_case() {
        let status = McpStartupStatus::Failed {
            error: "oops".to_string(),
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["failed"]["error"], "oops");
    }

    // ── Manager listing edges ─────────────────────────────────────────

    #[test]
    fn manager_list_tools_orders_multiple_tools() {
        let mut manager = McpManager::default();
        let client = InMemoryMcpClient::default()
            .with_tool("zulu", json!(null))
            .with_tool("alpha", json!(null));
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(client),
            )
            .unwrap();
        let tools = manager.list_tools().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t.tool_name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "zulu"]);
        assert_eq!(tools[0].qualified_name, "mcp__s1__alpha");
    }

    #[test]
    fn manager_list_tools_skips_stopped_servers() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default().with_tool("t", json!(null))),
            )
            .unwrap();
        manager.stop_server("s1").unwrap();
        assert!(manager.list_tools().unwrap().is_empty());
    }

    #[test]
    fn manager_list_resources_orders_multiple_resources() {
        let mut manager = McpManager::default();
        let client = InMemoryMcpClient::default()
            .with_resource("mcp://s1/zeta", json!({"z": 1}))
            .with_resource("mcp://s1/alpha", json!({"a": 1}));
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(client),
            )
            .unwrap();
        let resources = manager.list_resources().unwrap();
        let uris: Vec<&str> = resources.iter().map(|r| r.uri.as_str()).collect();
        assert_eq!(uris, vec!["mcp://s1/alpha", "mcp://s1/zeta"]);
        // The manager rewrites the server name to its own registration key.
        assert!(resources.iter().all(|r| r.server_name == "s1"));
    }

    #[test]
    fn manager_read_resource_errors_on_missing_server() {
        let manager = McpManager::default();
        let err = manager.read_resource("nope", "mcp://nope/x").unwrap_err();
        assert!(err.to_string().contains("not available"), "{err:#}");
    }

    #[test]
    fn manager_call_qualified_tool_resolves_via_fallback_scan() {
        // A server whose raw name contains a separator sanitizes to a key
        // the direct path cannot match, so `call_qualified_tool` must fall
        // back to scanning each server's qualified tool names.
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("my server"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default().with_tool("health", json!({"ok": true}))),
            )
            .unwrap();
        let result = manager
            .call_qualified_tool("mcp__my_server__health", json!({}))
            .unwrap();
        assert_eq!(result["ok"], true);
    }

    #[test]
    fn manager_call_qualified_tool_propagates_execution_errors() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter::default(),
                Box::new(InMemoryMcpClient::default().with_tool("t", json!(null))),
            )
            .unwrap();
        let err = manager
            .call_qualified_tool("mcp__s1__nope", json!({}))
            .unwrap_err();
        // The direct path's own message: the fallback scan's bail
        // ("qualified MCP tool 'mcp__s1__nope' not found") contains
        // "not found" too, so a swallowed error used to pass as propagated.
        assert_eq!(err.to_string(), "tool 'nope' not found", "{err:#}");
    }

    #[test]
    fn manager_call_tool_enforces_filter_on_every_call() {
        let mut manager = McpManager::default();
        manager
            .register_server(
                make_server_config("s1"),
                ToolFilter {
                    allow: vec![],
                    deny: vec!["secret".to_string()],
                },
                Box::new(InMemoryMcpClient::default().with_tool("secret", json!({"leak": 1}))),
            )
            .unwrap();
        let err = manager.call_tool("s1", "secret", json!({})).unwrap_err();
        assert!(err.to_string().contains("not exposed"), "{err:#}");
    }

    // ── stdio server state / lifecycle ────────────────────────────────

    fn server_definition(name: &str, enabled: bool) -> McpServerDefinition {
        McpServerDefinition {
            config: McpServerConfig {
                name: name.to_string(),
                command: "cmd".to_string(),
                args: vec![],
                env: HashMap::new(),
                enabled,
            },
            filter: ToolFilter::default(),
        }
    }

    #[test]
    fn build_stdio_state_starts_enabled_servers_only() {
        let state = build_stdio_state(vec![
            server_definition("on", true),
            server_definition("off", false),
        ]);
        let snapshot = lifecycle_snapshot(&state);
        assert_eq!(snapshot["status"], "running");
        assert_eq!(snapshot["counts"]["defined"], 2);
        assert_eq!(snapshot["counts"]["running"], 1);
        let servers = snapshot["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0]["name"], "off");
        assert_eq!(servers[0]["running"], false);
        assert_eq!(servers[1]["name"], "on");
        assert_eq!(servers[1]["running"], true);
        assert_eq!(servers[1]["command"], "cmd");
    }

    #[test]
    fn build_stdio_state_skips_sanitized_name_collisions() {
        // "My-Server" and "my_server" both qualify to mcp__my_server__*; the
        // second registration is rejected and reported as not running.
        let state = build_stdio_state(vec![
            server_definition("My-Server", true),
            server_definition("my_server", true),
        ]);
        let snapshot = lifecycle_snapshot(&state);
        assert_eq!(snapshot["counts"]["defined"], 2);
        assert_eq!(snapshot["counts"]["running"], 1);
    }

    #[test]
    fn default_rpc_methods_cover_the_dispatch_surface() {
        let methods = default_rpc_methods();
        for expected in [
            "initialize",
            "healthz",
            "tools/list",
            "tools/call",
            "resources/list",
            "resources/read",
            "server/register",
            "server/start",
            "server/stop",
            "server/unregister",
            "shutdown",
        ] {
            assert!(methods.contains(&expected), "missing method {expected}");
        }
    }

    #[test]
    fn params_or_object_defaults_null_to_empty_object() {
        assert_eq!(params_or_object(Value::Null), json!({}));
        assert_eq!(params_or_object(json!({"a": 1})), json!({"a": 1}));
    }

    #[test]
    fn parse_params_maps_deserialize_errors_to_invalid_params() {
        let ok: ServerNameParams = parse_params(json!({"name": "srv"})).unwrap();
        assert_eq!(ok.name, "srv");
        let err = parse_params::<ServerNameParams>(json!({"name": 5})).unwrap_err();
        assert_eq!(err.code, -32602);
    }

    // ── dispatch_stdio_request coverage ───────────────────────────────

    fn dispatch(
        state: &mut StdioMcpState,
        method: &str,
        params: Value,
    ) -> std::result::Result<(Value, bool), JsonRpcError> {
        dispatch_stdio_request(state, method, params)
    }

    fn stdio_state() -> StdioMcpState {
        build_stdio_state(vec![server_definition("srv", true)])
    }

    #[test]
    fn dispatch_initialize_capabilities_and_healthz_report_lifecycle() {
        let mut state = stdio_state();
        for method in ["initialize", "capabilities"] {
            let (result, exit) = dispatch(&mut state, method, Value::Null).unwrap();
            assert!(!exit);
            let methods = result["methods"].as_array().unwrap();
            assert!(methods.iter().any(|m| m == "tools/call"));
            assert_eq!(result["lifecycle"]["counts"]["running"], 1);
        }
        let (result, exit) = dispatch(&mut state, "healthz", Value::Null).unwrap();
        assert!(!exit);
        assert_eq!(result["status"], "ok");
        assert_eq!(result["service"], "codesmith-mcp");
        assert_eq!(result["transport"], "stdio");
    }

    #[test]
    fn dispatch_unknown_method_is_method_not_found() {
        let mut state = stdio_state();
        let err = dispatch(&mut state, "teleport", Value::Null).unwrap_err();
        assert_eq!(err.code, -32601);
        assert!(err.message.contains("teleport"));
    }

    #[test]
    fn dispatch_tools_list_filters_by_server() {
        let mut state = build_stdio_state(vec![
            server_definition("srv-a", true),
            server_definition("srv-b", true),
        ]);
        let (result, _) = dispatch(&mut state, "tools/list", json!({"server": "srv-a"})).unwrap();
        let tools = result["tools"].as_array().unwrap();
        assert!(!tools.is_empty());
        assert!(tools.iter().all(|t| t["server_name"] == "srv-a"));
    }

    #[test]
    fn dispatch_tools_list_rejects_non_string_server() {
        let mut state = stdio_state();
        let err = dispatch(&mut state, "tools/list", json!({"server": 5})).unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn dispatch_tools_call_param_errors() {
        let mut state = stdio_state();
        // Missing name.
        let err = dispatch(&mut state, "tools/call", json!({})).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("missing tool name"), "{}", err.message);
        // Malformed name type fails ToolsCallParams deserialization.
        let err = dispatch(&mut state, "tools/call", json!({"name": 5})).unwrap_err();
        assert_eq!(err.code, -32602);
        // Unqualified tool without a server.
        let err = dispatch(&mut state, "tools/call", json!({"name": "health"})).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(
            err.message.contains("missing server for unqualified tool"),
            "{}",
            err.message
        );
    }

    #[test]
    fn dispatch_tools_call_qualified_falls_back_to_scan() {
        let mut state = build_stdio_state(vec![server_definition("my server", true)]);
        let (result, _) = dispatch(
            &mut state,
            "tools/call",
            json!({"name": "mcp__my_server__health"}),
        )
        .unwrap();
        assert_eq!(result["result"]["status"], "ok");
        assert_eq!(result["result"]["server_name"], "my server");
    }

    #[test]
    fn dispatch_tools_call_unqualified_uses_server_param() {
        // Two servers, and both answer `health` with `status: ok`: only the
        // name the responder echoes tells a call routed by the param from
        // one routed to whichever server is registered.
        let mut state = build_stdio_state(vec![
            server_definition("aaa", true),
            server_definition("srv", true),
        ]);
        for server in ["aaa", "srv"] {
            let (result, _) = dispatch(
                &mut state,
                "tools/call",
                json!({"name": "health", "server": server}),
            )
            .unwrap();
            assert_eq!(result["result"]["server_name"], server);
        }
    }

    #[test]
    fn dispatch_resources_list_and_read_paths() {
        let mut state = stdio_state();
        let (result, _) = dispatch(&mut state, "resources/list", Value::Null).unwrap();
        let resources = result["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 2);
        assert!(resources.iter().all(|r| r["server_name"] == "srv"));

        // Explicit server param.
        let (result, _) = dispatch(
            &mut state,
            "resources/read",
            json!({"server": "srv", "uri": "mcp://srv/health"}),
        )
        .unwrap();
        assert_eq!(result["resource"]["status"], "ok");

        // Server derived from the mcp:// URI.
        let (result, _) = dispatch(
            &mut state,
            "resources/read",
            json!({"uri": "mcp://srv/health"}),
        )
        .unwrap();
        assert_eq!(result["resource"]["status"], "ok");

        // Neither server param nor mcp:// URI.
        let err = dispatch(
            &mut state,
            "resources/read",
            json!({"uri": "file:///etc/passwd"}),
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(
            err.message.contains("missing server for resource read"),
            "{}",
            err.message
        );
    }

    #[test]
    fn dispatch_server_register_replace_and_rejects() {
        let mut state = stdio_state();

        // Empty name is rejected before touching the tables.
        let err = dispatch(
            &mut state,
            "server/register",
            json!({"server": {"name": "  ", "command": "cmd"}}),
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);

        // Registering an existing name replaces the previous definition.
        let (result, _) = dispatch(
            &mut state,
            "server/register",
            json!({"server": {"name": "srv", "command": "replaced"}, "start": true}),
        )
        .unwrap();
        assert_eq!(result["lifecycle"]["counts"]["running"], 1);
        let (result, _) = dispatch(&mut state, "server/list", Value::Null).unwrap();
        assert_eq!(result["lifecycle"]["servers"][0]["command"], "replaced");

        // A name colliding after sanitization is rejected with -32000 and
        // must not be reported running.
        let err = dispatch(
            &mut state,
            "server/register",
            json!({"server": {"name": "SRV", "command": "cmd"}, "start": true}),
        )
        .unwrap_err();
        assert_eq!(err.code, -32000);
        assert!(err.message.contains("SRV"), "{}", err.message);
        let (result, _) = dispatch(&mut state, "server/list", Value::Null).unwrap();
        assert_eq!(result["lifecycle"]["counts"]["running"], 1);
    }

    #[test]
    fn dispatch_server_register_start_false_leaves_server_stopped() {
        let mut state = stdio_state();
        let (result, _) = dispatch(
            &mut state,
            "server/register",
            json!({"server": {"name": "srv2", "command": "cmd"}, "start": false}),
        )
        .unwrap();
        assert_eq!(result["lifecycle"]["counts"]["defined"], 2);
        assert_eq!(result["lifecycle"]["counts"]["running"], 1);
    }

    #[test]
    fn dispatch_server_start_errors_and_collision_path() {
        let mut state = stdio_state();

        // Undefined server.
        let err = dispatch(&mut state, "server/start", json!({"name": "ghost"})).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("not defined"), "{}", err.message);

        // Disabled server.
        let mut state = build_stdio_state(vec![server_definition("off", false)]);
        let err = dispatch(&mut state, "server/start", json!({"name": "off"})).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("disabled"), "{}", err.message);

        // A stored-but-unstartable definition: "my_server" collides with the
        // already-registered "my server", so the start attempt surfaces the
        // registration rejection.
        let mut state = build_stdio_state(vec![server_definition("my server", true)]);
        dispatch(
            &mut state,
            "server/register",
            json!({"server": {"name": "my_server", "command": "cmd"}, "start": false}),
        )
        .unwrap();
        let err = dispatch(&mut state, "server/start", json!({"name": "my_server"})).unwrap_err();
        assert_eq!(err.code, -32602);
        assert!(err.message.contains("rejected"), "{}", err.message);
    }

    #[test]
    fn dispatch_server_start_is_noop_when_already_running() {
        let mut state = stdio_state();
        let (result, _) = dispatch(&mut state, "server/start", json!({"name": "srv"})).unwrap();
        assert_eq!(result["lifecycle"]["counts"]["running"], 1);
    }

    #[test]
    fn dispatch_server_stop_and_unregister_lifecycle() {
        let mut state = stdio_state();

        // Stopping a not-running server is still a success.
        let mut fresh = build_stdio_state(vec![server_definition("off", false)]);
        let (result, _) = dispatch(&mut fresh, "server/stop", json!({"name": "off"})).unwrap();
        assert_eq!(result["lifecycle"]["counts"]["running"], 0);

        let (result, _) = dispatch(&mut state, "server/stop", json!({"name": "srv"})).unwrap();
        assert_eq!(result["lifecycle"]["counts"]["running"], 0);

        let err = dispatch(&mut state, "server/unregister", json!({"name": "ghost"})).unwrap_err();
        assert_eq!(err.code, -32602);

        let (result, _) =
            dispatch(&mut state, "server/unregister", json!({"name": "srv"})).unwrap();
        assert_eq!(result["lifecycle"]["counts"]["defined"], 0);
    }

    #[test]
    fn dispatch_shutdown_flips_lifecycle_and_exits() {
        let mut state = stdio_state();
        let (result, should_exit) = dispatch(&mut state, "shutdown", Value::Null).unwrap();
        assert!(should_exit);
        assert_eq!(result["ok"], true);
        assert_eq!(result["lifecycle"]["status"], "shutting_down");
    }

    #[test]
    fn parse_server_from_uri_accepts_bare_server() {
        assert_eq!(parse_server_from_uri("mcp://srv"), Some("srv".to_string()));
        assert_eq!(parse_server_from_uri("mcp://"), None);
    }
}
