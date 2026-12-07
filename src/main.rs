mod auth;
mod bearer_auth;
mod client;
mod config;
mod http_transport;
mod posthog;
mod server;
mod usage;

use std::sync::Arc;

use rmcp::ServiceExt;
use tracing_subscriber::EnvFilter;

use bearer_auth::BearerValidator;
use client::ApiClient;
use config::{AppConfig, Transport};
use server::DggsServer;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // stdout is the MCP transport in stdio mode (JSON-RPC over stdio); all
    // logging must go to stderr or it corrupts the protocol stream. HTTP
    // mode doesn't use stdout for protocol, but stderr logging is kept
    // consistent across both.
    // LOG_FORMAT=json gives one JSON object per line (e.g. the `usage`
    // events in `src/usage.rs`), for counting with jq or a log pipeline.
    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()));
    if std::env::var("LOG_FORMAT").is_ok_and(|format| format == "json") {
        subscriber.json().init();
    } else {
        subscriber.init();
    }

    let config = AppConfig::from_env();
    let client = ApiClient::new(&config);

    match config.transport {
        Transport::Stdio => {
            tracing::info!(
                base_url = %config.base_url,
                auth0_configured = config.auth0.is_some(),
                "starting ogc-dggs-mcp (stdio)"
            );

            let server = DggsServer::for_stdio(client);
            let service = server.serve(rmcp::transport::stdio()).await?;
            service.waiting().await?;
        }
        Transport::Http { bind_addr, allowed_hosts, public_url, posthog, docs_url } => {
            // Checked in AppConfig::from_env(): HTTP mode always has
            // http_auth set, or the process already panicked at startup.
            let http_auth = config
                .http_auth
                .expect("AppConfig::from_env guarantees http_auth is set when transport is Http");

            tracing::info!(
                base_url = %config.base_url,
                public_base_url = %config.public_base_url,
                %bind_addr,
                ?allowed_hosts,
                ?public_url,
                ?docs_url,
                posthog = posthog.is_some(),
                "starting ogc-dggs-mcp (http)"
            );

            // Events name the server they came from, so one PostHog project
            // can hold dev and prod: its public host, else the first allowed one.
            let analytics = posthog.map(|config| usage::Analytics {
                posthog: posthog::PostHog::start(config.api_key, &config.host, reqwest::Client::new()),
                server: public_url
                    .as_deref()
                    .map(|url| url.trim_start_matches("https://").trim_start_matches("http://").to_string())
                    .or_else(|| allowed_hosts.first().cloned())
                    .unwrap_or_default(),
            });
            let discovery = public_url.map(|url| http_transport::OAuthDiscovery::new(&url, &http_auth.domain));
            let validator = Arc::new(BearerValidator::new(http_auth, reqwest::Client::new()));
            http_transport::serve(client, bind_addr, allowed_hosts, validator, discovery, docs_url, analytics).await?;
        }
    }

    Ok(())
}
