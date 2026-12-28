use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value};

#[derive(Debug, Clone, Deserialize)]
pub struct IndexMapping {
    pub mappings: Mappings,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Mappings {
    pub properties: HashMap<String, FieldMapping>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FieldMapping {
    #[serde(rename = "type")]
    pub data_type: Option<String>,

    pub index: Option<bool>,
    pub analyzer: Option<String>,
    pub search_analyzer: Option<String>,
    pub ignore_above: Option<usize>,

    pub properties: Option<HashMap<String, FieldMapping>>,
    pub fields: Option<HashMap<String, FieldMapping>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Index {
    pub index: String,
    pub uuid: String,
    pub health: String,
    pub status: String,
    pub pri: String,
    pub rep: String,
    #[serde(rename = "docs.count")]
    pub docs_count: String,
    #[serde(rename = "docs.deleted")]
    pub docs_deleted: String,
    #[serde(rename = "store.size")]
    pub store_size: String,
    #[serde(rename = "pri.store.size")]
    pub pri_store_size: String,
    #[serde(rename = "dataset.size")]
    pub dataset_size: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Column {
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Field {
    pub field: String,
    pub format: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SqlResponse {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EsqlResponse {
    pub took: usize,
    pub is_partial: bool,
    pub documents_found: usize,
    pub values_loaded: usize,
    pub columns: Vec<Column>,
    pub values: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Shards {
    pub total: i64,
    pub successful: i64,
    pub skipped: i64,
    pub failed: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Hit {
    #[serde(rename = "_index")]
    pub index: String,
    #[serde(rename = "_id")]
    pub id: String,
    #[serde(rename = "_score")]
    pub score: Option<f64>,
    #[serde(rename = "_source")]
    pub source: Option<Map<String, Value>>,
    pub fields: Option<Map<String, Value>>,
    pub sort: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Hits {
    pub max_score: Option<f64>,
    pub hits: Vec<Hit>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchResponse {
    pub took: usize,
    pub timed_out: bool,

    #[serde(rename = "_shards")]
    pub shards: Shards,
    pub hits: Hits,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TasksListResponse {
    #[serde(default)]
    pub tasks: Vec<TaskInfo>,
    #[serde(default)]
    pub nodes: HashMap<String, TaskNodeInfo>,
    #[serde(default)]
    pub node_failures: Vec<TaskFailure>,
    #[serde(default)]
    pub task_failures: Vec<TaskOperationFailure>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskNodeInfo {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub transport_address: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskInfo {
    pub node: String,
    pub id: i64,
    pub action: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub running_time_in_nanos: i64,
    #[serde(default)]
    pub cancellable: bool,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CancelTaskResponse {
    #[serde(default)]
    pub node_failures: Vec<TaskFailure>,
    #[serde(default)]
    pub task_failures: Vec<TaskOperationFailure>,
}

/// Matches Elasticsearch `TaskOperationFailure.toXContent`, where `reason` is a
/// nested exception object (`{"type": "...", "reason": "...", "caused_by": ...}`).
#[derive(Debug, Clone, Deserialize)]
pub struct TaskOperationFailure {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub reason: Option<TaskFailure>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TaskFailure {
    #[serde(rename = "type", default)]
    pub error_type: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub caused_by: Option<Box<TaskFailure>>,
}
