//! Web browsing tool with multi-command support (search/open/click/find/screenshot).
//!
//! This mirrors the Codex harness `web.run` interface so models can use a single
//! tool call to perform multiple web actions and cite sources with ref_ids.
//!
//! Transport is a consumer of the unified web service (TODO-49,
//! `crates/tool-impls/src/web_service.rs`): text search follows the
//! configured `[search]` provider and page fetching runs the service's SSRF
//! validation and per-hop policy checks (this tool's private fetch loop had
//! neither before the seam). Known limitation: `image_query` stays on its own
//! DuckDuckGo-images scrape — it is not part of the `WebService` contract.

use async_trait::async_trait;
use codesmith_agent_runtime::network_policy::{
    Decision, host_from_url, network_approval_requirement,
};
use codesmith_agent_runtime::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_u64, required_str,
};
use codesmith_agent_runtime::web_service::{FetchRequest, SearchHit, SearchRequest};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const MAX_RESULTS: usize = 10;
const DEFAULT_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_OPEN_TIMEOUT_MS: u64 = 20_000;

/// Redirect hops the service fetch will follow for page opens; every hop is
/// re-checked against the network policy inside the service.
const MAX_REDIRECT_HOPS: usize = 10;
/// Response-body cap for fetched pages, matching `fetch_url`'s hard ceiling:
/// the page is parsed into lines/links in memory, so an uncapped body is an
/// uncapped allocation.
const WEB_RUN_MAX_PAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_WEB_RUN_SESSIONS: usize = 64;
const MAX_PAGES_PER_SESSION: usize = 256;
const WEB_RUN_SESSION_TTL: Duration = Duration::from_secs(30 * 60);
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Safari/605.1.15";

static WEB_RUN_STATE: OnceLock<Mutex<WebRunState>> = OnceLock::new();

#[derive(Default)]
struct WebRunState {
    sessions: HashMap<String, WebRunSessionState>,
    pages: HashMap<String, StoredWebPage>,
}

struct WebRunSessionState {
    next_turn: u64,
    refs: VecDeque<String>,
    last_access: Instant,
}

impl Default for WebRunSessionState {
    fn default() -> Self {
        Self {
            next_turn: 0,
            refs: VecDeque::new(),
            last_access: Instant::now(),
        }
    }
}

#[derive(Debug, Clone)]
struct StoredWebPage {
    namespace: String,
    page: WebPage,
}

impl WebRunState {
    fn cleanup(&mut self) {
        let now = Instant::now();
        let expired = self
            .sessions
            .iter()
            .filter_map(|(namespace, session)| {
                if now.duration_since(session.last_access) > WEB_RUN_SESSION_TTL {
                    Some(namespace.clone())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        for namespace in expired {
            self.remove_session(&namespace);
        }

        while self.sessions.len() > MAX_WEB_RUN_SESSIONS {
            let Some(oldest_namespace) = self
                .sessions
                .iter()
                .min_by_key(|(_, session)| session.last_access)
                .map(|(namespace, _)| namespace.clone())
            else {
                break;
            };
            self.remove_session(&oldest_namespace);
        }
    }

    fn remove_session(&mut self, namespace: &str) {
        if let Some(session) = self.sessions.remove(namespace) {
            for ref_id in session.refs {
                self.pages.remove(&ref_id);
            }
        }
    }

    fn touch_session(&mut self, namespace: &str) {
        self.cleanup();
        if !self.sessions.contains_key(namespace)
            && self.sessions.len() >= MAX_WEB_RUN_SESSIONS
            && let Some(oldest_namespace) = self
                .sessions
                .iter()
                .min_by_key(|(_, session)| session.last_access)
                .map(|(existing_namespace, _)| existing_namespace.clone())
        {
            self.remove_session(&oldest_namespace);
        }

        let session = self.sessions.entry(namespace.to_string()).or_default();
        session.last_access = Instant::now();
    }

    fn next_turn(&mut self, namespace: &str) -> u64 {
        self.touch_session(namespace);
        let session = self
            .sessions
            .get_mut(namespace)
            .expect("session should exist after touch");
        let current = session.next_turn;
        session.next_turn = session.next_turn.saturating_add(1);
        current
    }

    fn store_page(&mut self, namespace: &str, ref_id: &str, page: WebPage) {
        self.touch_session(namespace);
        let mut evicted_refs = Vec::new();
        {
            let session = self
                .sessions
                .get_mut(namespace)
                .expect("session should exist after touch");
            if let Some(existing_idx) = session.refs.iter().position(|existing| existing == ref_id)
            {
                session.refs.remove(existing_idx);
            }
            session.refs.push_back(ref_id.to_string());

            while session.refs.len() > MAX_PAGES_PER_SESSION {
                if let Some(evicted_ref) = session.refs.pop_front() {
                    evicted_refs.push(evicted_ref);
                }
            }
        }

        self.pages.insert(
            ref_id.to_string(),
            StoredWebPage {
                namespace: namespace.to_string(),
                page,
            },
        );
        for evicted_ref in evicted_refs {
            self.pages.remove(&evicted_ref);
        }
    }

    fn get_page(&mut self, ref_id: &str, namespace: &str) -> Option<WebPage> {
        self.cleanup();
        let stored = self.pages.get(ref_id)?;
        // ref_ids are echoed into model output and shared transcripts, and
        // the scoped_ref_prefix hash is deterministic and non-secret: the
        // stored page belongs to `namespace` only, never to whichever
        // caller learned the string.
        if stored.namespace != namespace {
            return None;
        }
        let stored = stored.clone();
        if let Some(session) = self.sessions.get_mut(namespace) {
            session.last_access = Instant::now();
        }
        Some(stored.page)
    }
}

#[derive(Debug, Clone, Serialize)]
struct WebLink {
    id: usize,
    url: String,
    text: String,
}

#[derive(Debug, Clone)]
struct WebPage {
    url: String,
    title: Option<String>,
    content_type: Option<String>,
    lines: Vec<String>,
    links: Vec<WebLink>,
    pdf_pages: Option<Vec<Vec<String>>>,
}

#[derive(Debug, Clone, Copy)]
enum ResponseLength {
    Short,
    Medium,
    Long,
}

impl ResponseLength {
    fn from_input(input: Option<&Value>) -> Self {
        let raw = input.and_then(|v| v.as_str()).unwrap_or("medium");
        match raw.to_lowercase().as_str() {
            "short" => Self::Short,
            "long" => Self::Long,
            _ => Self::Medium,
        }
    }

    fn view_lines(self) -> usize {
        match self {
            Self::Short => 40,
            Self::Medium => 80,
            Self::Long => 160,
        }
    }

    fn wrap_width(self) -> usize {
        match self {
            Self::Short => 88,
            Self::Medium => 110,
            Self::Long => 140,
        }
    }

    fn max_results(self) -> usize {
        match self {
            Self::Short => 5,
            Self::Medium => 8,
            Self::Long => 10,
        }
    }

    fn max_find_matches(self) -> usize {
        match self {
            Self::Short => 8,
            Self::Medium => 15,
            Self::Long => 30,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct SearchResult {
    ref_id: String,
    query: String,
    source: String,
    count: usize,
    results: Vec<SearchHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PageViewResult {
    ref_id: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    line_start: usize,
    line_end: usize,
    total_lines: usize,
    content: String,
    links: Vec<WebLink>,
}

#[derive(Debug, Clone, Serialize)]
struct FindMatch {
    line: usize,
    text: String,
}

#[derive(Debug, Clone, Serialize)]
struct FindResult {
    ref_id: String,
    pattern: String,
    count: usize,
    matches: Vec<FindMatch>,
}

#[derive(Debug, Clone, Serialize)]
struct ScreenshotResult {
    ref_id: String,
    pageno: usize,
    total_pages: usize,
    content: String,
}

#[derive(Debug, Clone, Serialize)]
struct ImageResultEntry {
    image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    thumbnail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
struct ImageQueryResult {
    query: String,
    source: String,
    count: usize,
    results: Vec<ImageResultEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct WebRunOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    search_query: Option<Vec<SearchResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_query: Option<Vec<ImageQueryResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    open: Option<Vec<PageViewResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    click: Option<Vec<PageViewResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    find: Option<Vec<FindResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    screenshot: Option<Vec<ScreenshotResult>>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    warnings: Vec<String>,
}

pub struct WebRunTool;

#[async_trait]
impl ToolSpec for WebRunTool {
    fn name(&self) -> &'static str {
        "web.run"
    }

    fn description(&self) -> &'static str {
        "Browse the web (search/open/click/find/screenshot/image_query) and return structured results with ref_ids for citations."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "search_query": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "q": { "type": "string" },
                            "recency": { "type": "integer" },
                            "max_results": { "type": "integer" },
                            "timeout_ms": { "type": "integer" },
                            "domains": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["q"]
                    }
                },
                "image_query": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "q": { "type": "string" },
                            "recency": { "type": "integer" },
                            "max_results": { "type": "integer" },
                            "timeout_ms": { "type": "integer" },
                            "domains": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["q"]
                    }
                },
                "open": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "ref_id": { "type": "string" },
                            "lineno": { "type": "integer" }
                        },
                        "required": ["ref_id"]
                    }
                },
                "click": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "ref_id": { "type": "string" },
                            "id": { "type": "integer" }
                        },
                        "required": ["ref_id", "id"]
                    }
                },
                "find": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "ref_id": { "type": "string" },
                            "pattern": { "type": "string" }
                        },
                        "required": ["ref_id", "pattern"]
                    }
                },
                "screenshot": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "ref_id": { "type": "string" },
                            "pageno": { "type": "integer" }
                        },
                        "required": ["ref_id", "pageno"]
                    }
                },
                "response_length": {
                    "type": "string",
                    "enum": ["short", "medium", "long"],
                    "description": "Controls result verbosity"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Network]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    /// P1-5: gate the URLs this batch of browser actions will actually
    /// contact (`open` items' `ref_id`s that look like URLs, a top-level
    /// `url` field if present, and the search endpoints when a search or
    /// image search is requested). A `Prompt` decision on any of them raises
    /// the standard inline approval prompt; later actions on an
    /// already-open page have no new host to gate, so they stay `Auto`.
    /// A `click` can reach a new host — it follows a link of a stored page —
    /// but its destination is not part of the input the user approves, so
    /// `execute` refuses a click that needs approval and names the URL to
    /// `open` instead.
    fn approval_requirement_for_input(
        &self,
        input: &serde_json::Value,
        context: &ToolContext,
    ) -> ApprovalRequirement {
        let mut hosts: Vec<String> = Vec::new();
        if let Some(url) = input.get("url").and_then(serde_json::Value::as_str)
            && let Some(host) = host_from_url(url)
        {
            hosts.push(host);
        }
        if let Some(opens) = input.get("open").and_then(|v| v.as_array()) {
            for open in opens {
                if let Some(ref_id) = open.get("ref_id").and_then(serde_json::Value::as_str)
                    && looks_like_url(ref_id)
                    && let Some(host) = host_from_url(ref_id)
                {
                    hosts.push(host);
                }
            }
        }
        // Searches contact the configured provider's endpoints; gate them
        // the same way. Without a service attached the execute path fails
        // closed anyway, so the default scrape pair is a safe stand-in.
        if input
            .get("search_query")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
        {
            let search_hosts = match context.web_service.as_ref() {
                Some(service) => service.search_hosts(),
                None => vec![
                    "html.duckduckgo.com".to_string(),
                    "www.bing.com".to_string(),
                ],
            };
            hosts.extend(search_hosts);
        }
        if input
            .get("image_query")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty())
        {
            hosts.push("duckduckgo.com".to_string());
        }
        for host in &hosts {
            if codesmith_agent_runtime::network_policy::network_approval_requirement(
                context.network_policy.as_ref(),
                host,
                "web_run",
            ) == ApprovalRequirement::Required
            {
                return ApprovalRequirement::Required;
            }
        }
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let response_length = ResponseLength::from_input(input.get("response_length"));
        let mut output = WebRunOutput::default();
        let scope = scoped_ref_prefix(&context.state_namespace);
        let turn = with_state(|state| state.next_turn(&context.state_namespace));

        let mut search_counter = 0usize;
        let mut view_counter = 0usize;
        let mut click_counter = 0usize;

        if let Some(searches) = input.get("search_query").and_then(|v| v.as_array()) {
            let mut results = Vec::new();
            for search in searches {
                let query = required_str(search, "q")?.trim().to_string();
                if query.is_empty() {
                    continue;
                }
                let recency = optional_u64(search, "recency", 0)?;
                let max_results = usize::try_from(optional_u64(
                    search,
                    "max_results",
                    response_length.max_results() as u64,
                )?)
                .unwrap_or(response_length.max_results())
                .clamp(1, MAX_RESULTS);
                let timeout_ms =
                    optional_u64(search, "timeout_ms", DEFAULT_TIMEOUT_MS)?.min(60_000);

                let domains = search
                    .get("domains")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                let (entries, source, warning) =
                    run_search(&query, max_results, timeout_ms, &domains, context).await?;
                let mut warnings = Vec::new();
                if recency > 0 {
                    warnings.push(format!(
                        "Recency filter not enforced (requested last {recency} days)"
                    ));
                }
                if let Some(w) = warning {
                    warnings.push(w);
                }
                search_counter += 1;
                let ref_id = format!("{scope}turn{turn}search{search_counter}");

                let page = page_from_search(&query, &entries);
                store_page(&context.state_namespace, &ref_id, page);

                results.push(SearchResult {
                    ref_id,
                    query,
                    source,
                    count: entries.len(),
                    results: entries,
                    warning: if warnings.is_empty() {
                        None
                    } else {
                        Some(warnings.join("; "))
                    },
                });
            }
            if !results.is_empty() {
                output.search_query = Some(results);
            }
        }

        if let Some(images) = input.get("image_query").and_then(|v| v.as_array()) {
            let mut results = Vec::new();
            for image in images {
                let query = required_str(image, "q")?.trim().to_string();
                if query.is_empty() {
                    continue;
                }
                let recency = optional_u64(image, "recency", 0)?;
                let max_results = usize::try_from(optional_u64(
                    image,
                    "max_results",
                    response_length.max_results() as u64,
                )?)
                .unwrap_or(response_length.max_results())
                .clamp(1, MAX_RESULTS);
                let timeout_ms = optional_u64(image, "timeout_ms", DEFAULT_TIMEOUT_MS)?.min(60_000);

                let domains = image
                    .get("domains")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                let (entries, warning) =
                    run_image_search(&query, max_results, timeout_ms, &domains, context).await?;

                let mut warnings = Vec::new();
                if recency > 0 {
                    warnings.push(format!(
                        "Recency filter not enforced (requested last {recency} days)"
                    ));
                }
                if let Some(w) = warning {
                    warnings.push(w);
                }

                results.push(ImageQueryResult {
                    query,
                    source: "duckduckgo_images".to_string(),
                    count: entries.len(),
                    results: entries,
                    warning: if warnings.is_empty() {
                        None
                    } else {
                        Some(warnings.join("; "))
                    },
                });
            }
            if !results.is_empty() {
                output.image_query = Some(results);
            }
        }

        if let Some(opens) = input.get("open").and_then(|v| v.as_array()) {
            let mut views = Vec::new();
            for open in opens {
                let ref_id = required_str(open, "ref_id")?.to_string();
                let lineno = optional_u64(open, "lineno", 1)?.max(1) as usize;

                let page = resolve_or_fetch_page(&ref_id, DEFAULT_OPEN_TIMEOUT_MS, context).await?;
                view_counter += 1;
                let view_ref = format!("{scope}turn{turn}view{view_counter}");
                store_page(&context.state_namespace, &view_ref, page.clone());

                let view = render_view(&view_ref, &page, lineno, response_length);
                views.push(view);
            }
            if !views.is_empty() {
                output.open = Some(views);
            }
        }

        if let Some(clicks) = input.get("click").and_then(|v| v.as_array()) {
            let mut views = Vec::new();
            for click in clicks {
                let ref_id = required_str(click, "ref_id")?.to_string();
                let link_id = optional_u64(click, "id", 0)? as usize;
                if link_id == 0 {
                    return Err(ToolError::invalid_input("click.id must be >= 1"));
                }
                let page = get_page(&ref_id, &context.state_namespace).ok_or_else(|| {
                    ToolError::invalid_input(format!("Unknown ref_id '{ref_id}'"))
                })?;
                let link = page.links.iter().find(|l| l.id == link_id).ok_or_else(|| {
                    ToolError::invalid_input(format!(
                        "Link id {link_id} not found for ref_id '{ref_id}'"
                    ))
                })?;
                let target = link.url.clone();
                // The dispatch gate cannot see a click's destination — it is
                // a link of an already-stored page — so it is checked here. A
                // host that needs approval is refused: the URL goes back to
                // the model as an `open`, whose input is what the user
                // approves.
                if let Some(host) = host_from_url(&target)
                    && network_approval_requirement(
                        context.network_policy.as_ref(),
                        &host,
                        "web_run",
                    ) == ApprovalRequirement::Required
                {
                    return Err(ToolError::permission_denied(format!(
                        "click would fetch '{target}', whose host needs network approval. A \
                         click cannot raise that approval — pass the URL as an `open` item's \
                         ref_id so the user approves it"
                    )));
                }
                let fetched =
                    resolve_or_fetch_page(&target, DEFAULT_OPEN_TIMEOUT_MS, context).await?;
                click_counter += 1;
                let click_ref = format!("{scope}turn{turn}click{click_counter}");
                store_page(&context.state_namespace, &click_ref, fetched.clone());
                let view = render_view(&click_ref, &fetched, 1, response_length);
                views.push(view);
            }
            if !views.is_empty() {
                output.click = Some(views);
            }
        }

        if let Some(find_requests) = input.get("find").and_then(|v| v.as_array()) {
            let mut finds = Vec::new();
            for find_req in find_requests {
                let ref_id = required_str(find_req, "ref_id")?.to_string();
                let pattern = required_str(find_req, "pattern")?.to_string();
                let page = get_page(&ref_id, &context.state_namespace).ok_or_else(|| {
                    ToolError::invalid_input(format!("Unknown ref_id '{ref_id}'"))
                })?;
                let find_result = find_in_page(&ref_id, &pattern, &page, response_length);
                finds.push(find_result);
            }
            if !finds.is_empty() {
                output.find = Some(finds);
            }
        }

        if let Some(shots) = input.get("screenshot").and_then(|v| v.as_array()) {
            let mut screenshots = Vec::new();
            for shot in shots {
                let ref_id = required_str(shot, "ref_id")?.to_string();
                let pageno = optional_u64(shot, "pageno", 0)? as usize;
                let page = get_page(&ref_id, &context.state_namespace).ok_or_else(|| {
                    ToolError::invalid_input(format!("Unknown ref_id '{ref_id}'"))
                })?;
                let screenshot = screenshot_page(&ref_id, pageno, &page)?;
                screenshots.push(screenshot);
            }
            if !screenshots.is_empty() {
                output.screenshot = Some(screenshots);
            }
        }

        ToolResult::json(&output).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

fn with_state<T>(f: impl FnOnce(&mut WebRunState) -> T) -> T {
    let lock = WEB_RUN_STATE.get_or_init(|| Mutex::new(WebRunState::default()));
    let mut state = lock
        .lock()
        .expect("web run state mutex should not be poisoned");
    state.cleanup();
    f(&mut state)
}

fn scoped_ref_prefix(namespace: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    namespace.hash(&mut hasher);
    format!("s{:016x}_", hasher.finish())
}

fn store_page(namespace: &str, ref_id: &str, page: WebPage) {
    with_state(|state| {
        state.store_page(namespace, ref_id, page);
    });
}

fn get_page(ref_id: &str, namespace: &str) -> Option<WebPage> {
    with_state(|state| state.get_page(ref_id, namespace))
}

#[cfg(test)]
fn reset_web_run_state() {
    with_state(|state| {
        *state = WebRunState::default();
    });
}

#[cfg(test)]
fn next_turn_for_namespace(namespace: &str) -> u64 {
    with_state(|state| state.next_turn(namespace))
}

async fn resolve_or_fetch_page(
    ref_id: &str,
    timeout_ms: u64,
    context: &ToolContext,
) -> Result<WebPage, ToolError> {
    if let Some(page) = get_page(ref_id, &context.state_namespace) {
        return Ok(page);
    }
    if looks_like_url(ref_id) {
        return fetch_page(ref_id, timeout_ms, context).await;
    }
    Err(ToolError::invalid_input(format!(
        "Unknown ref_id '{ref_id}'"
    )))
}

fn looks_like_url(value: &str) -> bool {
    value.starts_with("http://") || value.starts_with("https://")
}

/// Text search through the unified web service. The domain filter is a
/// web_run-specific post-processing step on top of the service outcome.
async fn run_search(
    query: &str,
    max_results: usize,
    timeout_ms: u64,
    domains: &[String],
    context: &ToolContext,
) -> Result<(Vec<SearchHit>, String, Option<String>), ToolError> {
    let service = context.web_service.as_ref().ok_or_else(|| {
        ToolError::not_available(
            "web.run: no web service attached to this context; web tools are unavailable",
        )
    })?;

    let outcome = service
        .search(
            SearchRequest::new(query)
                .with_max_results(max_results)
                .with_timeout(Duration::from_millis(timeout_ms))
                .with_policy(context.network_policy.clone())
                .with_cancel(context.cancel_token.clone())
                .for_tool("web_run"),
        )
        .await
        .map_err(ToolError::from)?;

    let mut results = outcome.results;
    let mut warnings = outcome.warnings;

    if !domains.is_empty() {
        let before = results.len();
        results.retain(|entry| domain_matches(&entry.url, domains));
        if before != results.len() {
            warnings.push("Filtered search results by domain list".to_string());
        }
    }

    Ok((
        results,
        outcome.source,
        if warnings.is_empty() {
            None
        } else {
            Some(warnings.join("; "))
        },
    ))
}

fn domain_matches(url: &str, domains: &[String]) -> bool {
    if domains.is_empty() {
        return true;
    }
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    domains.iter().any(|domain| {
        let domain = domain.trim_start_matches("www.");
        host == domain || host.ends_with(&format!(".{domain}"))
    })
}

#[derive(Debug, Clone, Deserialize)]
struct DuckDuckGoImageResponse {
    #[serde(default)]
    results: Vec<DuckDuckGoImageResult>,
}

#[derive(Debug, Clone, Deserialize)]
struct DuckDuckGoImageResult {
    image: String,
    #[serde(default)]
    thumbnail: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

fn extract_duckduckgo_vqd(html: &str) -> Option<String> {
    let html = html.trim();
    if html.is_empty() {
        return None;
    }

    for (prefix, suffix) in [("vqd='", "'"), ("vqd=\"", "\"")] {
        if let Some(start) = html.find(prefix) {
            let rest = &html[start + prefix.len()..];
            if let Some(end) = rest.find(suffix) {
                let token = rest[..end].trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
    }

    // Fallback: look for `vqd=` and accept a conservative token charset.
    if let Some(start) = html.find("vqd=") {
        let rest = &html[start + 4..];
        let mut token = String::new();
        for ch in rest.chars() {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                token.push(ch);
            } else {
                break;
            }
        }
        if !token.is_empty() {
            return Some(token);
        }
    }

    None
}

async fn run_image_search(
    query: &str,
    max_results: usize,
    timeout_ms: u64,
    domains: &[String],
    context: &ToolContext,
) -> Result<(Vec<ImageResultEntry>, Option<String>), ToolError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| ToolError::execution_failed(format!("Failed to build HTTP client: {e}")))?;

    // Step 1: fetch the HTML page to obtain the `vqd` token used by the images API.
    let encoded = url_encode(query);
    let seed_url = format!("https://duckduckgo.com/?q={encoded}&iax=images&ia=images");
    check_network_policy(&seed_url, context).await?;
    let seed_resp = client
        .get(&seed_url)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Accept-Language", "en-US,en;q=0.5")
        .send()
        .await
        .map_err(|e| {
            ToolError::execution_failed(format!("Image search seed request failed: {e}"))
        })?;

    let seed_status = seed_resp.status();
    let seed_body = seed_resp.text().await.map_err(|e| {
        ToolError::execution_failed(format!("Failed to read image seed response: {e}"))
    })?;

    if !seed_status.is_success() {
        return Err(ToolError::execution_failed(format!(
            "Image search seed request failed: HTTP {}",
            seed_status.as_u16()
        )));
    }

    let vqd = extract_duckduckgo_vqd(&seed_body).ok_or_else(|| {
        ToolError::execution_failed("Failed to extract DuckDuckGo image token (vqd)")
    })?;

    // Step 2: query the DuckDuckGo images JSON endpoint.
    let api_url = format!("https://duckduckgo.com/i.js?l=us-en&o=json&q={encoded}&vqd={vqd}&p=1");
    check_network_policy(&api_url, context).await?;
    let api_resp = client
        .get(&api_url)
        .header("Accept", "application/json")
        .header("Referer", "https://duckduckgo.com/")
        .send()
        .await
        .map_err(|e| ToolError::execution_failed(format!("Image search request failed: {e}")))?;

    let api_status = api_resp.status();
    let api_body = api_resp
        .text()
        .await
        .map_err(|e| ToolError::execution_failed(format!("Failed to read image response: {e}")))?;

    if !api_status.is_success() {
        return Err(ToolError::execution_failed(format!(
            "Image search failed: HTTP {}",
            api_status.as_u16()
        )));
    }

    let parsed: DuckDuckGoImageResponse = serde_json::from_str(&api_body).map_err(|e| {
        ToolError::execution_failed(format!("Failed to parse image search JSON: {e}"))
    })?;

    let mut results = parsed
        .results
        .into_iter()
        .filter(|item| !item.image.trim().is_empty())
        .map(|item| ImageResultEntry {
            image: item.image,
            thumbnail: item.thumbnail,
            title: item.title,
            url: item.url,
            source: item.source,
            width: item.width,
            height: item.height,
        })
        .collect::<Vec<_>>();

    // Domain filter is applied to the source page URL when available.
    let warning = if !domains.is_empty() {
        let before = results.len();
        results.retain(|entry| match entry.url.as_deref() {
            Some(url) => domain_matches(url, domains),
            None => true,
        });
        if before != results.len() {
            Some("Filtered image results by domain list".to_string())
        } else {
            None
        }
    } else {
        None
    };

    results.truncate(max_results);
    Ok((results, warning))
}

fn page_from_search(query: &str, results: &[SearchHit]) -> WebPage {
    let mut lines = Vec::new();
    let mut links = Vec::new();

    lines.push(format!("Search results for: {query}"));
    for (idx, entry) in results.iter().enumerate() {
        let id = idx + 1;
        links.push(WebLink {
            id,
            url: entry.url.clone(),
            text: entry.title.clone(),
        });
        lines.push(format!("{}. [{}] {}", id, id, entry.title));
        if let Some(snippet) = entry.snippet.as_ref()
            && !snippet.trim().is_empty()
        {
            lines.push(format!("    {snippet}"));
        }
        lines.push(format!("    {url}", url = entry.url));
    }

    WebPage {
        url: "https://html.duckduckgo.com/html/".to_string(),
        title: Some("Search Results".to_string()),
        content_type: Some("text/html".to_string()),
        lines,
        links,
        pdf_pages: None,
    }
}

/// Check network policy for a URL before fetching.
/// Returns an error if the policy denies access.
async fn check_network_policy(url: &str, context: &ToolContext) -> Result<(), ToolError> {
    let Some(decider) = context.network_policy.clone() else {
        return Ok(());
    };
    let Some(host) = host_from_url(url) else {
        return Ok(());
    };
    // The evaluation appends to the network audit log — a file write — so it
    // runs on the blocking pool. If it cannot run, the call is refused.
    let host_for_check = host.clone();
    let decision =
        tokio::task::spawn_blocking(move || decider.evaluate(&host_for_check, "web_run")).await;
    match decision.unwrap_or(Decision::Deny) {
        Decision::Allow => Ok(()),
        Decision::Deny => Err(ToolError::permission_denied(format!(
            "network call to '{host}' blocked by network policy"
        ))),
        // P1-5: Prompt no longer errors here — the inline approval gate at
        // dispatch time (`approval_requirement_for_input`) owns the ask.
        Decision::Prompt => Ok(()),
    }
}

/// Fetch one page through the unified web service: policy per redirect hop
/// and SSRF validation live in the service; this side owns the page parsing
/// (HTML to lines/links, PDF extraction).
async fn fetch_page(
    url: &str,
    timeout_ms: u64,
    context: &ToolContext,
) -> Result<WebPage, ToolError> {
    let service = context.web_service.as_ref().ok_or_else(|| {
        ToolError::not_available(
            "web.run: no web service attached to this context; web tools are unavailable",
        )
    })?;

    let outcome = service
        .fetch(
            FetchRequest::new(url)
                .with_timeout(Duration::from_millis(timeout_ms))
                .with_max_bytes(WEB_RUN_MAX_PAGE_BYTES)
                .with_max_redirects(MAX_REDIRECT_HOPS)
                .with_policy(context.network_policy.clone())
                .with_cancel(context.cancel_token.clone())
                .for_tool("web_run"),
        )
        .await
        .map_err(ToolError::from)?;

    let current = outcome.url;
    let content_type = Some(outcome.content_type);

    if !(200..300).contains(&outcome.status) {
        return Err(ToolError::execution_failed(format!(
            "Web request failed: HTTP {}",
            outcome.status
        )));
    }

    if is_pdf(&content_type, &current) {
        return parse_pdf_page(&current, content_type, &outcome.body);
    }

    let body = String::from_utf8_lossy(&outcome.body).to_string();
    let (lines, links, title) = parse_html(&body, &current);

    Ok(WebPage {
        url: current,
        title,
        content_type,
        lines,
        links,
        pdf_pages: None,
    })
}

fn is_pdf(content_type: &Option<String>, url: &str) -> bool {
    if let Some(ct) = content_type
        && ct.to_lowercase().contains("application/pdf")
    {
        return true;
    }
    url.to_lowercase().ends_with(".pdf")
}

fn parse_pdf_page(
    url: &str,
    content_type: Option<String>,
    bytes: &[u8],
) -> Result<WebPage, ToolError> {
    let text = pdf_extract_text(bytes)?;
    let pages = split_pdf_pages(&text);
    let lines = pages.first().cloned().unwrap_or_default();

    Ok(WebPage {
        url: url.to_string(),
        title: Some("PDF Document".to_string()),
        content_type,
        lines,
        links: Vec::new(),
        pdf_pages: Some(pages),
    })
}

fn pdf_extract_text(bytes: &[u8]) -> Result<String, ToolError> {
    pdf_extract::extract_text_from_mem(bytes)
        .map_err(|e| ToolError::execution_failed(format!("PDF extract failed: {e}")))
}

fn split_pdf_pages(text: &str) -> Vec<Vec<String>> {
    let raw_pages: Vec<&str> = text.split('\x0C').collect();
    raw_pages
        .iter()
        .map(|page| {
            page.lines()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn render_view(
    ref_id: &str,
    page: &WebPage,
    lineno: usize,
    response: ResponseLength,
) -> PageViewResult {
    let total = page.lines.len();
    let view_lines = response.view_lines();
    let start = if total == 0 {
        1
    } else if lineno > total {
        total.saturating_sub(view_lines.saturating_sub(1)).max(1)
    } else {
        lineno
    };
    let end = if total == 0 {
        0
    } else {
        (start + view_lines - 1).min(total)
    };

    let content = if total == 0 {
        "(no content)".to_string()
    } else {
        render_lines(&page.lines, start, end)
    };

    PageViewResult {
        ref_id: ref_id.to_string(),
        url: page.url.clone(),
        title: page.title.clone(),
        content_type: page.content_type.clone(),
        line_start: start,
        line_end: end,
        total_lines: total,
        content,
        links: page.links.clone(),
    }
}

fn render_lines(lines: &[String], start: usize, end: usize) -> String {
    lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            let line_no = idx + 1;
            if line_no < start || line_no > end {
                return None;
            }
            Some(format!("{line_no:>4} {line}"))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn find_in_page(
    ref_id: &str,
    pattern: &str,
    page: &WebPage,
    response: ResponseLength,
) -> FindResult {
    let needle = pattern.to_lowercase();
    let mut matches = Vec::new();
    for (idx, line) in page.lines.iter().enumerate() {
        if line.to_lowercase().contains(&needle) {
            matches.push(FindMatch {
                line: idx + 1,
                text: line.clone(),
            });
        }
        if matches.len() >= response.max_find_matches() {
            break;
        }
    }

    FindResult {
        ref_id: ref_id.to_string(),
        pattern: pattern.to_string(),
        count: matches.len(),
        matches,
    }
}

fn screenshot_page(
    ref_id: &str,
    pageno: usize,
    page: &WebPage,
) -> Result<ScreenshotResult, ToolError> {
    let pages = page
        .pdf_pages
        .as_ref()
        .ok_or_else(|| ToolError::invalid_input("screenshot is only supported for PDF pages"))?;
    if pages.is_empty() {
        return Err(ToolError::execution_failed("PDF has no pages"));
    }
    if pageno >= pages.len() {
        return Err(ToolError::invalid_input(format!(
            "pageno {pageno} out of range (0..{max})",
            max = pages.len().saturating_sub(1)
        )));
    }
    let content = pages[pageno].join("\n");
    Ok(ScreenshotResult {
        ref_id: ref_id.to_string(),
        pageno,
        total_pages: pages.len(),
        content,
    })
}

// === HTML Parsing ===

static ANCHOR_RE: OnceLock<Regex> = OnceLock::new();
static TAG_RE: OnceLock<Regex> = OnceLock::new();
static BLOCK_RE: OnceLock<Regex> = OnceLock::new();
static SCRIPT_RE: OnceLock<Regex> = OnceLock::new();
static STYLE_RE: OnceLock<Regex> = OnceLock::new();
static TITLE_RE: OnceLock<Regex> = OnceLock::new();

fn get_anchor_re() -> &'static Regex {
    ANCHOR_RE.get_or_init(|| {
        Regex::new(r#"(?is)<a\s+[^>]*href\s*=\s*['\"]([^'\"]+)['\"][^>]*>(.*?)</a>"#)
            .expect("anchor regex")
    })
}

fn get_tag_re() -> &'static Regex {
    TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("tag regex"))
}

fn get_block_re() -> &'static Regex {
    BLOCK_RE.get_or_init(|| {
        Regex::new(r"(?is)</?(p|div|li|ul|ol|br|h[1-6]|tr|td|th|table|section|article)[^>]*>")
            .expect("block regex")
    })
}

fn get_script_re() -> &'static Regex {
    SCRIPT_RE.get_or_init(|| Regex::new(r"(?is)<script[^>]*>.*?</script>").unwrap())
}

fn get_style_re() -> &'static Regex {
    STYLE_RE.get_or_init(|| Regex::new(r"(?is)<style[^>]*>.*?</style>").unwrap())
}

fn get_title_re() -> &'static Regex {
    TITLE_RE.get_or_init(|| Regex::new(r"(?is)<title[^>]*>(.*?)</title>").unwrap())
}

fn parse_html(html: &str, base_url: &str) -> (Vec<String>, Vec<WebLink>, Option<String>) {
    let title = extract_title(html);
    let without_scripts = get_script_re().replace_all(html, "").to_string();
    let without_styles = get_style_re().replace_all(&without_scripts, "").to_string();

    let (with_links, links) = replace_links(&without_styles, base_url);
    let with_breaks = get_block_re().replace_all(&with_links, "\n").to_string();
    let without_tags = get_tag_re().replace_all(&with_breaks, "").to_string();
    let decoded = decode_html_entities(&without_tags);

    let mut lines = Vec::new();
    for line in decoded.lines() {
        let trimmed = normalize_whitespace(line);
        if trimmed.is_empty() {
            continue;
        }
        for wrapped in wrap_line(&trimmed, ResponseLength::Medium.wrap_width()) {
            lines.push(wrapped);
        }
    }

    (lines, links, title)
}

fn extract_title(html: &str) -> Option<String> {
    let re = get_title_re();
    let cap = re.captures(html)?;
    let raw = cap.get(1)?.as_str();
    let cleaned = normalize_whitespace(&decode_html_entities(raw));
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn replace_links(html: &str, base_url: &str) -> (String, Vec<WebLink>) {
    let re = get_anchor_re();
    let mut links = Vec::new();
    let mut output = String::with_capacity(html.len());
    let mut last = 0;

    for cap in re.captures_iter(html) {
        let Some(full) = cap.get(0) else { continue };
        let Some(href) = cap.get(1) else { continue };
        let Some(text_match) = cap.get(2) else {
            continue;
        };

        output.push_str(&html[last..full.start()]);
        // An href is HTML like the rest of the page: `&amp;` in it is an
        // escaped `&`, not part of the URL.
        let text = normalize_whitespace(&decode_html_entities(&strip_tags(text_match.as_str())));
        let resolved = resolve_url(base_url, &decode_html_entities(href.as_str()));
        if !text.is_empty() {
            let id = links.len() + 1;
            links.push(WebLink {
                id,
                url: resolved.clone(),
                text: text.clone(),
            });
            output.push_str(&format!("[{id}] {text}"));
        } else {
            output.push_str(&resolved);
        }
        last = full.end();
    }

    output.push_str(&html[last..]);
    (output, links)
}

fn resolve_url(base: &str, href: &str) -> String {
    if href.starts_with("http://") || href.starts_with("https://") {
        return href.to_string();
    }
    if href.starts_with("//") {
        return format!("https:{href}");
    }
    if let Ok(base_url) = reqwest::Url::parse(base)
        && let Ok(joined) = base_url.join(href)
    {
        return joined.to_string();
    }
    href.to_string()
}

fn strip_tags(text: &str) -> String {
    get_tag_re().replace_all(text, "").to_string()
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn wrap_line(text: &str, width: usize) -> Vec<String> {
    if text.len() <= width {
        return vec![text.to_string()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
        } else if current.len() + word.len() < width {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(current);
            current = word.to_string();
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn decode_html_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

fn url_encode(input: &str) -> String {
    codesmith_agent_runtime::utils::url_encode(input)
}

// === Tests ===

#[cfg(test)]
mod tests {
    // The test mutex serializes process-global WebRunState resets across the
    // module's tests, including the async ones below: holding the guard
    // across an await is safe here because no other holder blocks — every
    // other acquisition is a brief synchronous with_state call.
    #![allow(clippy::await_holding_lock)]
    use super::*;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// Serialized: every state-touching test below resets the process-global
    /// `WebRunState`, so a parallel test's reset can wipe another test's
    /// stored page between its store and get calls (observed as an
    /// intermittent failure on Windows CI runners, whose thread scheduling
    /// widens the race window).
    static WEB_RUN_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_web_run_tests() -> std::sync::MutexGuard<'static, ()> {
        WEB_RUN_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sample_page(url: &str) -> WebPage {
        WebPage {
            url: url.to_string(),
            title: Some("Example".to_string()),
            content_type: Some("text/html".to_string()),
            lines: vec!["example line".to_string()],
            links: Vec::new(),
            pdf_pages: None,
        }
    }

    #[test]
    fn html_link_parsing_extracts_links() {
        let html = r#"
            <html><body>
            <p>Hello <a href="https://example.com">Example</a> world.</p>
            </body></html>
        "#;
        let (lines, links, title) = parse_html(html, "https://example.com");
        assert!(title.is_none());
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].url, "https://example.com");
        assert!(lines.iter().any(|line| line.contains("Example")));
    }

    #[test]
    fn link_urls_and_texts_are_entity_decoded() {
        let html = r#"<a href="/list?p=2&amp;q=x">A &amp; B</a>"#;
        let (_, links, _) = parse_html(html, "https://example.com/");
        assert_eq!(links[0].url, "https://example.com/list?p=2&q=x");
        assert_eq!(links[0].text, "A & B");
    }

    #[test]
    fn wrap_line_splits_long_lines() {
        let line = "This is a long line that should wrap cleanly at word boundaries";
        let wrapped = wrap_line(line, 20);
        assert!(wrapped.len() > 1);
        assert!(wrapped.iter().all(|l| l.len() <= 20));
    }

    #[test]
    fn extracts_duckduckgo_vqd_token() {
        let html_single = "<script>var x = {vqd='3-1234567890'};</script>";
        assert_eq!(
            extract_duckduckgo_vqd(html_single),
            Some("3-1234567890".to_string())
        );

        let html_double = "<script>var x = {vqd=\"3-abcdef\"};</script>";
        assert_eq!(
            extract_duckduckgo_vqd(html_double),
            Some("3-abcdef".to_string())
        );

        let html_plain = "https://duckduckgo.com/?q=test&vqd=3-xyz_123&ia=images";
        assert_eq!(
            extract_duckduckgo_vqd(html_plain),
            Some("3-xyz_123".to_string())
        );
    }

    #[test]
    fn scoped_ref_prefix_is_session_specific() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let alpha = scoped_ref_prefix("session-alpha");
        let beta = scoped_ref_prefix("session-beta");

        assert_ne!(alpha, beta);
        assert!(alpha.starts_with('s'));
        assert!(alpha.ends_with('_'));
        assert_eq!(alpha.len(), 18);
    }

    #[test]
    fn stored_pages_do_not_cross_scoped_sessions() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let shared_suffix = "turn1search1";
        let ref_alpha = format!("{}{}", scoped_ref_prefix("session-alpha"), shared_suffix);
        let ref_beta = format!("{}{}", scoped_ref_prefix("session-beta"), shared_suffix);

        store_page(
            "session-alpha",
            &ref_alpha,
            sample_page("https://example.com/alpha"),
        );

        assert!(get_page(&ref_alpha, "session-alpha").is_some());
        assert!(get_page(&ref_beta, "session-beta").is_none());
    }

    #[test]
    fn get_page_rejects_foreign_namespace_refs() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let shared_suffix = "turn1search1";
        let ref_alpha = format!("{}{}", scoped_ref_prefix("session-alpha"), shared_suffix);

        store_page(
            "session-alpha",
            &ref_alpha,
            sample_page("https://example.com/alpha"),
        );

        assert!(get_page(&ref_alpha, "session-alpha").is_some());
        // The very same ref string, learned or guessed by another session:
        // the scoped_ref_prefix hash is deterministic and non-secret, so
        // the namespace check is the actual isolation boundary.
        assert!(get_page(&ref_alpha, "session-beta").is_none());
    }

    #[test]
    fn turn_counters_are_scoped_per_session() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();

        assert_eq!(next_turn_for_namespace("session-alpha"), 0);
        assert_eq!(next_turn_for_namespace("session-alpha"), 1);
        assert_eq!(next_turn_for_namespace("session-beta"), 0);
    }

    /// On Windows `Instant`'s epoch is system boot: on a host up for less
    /// than `WEB_RUN_SESSION_TTL` the back-dated instant does not exist, and
    /// the test is ignored there — counted, where a bare `return` used to
    /// report an unasserted run as a pass. Known limitation: running the
    /// expiry on such a host needs a test seam on the TTL.
    #[cfg_attr(
        windows,
        ignore = "Instant cannot go back past boot on Windows: the back-dated session does not exist"
    )]
    #[test]
    fn stale_session_pages_are_evicted() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let namespace = "session-alpha";
        let ref_id = format!("{}turn0search1", scoped_ref_prefix(namespace));
        store_page(namespace, &ref_id, sample_page("https://example.com/alpha"));

        // Back-date the session past the TTL.
        let stale = WEB_RUN_SESSION_TTL + Duration::from_secs(1);
        let back_dated = with_state(|state| {
            let session = state
                .sessions
                .get_mut(namespace)
                .expect("session should exist");
            match Instant::now().checked_sub(stale) {
                Some(past) => {
                    session.last_access = past;
                    true
                }
                None => false,
            }
        });
        assert!(
            back_dated,
            "a session just past the TTL must be representable on this host"
        );

        let _ = next_turn_for_namespace("session-beta");

        assert!(get_page(&ref_id, "session-alpha").is_none());
    }

    #[test]
    fn direct_urls_remain_compatible_open_refs() {
        assert!(looks_like_url("https://example.com"));
        assert!(looks_like_url("http://example.com"));
        assert!(!looks_like_url("turn0search0"));
    }

    #[tokio::test]
    async fn network_policy_denies_direct_open_url() {
        use codesmith_agent_runtime::network_policy::{
            Decision, NetworkPolicy, NetworkPolicyDecider,
        };

        let policy = NetworkPolicy {
            default: Decision::Deny.into(),
            allow: vec!["api.deepseek.com".to_string()],
            deny: vec![],
            proxy: Vec::new(),
            audit: false,
        };
        let decider = NetworkPolicyDecider::new(policy, None);
        let ctx = ToolContext::new(PathBuf::from(".")).with_network_policy(decider);

        let err = check_network_policy("https://example.com/private", &ctx)
            .await
            .expect_err("blocked host should fail");
        assert!(format!("{err}").contains("blocked by network policy"));
    }

    // === unified web service paths (TODO-49) ==============================

    use codesmith_agent_runtime::web_service::mock::MockWebService;
    use codesmith_agent_runtime::web_service::{
        FetchOutcome, SearchOutcome, WebError, WebErrorKind,
    };
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn service_ctx(service: MockWebService) -> ToolContext {
        ToolContext::new(PathBuf::from("."))
            .with_state_namespace("web-run-tests".to_string())
            .with_web_service(Arc::new(service))
    }

    #[tokio::test]
    async fn search_query_runs_through_the_service_and_stores_a_ref() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let service = MockWebService::ok().with_search(Ok(SearchOutcome {
            results: vec![SearchHit {
                title: "Rust docs".to_string(),
                url: "https://doc.rust-lang.org/".to_string(),
                snippet: Some("the book".to_string()),
            }],
            source: "mock".to_string(),
            warnings: vec!["fallback note".to_string()],
        }));
        let result = WebRunTool
            .execute(
                json!({"search_query": [{"q": "rust book"}]}),
                &service_ctx(service),
            )
            .await
            .expect("search through service");
        let parsed: serde_json::Value = serde_json::from_str(&result.content).unwrap();
        let searches = parsed["search_query"].as_array().unwrap();
        assert_eq!(searches.len(), 1);
        assert_eq!(searches[0]["source"], "mock");
        assert_eq!(searches[0]["count"], 1);
        assert_eq!(
            searches[0]["results"][0]["url"],
            "https://doc.rust-lang.org/"
        );
        assert!(
            searches[0]["warning"]
                .as_str()
                .unwrap()
                .contains("fallback note")
        );
        // The ref_id the model cites resolves back to a stored page.
        let ref_id = searches[0]["ref_id"].as_str().unwrap().to_string();
        let page =
            get_page(&ref_id, "web-run-tests").expect("search results are stored under ref_id");
        assert!(
            page.links
                .iter()
                .any(|l| l.url == "https://doc.rust-lang.org/")
        );
    }

    #[tokio::test]
    async fn search_query_domain_filter_applies_on_top_of_the_service() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let service = MockWebService::ok().with_search(Ok(SearchOutcome {
            results: vec![
                SearchHit {
                    title: "inside".to_string(),
                    url: "https://rust-lang.org/inside".to_string(),
                    snippet: None,
                },
                SearchHit {
                    title: "outside".to_string(),
                    url: "https://example.com/outside".to_string(),
                    snippet: None,
                },
            ],
            source: "mock".to_string(),
            warnings: Vec::new(),
        }));
        let result = WebRunTool
            .execute(
                json!({"search_query": [{"q": "rust", "domains": ["rust-lang.org"]}]}),
                &service_ctx(service),
            )
            .await
            .expect("filtered search");
        let parsed: serde_json::Value = serde_json::from_str(&result.content).unwrap();
        let searches = parsed["search_query"].as_array().unwrap();
        assert_eq!(searches[0]["count"], 1);
        assert_eq!(
            searches[0]["results"][0]["url"],
            "https://rust-lang.org/inside"
        );
        assert!(
            searches[0]["warning"]
                .as_str()
                .unwrap()
                .contains("Filtered")
        );
    }

    #[tokio::test]
    async fn open_url_fetches_through_the_service_and_renders_lines() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let service = MockWebService::ok().with_fetch(Ok(FetchOutcome {
            url: "https://example.com/article".to_string(),
            status: 200,
            headers: BTreeMap::new(),
            content_type: "text/html".to_string(),
            body: b"<html><head><title>Article</title></head><body><p>hello web</p></body></html>"
                .to_vec(),
            truncated: false,
        }));
        let result = WebRunTool
            .execute(
                json!({"open": [{"ref_id": "https://example.com/article"}]}),
                &service_ctx(service),
            )
            .await
            .expect("open through service");
        let parsed: serde_json::Value = serde_json::from_str(&result.content).unwrap();
        let opens = parsed["open"].as_array().unwrap();
        assert_eq!(opens[0]["url"], "https://example.com/article");
        assert_eq!(opens[0]["title"], "Article");
        assert!(opens[0]["content"].as_str().unwrap().contains("hello web"));
    }

    #[tokio::test]
    async fn open_service_error_surfaces_as_tool_error() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let service = MockWebService::ok().with_fetch(Err(WebError::new(
            WebErrorKind::PolicyDenied,
            "network call to 'evil.example' blocked by network policy",
        )));
        let err = WebRunTool
            .execute(
                json!({"open": [{"ref_id": "https://evil.example/x"}]}),
                &service_ctx(service),
            )
            .await
            .expect_err("policy deny must surface");
        assert!(format!("{err}").contains("blocked by network policy"));
    }

    #[tokio::test]
    async fn missing_service_fails_loud_not_silently() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let err = WebRunTool
            .execute(
                json!({"search_query": [{"q": "rust"}]}),
                &ToolContext::new(PathBuf::from(".")),
            )
            .await
            .expect_err("no service attached must fail");
        assert!(format!("{err}").contains("no web service attached"));
    }

    #[tokio::test]
    async fn open_without_a_service_fails_loud_not_silently() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let err = WebRunTool
            .execute(
                json!({"open": [{"ref_id": "https://example.com/x"}]}),
                &ToolContext::new(PathBuf::from(".")),
            )
            .await
            .expect_err("no service attached must fail");
        assert!(format!("{err}").contains("no web service attached"));
    }

    // === response length parsing and limits ===============================

    #[test]
    fn response_length_parsing_and_limits() {
        let short = ResponseLength::from_input(Some(&serde_json::json!("SHORT")));
        assert_eq!(short.view_lines(), 40);
        assert_eq!(short.wrap_width(), 88);
        assert_eq!(short.max_results(), 5);
        assert_eq!(short.max_find_matches(), 8);

        let long = ResponseLength::from_input(Some(&serde_json::json!("long")));
        assert_eq!(long.view_lines(), 160);
        assert_eq!(long.wrap_width(), 140);
        assert_eq!(long.max_results(), 10);
        assert_eq!(long.max_find_matches(), 30);

        let unknown = ResponseLength::from_input(Some(&serde_json::json!("bogus")));
        assert_eq!(unknown.view_lines(), 80);
        assert_eq!(unknown.max_find_matches(), 15);

        let absent = ResponseLength::from_input(None);
        assert_eq!(absent.wrap_width(), 110);
    }

    // === ToolSpec surface =================================================

    #[test]
    fn web_run_tool_spec_surface() {
        let tool = WebRunTool;
        assert_eq!(tool.name(), "web.run");
        assert!(!tool.description().is_empty());
        assert_eq!(
            tool.input_schema().get("type"),
            Some(&json!("object")),
            "schema is an object"
        );
        assert!(tool.input_schema().get("properties").is_some());
        assert_eq!(tool.capabilities().len(), 2);
        assert_eq!(tool.approval_requirement(), ApprovalRequirement::Auto);
    }

    fn prompt_policy_ctx() -> ToolContext {
        use codesmith_agent_runtime::network_policy::{
            Decision, NetworkPolicy, NetworkPolicyDecider,
        };
        ToolContext::new(PathBuf::from(".")).with_network_policy(NetworkPolicyDecider::new(
            NetworkPolicy {
                default: Decision::Prompt.into(),
                allow: Vec::new(),
                deny: Vec::new(),
                proxy: Vec::new(),
                audit: false,
            },
            None,
        ))
    }

    #[test]
    fn approval_gate_prompts_for_every_contacted_host_class() {
        let tool = WebRunTool;
        let prompt = prompt_policy_ctx();
        // Top-level legacy `url` field.
        assert_eq!(
            tool.approval_requirement_for_input(&json!({"url": "https://example.com/x"}), &prompt),
            ApprovalRequirement::Required
        );
        // An open whose ref_id is a direct URL.
        assert_eq!(
            tool.approval_requirement_for_input(
                &json!({"open": [{"ref_id": "https://example.com/a"}]}),
                &prompt,
            ),
            ApprovalRequirement::Required
        );
        // A search gates the configured provider hosts (the default scrape
        // pair when no service is attached).
        assert_eq!(
            tool.approval_requirement_for_input(&json!({"search_query": [{"q": "x"}]}), &prompt),
            ApprovalRequirement::Required
        );
        // An image search gates duckduckgo.com.
        assert_eq!(
            tool.approval_requirement_for_input(&json!({"image_query": [{"q": "x"}]}), &prompt),
            ApprovalRequirement::Required
        );
        // Nothing contacted: Auto.
        assert_eq!(
            tool.approval_requirement_for_input(&json!({}), &prompt),
            ApprovalRequirement::Auto
        );
        // With a service attached, its reported hosts are the gate.
        let with_service = prompt_policy_ctx().with_web_service(Arc::new(
            MockWebService::ok().with_search_hosts(vec!["mock.search.host".to_string()]),
        ));
        assert_eq!(
            tool.approval_requirement_for_input(
                &json!({"search_query": [{"q": "x"}]}),
                &with_service,
            ),
            ApprovalRequirement::Required
        );
        // An allow-listed host passes without a prompt.
        use codesmith_agent_runtime::network_policy::{
            Decision, NetworkPolicy, NetworkPolicyDecider,
        };
        let allowing =
            ToolContext::new(PathBuf::from(".")).with_network_policy(NetworkPolicyDecider::new(
                NetworkPolicy {
                    default: Decision::Prompt.into(),
                    allow: vec!["example.com".to_string()],
                    deny: Vec::new(),
                    proxy: Vec::new(),
                    audit: false,
                },
                None,
            ));
        assert_eq!(
            tool.approval_requirement_for_input(
                &json!({"url": "https://example.com/x"}),
                &allowing
            ),
            ApprovalRequirement::Auto
        );
    }

    // === session-state bookkeeping ========================================

    #[test]
    fn session_capacity_evicts_oldest_sessions() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        // Exceed the cap by inserting directly; cleanup's while-loop evicts
        // by oldest last_access (staggered so "oldest" is deterministic).
        with_state(|state| {
            for i in 0..=MAX_WEB_RUN_SESSIONS {
                let fresh = WebRunSessionState {
                    last_access: Instant::now()
                        - Duration::from_secs((MAX_WEB_RUN_SESSIONS - i + 1) as u64),
                    ..WebRunSessionState::default()
                };
                state.sessions.insert(format!("ns-{i}"), fresh);
            }
        });
        with_state(|state| state.cleanup());
        let (count, oldest_gone) =
            with_state(|state| (state.sessions.len(), !state.sessions.contains_key("ns-0")));
        assert_eq!(count, MAX_WEB_RUN_SESSIONS);
        assert!(oldest_gone, "the oldest session is evicted first");

        // Touching a brand-new namespace at capacity also evicts the oldest.
        with_state(|state| {
            state.next_turn("ns-fresh");
        });
        assert!(with_state(|state| !state.sessions.contains_key("ns-1")));
        assert!(with_state(|state| state.sessions.contains_key("ns-fresh")));
    }

    #[test]
    fn restoring_a_ref_moves_it_to_the_back_of_the_session() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let ns = "session-alpha";
        let ref_a = format!("{}turn0search1", scoped_ref_prefix(ns));
        let ref_b = format!("{}turn0search2", scoped_ref_prefix(ns));
        store_page(ns, &ref_a, sample_page("https://a.example"));
        store_page(ns, &ref_b, sample_page("https://b.example"));
        // Re-storing ref_a updates the stored page and moves it to the back.
        store_page(ns, &ref_a, sample_page("https://a-again.example"));
        let order = with_state(|state| {
            state
                .sessions
                .get(ns)
                .expect("session exists")
                .refs
                .iter()
                .cloned()
                .collect::<Vec<_>>()
        });
        assert_eq!(order, vec![ref_b.clone(), ref_a.clone()]);
        assert_eq!(
            get_page(&ref_a, ns).expect("re-stored page").url,
            "https://a-again.example"
        );
    }

    // === view helpers =====================================================

    fn text_page(lines: Vec<&str>) -> WebPage {
        WebPage {
            url: "https://example.com/page".to_string(),
            title: Some("Page".to_string()),
            content_type: Some("text/html".to_string()),
            lines: lines.iter().map(|s| s.to_string()).collect(),
            links: Vec::new(),
            pdf_pages: None,
        }
    }

    #[test]
    fn find_in_page_reports_lines_and_caps_matches() {
        let page = text_page(vec!["alpha one", "beta two", "alpha three"]);
        let result = find_in_page("ref1", "alpha", &page, ResponseLength::Short);
        assert_eq!(result.ref_id, "ref1");
        assert_eq!(result.matches.len(), 2);
        assert_eq!(result.matches[0].line, 1);
        assert_eq!(result.matches[1].line, 3);

        let many_lines: Vec<String> = (1..=20).map(|i| format!("hit {i}")).collect();
        let many = WebPage {
            lines: many_lines,
            ..text_page(Vec::new())
        };
        let capped = find_in_page("ref2", "hit", &many, ResponseLength::Short);
        assert_eq!(
            capped.matches.len(),
            ResponseLength::Short.max_find_matches()
        );
    }

    #[test]
    fn screenshot_page_bounds_checks_pdf_pages() {
        let plain = text_page(vec!["line"]);
        let err = screenshot_page("ref", 0, &plain).expect_err("non-PDF page");
        assert!(
            format!("{err}").contains("only supported for PDF pages"),
            "got `{err}`"
        );

        let empty_pdf = WebPage {
            pdf_pages: Some(Vec::new()),
            ..text_page(Vec::new())
        };
        let err = screenshot_page("ref", 0, &empty_pdf).expect_err("no pages");
        assert!(format!("{err}").contains("no pages"), "got `{err}`");

        let pdf = WebPage {
            pdf_pages: Some(vec![
                vec!["page one line".to_string()],
                vec!["page two line".to_string()],
            ]),
            ..text_page(Vec::new())
        };
        let shot = screenshot_page("ref", 1, &pdf).expect("in-range page");
        assert_eq!(shot.pageno, 1);
        assert_eq!(shot.total_pages, 2);
        assert!(shot.content.contains("page two line"));
        assert!(screenshot_page("ref", 2, &pdf).is_err());
    }

    #[test]
    fn split_pdf_pages_trims_and_keeps_empty_pages() {
        let pages = split_pdf_pages(" alpha \n beta \x0c\x0c gamma ");
        assert_eq!(
            pages,
            vec![
                vec!["alpha".to_string(), "beta".to_string()],
                Vec::new(),
                vec!["gamma".to_string()]
            ]
        );
    }

    /// Assemble a minimal valid one-page PDF carrying the given text lines,
    /// so the PDF fetch path runs against real extractor input without any
    /// network or fixture file (xref offsets are computed, not hand-written).
    fn minimal_pdf(lines: &[&str]) -> Vec<u8> {
        let mut content = String::from("BT\n/F1 12 Tf\n72 720 Td\n14 TL\n");
        for line in lines {
            content.push_str(&format!("({line}) Tj\nT*\n"));
        }
        content.push_str("ET\n");
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_string(),
            format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        let mut pdf = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (idx, obj) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{obj}\nendobj\n", idx + 1));
        }
        let xref_at = pdf.len();
        pdf.push_str("xref\n0 6\n0000000000 65535 f \n");
        for off in offsets {
            pdf.push_str(&format!("{off:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n"
        ));
        pdf.into_bytes()
    }

    #[tokio::test]
    async fn open_pdf_builds_page_views_and_screenshot_pages() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let service = MockWebService::ok().with_fetch(Ok(FetchOutcome {
            url: "https://example.com/manual.pdf".to_string(),
            status: 200,
            headers: BTreeMap::new(),
            content_type: "application/pdf".to_string(),
            body: minimal_pdf(&["hello pdf page", "second line"]),
            truncated: false,
        }));
        let ctx = service_ctx(service);
        let result = WebRunTool
            .execute(
                json!({"open": [{"ref_id": "https://example.com/manual.pdf"}]}),
                &ctx,
            )
            .await
            .expect("open pdf through service");
        let parsed: serde_json::Value = serde_json::from_str(&result.content).unwrap();
        let opens = parsed["open"].as_array().unwrap();
        assert_eq!(opens[0]["title"], "PDF Document");
        assert!(
            opens[0]["content"]
                .as_str()
                .unwrap()
                .contains("hello pdf page"),
            "first PDF page renders as the page view: {parsed}"
        );
        let pdf_ref = opens[0]["ref_id"].as_str().unwrap().to_string();

        // Screenshot page 0 renders the page's lines.
        let shot = WebRunTool
            .execute(
                json!({"screenshot": [{"ref_id": pdf_ref, "pageno": 0}]}),
                &ctx,
            )
            .await
            .expect("screenshot");
        let parsed: serde_json::Value = serde_json::from_str(&shot.content).unwrap();
        assert!(
            parsed["screenshot"][0]["content"]
                .as_str()
                .unwrap()
                .contains("hello pdf page"),
            "{parsed}"
        );
        assert_eq!(parsed["screenshot"][0]["total_pages"], 1);

        // Out-of-range pageno is rejected.
        let err = WebRunTool
            .execute(
                json!({"screenshot": [{"ref_id": pdf_ref, "pageno": 7}]}),
                &ctx,
            )
            .await
            .expect_err("out of range");
        assert!(format!("{err}").contains("out of range"));
    }

    #[tokio::test]
    async fn open_invalid_pdf_surfaces_extract_failure() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let service = MockWebService::ok().with_fetch(Ok(FetchOutcome {
            url: "https://example.com/broken.pdf".to_string(),
            status: 200,
            headers: BTreeMap::new(),
            content_type: "application/pdf".to_string(),
            body: b"%PDF-1.4 this is not really a pdf".to_vec(),
            truncated: false,
        }));
        let err = WebRunTool
            .execute(
                json!({"open": [{"ref_id": "https://example.com/broken.pdf"}]}),
                &service_ctx(service),
            )
            .await
            .expect_err("broken pdf must fail");
        assert!(format!("{err}").contains("PDF extract failed"));
    }

    /// Answers every fetch with a page that names the URL it was asked for
    /// and carries one link. `MockWebService` gives every call the same
    /// stored outcome, so it cannot show which URL a `click` fetched.
    struct UrlEchoService;

    #[async_trait::async_trait]
    impl codesmith_agent_runtime::web_service::WebService for UrlEchoService {
        async fn search(&self, _req: SearchRequest) -> Result<SearchOutcome, WebError> {
            Err(WebError::new(
                WebErrorKind::Config,
                "UrlEchoService answers fetches only",
            ))
        }

        async fn fetch(&self, req: FetchRequest) -> Result<FetchOutcome, WebError> {
            Ok(FetchOutcome {
                url: req.url.clone(),
                status: 200,
                headers: BTreeMap::new(),
                content_type: "text/html".to_string(),
                body: format!(
                    "<html><body><p>fetched {}</p><p>second paragraph</p>\
                     <a href=\"https://example.com/next\">Next page</a></body></html>",
                    req.url
                )
                .into_bytes(),
                truncated: false,
            })
        }

        fn search_hosts(&self) -> Vec<String> {
            Vec::new()
        }
    }

    #[tokio::test]
    async fn click_follows_stored_links_and_open_respects_lineno() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let ctx = ToolContext::new(PathBuf::from("."))
            .with_state_namespace("web-run-tests".to_string())
            .with_web_service(Arc::new(UrlEchoService));

        // Open at line 2 — the view starts there.
        let result = WebRunTool
            .execute(
                json!({"open": [{"ref_id": "https://example.com/article", "lineno": 2}]}),
                &ctx,
            )
            .await
            .expect("open");
        let parsed: serde_json::Value = serde_json::from_str(&result.content).unwrap();
        let opens = parsed["open"].as_array().unwrap();
        assert_eq!(opens[0]["line_start"], 2, "{parsed}");
        let view_ref = opens[0]["ref_id"].as_str().unwrap().to_string();

        // Click link 1 — the link's target is what gets fetched, through the
        // service: the view names the URL it was answered for.
        let clicked = WebRunTool
            .execute(json!({"click": [{"ref_id": view_ref, "id": 1}]}), &ctx)
            .await
            .expect("click");
        let parsed: serde_json::Value = serde_json::from_str(&clicked.content).unwrap();
        let clicks = parsed["click"].as_array().unwrap();
        assert_eq!(clicks[0]["url"], "https://example.com/next", "{parsed}");
        assert!(
            clicks[0]["content"]
                .as_str()
                .unwrap()
                .contains("fetched https://example.com/next"),
            "the click view is the fetched target: {parsed}"
        );

        // Find reports the lines that matched.
        let found = WebRunTool
            .execute(
                json!({"find": [{"ref_id": view_ref, "pattern": "second"}]}),
                &ctx,
            )
            .await
            .expect("find");
        let parsed: serde_json::Value = serde_json::from_str(&found.content).unwrap();
        let finds = parsed["find"].as_array().unwrap();
        assert_eq!(finds[0]["count"], 1, "{parsed}");
        assert!(
            finds[0]["matches"][0]["text"]
                .as_str()
                .unwrap()
                .contains("second"),
            "{parsed}"
        );

        // Unknown ref, id 0, and an unknown link id are input errors.
        let err = WebRunTool
            .execute(
                json!({"click": [{"ref_id": "turn0search9", "id": 1}]}),
                &ctx,
            )
            .await
            .expect_err("unknown ref");
        assert!(format!("{err}").contains("Unknown ref_id"));
        let err = WebRunTool
            .execute(json!({"click": [{"ref_id": view_ref, "id": 0}]}), &ctx)
            .await
            .expect_err("id 0");
        assert!(format!("{err}").contains("id must be >= 1"));
        let err = WebRunTool
            .execute(json!({"click": [{"ref_id": view_ref, "id": 99}]}), &ctx)
            .await
            .expect_err("unknown link id");
        assert!(format!("{err}").contains("not found"));
    }

    /// A `Prompt`-by-default network policy that allow-lists `hosts`.
    fn policy_allowing(
        hosts: &[&str],
    ) -> codesmith_agent_runtime::network_policy::NetworkPolicyDecider {
        use codesmith_agent_runtime::network_policy::{
            Decision, NetworkPolicy, NetworkPolicyDecider,
        };
        NetworkPolicyDecider::new(
            NetworkPolicy {
                default: Decision::Prompt.into(),
                allow: hosts.iter().map(|host| host.to_string()).collect(),
                deny: Vec::new(),
                proxy: Vec::new(),
                audit: false,
            },
            None,
        )
    }

    /// A click follows a link of a stored page, so its destination never
    /// reaches the dispatch gate. A link to a host that needs approval is
    /// refused before anything is fetched; a link to an allowed host still
    /// works.
    #[tokio::test]
    async fn click_to_a_host_needing_approval_is_refused() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let service = MockWebService::ok().with_fetch(Ok(FetchOutcome {
            url: "https://allowed.example/article".to_string(),
            status: 200,
            headers: BTreeMap::new(),
            content_type: "text/html".to_string(),
            body: b"<html><body><p>article body</p>\
                    <a href=\"https://unlisted.example/next\">Unlisted</a>\
                    <a href=\"https://allowed.example/more\">Allowed</a></body></html>"
                .to_vec(),
            truncated: false,
        }));
        let ctx = service_ctx(service).with_network_policy(policy_allowing(&["allowed.example"]));
        let opened = WebRunTool
            .execute(
                json!({"open": [{"ref_id": "https://allowed.example/article"}]}),
                &ctx,
            )
            .await
            .expect("open on an allowed host");
        let parsed: serde_json::Value = serde_json::from_str(&opened.content).unwrap();
        let view_ref = parsed["open"][0]["ref_id"].as_str().unwrap().to_string();
        let click = |id: u64| json!({"click": [{"ref_id": view_ref, "id": id}]});

        // The gate cannot see where a click goes: it stays Auto.
        assert_eq!(
            WebRunTool.approval_requirement_for_input(&click(1), &ctx),
            ApprovalRequirement::Auto
        );
        let err = format!(
            "{}",
            WebRunTool
                .execute(click(1), &ctx)
                .await
                .expect_err("a click to an unapproved host is refused")
        );
        assert!(err.contains("https://unlisted.example/next"), "{err}");
        assert!(err.contains("approval"), "{err}");
        // An allow-listed host is not held up by the check.
        WebRunTool
            .execute(click(2), &ctx)
            .await
            .expect("click on an allowed host");
    }

    /// The error text cannot tell the two policy checks apart; the seed
    /// request can. Known limitation: on a host whose `NO_PROXY` covers
    /// duckduckgo.com the request would bypass the listener and stay unseen.
    #[tokio::test]
    async fn image_query_policy_deny_fails_before_the_seed_request() {
        let _lock = lock_web_run_tests();
        reset_web_run_state();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the recording proxy");
        // The env mutex serializes env mutation across the test binary; every
        // other holder acquires it only briefly (no blocking), so holding the
        // guard across this await cannot deadlock.
        let _guard = codesmith_agent_runtime::test_support::lock_test_env();
        let _https_proxy = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "HTTPS_PROXY",
            format!("http://{}", listener.local_addr().expect("proxy address")),
        );
        let (reached_tx, mut reached_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        tokio::spawn(async move {
            while let Ok((connection, _)) = listener.accept().await {
                // Record it, then hang up: a client that came here fails fast.
                let _ = reached_tx.send(());
                drop(connection);
            }
        });
        use codesmith_agent_runtime::network_policy::{
            Decision, NetworkPolicy, NetworkPolicyDecider,
        };
        let ctx =
            ToolContext::new(PathBuf::from(".")).with_network_policy(NetworkPolicyDecider::new(
                NetworkPolicy {
                    default: Decision::Allow.into(),
                    allow: Vec::new(),
                    deny: vec!["duckduckgo.com".to_string()],
                    proxy: Vec::new(),
                    audit: false,
                },
                None,
            ));
        let err = WebRunTool
            .execute(json!({"image_query": [{"q": "rust logo"}]}), &ctx)
            .await
            .expect_err("duckduckgo.com is denied");
        // A request would have reached the listener before `execute` returned;
        // the bound only covers the accept task being polled.
        let reached_network = tokio::time::timeout(Duration::from_millis(500), reached_rx.recv())
            .await
            .is_ok();
        assert!(
            !reached_network,
            "the seed request left before the policy check"
        );
        assert!(format!("{err}").contains("blocked by network policy"));
    }
}
