//! One `usage` log event per tool call: who called which tool with what,
//! how it went, how long it took and how many ogc-dggs-api requests it
//! fanned out to. Filter the logs on target `usage` to count calls and
//! callers; with `LOG_FORMAT=json` each event is one JSON line. Over HTTP,
//! the same call also goes to PostHog as a `$mcp_tool_call` event when
//! `POSTHOG_API_KEY` is set (`src/posthog.rs`), in the shape PostHog's MCP
//! Analytics dashboards read:
//! https://posthog.com/docs/mcp-analytics/installation/other-languages

use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use chrono::{SecondsFormat, Utc};
use regex::Regex;

use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolRequestParams, CallToolResponse, ErrorCode};
use rmcp::service::RequestContext;
use rmcp::RoleServer;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::posthog::PostHog;

/// The authenticated caller's Auth0 `sub`, put on the HTTP request by the
/// bearer middleware (`src/http_transport.rs`) once its token validated.
#[derive(Clone, Debug)]
pub struct CallerId(pub String);

tokio::task_local! {
    /// Backend requests sent while the current tool call runs. A task-local
    /// rather than a field, because `ApiClient` is shared by every
    /// concurrent call; the per-zone fan-out runs on the call's own task
    /// (`bounded` polls the futures in place), so all of it lands here.
    static BACKEND_REQUESTS: Arc<AtomicU32>;
}

/// Counts one request to ogc-dggs-api against the running tool call, if
/// there is one (retries count too: each is a real request).
pub fn count_backend_request() {
    let _ = BACKEND_REQUESTS.try_with(|count| count.fetch_add(1, Ordering::Relaxed));
}

/// `sub` over HTTP; `stdio` for the local transport, whose one caller is
/// whoever started the process.
fn caller(ctx: &RequestContext<RoleServer>) -> String {
    ctx.extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<CallerId>())
        .map(|caller| caller.0.clone())
        .unwrap_or_else(|| "stdio".to_string())
}

/// Where tool calls are sent as analytics events, and the server's own
/// public host (`mcp.geoinsight.ai`, `mcp-dev.…`), so one PostHog project
/// can hold every environment and be filtered by it.
pub struct Analytics {
    pub posthog: PostHog,
    pub server: String,
}

/// Runs one tool call and logs its `usage` event, and sends it to PostHog
/// when `analytics` is set and the caller is an HTTP caller.
pub async fn record<F>(
    request: &CallToolRequestParams,
    ctx: &RequestContext<RoleServer>,
    analytics: Option<&Analytics>,
    call: F,
) -> Result<CallToolResponse, McpError>
where
    F: Future<Output = Result<CallToolResponse, McpError>>,
{
    let caller = caller(ctx);
    let tool = request.name.to_string();
    let arguments = request
        .arguments
        .as_ref()
        .map(|args| serde_json::Value::Object(args.clone()).to_string())
        .unwrap_or_default();

    let backend_requests = Arc::new(AtomicU32::new(0));
    let started_at = Utc::now();
    let started = Instant::now();
    let result = BACKEND_REQUESTS.scope(backend_requests.clone(), call).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    let backend_requests = backend_requests.load(Ordering::Relaxed);

    let (outcome, error) = match &result {
        Ok(CallToolResponse::Complete(done)) if done.is_error == Some(true) => ("tool_error", None),
        Ok(_) => ("ok", None),
        Err(err) => ("error", Some(err)),
    };
    tracing::info!(
        target: "usage",
        %caller,
        %tool,
        %arguments,
        outcome,
        error = error.map(|err| err.message.as_ref()),
        duration_ms,
        backend_requests,
        "tool call"
    );

    // stdio has no user of its own to count: it's someone's local process.
    if let Some(analytics) = analytics.filter(|_| caller != "stdio") {
        let properties = ToolCall {
            tool: &tool,
            arguments: request.arguments.as_ref(),
            failure: match (outcome, error) {
                (_, Some(err)) => Some(Failure::from_error(err)),
                ("tool_error", None) => Some(Failure::tool_error()),
                _ => None,
            },
            duration_ms,
            backend_requests,
            caller: &caller,
            server: &analytics.server,
            client: ClientHeaders::from_ctx(ctx),
        }
        .properties();
        let timestamp = started_at.to_rfc3339_opts(SecondsFormat::Millis, true);
        analytics.posthog.capture("$mcp_tool_call", &caller, properties, Some(timestamp));
    }
    result
}

/// What PostHog's MCP Analytics reads from the HTTP request, beyond the
/// caller: the MCP session and the client.
#[derive(Default)]
struct ClientHeaders {
    session_id: Option<String>,
    user_agent: Option<String>,
    /// `X-Anthropic-Client`: which Claude app (claude.ai, Desktop, …).
    vendor_client: Option<String>,
    protocol_version: Option<String>,
}

impl ClientHeaders {
    fn from_ctx(ctx: &RequestContext<RoleServer>) -> Self {
        let Some(parts) = ctx.extensions.get::<http::request::Parts>() else {
            return Self::default();
        };
        let header = |name: &str| {
            parts
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(|value| truncate(value, 256))
        };
        Self {
            session_id: header("mcp-session-id"),
            user_agent: header("user-agent"),
            vendor_client: header("x-anthropic-client"),
            protocol_version: header("mcp-protocol-version"),
        }
    }

    /// `ses_` and the first 32 hex characters of the transport session id's
    /// SHA-256, the same on every replica; a fresh `ses_<UUIDv7>` for a
    /// request without one (each call its own session).
    fn posthog_session_id(&self) -> String {
        match &self.session_id {
            Some(id) => {
                let hash = Sha256::digest(id.as_bytes());
                let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
                format!("ses_{}", &hex[..32])
            }
            None => format!("ses_{}", uuid::Uuid::now_v7()),
        }
    }
}

/// A failed call in PostHog's terms: a low-cardinality type, the (masked)
/// message, and the upstream HTTP status when there was one.
struct Failure {
    error_type: &'static str,
    message: Option<String>,
    status: Option<u16>,
}

impl Failure {
    fn from_error(err: &McpError) -> Self {
        let message = err.message.as_ref();
        // `ApiClient` puts the backend's status in the message:
        // "ogc-dggs-api returned 404 Not Found for …".
        let status = message
            .split("returned ")
            .nth(1)
            .and_then(|rest| rest.get(..3))
            .and_then(|code| code.parse::<u16>().ok());
        // Copernicus rate limits reach us as a 500 whose hint says so, and
        // a no-data error quotes the first zone's failure.
        let hint = err.data.as_ref().map(Value::to_string).unwrap_or_default();
        let rate_limited = status == Some(429) || message.contains("Too Many Requests") || hint.contains("Too Many Requests");
        let error_type = if rate_limited {
            "rate_limited"
        } else if matches!(status, Some(401 | 403)) {
            "permission"
        } else if status.is_some_and(|s| (400..500).contains(&s)) {
            "api_4xx"
        } else if status.is_some_and(|s| s >= 500) {
            "api_5xx"
        } else if message.contains("timed out") || message.contains("operation timed out") {
            "timeout"
        } else if err.code == ErrorCode::INVALID_PARAMS {
            "validation"
        } else {
            "internal"
        };
        Self { error_type, message: Some(truncate(&redact(message), 2048)), status }
    }

    /// A tool that answered with `isError: true` instead of failing.
    fn tool_error() -> Self {
        Self { error_type: "Error", message: None, status: None }
    }
}

struct ToolCall<'a> {
    tool: &'a str,
    arguments: Option<&'a Map<String, Value>>,
    failure: Option<Failure>,
    duration_ms: u64,
    backend_requests: u32,
    caller: &'a str,
    server: &'a str,
    client: ClientHeaders,
}

impl ToolCall<'_> {
    /// PostHog's required and optional `$mcp_*` properties, plus our own
    /// for breaking down by (insight, collections, place, dates). PostHog
    /// wants every property flat (strings, numbers, booleans; nested JSON
    /// only in `$mcp_parameters`/`$mcp_response`, which are left out since
    /// we don't need full arguments or responses), so lists become
    /// comma-separated strings and a point or bbox its numbers.
    fn properties(&self) -> Value {
        let arg = |name: &str| self.arguments.and_then(|args| args.get(name));
        let number = |name: &str| arg(name).and_then(Value::as_f64);
        let text = |name: &str| arg(name).and_then(Value::as_str);

        // get_data names its collections in a list; get_insight and
        // get_collection name at most one.
        let collections: Vec<&str> = match arg("collections").and_then(Value::as_array) {
            Some(list) => list.iter().filter_map(|c| c["collection_id"].as_str()).collect(),
            None => text("collection_id").into_iter().collect(),
        };
        let has_bbox = ["min_lon", "min_lat", "max_lon", "max_lat"].iter().all(|k| number(k).is_some());
        let place = if has_bbox {
            "area"
        } else if number("lon").is_some() && number("lat").is_some() {
            "point"
        } else {
            "none"
        };
        let derived_fields = arg("derived_fields")
            .and_then(Value::as_object)
            .map(|fields| fields.keys().map(String::as_str).collect::<Vec<_>>().join(","));
        let input_keys: Vec<&str> = self.arguments.map(|args| args.keys().map(String::as_str).collect()).unwrap_or_default();

        let mut props = json!({
            // Required by MCP Analytics.
            "$mcp_source": "posthog_mcp_analytics",
            "$mcp_tool_name": truncate(self.tool, 256),
            "$mcp_is_error": self.failure.is_some(),
            "$mcp_duration_ms": self.duration_ms,
            "$session_id": self.client.posthog_session_id(),
            "$mcp_server_name": truncate(self.server, 256),
            // Optional ones we know.
            "$mcp_server_version": env!("CARGO_PKG_VERSION"),
            "$mcp_server_build": std::env::var("OGC_DGGS_MCP_GIT_SHA").ok(),
            "$mcp_client_user_agent": self.client.user_agent,
            "$mcp_vendor_client": self.client.vendor_client,
            "$mcp_protocol_version": self.client.protocol_version,
            "$mcp_input_keys": input_keys,
            "$mcp_interface": "mcp",
            // Ours.
            "backend_requests": self.backend_requests,
            "insight": text("insight"),
            "collections": (!collections.is_empty()).then(|| collections.join(",")),
            "query": text("query").map(|q| truncate(&redact(q), 2048)),
            "place": place,
            "lon": number("lon"),
            "lat": number("lat"),
            "min_lon": number("min_lon"),
            "min_lat": number("min_lat"),
            "max_lon": number("max_lon"),
            "max_lat": number("max_lat"),
            "datetime": text("datetime"),
            "derived_fields": derived_fields,
            // Explore's chat calls with its own Auth0 machine-to-machine
            // token, whose `sub` ends in "@clients": one caller standing for
            // all of explore's anonymous users, not a person.
            "caller_type": if self.caller.ends_with("@clients") { "m2m" } else { "user" },
            "$lib": "ogc-dggs-mcp",
            "$lib_version": env!("CARGO_PKG_VERSION"),
            // Sent from this server, so the request IP would only locate
            // the cluster, never the user.
            "$geoip_disable": true,
        });
        if let Some(failure) = &self.failure {
            props["$mcp_error_type"] = json!(failure.error_type);
            props["$mcp_error_message"] = json!(failure.message);
            props["$mcp_error_status"] = json!(failure.status);
        }
        // Absent values are left out rather than sent as null.
        props.as_object_mut().unwrap().retain(|_, value| !value.is_null());
        props
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// Masks what PostHog's MCP Analytics asks to keep out of free text (error
/// messages, search queries): credentials in URLs and `key=value`/`key:
/// value` pairs, PostHog keys, email and IP addresses, card-like numbers.
fn redact(text: &str) -> String {
    static RULES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
        let credential_keys = r"authorization|cookie|set-cookie|x-api-key|token|password|secret|sig|signature|x-amz-signature|api[_-]?key|api[_-]?token|access[_-]?token|refresh[_-]?token|client[_-]?secret|private[_-]?key";
        [
            (r"(?i)([a-z][a-z0-9+.-]*://)[^/\s:@]+:[^/\s@]+@", "${1}[redacted]@"),
            (&*format!(r#"(?i)\b({credential_keys})("?\s*[:=]\s*"?)[^\s&",;]+"#), "${1}${2}[redacted]"),
            (r"\bph[a-z]_[A-Za-z0-9_-]{20,}", "[redacted]"),
            (r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}", "[redacted]"),
            (r"\b(?:\d{1,3}\.){3}\d{1,3}\b", "[redacted]"),
            (r"\b\d{13,19}\b", "[redacted]"),
        ]
        .into_iter()
        .map(|(pattern, replacement)| (Regex::new(pattern).expect("valid redaction pattern"), replacement))
        .collect()
    });
    RULES
        .iter()
        .fold(text.to_string(), |text, (pattern, replacement)| pattern.replace_all(&text, *replacement).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call<'a>(arguments: &'a Map<String, Value>, caller: &'a str, failure: Option<Failure>) -> ToolCall<'a> {
        ToolCall {
            tool: "get_data",
            arguments: Some(arguments),
            failure,
            duration_ms: 1200,
            backend_requests: 7,
            caller,
            server: "mcp.example.com",
            client: ClientHeaders {
                session_id: Some("abc".into()),
                user_agent: Some("Claude-User".into()),
                vendor_client: Some("claude-ai".into()),
                protocol_version: Some("2025-11-25".into()),
            },
        }
    }

    #[test]
    fn has_every_property_mcp_analytics_requires_with_the_right_types() {
        let args = json!({ "insight": "ndvi", "lon": -7.91, "lat": 38.57 });
        let props = call(args.as_object().unwrap(), "auth0|abc", None).properties();
        assert_eq!(props["$mcp_source"], "posthog_mcp_analytics");
        assert_eq!(props["$mcp_tool_name"], "get_data");
        assert_eq!(props["$mcp_is_error"], json!(false));
        assert_eq!(props["$mcp_duration_ms"], json!(1200));
        assert_eq!(props["$mcp_server_name"], "mcp.example.com");
        // ses_ + 32 hex of SHA-256("abc"), stable across replicas.
        assert_eq!(props["$session_id"], "ses_ba7816bf8f01cfea414140de5dae2223");
        assert_eq!(props["$mcp_vendor_client"], "claude-ai");
        assert!(props.get("$mcp_error_type").is_none());
        // Flat: nothing nested except the input keys (a string list).
        for (key, value) in props.as_object().unwrap() {
            assert!(!value.is_object(), "{key} is nested");
        }
    }

    #[test]
    fn get_data_lifts_collections_area_dates_and_formula_names_flat() {
        let args = json!({
            "collections": [{ "collection_id": "sentinel-2-l2a" }, { "collection_id": "worldpop_population" }],
            "min_lon": -8.0, "min_lat": 38.0, "max_lon": -7.0, "max_lat": 39.0,
            "datetime": "2025-07-01/2025-07-31",
            "derived_fields": { "ndvi": "(B08 - B04) / (B08 + B04)" },
        });
        let props = call(args.as_object().unwrap(), "auth0|abc", None).properties();
        assert_eq!(props["collections"], "sentinel-2-l2a,worldpop_population");
        assert_eq!(props["place"], "area");
        assert_eq!(props["min_lon"], json!(-8.0));
        assert!(props.get("lon").is_none());
        assert_eq!(props["datetime"], "2025-07-01/2025-07-31");
        assert_eq!(props["derived_fields"], "ndvi");
        assert_eq!(props["caller_type"], "user");
    }

    #[test]
    fn machine_callers_are_flagged() {
        let args = json!({});
        let props = call(args.as_object().unwrap(), "AbC123@clients", None).properties();
        assert_eq!(props["caller_type"], "m2m");
        assert_eq!(props["place"], "none");
    }

    #[test]
    fn backend_errors_get_a_type_status_and_masked_message() {
        let err = McpError::invalid_params(
            "ogc-dggs-api returned 404 Not Found for https://user:pw@api.example.com/x?token=abc123&f=json",
            None,
        );
        let args = json!({});
        let props = call(args.as_object().unwrap(), "auth0|abc", Some(Failure::from_error(&err))).properties();
        assert_eq!(props["$mcp_is_error"], json!(true));
        assert_eq!(props["$mcp_error_type"], "api_4xx");
        assert_eq!(props["$mcp_error_status"], json!(404));
        assert_eq!(
            props["$mcp_error_message"],
            "ogc-dggs-api returned 404 Not Found for https://[redacted]@api.example.com/x?token=[redacted]&f=json"
        );
    }

    #[test]
    fn copernicus_rate_limits_and_plain_validation_errors_are_told_apart() {
        let limited = McpError::internal_error(
            "ogc-dggs-api returned 500 Internal Server Error for https://api.example.com/x",
            Some(json!({ "hint": "upstream: 429 Too Many Requests" })),
        );
        assert_eq!(Failure::from_error(&limited).error_type, "rate_limited");
        let invalid = McpError::invalid_params("pass lon/lat or a bbox", None);
        let failure = Failure::from_error(&invalid);
        assert_eq!(failure.error_type, "validation");
        assert_eq!(failure.status, None);
    }

    #[test]
    fn redact_masks_emails_ips_keys_and_credentials() {
        assert_eq!(
            redact("mail me@example.com from 10.0.0.1 with phc_abcdefghijklmnopqrstu password: hunter2"),
            "mail [redacted] from [redacted] with [redacted] password: [redacted]"
        );
        assert_eq!(redact("5G mobile fibre broadband"), "5G mobile fibre broadband");
    }
}
