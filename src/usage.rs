//! One `usage` log event per tool call: who called which tool with what,
//! how it went, how long it took and how many ogc-dggs-api requests it
//! fanned out to. Filter the logs on target `usage` to count calls and
//! callers; with `LOG_FORMAT=json` each event is one JSON line. Over HTTP,
//! the same call also goes to PostHog as an `mcp_tool_call` event when
//! `POSTHOG_API_KEY` is set (`src/posthog.rs`).

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::model::{CallToolRequestParams, CallToolResponse};
use rmcp::service::RequestContext;
use rmcp::RoleServer;
use serde_json::{Map, Value, json};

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
    let started = Instant::now();
    let result = BACKEND_REQUESTS.scope(backend_requests.clone(), call).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    let backend_requests = backend_requests.load(Ordering::Relaxed);

    let (outcome, error) = match &result {
        Ok(CallToolResponse::Complete(done)) if done.is_error == Some(true) => ("tool_error", None),
        Ok(_) => ("ok", None),
        Err(err) => ("error", Some(err.message.to_string())),
    };
    tracing::info!(
        target: "usage",
        %caller,
        %tool,
        %arguments,
        outcome,
        error,
        duration_ms,
        backend_requests,
        "tool call"
    );

    // stdio has no user of its own to count: it's someone's local process.
    if let Some(analytics) = analytics.filter(|_| caller != "stdio") {
        let properties = ToolCall {
            tool: &tool,
            arguments: request.arguments.as_ref(),
            outcome,
            error: error.as_deref(),
            duration_ms,
            backend_requests,
            caller: &caller,
            server: &analytics.server,
        }
        .properties();
        analytics.posthog.capture("mcp_tool_call", &caller, properties);
    }
    result
}

struct ToolCall<'a> {
    tool: &'a str,
    arguments: Option<&'a Map<String, Value>>,
    outcome: &'a str,
    error: Option<&'a str>,
    duration_ms: u64,
    backend_requests: u32,
    caller: &'a str,
    server: &'a str,
}

impl ToolCall<'_> {
    /// The event's properties: the call itself, plus the arguments worth
    /// breaking down by (insight, collections, place, dates) lifted to the
    /// top level, since PostHog breaks down by top-level properties. The
    /// full arguments stay under `arguments`.
    fn properties(&self) -> Value {
        let arg = |name: &str| self.arguments.and_then(|args| args.get(name));
        let number = |name: &str| arg(name).and_then(Value::as_f64);

        // get_data names its collections in a list; get_insight and
        // get_collection name at most one.
        let collections: Vec<&str> = match arg("collections").and_then(Value::as_array) {
            Some(list) => list.iter().filter_map(|c| c["collection_id"].as_str()).collect(),
            None => arg("collection_id").and_then(Value::as_str).into_iter().collect(),
        };
        let point = match (number("lon"), number("lat")) {
            (Some(lon), Some(lat)) => Some([lon, lat]),
            _ => None,
        };
        let bbox = match (number("min_lon"), number("min_lat"), number("max_lon"), number("max_lat")) {
            (Some(a), Some(b), Some(c), Some(d)) => Some([a, b, c, d]),
            _ => None,
        };
        let place = if bbox.is_some() {
            "area"
        } else if point.is_some() {
            "point"
        } else {
            "none"
        };

        json!({
            "tool": self.tool,
            "outcome": self.outcome,
            "error": self.error,
            "duration_ms": self.duration_ms,
            "backend_requests": self.backend_requests,
            "insight": arg("insight"),
            "collections": collections,
            "place": place,
            "point": point,
            "bbox": bbox,
            "datetime": arg("datetime"),
            "derived_fields": arg("derived_fields")
                .and_then(Value::as_object)
                .map(|fields| fields.keys().collect::<Vec<_>>()),
            "arguments": self.arguments,
            // Explore's chat calls with its own Auth0 machine-to-machine
            // token, whose `sub` ends in "@clients": one caller standing for
            // all of explore's anonymous users, not a person.
            "caller_type": if self.caller.ends_with("@clients") { "m2m" } else { "user" },
            "server": self.server,
            "$lib": "ogc-dggs-mcp",
            "$lib_version": env!("CARGO_PKG_VERSION"),
            // Sent from this server, so the request IP would only locate
            // the cluster, never the user.
            "$geoip_disable": true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call<'a>(arguments: &'a Map<String, Value>, caller: &'a str) -> ToolCall<'a> {
        ToolCall {
            tool: "get_data",
            arguments: Some(arguments),
            outcome: "ok",
            error: None,
            duration_ms: 1200,
            backend_requests: 7,
            caller,
            server: "mcp.example.com",
        }
    }

    #[test]
    fn get_data_lifts_collections_area_dates_and_formula_names() {
        let args = json!({
            "collections": [{ "collection_id": "sentinel-2-l2a" }, { "collection_id": "worldpop_population" }],
            "min_lon": -8.0, "min_lat": 38.0, "max_lon": -7.0, "max_lat": 39.0,
            "datetime": "2025-07-01/2025-07-31",
            "derived_fields": { "ndvi": "(B08 - B04) / (B08 + B04)" },
        });
        let props = call(args.as_object().unwrap(), "auth0|abc").properties();
        assert_eq!(props["collections"], json!(["sentinel-2-l2a", "worldpop_population"]));
        assert_eq!(props["place"], "area");
        assert_eq!(props["bbox"], json!([-8.0, 38.0, -7.0, 39.0]));
        assert_eq!(props["point"], Value::Null);
        assert_eq!(props["datetime"], "2025-07-01/2025-07-31");
        assert_eq!(props["derived_fields"], json!(["ndvi"]));
        assert_eq!(props["caller_type"], "user");
        assert_eq!(props["arguments"], args);
        assert_eq!(props["$geoip_disable"], true);
    }

    #[test]
    fn get_insight_lifts_insight_and_point_and_flags_machine_callers() {
        let args = json!({ "insight": "ndvi", "lon": -7.91, "lat": 38.57 });
        let props = call(args.as_object().unwrap(), "AbC123@clients").properties();
        assert_eq!(props["insight"], "ndvi");
        assert_eq!(props["place"], "point");
        assert_eq!(props["point"], json!([-7.91, 38.57]));
        assert_eq!(props["collections"], json!([]));
        assert_eq!(props["caller_type"], "m2m");
    }
}
