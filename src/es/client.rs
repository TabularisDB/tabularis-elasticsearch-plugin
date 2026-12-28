use super::pool;
use crate::error::PluginError;
use crate::es::models::{
    CancelTaskResponse, EsqlResponse, Index, IndexMapping, SearchResponse, SqlResponse,
    TaskFailure, TaskOperationFailure, TasksListResponse,
};
use crate::handlers::models::Query;
use elasticsearch::http::headers::HeaderMap;
use elasticsearch::http::request::JsonBody;
use elasticsearch::http::Method;
use elasticsearch::{
    cat::CatIndicesParts, http::StatusCode, indices::IndicesGetMappingParts, Elasticsearch,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use url::Url;

#[derive(Debug)]
pub struct Client {
    es: Elasticsearch,
}

impl Client {
    pub async fn from_url(url: &str) -> Result<Self, PluginError> {
        let transport = pool::get_transport(url).await?;

        Ok(Self {
            es: Elasticsearch::new(transport.clone()),
        })
    }

    pub async fn ping(&self) -> Result<(), PluginError> {
        let response = self.es.ping().send().await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(
                response.text().await.unwrap_or_default(),
            ));
        }

        Ok(())
    }

    pub async fn get_indices(&self) -> Result<Vec<Index>, PluginError> {
        let response = self
            .es
            .cat()
            .indices(CatIndicesParts::None)
            .format("json")
            .s(&["index"])
            .send()
            .await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(
                response.text().await.unwrap_or_default(),
            ));
        }

        Ok(response.json().await?)
    }

    pub async fn get_mapping(
        &self,
        index: &str,
    ) -> Result<HashMap<String, IndexMapping>, PluginError> {
        let response = self
            .es
            .indices()
            .get_mapping(IndicesGetMappingParts::Index(&[index]))
            .send()
            .await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(
                response.text().await.unwrap_or_default(),
            ));
        }

        Ok(response.json().await?)
    }

    pub async fn execute_sql(self, query: Query) -> Result<SqlResponse, PluginError> {
        let resp = self
            .es
            .sql()
            .query()
            .body(json!({"query": query.body}))
            .send()
            .await?;
        if resp.status_code() != StatusCode::OK {
            return Err(PluginError::internal(resp.text().await.unwrap_or_default()));
        }

        Ok(resp.json().await?)
    }

    pub async fn execute_esql(&self, query: Query) -> Result<EsqlResponse, PluginError> {
        let resp = self
            .es
            .esql()
            .query()
            .body(json!({"query": query.body}))
            .send()
            .await?;
        if resp.status_code() != StatusCode::OK {
            return Err(PluginError::internal(resp.text().await.unwrap_or_default()));
        }

        Ok(resp.json().await?)
    }

    /// Execute query in format REST
    ///
    /// Query body example:
    ///
    /// GET /user_index/_search
    /// {
    ///   "size": 1000,
    ///   "query": {
    ///     "multi_match": {
    ///       "query": "%GU%",
    ///       "fields": [
    ///         "name^1.0"
    ///       ]
    ///     }
    ///   },
    ///   "track_total_hits": -1
    /// }
    pub async fn search(self, query: Query) -> Result<SearchResponse, PluginError> {
        let (header, body) = query.body.split_once('\n').unwrap_or((&query.body, ""));

        let (method, path) = header
            .split_once(char::is_whitespace)
            .map(|(m, p)| (m.trim(), p.trim()))
            .ok_or_else(|| PluginError::invalid_params("Invalid request line"))?;

        let method = match method.to_ascii_uppercase().as_str() {
            "GET" => Method::Get,
            "POST" => Method::Post,
            "PUT" => Method::Put,
            "DELETE" => Method::Delete,
            "HEAD" => Method::Head,
            other => {
                return Err(PluginError::invalid_params(format!(
                    "Unknown HTTP method: {other}"
                )))
            }
        };

        let url = Url::parse(&format!("http://localhost{path}")) // Assume path already have /
            .map_err(|e| PluginError::invalid_params(format!("Invalid path: {e}")))?;

        let path = url.path();

        if !(path == "/_search" || path.ends_with("/_search")) {
            return Err(PluginError::invalid_params(format!(
                "Unsupported path: {path}. Only '/_search' and '/<index>/_search' are supported."
            )));
        }

        let query_params: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();

        let query_params = (!query_params.is_empty()).then_some(&query_params);

        let body = (!body.is_empty())
            .then_some(body)
            .map(|b| serde_json::from_str::<Value>(b))
            .transpose()
            .map_err(|err| PluginError::internal(err.to_string()))? // Option<Result<T, E>> -> Result<Option<T>, E>
            .map(JsonBody::from);

        let response = self
            .es
            .send(method, path, HeaderMap::new(), query_params, body, None)
            .await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(format!(
                "Unexpected status code {} {}",
                response.status_code(),
                response.text().await.unwrap_or_default()
            )));
        }

        Ok(response.json().await?)
    }

    pub async fn translate_sql(&self, query: &str) -> Result<Value, PluginError> {
        let response = self
            .es
            .sql()
            .translate()
            .body(json!({ "query": query }))
            .send()
            .await?;

        if response.status_code() != StatusCode::OK {
            return Err(PluginError::internal(
                response.text().await.unwrap_or_default(),
            ));
        }

        Ok(response.json().await?)
    }

    /// Fetch running cluster tasks via `GET /_tasks?detailed=true&group_by=none`.
    pub async fn list_tasks(&self) -> Result<TasksListResponse, PluginError> {
        let query_params = [("detailed", "true"), ("group_by", "none")];
        let response = self
            .es
            .send(
                Method::Get,
                "/_tasks",
                HeaderMap::new(),
                Some(&query_params),
                Option::<JsonBody<Value>>::None,
                None,
            )
            .await?;

        let status = response.status_code();
        if status == StatusCode::OK {
            let parsed: TasksListResponse = response.json().await?;
            let failure_detail =
                first_task_or_node_failure(&parsed.task_failures, &parsed.node_failures);
            if let Some(detail) = failure_detail {
                if parsed.tasks.is_empty() {
                    return Err(PluginError::internal(format_es_error(
                        "Failed to list Elasticsearch tasks",
                        Some(detail.as_str()),
                    )));
                }
                eprintln!("warning: Elasticsearch /_tasks returned partial failures: {detail}");
            }
            return Ok(parsed);
        }

        let body = response.text().await.unwrap_or_default();
        let detail = extract_es_error_reason(&body);
        match status {
            StatusCode::FORBIDDEN => Err(PluginError::internal(format_es_error(
                "Insufficient Elasticsearch cluster privileges to list tasks (requires 'monitor' privilege)",
                detail.as_deref(),
            ))),
            StatusCode::UNAUTHORIZED => Err(PluginError::internal(format_es_error(
                "Elasticsearch authentication failed while listing tasks",
                detail.as_deref(),
            ))),
            _ => Err(PluginError::internal(format_es_error(
                &format!("Failed to list Elasticsearch tasks (HTTP {status})"),
                detail.as_deref(),
            ))),
        }
    }

    /// Cancel a running cluster task via `POST /_tasks/{task_id}/_cancel`.
    /// Callers must validate `task_id` before calling this method.
    pub async fn cancel_task(&self, task_id: &str) -> Result<(), PluginError> {
        let path = format!("/_tasks/{task_id}/_cancel");
        let response = self
            .es
            .send(
                Method::Post,
                &path,
                HeaderMap::new(),
                Option::<&[(&str, &str)]>::None,
                Option::<JsonBody<Value>>::None,
                None,
            )
            .await?;

        let status = response.status_code();
        let body = response.text().await.unwrap_or_default();

        if status == StatusCode::OK {
            if !body.trim().is_empty() {
                let parsed: CancelTaskResponse = serde_json::from_str(&body).map_err(|err| {
                    PluginError::internal(format!(
                        "Failed to parse Elasticsearch cancel response for task '{task_id}': {err}"
                    ))
                })?;
                if let Some(detail) =
                    first_task_or_node_failure(&parsed.task_failures, &parsed.node_failures)
                {
                    return Err(PluginError::internal(format_es_error(
                        &format!("Failed to cancel task '{task_id}'"),
                        Some(detail.as_str()),
                    )));
                }
            }
            return Ok(());
        }

        let detail = extract_es_error_reason(&body);
        match status {
            StatusCode::NOT_FOUND => Err(PluginError::internal(format_es_error(
                &format!("Task '{task_id}' was not found or has already completed"),
                detail.as_deref(),
            ))),
            StatusCode::FORBIDDEN => Err(PluginError::internal(format_es_error(
                &format!(
                    "Insufficient Elasticsearch cluster privileges to cancel task '{task_id}' (requires 'cancel_task' privilege)"
                ),
                detail.as_deref(),
            ))),
            StatusCode::BAD_REQUEST => Err(PluginError::internal(format_es_error(
                &format!("Task '{task_id}' cannot be cancelled"),
                detail.as_deref(),
            ))),
            _ => Err(PluginError::internal(format_es_error(
                &format!("Failed to cancel task '{task_id}' (HTTP {status})"),
                detail.as_deref(),
            ))),
        }
    }
}

fn format_es_error(prefix: &str, detail: Option<&str>) -> String {
    match detail {
        Some(reason) if !reason.is_empty() => format!("{prefix}: {reason}"),
        _ => prefix.to_string(),
    }
}

fn extract_es_error_reason(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(error) = val.get("error") {
            if let Some(reason) = error.get("reason").and_then(Value::as_str) {
                if !reason.trim().is_empty() {
                    return Some(reason.trim().to_string());
                }
            }
            if let Some(reason) = error
                .get("root_cause")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|rc| rc.get("reason"))
                .and_then(Value::as_str)
            {
                if !reason.trim().is_empty() {
                    return Some(reason.trim().to_string());
                }
            }
            if let Some(err_str) = error.as_str() {
                if !err_str.trim().is_empty() {
                    return Some(err_str.trim().to_string());
                }
            }
        }
    }

    Some(trimmed.to_string())
}

fn first_task_or_node_failure(
    task_failures: &[TaskOperationFailure],
    node_failures: &[TaskFailure],
) -> Option<String> {
    if let Some(op_failure) = task_failures.first() {
        return op_failure
            .reason
            .as_ref()
            .and_then(extract_task_failure_detail)
            .or_else(|| {
                op_failure
                    .status
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| Some("task operation failed".to_string()));
    }
    if let Some(node_failure) = node_failures.first() {
        return extract_task_failure_detail(node_failure)
            .or_else(|| Some("node operation failed".to_string()));
    }
    None
}

fn extract_task_failure_detail(failure: &TaskFailure) -> Option<String> {
    let mut current = failure;
    while let Some(cause) = current.caused_by.as_deref() {
        current = cause;
    }

    current
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            current
                .error_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            failure
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::models::QueryMode;

    #[derive(Debug)]
    struct TestCase {
        q: Query,
    }

    #[tokio::test]
    async fn get_mapping_success() {
        let client = Client::from_url("http://elastic:secret@123@localhost:9200").await;
        assert!(client.is_ok(), "{:?}", client);

        let index_name = "posts";
        let resp = client.unwrap().get_mapping(index_name).await;
        assert!(resp.is_ok(), "{:?}", resp);
    }

    #[tokio::test]
    async fn execute_sql_success() {
        let tcs = [TestCase {
            q: Query {
                mode: QueryMode::Sql,
                body: r"SELECT * FROM posts".to_string(),
            },
        }];

        for tc in tcs {
            let client = Client::from_url("http://elastic:secret@123@localhost:9200").await;
            assert!(client.is_ok(), "{:?}", client);

            let resp = client.unwrap().execute_sql(tc.q).await;
            assert!(resp.is_ok(), "{:?}", resp);
        }
    }

    #[tokio::test]
    async fn execute_esql_success() {
        let tcs = [
            TestCase {
                q: Query {
                    mode: QueryMode::Esql,
                    body: "FROM posts | WHERE author LIKE \"*Erwin*\" | KEEP author, content"
                        .to_string(),
                },
            },
            TestCase {
                q: Query {
                    mode: QueryMode::Esql,
                    body: "FROM posts \n| WHERE author LIKE \"*Erwin*\" \n| KEEP author, content"
                        .to_string(),
                },
            },
        ];

        for tc in tcs {
            let client = Client::from_url("http://elastic:secret@123@localhost:9200").await;
            assert!(client.is_ok(), "{:?}", client);

            let resp = client.unwrap().execute_esql(tc.q).await;
            assert!(resp.is_ok(), "{:?}", resp);
        }
    }

    #[tokio::test]
    async fn execute_search_success() {
        let tcs = [
            TestCase {
                q: Query {
                    mode: QueryMode::Rest,
                    body: "POST /posts/_search\n{\"_source\":[\"author\",\"content\"],\"query\":{\"wildcard\":{\"author\":{\"value\":\"*Erwin*\"}}}}"
                        .to_string(),
                },
            },
        ];

        for tc in tcs {
            let client = Client::from_url("http://elastic:secret@123@localhost:9200").await;
            assert!(client.is_ok(), "{:?}", client);

            let resp = client.unwrap().search(tc.q).await;
            assert!(resp.is_ok(), "{:?}", resp);
        }
    }
}
