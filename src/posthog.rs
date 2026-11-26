//! Sends product-analytics events to PostHog (`POSTHOG_API_KEY`), in the
//! background: `capture` only queues the event, and a task posts the queue
//! in batches to PostHog's `/batch/` endpoint. A tool call never waits on
//! PostHog, and a PostHog outage or a full queue only drops events (with a
//! warning), never a call.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout_at};

/// Events waiting to be sent. Far above normal traffic; if PostHog is down
/// long enough to fill it, newer events are dropped rather than holding
/// memory without bound.
const QUEUE_CAPACITY: usize = 10_000;
/// Most events in one `/batch/` request.
const MAX_BATCH: usize = 100;
/// How long the first event in a batch waits for others to join it.
const FLUSH_AFTER: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct PostHog {
    tx: mpsc::Sender<Value>,
}

impl PostHog {
    /// Starts the background sender. `host` is PostHog's ingestion host
    /// (e.g. `https://eu.i.posthog.com`), without a trailing slash.
    pub fn start(api_key: String, host: &str, http: reqwest::Client) -> Self {
        let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(send_batches(rx, api_key, format!("{host}/batch/"), http));
        Self { tx }
    }

    /// Queues one event: `distinct_id` is who it is about, `properties` a
    /// JSON object, and `timestamp` (ISO 8601) when it happened; without
    /// one, PostHog stamps the event on arrival.
    pub fn capture(&self, event: &str, distinct_id: &str, properties: Value, timestamp: Option<String>) {
        let mut event = json!({ "event": event, "distinct_id": distinct_id, "properties": properties });
        if let Some(timestamp) = timestamp {
            event["timestamp"] = json!(timestamp);
        }
        if self.tx.try_send(event).is_err() {
            tracing::warn!("PostHog queue full or sender stopped; dropping an analytics event");
        }
    }
}

async fn send_batches(mut rx: mpsc::Receiver<Value>, api_key: String, url: String, http: reqwest::Client) {
    // Sleeps on `recv` while there is nothing to send, so an idle server
    // makes no requests at all.
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        let deadline = Instant::now() + FLUSH_AFTER;
        while batch.len() < MAX_BATCH {
            match timeout_at(deadline, rx.recv()).await {
                Ok(Some(event)) => batch.push(event),
                Ok(None) | Err(_) => break,
            }
        }

        let count = batch.len();
        let body = json!({ "api_key": api_key, "batch": batch });
        match http.post(&url).timeout(REQUEST_TIMEOUT).json(&body).send().await {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => {
                tracing::warn!(status = response.status().as_u16(), count, "PostHog rejected a batch of analytics events")
            }
            Err(err) => tracing::warn!(error = %err, count, "could not send a batch of analytics events to PostHog"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::Json;
    use axum::routing::post;

    use super::*;

    #[tokio::test]
    async fn queued_events_arrive_in_one_batch_with_the_api_key() {
        let received: Arc<Mutex<Vec<Value>>> = Arc::default();
        let seen = received.clone();
        let app = Router::new().route(
            "/batch/",
            post(move |Json(body): Json<Value>| {
                seen.lock().unwrap().push(body);
                async { "ok" }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let posthog = PostHog::start("phc_test".into(), &format!("http://{addr}"), reqwest::Client::new());
        posthog.capture("$mcp_tool_call", "auth0|a", json!({ "tool": "get_zone" }), Some("2026-11-25T10:00:00.000Z".into()));
        posthog.capture("$mcp_tool_call", "auth0|b", json!({ "tool": "get_data" }), None);

        // Both events are queued before the first flush, so one request.
        tokio::time::sleep(FLUSH_AFTER + Duration::from_secs(1)).await;
        let received = received.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0]["api_key"], "phc_test");
        let batch = received[0]["batch"].as_array().unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0]["event"], "$mcp_tool_call");
        assert_eq!(batch[0]["distinct_id"], "auth0|a");
        assert_eq!(batch[0]["timestamp"], "2026-11-25T10:00:00.000Z");
        assert!(batch[1].get("timestamp").is_none());
        assert_eq!(batch[1]["properties"]["tool"], "get_data");
    }
}
