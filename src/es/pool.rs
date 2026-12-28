use crate::error::PluginError;
use elasticsearch::http::headers::{HeaderName, HeaderValue};
use elasticsearch::http::transport::{SingleNodeConnectionPool, Transport, TransportBuilder};
use std::{
    collections::HashMap,
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex;
use url::Url;

/// HTTP header stamped on every Elasticsearch request made by this plugin process
/// so `list_server_sessions` can identify tasks originating from this instance.
pub const OPAQUE_ID_HEADER: &str = "x-opaque-id";

static PROCESS_OPAQUE_ID: LazyLock<String> = LazyLock::new(|| {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("tabularis-es-{pid}-{nanos:x}")
});

/// Returns the per-process `X-Opaque-Id` value attached to all outgoing ES requests.
pub fn process_opaque_id() -> &'static str {
    PROCESS_OPAQUE_ID.as_str()
}

// Pool TTL: To evict stale connections after 30 minutes
const POOL_TTL: Duration = Duration::from_secs(30 * 60);

// A global connection pool for cached Elasticsearch transports.
// Always accessed via a plain mutex: every access (hit or miss) needs to
// write `last_used`, so a read/write split bought nothing but complexity.
static CONNECTION_POOLS: LazyLock<Mutex<HashMap<String, CachedTransport>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone)]
pub struct CachedTransport {
    transport: Transport,
    last_used: Instant,
}

pub async fn get_transport(url: &str) -> Result<Transport, PluginError> {
    let mut pools = CONNECTION_POOLS.lock().await;

    if let Some(cached) = pools.get_mut(url) {
        cached.last_used = Instant::now();
        return Ok(cached.transport.clone());
    }

    let u = Url::parse(url).map_err(|_| PluginError::invalid_params("invalid url"))?;

    let conn_pool = SingleNodeConnectionPool::new(u);
    let opaque_header = HeaderValue::from_str(process_opaque_id())
        .map_err(|_| PluginError::internal("failed to build x-opaque-id header"))?;

    // Cannot use Transport::single_node(url) because
    // we want to support URL with special characters
    // e.g. http://user:pass@123@localhost:9200
    let transport = TransportBuilder::new(conn_pool)
        .header(HeaderName::from_static(OPAQUE_ID_HEADER), opaque_header)
        .build()
        .map_err(|_| PluginError::internal("failed to create transport"))?;

    let cached = pools
        .entry(url.to_string())
        .or_insert_with(|| CachedTransport {
            transport,
            last_used: Instant::now(),
        });

    Ok(cached.transport.clone())
}

pub async fn cleanup_pools() {
    let mut pools = CONNECTION_POOLS.lock().await;

    pools.retain(|_, pool| pool.last_used.elapsed() < POOL_TTL);
}
