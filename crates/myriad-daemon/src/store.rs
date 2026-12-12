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
            );
            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                workspace TEXT NOT NULL,
                title TEXT NOT NULL,
                agent TEXT,
                model TEXT,
                orch_enabled INTEGER NOT NULL DEFAULT 0,
                planner TEXT,
                executor TEXT,
                mode TEXT,
                swarm_active INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL
            );",
        )?;
        Ok(())
    }

    pub fn upsert_session(
        &self,
        workspace: &str,
        summary: &myriad_core::session::SessionSummary,
    ) -> anyhow::Result<()> {
        let workspace = summary
            .workspace
            .as_deref()
            .filter(|path| !path.trim().is_empty())
            .unwrap_or(workspace);
        let model_json = match &summary.model {
            Some(spec) => Some(serde_json::to_string(spec)?),
            None => None,
        };
        let planner_json = match &summary.planner {
            Some(spec) => Some(serde_json::to_string(spec)?),
            None => None,
        };
        let executor_json = match &summary.executor {
            Some(spec) => Some(serde_json::to_string(spec)?),
            None => None,
        };
        self.conn.execute(
            "INSERT INTO sessions (
                id, workspace, title, agent, model, orch_enabled, planner, executor, mode, swarm_active, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
               workspace = excluded.workspace,
               title = excluded.title,
               agent = excluded.agent,
               model = excluded.model,
               orch_enabled = excluded.orch_enabled,
               planner = excluded.planner,
               executor = excluded.executor,
               mode = excluded.mode,
               swarm_active = excluded.swarm_active,
               updated_at = excluded.updated_at",
            (
                &summary.id,
                workspace,
                &summary.title,
                &summary.agent,
                model_json,
                summary.orch_enabled as i64,
                planner_json,
                executor_json,
                &summary.mode,
                summary.swarm_active as i64,
                summary.updated_at_ms as i64,
            ),
        )?;
        Ok(())
    }

    pub fn delete_session(&self, id: &str) -> anyhow::Result<()> {
        self.conn
            .execute("DELETE FROM sessions WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn session_count(&self) -> anyhow::Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
        Ok(count.max(0) as usize)
    }

    /// Persist the full graph (idempotent upsert) in one transaction.
    pub fn save_graph(&mut self, graph: &TaskGraph) -> anyhow::Result<()> {
        let tx = self.conn.transaction()?;
        {
            let mut statement = tx.prepare(
                "INSERT INTO tasks (id, title, status, deps, worker, worktree, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                   title = excluded.title, deps = excluded.deps,
                   status = excluded.status, worker = excluded.worker,
                   worktree = excluded.worktree, updated_at = excluded.updated_at",
            )?;
            let now = now_ms();
            for task in graph.tasks() {
                let deps = serde_json::to_string(&task.deps)?;
                statement.execute((
                    &task.id,
                    &task.title,
                    task.status.as_str(),
                    deps,
                    &task.worker,
                    &task.worktree,
                    now,
                ))?;
            }
        }
        tx.commit()?;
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
    fn session_workspace_and_model_specs_survive_reopen() {
        use myriad_core::{orchestrator::ModelSpec, session::SessionStore};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let path = path.to_str().unwrap();
        let mut tree = SessionStore::new(dir.path().join("sessions"))
            .new_session_in(Some(dir.path()))
            .unwrap();
        tree.update_meta(|meta| {
            meta.model = Some(ModelSpec::new("model").with_effort(Some("high".into())));
            meta.planner = Some(ModelSpec::new("plan").with_provider(Some("local".into())));
        })
        .unwrap();
        let summary = tree.summary();
        Store::open(path)
            .unwrap()
            .upsert_session(".", &summary)
            .unwrap();
        let store = Store::open(path).unwrap();
        let (workspace, model, planner, executor): (String, String, String, Option<String>) = store
            .conn
            .query_row(
                "SELECT workspace, model, planner, executor FROM sessions WHERE id = ?1",
                [&summary.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(Some(workspace), summary.workspace);
        assert_eq!(
            serde_json::from_str::<ModelSpec>(&model).unwrap(),
            summary.model.unwrap()
        );
        assert_eq!(
            serde_json::from_str::<ModelSpec>(&planner).unwrap(),
            summary.planner.unwrap()
        );
        assert_eq!(executor, None);
    }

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

        let mut store = Store::open(path).unwrap();
        store.save_graph(&graph).unwrap();

        // A second save updates title/deps on conflict, not just status.
        let mut graph2 = TaskGraph::new();
        graph2.add("a", "renamed", vec!["b".into()]);
        graph2.add("b", "second", vec!["a".into()]);
        store.save_graph(&graph2).unwrap();
        drop(store);

        let reopened = Store::open(path).unwrap().load_graph().unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(reopened.get("a").unwrap().title, "renamed");
        assert_eq!(reopened.get("a").unwrap().deps, vec!["b".to_string()]);
        assert_eq!(reopened.get("b").unwrap().title, "second");
        assert_eq!(reopened.get("b").unwrap().deps, vec!["a".to_string()]);
    }
}
