use std::{process::Command, time::Duration};

use std::sync::OnceLock;

use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt, handler::server::wrapper::Parameters,
    model::CallToolResult, schemars, tool, tool_handler, tool_router, transport::stdio,
};
use serde::Deserialize;
use serde_json::{Value, json};

const API: &str = "https://api.deepseek.com/v1/tools";
const UA: &str = "deepseek-mcp/1.0.0 (+https://api-docs.deepseek.com/zh-cn/guides/search)";
/// Per-process cache, primed by `--keyValue` and filled on first use otherwise.
static KEY_CACHE: OnceLock<Option<String>> = OnceLock::new();
// (opening tag body, closing tag body after the '<') — the scanner has already
// consumed the '<', so both sides exclude it.
const SKIP_TAGS: [(&str, &str); 4] = [
    ("script", "/script"),
    ("style", "/style"),
    ("noscript", "/noscript"),
    ("svg", "/svg"),
];

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct SearchParams {
    /// Search query (1-128 characters)
    query: String,
    /// How many results to return (1-20, default 8)
    count: Option<u8>,
    /// Include each result's full page text (default false; prefer read_url)
    need_content: Option<bool>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct ReadParams {
    /// Absolute http(s) URL
    url: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
struct FetchParams {
    /// Absolute http(s) URL to download
    url: String,
    /// Strip HTML to readable text (default true); false returns raw HTML
    text_only: Option<bool>,
    /// Maximum characters to return (default 200000)
    max_chars: Option<usize>,
}

#[derive(Clone)]
struct Deepseek;

fn api_key() -> Option<String> {
    if let Some(cached) = KEY_CACHE.get() {
        return cached.clone();
    }
    let key = resolve_key();
    let _ = KEY_CACHE.set(key.clone());
    key
}

fn resolve_key() -> Option<String> {
    if let Ok(key) = std::env::var("DEEPSEEK_API_KEY")
        && !key.trim().is_empty()
    {
        return Some(key.trim().to_string());
    }
    if let Ok(home) = std::env::var("HOME") {
        let key_file = format!("{home}/.config/deepseek-search/token.yml");
        if let Ok(text) = std::fs::read_to_string(key_file) {
            for line in text.lines() {
                if let Some(rest) = line.trim().strip_prefix("api_key:") {
                    let key = rest.trim();
                    if !key.is_empty() {
                        return Some(key.to_string());
                    }
                }
            }
        }
    }
    let out = Command::new("fish")
        .args([
            "-c",
            "set -q DEEPSEEK_API_KEY; and printf %s $DEEPSEEK_API_KEY",
        ])
        .output()
        .ok()?;
    let key = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!key.is_empty()).then_some(key)
}

async fn post(path: &str, payload: Value) -> Result<Value, McpError> {
    let key =
        api_key().ok_or_else(|| McpError::internal_error("DeepSeek API key not found", None))?;
    let response = reqwest::Client::builder()
        .no_proxy()
        .user_agent(UA)
        .build()
        .map_err(|e| McpError::internal_error(format!("client: {e}"), None))?
        .post(format!("{API}{path}"))
        .bearer_auth(&key)
        .json(&payload)
        .timeout(Duration::from_secs(90))
        .send()
        .await
        .map_err(|e| McpError::internal_error(format!("request failed: {e}"), None))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|e| McpError::internal_error(format!("read body: {e}"), None))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| McpError::internal_error(format!("bad DeepSeek response ({e})"), None))?;
    if let Some(err) = value.get("error").filter(|e| !e.is_null()) {
        return Err(McpError::internal_error(
            format!("DeepSeek error: {err}"),
            None,
        ));
    }
    if !status.is_success() {
        return Err(McpError::internal_error(
            format!("DeepSeek HTTP {status}"),
            None,
        ));
    }
    Ok(value)
}

/// Direct fetch of an arbitrary URL with reqwest, used when DeepSeek's own
/// fetch endpoint is unavailable. No proxy so traffic follows the host route.
async fn http_get(url: &str) -> Result<(u16, String), String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .user_agent(UA)
        .redirect(reqwest::redirect::Policy::limited(10))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("client: {e}"))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .map_err(|e| format!("read body: {e}"))?;
    if !(200..400).contains(&status) {
        let head: String = text.chars().take(300).collect();
        return Err(format!("HTTP {status}: {head}"));
    }
    Ok((status, text))
}

fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    let mut in_skip: Option<&'static str> = None;
    let mut rest = html;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match (c, in_skip, in_tag) {
            ('<', None, _) => {
                for (open, close) in SKIP_TAGS {
                    // byte slicing would panic mid-codepoint; get() returns None instead
                    if rest.get(..open.len()).is_some_and(|s| s.eq_ignore_ascii_case(open)) {
                        in_skip = Some(close);
                        break;
                    }
                }
                in_tag = true;
            }
            ('<', Some(close), _) => {
                // `close` already carries the leading '/' ("/script"); require a
                // tag-name boundary so "</scripture>" is not taken as "</script".
                let boundary = rest
                    .get(close.len()..)
                    .and_then(|tail| tail.chars().next())
                    .is_some_and(|c| c == '>' || c.is_whitespace());
                if boundary
                    && rest
                        .get(..close.len())
                        .is_some_and(|s| s.eq_ignore_ascii_case(close))
                {
                    in_skip = None;
                    in_tag = true;
                }
            }
            ('>', _, _) => in_tag = false,
            _ if in_tag || in_skip.is_some() => {}
            ('\n' | '\r', _, _) => out.push('\n'),
            (' ' | '\t', _, _) => {
                if !out.ends_with([' ', '\n']) {
                    out.push(' ');
                }
            }
            _ => out.push(c),
        }
    }
    out.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tool_router]
impl Deepseek {
    /// Search the live web with DeepSeek. Returns ranked results with title,
    /// url, site, publish date, authority score and summary. Use for current
    /// events, docs, versions, or anything newer than the model.
    #[tool]
    async fn web_search(
        &self,
        Parameters(p): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let count = p.count.unwrap_or(8).clamp(1, 20);
        let data = post(
            "/search",
            json!({
                "query": p.query,
                "count": count,
                "need_content": p.need_content.unwrap_or(false),
            }),
        )
        .await?;
        let results = data["results"].as_array().cloned().unwrap_or_default();
        if results.is_empty() {
            return Ok(CallToolResult::success(vec![
                rmcp::model::ContentBlock::text("No results."),
            ]));
        }
        let mut out = String::new();
        for (i, r) in results.iter().enumerate() {
            let s = |k: &str| r[k].as_str().unwrap_or("");
            out.push_str(&format!(
                "[{}] {}\n    {}\n    site={} date={} authority={} score={:.2}\n    {}\n",
                i + 1,
                s("title"),
                s("url"),
                if s("site_name").is_empty() {
                    "?"
                } else {
                    s("site_name")
                },
                if s("date").is_empty() { "?" } else { s("date") },
                r["authority"],
                r["rerank_score"].as_f64().unwrap_or(0.0),
                if s("summary").is_empty() {
                    s("snippet")
                } else {
                    s("summary")
                },
            ));
            let content = s("content");
            if p.need_content.unwrap_or(false) && !content.is_empty() {
                out.push_str(&format!("    ---\n{content}\n"));
            }
        }
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(out),
        ]))
    }

    /// Read one web page and return its Markdown body. Use after web_search
    /// when a result's summary is not enough.
    #[tool]
    async fn read_url(
        &self,
        Parameters(p): Parameters<ReadParams>,
    ) -> Result<CallToolResult, McpError> {
        match post("/fetch", json!({ "url": p.url })).await {
            Ok(data) => {
                let title = data["title"].as_str().unwrap_or(&p.url);
                let content = data["content"].as_str().unwrap_or("");
                // Surface the size so the model can tell real prose from a
                // JS-only shell without us guessing whether that is a failure.
                let note = if content.trim().len() < 400 {
                    format!(
                        "\n\n[{} chars from DeepSeek; short body — may be a JS-rendered page or paywall]",
                        content.chars().count()
                    )
                } else {
                    String::new()
                };
                Ok(CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text(format!("# {title}\n\n{content}{note}")),
                ]))
            }
            Err(e) => {
                let (_, text) = http_get(&p.url).await.map_err(|ce| {
                    McpError::internal_error(
                        format!("DeepSeek fetch failed ({e}); direct fetch failed: {ce}"),
                        None,
                    )
                })?;
                Ok(CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text(format!(
                        "DeepSeek fetch failed ({e}); direct fetch used.\n\n# {}\n\n{}",
                        p.url,
                        html_to_text(&text)
                    )),
                ]))
            }
        }
    }

    /// Download a URL directly, bypassing DeepSeek. Use as a
    /// fallback when read_url fails, or for pages DeepSeek cannot fetch
    /// (login walls, anti-bot, plain-text/binary files).
    #[tool]
    async fn fetch_url(
        &self,
        Parameters(p): Parameters<FetchParams>,
    ) -> Result<CallToolResult, McpError> {
        let text = match http_get(&p.url).await {
            Ok((_, text)) => text,
            Err(e) => {
                return Ok(CallToolResult::error(vec![
                    rmcp::model::ContentBlock::text(format!("# {}\n\n{e}", p.url)),
                ]));
            }
        };
        let body = if p.text_only.unwrap_or(true) && text.trim_start().starts_with('<') {
            html_to_text(&text)
        } else {
            text
        };
        let limit = p.max_chars.unwrap_or(200_000);
        let total = body.chars().count();
        let body: String = body.chars().take(limit).collect();
        let note = if total > limit {
            format!("\n\n[truncated at {limit} of {total} chars]")
        } else if total < 400 {
            format!("\n\n[{total} chars; short body — may be a JS-rendered page or paywall]")
        } else {
            String::new()
        };
        Ok(CallToolResult::success(vec![
            rmcp::model::ContentBlock::text(format!("# {}\n\n{body}{note}", p.url)),
        ]))
    }
}

#[tool_handler(
    name = "deepseek-search",
    version = "1.0.0",
    instructions = "DeepSeek web search and page reading."
)]
impl ServerHandler for Deepseek {}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // rustls 0.23 needs a process-wide crypto provider; reqwest's
    // "rustls-no-provider" mode does not install one, and the ring backend
    // keeps this binary free of a C toolchain (works on musl).
    let _ = rustls::crypto::ring::default_provider().install_default();
    // `--keyValue <sk-...>` (or `--keyValue=`/`--key-value`) supplies the key
    // directly and wins over env/token.yml/fish.
    let args: Vec<String> = std::env::args().skip(1).collect();
    for (i, arg) in args.iter().enumerate() {
        let value = if let Some(v) = arg
            .strip_prefix("--keyValue=")
            .or_else(|| arg.strip_prefix("--key-value="))
        {
            Some(v.to_string())
        } else if arg == "--keyValue" || arg == "--key-value" {
            args.get(i + 1).cloned()
        } else {
            None
        };
        if let Some(v) = value.filter(|v| !v.trim().is_empty()) {
            let _ = KEY_CACHE.set(Some(v.trim().to_string()));
            break;
        }
    }
    let service = Deepseek.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
