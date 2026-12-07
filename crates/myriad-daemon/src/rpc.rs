//! JSON-RPC 2.0 dispatch for the daemon.

use std::sync::Mutex;

use myriad_swarm::{TaskGraph, TaskStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::store::Store;

#[derive(Debug, Deserialize)]
struct Request {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct Response {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

/// Shared daemon state: live graph + durable store.
pub struct DaemonState {
    graph: Mutex<TaskGraph>,
    store: Mutex<Store>,
}

impl DaemonState {
    pub fn new(store: Store) -> anyhow::Result<Self> {
        let graph = store.load_graph()?;
        Ok(Self {
            graph: Mutex::new(graph),
            store: Mutex::new(store),
        })
    }

    pub fn graph(&self) -> std::sync::MutexGuard<'_, TaskGraph> {
        self.graph.lock().unwrap()
    }

    /// Handle one newline-delimited JSON-RPC line. Notifications (`id: null`)
    /// produce no response.
    pub fn handle_line(&self, line: &str) -> Option<String> {
        let request: Request = match serde_json::from_str(line) {
            Ok(request) => request,
            Err(error) => {
                let response = Response {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(RpcError {
                        code: -32700,
                        message: error.to_string(),
                    }),
                };
                return Some(serde_json::to_string(&response).unwrap());
            }
        };
        let id = request.id.clone().unwrap_or(Value::Null);
        let result = self.dispatch(&request.method, request.params.unwrap_or(Value::Null));
        if request.id.is_none() {
            return None;
        }
        let response = match result {
            Ok(result) => Response {
                jsonrpc: "2.0",
                id,
                result: Some(result),
                error: None,
            },
            Err(error) => Response {
                jsonrpc: "2.0",
                id,
                result: None,
                error: Some(error),
            },
        };
        Some(serde_json::to_string(&response).unwrap())
    }

    fn dispatch(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "swarm.status" => {
                let graph = self.graph.lock().unwrap();
                Ok(json!({
                    "tasks": graph.len(),
                    "counts": graph.counts(),
                    "ready": graph.ready().iter().map(|task| task.id.clone()).collect::<Vec<_>>(),
                }))
            }
            "task.list" => {
                let graph = self.graph.lock().unwrap();
                Ok(json!(graph.tasks().collect::<Vec<_>>()))
            }
            "task.add" => {
                let id = field(&params, "id")?;
                let title = field(&params, "title")?;
                let deps: Vec<String> = params
                    .get("deps")
                    .and_then(|value| serde_json::from_value(value.clone()).ok())
                    .unwrap_or_default();
                let mut graph = self.graph.lock().unwrap();
                graph.add(id.clone(), title, deps);
                self.persist(&graph)?;
                Ok(json!({ "id": id }))
            }
            "task.transition" => {
                let id = field(&params, "id")?;
                let status_name = field(&params, "status")?;
                let status = TaskStatus::parse(&status_name).ok_or_else(|| RpcError {
                    code: -32602,
                    message: format!("unknown status `{status_name}`"),
                })?;
                let mut graph = self.graph.lock().unwrap();
                graph.transition(&id, status).map_err(|error| RpcError {
                    code: -32000,
                    message: error.to_string(),
                })?;
                self.persist(&graph)?;
                Ok(json!({ "id": id, "status": status.as_str() }))
            }
            other => Err(RpcError {
                code: -32601,
                message: format!("method not found: {other}"),
            }),
        }
    }

    fn persist(&self, graph: &TaskGraph) -> Result<(), RpcError> {
        self.store
            .lock()
            .unwrap()
            .save_graph(graph)
            .map_err(|error| RpcError {
                code: -32001,
                message: error.to_string(),
            })
    }
}

fn field(params: &Value, name: &str) -> Result<String, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| RpcError {
            code: -32602,
            message: format!("missing `{name}`"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> DaemonState {
        DaemonState::new(Store::in_memory().unwrap()).unwrap()
    }

    fn call(state: &DaemonState, line: &str) -> Value {
        serde_json::from_str(&state.handle_line(line).expect("response")).unwrap()
    }

    #[test]
    fn task_lifecycle_over_json_rpc() {
        let state = state();
        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":1,"method":"task.add","params":{"id":"a","title":"first"}}"#,
        );
        assert_eq!(response["result"]["id"], "a");

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":2,"method":"task.transition","params":{"id":"a","status":"running"}}"#,
        );
        assert_eq!(response["result"]["status"], "running");

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":3,"method":"swarm.status"}"#,
        );
        assert_eq!(response["result"]["tasks"], 1);
        assert_eq!(response["result"]["counts"]["running"], 1);

        let response = call(
            &state,
            r#"{"jsonrpc":"2.0","id":4,"method":"task.transition","params":{"id":"a","status":"merged"}}"#,
        );
        assert_eq!(response["error"]["code"], -32000);

        let response = call(&state, r#"{"jsonrpc":"2.0","id":5,"method":"nope"}"#);
        assert_eq!(response["error"]["code"], -32601);
    }

    #[test]
    fn notifications_get_no_response() {
        let state = state();
        assert!(
            state
                .handle_line(r#"{"jsonrpc":"2.0","method":"swarm.status"}"#)
                .is_none()
        );
    }
}
