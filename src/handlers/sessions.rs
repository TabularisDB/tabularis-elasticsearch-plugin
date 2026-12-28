//! Server Sessions handlers backed by Elasticsearch's Task Management API.
//!
//! - `list_server_sessions`: `GET /_tasks?detailed=true&group_by=none`
//! - `cancel_server_session`: `POST /_tasks/{task_id}/_cancel`
//! - `terminate_server_session`: returns JSON-RPC `-32601` because Elasticsearch
//!   HTTP tasks do not have persistent server sessions to terminate.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    error::{ErrorCode, PluginError},
    es::{
        client::Client,
        models::{TaskInfo, TaskNodeInfo, TasksListResponse},
        pool::{self, OPAQUE_ID_HEADER},
    },
    rpc::{error_response, ok_response},
    utils::extractor,
};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ServerSession {
    pub id: String,
    pub user: String,
    pub host: Option<String>,
    pub database: Option<String>,
    pub command: Option<String>,
    pub state: Option<String>,
    pub duration_ms: Option<u64>,
    pub query: Option<String>,
    pub is_current: bool,
}

/// Lists active Elasticsearch tasks as Tabularis server sessions.
pub async fn list_server_sessions(id: Value, params: &Value) -> Value {
    let url = match extractor::extract_url(params) {
        Some(url) if !url.is_empty() => url,
        _ => {
            return error_response(
                id,
                ErrorCode::InvalidParams,
                "url must be a non-empty string",
            )
        }
    };

    let client = match Client::from_url(&url).await {
        Ok(client) => client,
        Err(err) => return error_response(id, err.code, &err.message),
    };

    let response = match client.list_tasks().await {
        Ok(resp) => resp,
        Err(err) => return error_response(id, err.code, &err.message),
    };

    let sessions = map_tasks_to_sessions(&response, pool::process_opaque_id());
    ok_response(id, json!(sessions))
}

/// Cancels a running Elasticsearch task by `<node_id>:<task_number>`.
pub async fn cancel_server_session(id: Value, params: &Value) -> Value {
    let session_id = match extractor::extract_session_id(params) {
        Some(session_id) => session_id,
        None => {
            return error_response(
                id,
                ErrorCode::InvalidParams,
                "session_id must be a string in '<node_id>:<task_number>' format",
            )
        }
    };

    let task_id = match validate_task_id(&session_id) {
        Ok(valid) => valid,
        Err(err) => return error_response(id, err.code, &err.message),
    };

    let url = match extractor::extract_url(params) {
        Some(url) if !url.is_empty() => url,
        _ => {
            return error_response(
                id,
                ErrorCode::InvalidParams,
                "url must be a non-empty string",
            )
        }
    };

    let client = match Client::from_url(&url).await {
        Ok(client) => client,
        Err(err) => return error_response(id, err.code, &err.message),
    };

    match client.cancel_task(task_id).await {
        Ok(()) => ok_response(id, Value::Null),
        Err(err) => error_response(id, err.code, &err.message),
    }
}

/// Elasticsearch does not maintain persistent server sessions over HTTP;
/// return JSON-RPC `-32601` directing callers to `cancel_server_session`.
pub fn terminate_server_session(id: Value, _params: &Value) -> Value {
    error_response(
        id,
        ErrorCode::MethodNotFound,
        "Elasticsearch does not support terminating server sessions; use cancel_server_session to cancel a running task instead",
    )
}

/// Strictly validates an Elasticsearch task ID of the form `<node_id>:<task_number>`.
///
/// Rejects empty strings, whitespace-padded values, missing or extra colons,
/// non-integer task numbers, path traversal (`..`), and any URL/path-injection
/// characters (`/`, `\`, `?`, `#`, `%`, whitespace, control chars, etc.).
pub fn validate_task_id(session_id: &str) -> Result<&str, PluginError> {
    if session_id.is_empty() {
        return Err(PluginError::invalid_params("session_id must not be empty"));
    }

    if session_id.trim() != session_id {
        return Err(PluginError::invalid_params(
            "session_id must not have leading or trailing whitespace",
        ));
    }

    let Some((node_id, task_num_str)) = session_id.split_once(':') else {
        return Err(PluginError::invalid_params(
            "session_id must be in '<node_id>:<task_number>' format",
        ));
    };

    if task_num_str.contains(':') {
        return Err(PluginError::invalid_params(
            "session_id must contain exactly one ':' separator",
        ));
    }

    if node_id.is_empty()
        || node_id == "."
        || node_id.contains("..")
        || !node_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(PluginError::invalid_params(
            "session_id contains an invalid Elasticsearch node identifier",
        ));
    }

    if task_num_str.is_empty()
        || !task_num_str.bytes().all(|b| b.is_ascii_digit())
        || task_num_str.parse::<i64>().is_err()
    {
        return Err(PluginError::invalid_params(
            "session_id must end with a valid non-negative integer task number",
        ));
    }

    Ok(session_id)
}

/// Maps an Elasticsearch `GET /_tasks?detailed=true&group_by=none` response into
/// Tabularis `ServerSession` entries, excluding the observer `_tasks` call and
/// internal cluster transport noise.
pub fn map_tasks_to_sessions(
    response: &TasksListResponse,
    current_opaque_id: &str,
) -> Vec<ServerSession> {
    let mut sessions: Vec<ServerSession> = response
        .tasks
        .iter()
        .filter(|task| !should_exclude_task(task))
        .map(|task| map_task(task, &response.nodes, current_opaque_id))
        .collect();

    sessions.sort_by(|a, b| {
        b.duration_ms
            .cmp(&a.duration_ms)
            .then_with(|| a.id.cmp(&b.id))
    });

    sessions
}

fn should_exclude_task(task: &TaskInfo) -> bool {
    let action = task.action.trim();
    action == "cluster:monitor/tasks/lists"
        || action.starts_with("cluster:monitor/tasks/lists[")
        || action.starts_with("internal:")
}

fn map_task(
    task: &TaskInfo,
    nodes: &HashMap<String, TaskNodeInfo>,
    current_opaque_id: &str,
) -> ServerSession {
    let id = format!("{}:{}", task.node, task.id);
    let query = task.description.as_deref().and_then(non_empty_owned);
    let database = query.as_deref().and_then(extract_indices_from_description);
    let command = non_empty_owned(&task.action);
    let duration_ms = Some(u64::try_from(task.running_time_in_nanos).unwrap_or(0) / 1_000_000);
    let state = Some(task_state(task).to_string());
    let host = resolve_host(task, nodes);
    let is_current = !current_opaque_id.is_empty()
        && header_ci(&task.headers, OPAQUE_ID_HEADER).is_some_and(|v| v == current_opaque_id);

    ServerSession {
        id,
        user: String::new(),
        host,
        database,
        command,
        state,
        duration_ms,
        query,
        is_current,
    }
}

fn task_state(task: &TaskInfo) -> &'static str {
    if task.cancelled {
        "cancelling"
    } else if task.cancellable {
        "running"
    } else {
        "running (non-cancellable)"
    }
}

fn resolve_host(task: &TaskInfo, nodes: &HashMap<String, TaskNodeInfo>) -> Option<String> {
    header_ci(&task.headers, "x-forwarded-for")
        .or_else(|| header_ci(&task.headers, "host"))
        .and_then(non_empty_owned)
        .or_else(|| {
            nodes.get(&task.node).and_then(|node| {
                node.host
                    .as_deref()
                    .and_then(non_empty_owned)
                    .or_else(|| node.ip.as_deref().and_then(non_empty_owned))
                    .or_else(|| node.transport_address.as_deref().and_then(non_empty_owned))
                    .or_else(|| node.name.as_deref().and_then(non_empty_owned))
            })
        })
        .or_else(|| non_empty_owned(&task.node))
}

fn header_ci<'a>(headers: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn non_empty_owned(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Extracts target index names from Elasticsearch's standard search task
/// description prefix (`indices[a,b], ...`), returning `None` when absent or empty.
fn extract_indices_from_description(description: &str) -> Option<String> {
    let rest = description.strip_prefix("indices[")?;
    let (indices, _) = rest.split_once(']')?;
    non_empty_owned(indices)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };

    #[derive(Debug)]
    struct CapturedRequest {
        request_line: String,
        headers: HashMap<String, String>,
    }

    async fn spawn_mock_es(
        status: u16,
        reason: &'static str,
        body: String,
    ) -> (String, oneshot::Receiver<CapturedRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral mock port");
        let addr = listener.local_addr().expect("mock local_addr");
        let (tx, rx) = oneshot::channel();

        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };

            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => return,
                }
            }

            let raw = String::from_utf8_lossy(&buf);
            let mut lines = raw.split("\r\n");
            let request_line = lines.next().unwrap_or_default().to_string();
            let mut headers = HashMap::new();
            for line in lines {
                if line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }

            let _ = tx.send(CapturedRequest {
                request_line,
                headers,
            });

            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });

        (format!("http://127.0.0.1:{}", addr.port()), rx)
    }

    #[test]
    fn maps_tasks_filters_observer_and_internal_noise() {
        let payload = json!({
            "nodes": {
                "nodeA": {
                    "name": "es-node-1",
                    "host": "10.0.0.11",
                    "ip": "10.0.0.11:9300"
                }
            },
            "tasks": [
                {
                    "node": "nodeA",
                    "id": 10,
                    "action": "cluster:monitor/tasks/lists",
                    "running_time_in_nanos": 500_000,
                    "cancellable": false,
                    "headers": { "X-Opaque-Id": "tabularis-es-self" }
                },
                {
                    "node": "nodeA",
                    "id": 11,
                    "action": "cluster:monitor/tasks/lists[n]",
                    "running_time_in_nanos": 300_000,
                    "cancellable": false,
                    "headers": {}
                },
                {
                    "node": "nodeA",
                    "id": 12,
                    "action": "internal:transport/handshake",
                    "running_time_in_nanos": 100_000,
                    "cancellable": false,
                    "headers": {}
                },
                {
                    "node": "nodeA",
                    "id": 42,
                    "action": "indices:data/read/search",
                    "description": "indices[posts], search_type[QUERY_THEN_FETCH], source[{\"query\":{\"match_all\":{}}}]",
                    "running_time_in_nanos": 12_500_999_999_i64,
                    "cancellable": true,
                    "cancelled": false,
                    "headers": { "X-Opaque-Id": "tabularis-es-self" }
                },
                {
                    "node": "nodeB",
                    "id": 99,
                    "action": "indices:data/write/reindex",
                    "description": "   ",
                    "running_time_in_nanos": 45_000_000_000_i64,
                    "cancellable": true,
                    "cancelled": true,
                    "headers": {
                        "X-Forwarded-For": "192.168.1.50",
                        "X-Opaque-Id": "other-client"
                    }
                },
                {
                    "node": "nodeC",
                    "id": 7,
                    "action": "cluster:admin/snapshot/create",
                    "description": "create snapshot [daily]",
                    "running_time_in_nanos": -50,
                    "cancellable": false,
                    "cancelled": false,
                    "headers": {}
                }
            ]
        });

        let parsed: TasksListResponse =
            serde_json::from_value(payload).expect("deserialize tasks response");
        let sessions = map_tasks_to_sessions(&parsed, "tabularis-es-self");

        assert_eq!(sessions.len(), 3);

        // Longest running task first (45s)
        assert_eq!(sessions[0].id, "nodeB:99");
        assert_eq!(
            sessions[0].command.as_deref(),
            Some("indices:data/write/reindex")
        );
        assert_eq!(sessions[0].query, None);
        assert_eq!(sessions[0].database, None);
        assert_eq!(sessions[0].duration_ms, Some(45_000));
        assert_eq!(sessions[0].state.as_deref(), Some("cancelling"));
        assert_eq!(sessions[0].host.as_deref(), Some("192.168.1.50"));
        assert!(!sessions[0].is_current);

        // Second task (12.5s), matched via X-Opaque-Id
        assert_eq!(sessions[1].id, "nodeA:42");
        assert_eq!(
            sessions[1].command.as_deref(),
            Some("indices:data/read/search")
        );
        assert_eq!(sessions[1].database.as_deref(), Some("posts"));
        assert_eq!(sessions[1].duration_ms, Some(12_500));
        assert_eq!(sessions[1].state.as_deref(), Some("running"));
        assert_eq!(sessions[1].host.as_deref(), Some("10.0.0.11"));
        assert!(sessions[1].is_current);

        // Third task (negative nanos clamped to 0), non-cancellable, falls back to node id
        assert_eq!(sessions[2].id, "nodeC:7");
        assert_eq!(sessions[2].duration_ms, Some(0));
        assert_eq!(
            sessions[2].state.as_deref(),
            Some("running (non-cancellable)")
        );
        assert_eq!(sessions[2].host.as_deref(), Some("nodeC"));
        assert_eq!(
            sessions[2].query.as_deref(),
            Some("create snapshot [daily]")
        );
        assert!(!sessions[2].is_current);
    }

    #[test]
    fn opaque_id_header_matching_is_case_insensitive() {
        let payload = json!({
            "tasks": [
                {
                    "node": "n1",
                    "id": 5,
                    "action": "indices:data/read/sql",
                    "running_time_in_nanos": 2_000_000,
                    "cancellable": true,
                    "headers": { "x-opaque-id": "proc-abc" }
                }
            ]
        });

        let parsed: TasksListResponse = serde_json::from_value(payload).unwrap();
        let sessions = map_tasks_to_sessions(&parsed, "proc-abc");
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].is_current);
        assert_eq!(sessions[0].duration_ms, Some(2));
    }

    #[test]
    fn validate_task_id_accepts_valid_ids() {
        for valid in [
            "u5lcZHqcQhu-rUoFaqDphA:45",
            "node_1:0",
            "es.node-01:9876543210",
            "A:1",
        ] {
            assert_eq!(validate_task_id(valid).unwrap(), valid);
        }
    }

    #[test]
    fn validate_task_id_rejects_malformed_and_injection_inputs() {
        let invalid_cases = [
            "",
            "   ",
            " nodeA:42",
            "nodeA:42 ",
            "nodeA: 42",
            "node A:42",
            "nodeA",
            ":42",
            "nodeA:",
            "nodeA:abc",
            "nodeA:-1",
            "nodeA:+1",
            "nodeA:12:34",
            "nodeA:999999999999999999999999999",
            "../_cluster:42",
            "node..evil:42",
            ".:42",
            "nodeA/extra:42",
            "nodeA:42/extra",
            "nodeA:42?pretty=true",
            "nodeA:42#frag",
            "nodeA%2F..:42",
            "nodeA\\evil:42",
            "nodeA\n:42",
        ];

        for bad in invalid_cases {
            let err = validate_task_id(bad).expect_err(&format!("expected error for '{bad}'"));
            assert_eq!(err.code, ErrorCode::InvalidParams, "case '{bad}'");
        }
    }

    #[tokio::test]
    async fn cancel_server_session_validates_before_connecting() {
        // Point to an unreachable port; validation must fail with -32602 without connecting.
        let req = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "cancel_server_session",
            "params": {
                "params": { "database": "http://127.0.0.1:1" },
                "session_id": "../_all:42"
            }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        assert_eq!(resp["id"], 7);
        assert_eq!(resp["error"]["code"], ErrorCode::InvalidParams.value());
    }

    #[tokio::test]
    async fn list_server_sessions_mock_http_sends_opaque_id_and_parses_tasks() {
        let opaque = pool::process_opaque_id().to_string();
        let body = json!({
            "tasks": [
                {
                    "node": "n1",
                    "id": 1,
                    "action": "cluster:monitor/tasks/lists",
                    "running_time_in_nanos": 100_000,
                    "cancellable": false,
                    "headers": { "X-Opaque-Id": opaque }
                },
                {
                    "node": "n1",
                    "id": 2,
                    "action": "indices:data/read/search",
                    "description": "indices[logs], source[{}]",
                    "running_time_in_nanos": 3_500_000_000_i64,
                    "cancellable": true,
                    "cancelled": false,
                    "headers": { "X-Opaque-Id": pool::process_opaque_id() }
                }
            ]
        })
        .to_string();

        let (url, captured_rx) = spawn_mock_es(200, "OK", body).await;

        let req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "list_server_sessions",
            "params": { "params": { "database": url } }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        let captured = captured_rx.await.expect("mock server received request");

        assert!(
            captured
                .request_line
                .starts_with("GET /_tasks?detailed=true&group_by=none "),
            "unexpected request line: {}",
            captured.request_line
        );
        assert_eq!(
            captured.headers.get(OPAQUE_ID_HEADER).map(String::as_str),
            Some(pool::process_opaque_id()),
            "expected plugin X-Opaque-Id header on ES request"
        );

        let sessions = resp["result"].as_array().expect("result array");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["id"], "n1:2");
        assert_eq!(sessions[0]["command"], "indices:data/read/search");
        assert_eq!(sessions[0]["database"], "logs");
        assert_eq!(sessions[0]["duration_ms"], 3500);
        assert_eq!(sessions[0]["state"], "running");
        assert_eq!(sessions[0]["is_current"], true);
    }

    #[tokio::test]
    async fn list_server_sessions_mock_http_handles_403_privilege_error() {
        let body = json!({
            "error": {
                "type": "security_exception",
                "reason": "action [cluster:monitor/tasks/lists] is unauthorized for user [viewer]"
            },
            "status": 403
        })
        .to_string();

        let (url, _rx) = spawn_mock_es(403, "Forbidden", body).await;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "list_server_sessions",
            "params": { "params": { "database": url } }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        assert_eq!(resp["error"]["code"], ErrorCode::InternalError.value());
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("monitor"), "unexpected error: {msg}");
        assert!(msg.contains("unauthorized"), "unexpected error: {msg}");
    }

    #[tokio::test]
    async fn cancel_server_session_mock_http_success() {
        let body = json!({
            "nodes": {
                "nodeA": {
                    "tasks": {
                        "nodeA:42": { "node": "nodeA", "id": 42, "cancelled": true }
                    }
                }
            }
        })
        .to_string();

        let (url, captured_rx) = spawn_mock_es(200, "OK", body).await;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "cancel_server_session",
            "params": {
                "params": { "database": url },
                "session_id": "nodeA:42"
            }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        let captured = captured_rx.await.expect("mock server received cancel");
        assert!(
            captured
                .request_line
                .starts_with("POST /_tasks/nodeA:42/_cancel "),
            "unexpected request line: {}",
            captured.request_line
        );
        assert_eq!(resp["id"], 21);
        assert_eq!(resp["result"], Value::Null);
        assert!(resp.get("error").is_none());
    }

    #[tokio::test]
    async fn cancel_server_session_mock_http_handles_404_not_found() {
        let body = json!({
            "error": {
                "type": "resource_not_found_exception",
                "reason": "task [nodeA:42] isn't running and hasn't stored its results"
            },
            "status": 404
        })
        .to_string();

        let (url, _rx) = spawn_mock_es(404, "Not Found", body).await;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "cancel_server_session",
            "params": {
                "params": { "database": url },
                "session_id": "nodeA:42"
            }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        assert_eq!(resp["error"]["code"], ErrorCode::InternalError.value());
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("not found"), "unexpected error: {msg}");
        assert!(msg.contains("nodeA:42"), "unexpected error: {msg}");
    }

    #[tokio::test]
    async fn cancel_server_session_mock_http_handles_403_privilege_error() {
        let body = json!({
            "error": {
                "type": "security_exception",
                "reason": "action [cluster:admin/tasks/cancel] is unauthorized for user [reader]"
            },
            "status": 403
        })
        .to_string();

        let (url, _rx) = spawn_mock_es(403, "Forbidden", body).await;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "cancel_server_session",
            "params": {
                "params": { "database": url },
                "session_id": "nodeA:42"
            }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        assert_eq!(resp["error"]["code"], ErrorCode::InternalError.value());
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("cancel_task"), "unexpected error: {msg}");
        assert!(msg.contains("unauthorized"), "unexpected error: {msg}");
    }

    #[tokio::test]
    async fn cancel_server_session_mock_http_handles_non_cancellable_node_failure() {
        let body = json!({
            "node_failures": [
                {
                    "type": "failed_node_exception",
                    "reason": "Failed node [nodeA]",
                    "caused_by": {
                        "type": "illegal_argument_exception",
                        "reason": "task [nodeA:42] doesn't support cancellation"
                    }
                }
            ],
            "nodes": {}
        })
        .to_string();

        let (url, _rx) = spawn_mock_es(200, "OK", body).await;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 24,
            "method": "cancel_server_session",
            "params": {
                "params": { "database": url },
                "session_id": "nodeA:42"
            }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        assert_eq!(resp["error"]["code"], ErrorCode::InternalError.value());
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("doesn't support cancellation"),
            "unexpected error: {msg}"
        );
    }

    #[tokio::test]
    async fn terminate_server_session_returns_method_not_found() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 31,
            "method": "terminate_server_session",
            "params": {
                "params": { "database": "http://127.0.0.1:1" },
                "session_id": "nodeA:42"
            }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        assert_eq!(resp["id"], 31);
        assert_eq!(resp["error"]["code"], ErrorCode::MethodNotFound.value());
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("cancel_server_session"),
            "unexpected error: {msg}"
        );
    }

    #[tokio::test]
    async fn list_server_sessions_idle_cluster_returns_empty_array() {
        let body = json!({
            "tasks": [
                {
                    "node": "n1",
                    "id": 1,
                    "action": "cluster:monitor/tasks/lists",
                    "running_time_in_nanos": 100_000,
                    "cancellable": false,
                    "headers": { "X-Opaque-Id": pool::process_opaque_id() }
                },
                {
                    "node": "n1",
                    "id": 2,
                    "action": "cluster:monitor/tasks/lists[n]",
                    "running_time_in_nanos": 50_000,
                    "cancellable": false,
                    "headers": {}
                },
                {
                    "node": "n1",
                    "id": 3,
                    "action": "internal:cluster/coordination/join/validate",
                    "running_time_in_nanos": 25_000,
                    "cancellable": false,
                    "headers": {}
                }
            ]
        })
        .to_string();

        let (url, _rx) = spawn_mock_es(200, "OK", body).await;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "list_server_sessions",
            "params": { "params": { "database": url } }
        });

        let resp = rpc::handle_line(&req.to_string()).await;
        assert_eq!(resp["id"], 41);
        assert_eq!(resp["result"], json!([]));
    }

    #[tokio::test]
    async fn missing_params_return_invalid_params() {
        let list_req = json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "list_server_sessions",
            "params": { "params": {} }
        });
        let list_resp = rpc::handle_line(&list_req.to_string()).await;
        assert_eq!(list_resp["error"]["code"], ErrorCode::InvalidParams.value());

        let cancel_req = json!({
            "jsonrpc": "2.0",
            "id": 43,
            "method": "cancel_server_session",
            "params": { "params": { "database": "http://127.0.0.1:1" } }
        });
        let cancel_resp = rpc::handle_line(&cancel_req.to_string()).await;
        assert_eq!(
            cancel_resp["error"]["code"],
            ErrorCode::InvalidParams.value()
        );
    }

    #[tokio::test]
    async fn cancel_server_session_mock_http_handles_400_and_task_failures() {
        let body_400 = json!({
            "error": {
                "type": "illegal_argument_exception",
                "reason": "task [nodeA:7] doesn't support cancellation"
            },
            "status": 400
        })
        .to_string();

        let (url_400, _rx) = spawn_mock_es(400, "Bad Request", body_400).await;
        let req_400 = json!({
            "jsonrpc": "2.0",
            "id": 44,
            "method": "cancel_server_session",
            "params": {
                "params": { "database": url_400 },
                "session_id": "nodeA:7"
            }
        });
        let resp_400 = rpc::handle_line(&req_400.to_string()).await;
        assert_eq!(resp_400["error"]["code"], ErrorCode::InternalError.value());
        let msg_400 = resp_400["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg_400.contains("doesn't support cancellation"),
            "unexpected error: {msg_400}"
        );

        // Real Elasticsearch 7/8/9 `TaskOperationFailure` shape: `reason` is an object.
        let body_task_failure = json!({
            "task_failures": [
                {
                    "task_id": 8,
                    "node_id": "nodeA",
                    "status": "BAD_REQUEST",
                    "reason": {
                        "type": "illegal_argument_exception",
                        "reason": "task [nodeA:8] is not cancellable"
                    }
                }
            ]
        })
        .to_string();

        let (url_tf, _rx) = spawn_mock_es(200, "OK", body_task_failure).await;
        let req_tf = json!({
            "jsonrpc": "2.0",
            "id": 45,
            "method": "cancel_server_session",
            "params": {
                "params": { "database": url_tf },
                "session_id": "nodeA:8"
            }
        });
        let resp_tf = rpc::handle_line(&req_tf.to_string()).await;
        assert_eq!(resp_tf["error"]["code"], ErrorCode::InternalError.value());
        let msg_tf = resp_tf["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg_tf.contains("not cancellable"),
            "unexpected error: {msg_tf}"
        );

        // Malformed HTTP 200 body must fail instead of silently succeeding.
        let (url_bad, _rx) = spawn_mock_es(200, "OK", "{not-json".to_string()).await;
        let req_bad = json!({
            "jsonrpc": "2.0",
            "id": 46,
            "method": "cancel_server_session",
            "params": {
                "params": { "database": url_bad },
                "session_id": "nodeA:9"
            }
        });
        let resp_bad = rpc::handle_line(&req_bad.to_string()).await;
        assert_eq!(resp_bad["error"]["code"], ErrorCode::InternalError.value());
    }

    #[tokio::test]
    async fn list_server_sessions_errors_on_node_failures_with_no_tasks() {
        let body = json!({
            "tasks": [],
            "node_failures": [
                {
                    "type": "failed_node_exception",
                    "reason": "Failed node [nodeA]",
                    "caused_by": {
                        "type": "node_disconnected_exception",
                        "reason": "disconnected"
                    }
                }
            ]
        })
        .to_string();

        let (url, _rx) = spawn_mock_es(200, "OK", body).await;
        let req = json!({
            "jsonrpc": "2.0",
            "id": 47,
            "method": "list_server_sessions",
            "params": { "params": { "database": url } }
        });
        let resp = rpc::handle_line(&req.to_string()).await;
        assert_eq!(resp["error"]["code"], ErrorCode::InternalError.value());
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("disconnected"), "unexpected error: {msg}");
    }

    #[tokio::test]
    async fn cancel_server_session_rejects_non_string_session_ids() {
        for bad_id in [json!(123), json!(null), json!(["nodeA:1"])] {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 48,
                "method": "cancel_server_session",
                "params": {
                    "params": { "database": "http://127.0.0.1:1" },
                    "session_id": bad_id
                }
            });
            let resp = rpc::handle_line(&req.to_string()).await;
            assert_eq!(resp["error"]["code"], ErrorCode::InvalidParams.value());
        }
    }

    #[test]
    fn manifests_declare_server_sessions_capabilities() {
        for raw in [
            include_str!("../../.tabularium"),
            include_str!("../../manifest.json"),
        ] {
            let manifest: Value = serde_json::from_str(raw).expect("valid manifest JSON");
            assert_eq!(manifest["capabilities"]["server_sessions"], json!(true));
            assert_eq!(
                manifest["capabilities"]["server_session_cancel"],
                json!(true)
            );
        }
    }
}
