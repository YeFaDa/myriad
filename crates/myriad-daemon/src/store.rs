//! SQLite persistence for swarm task state.

use myriad_swarm::{TaskGraph, TaskStatus};
use rusqlite::Connection;

/// Durable task store (crash recovery source of truth).
pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &str) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        let store = Self { conn };
        store.init()?;
        Ok(store)
    }

    #[cfg(test)]
    pub fn in_memory() -> anyhow::Result<Self> {
        let store = Self {
            conn: Connection::open_in_memory()?,
        };
        store.init()?;
        Ok(store)
    }

    fn init(&self) -> anyhow::Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                status TEXT NOT NULL,
                deps TEXT NOT NULL DEFAULT '[]',
                worker TEXT,
                worktree TEXT,
                updated_at INTEGER NOT NULL
            );",
        )?;
        Ok(())
    }

    /// Persist the full graph (idempotent upsert).
    pub fn save_graph(&self, graph: &TaskGraph) -> anyhow::Result<()> {
        let mut statement = self.conn.prepare(
            "INSERT INTO tasks (id, title, status, deps, worker, worktree, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               status = excluded.status, worker = excluded.worker,
               worktree = excluded.worktree, updated_at = excluded.updated_at",
        )?;
        let now = now_ms();
        for task in graph.tasks() {
            statement.execute((
                &task.id,
                &task.title,
                task.status.as_str(),
                serde_json::to_string(&task.deps)?,
                &task.worker,
                &task.worktree,
                now,
            ))?;
        }
        Ok(())
    }

    /// Rebuild the graph after a restart.
    pub fn load_graph(&self) -> anyhow::Result<TaskGraph> {
        let mut statement = self
            .conn
            .prepare("SELECT id, title, status, deps, worker, worktree FROM tasks ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        })?;
        let mut graph = TaskGraph::new();
        for row in rows {
            let (id, title, status, deps, worker, worktree) = row?;
            let deps: Vec<String> = serde_json::from_str(&deps).unwrap_or_default();
            graph.add(id.clone(), title, deps);
            if let Some(status) = TaskStatus::parse(&status)
                && status != TaskStatus::Pending
            {
                // Restore the status directly (the state machine is not replayed).
                graph.restore_status(&id, status);
            }
            if let (Some(worker), Some(worktree)) = (worker, worktree) {
                graph.assign(&id, worker, worktree);
            }
        }
        Ok(graph)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let path = path.to_str().unwrap();
        let mut graph = TaskGraph::new();
        graph.add("a", "first", vec![]);
        graph.add("b", "second", vec!["a".into()]);
        graph.transition("a", TaskStatus::Running).unwrap();
        graph.assign("a", "worker-1", "/tmp/wt/a");

        let store = Store::open(path).unwrap();
        store.save_graph(&graph).unwrap();
        drop(store);

        let reopened = Store::open(path).unwrap().load_graph().unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(reopened.get("a").unwrap().status, TaskStatus::Running);
        assert_eq!(
            reopened.get("a").unwrap().worker.as_deref(),
            Some("worker-1")
        );
        assert_eq!(
            reopened.get("a").unwrap().worktree.as_deref(),
            Some("/tmp/wt/a")
        );
        assert_eq!(reopened.get("b").unwrap().deps, vec!["a".to_string()]);
    }
}
