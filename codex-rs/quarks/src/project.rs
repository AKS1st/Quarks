use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Input {
    pub id: String,
    pub text: String,
    pub task: Option<u64>,
    pub candidate: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Running,
    Review,
    Accepted,
    Blocked,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Message {
    pub input: Input,
    pub status: Status,
    pub tasks: Vec<u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Run {
    pub revision: u64,
    pub worktree: PathBuf,
    pub head: String,
    pub thread: String,
    pub turn: Option<String>,
    pub dependencies: Vec<(u64, String)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Delivery {
    pub revision: u64,
    pub sha: String,
    pub worktree: PathBuf,
    pub summary: String,
    pub dependencies: Vec<(u64, String)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Task {
    pub id: u64,
    pub title: String,
    pub requirements: Vec<Input>,
    pub revision: u64,
    pub priority: bool,
    pub dependencies: Vec<u64>,
    pub status: Status,
    pub error: Option<String>,
    pub run: Option<Run>,
    pub attempts: Vec<Run>,
    pub deliveries: Vec<Delivery>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    Create,
    Revise,
    Prioritize,
}

#[derive(Debug, Deserialize)]
pub struct Action {
    pub kind: ActionKind,
    pub task: Option<u64>,
    pub title: String,
    pub text: String,
    pub priority: bool,
    pub dependencies: Vec<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Project {
    pub repo: PathBuf,
    pub turns: u64,
    pub messages: Vec<Message>,
    pub tasks: Vec<Task>,
}

impl Project {
    pub fn task(&self, id: u64) -> Result<&Task> {
        self.tasks
            .iter()
            .find(|task| task.id == id)
            .context("Unknown task ID")
    }

    pub fn task_mut(&mut self, id: u64) -> Result<&mut Task> {
        self.tasks
            .iter_mut()
            .find(|task| task.id == id)
            .context("Unknown task ID")
    }

    pub fn message_mut(&mut self, id: &str) -> Result<&mut Message> {
        self.messages
            .iter_mut()
            .find(|entry| entry.input.id == id)
            .context("Unknown message ID")
    }

    pub fn submit(&mut self, input: Input) -> Result<Message> {
        ensure!(
            !input.id.trim().is_empty() && !input.text.trim().is_empty(),
            "Message ID and text are required"
        );
        if let Some(previous) = self.messages.iter().find(|item| item.input.id == input.id) {
            ensure!(
                previous.input.text == input.text
                    && previous.input.task == input.task
                    && previous.input.candidate == input.candidate,
                "Message ID already refers to different input"
            );
            return Ok(previous.clone());
        }
        let mut entry = Message {
            input,
            status: Status::Queued,
            tasks: vec![],
            error: None,
        };
        if let Some(id) = entry.input.task {
            let task = self.task_mut(id)?;
            if let Some(sha) = &entry.input.candidate {
                ensure!(
                    task.deliveries
                        .iter()
                        .any(|candidate| &candidate.sha == sha),
                    "Unknown candidate for this task"
                );
            }
            task.revise(entry.input.clone());
            entry.tasks.push(id);
            entry.status = Status::Accepted;
        } else {
            ensure!(
                entry.input.candidate.is_none(),
                "Candidate feedback requires a task"
            );
        }
        self.messages.push(entry.clone());
        Ok(entry)
    }

    pub fn apply(&mut self, input: &Input, actions: Vec<Action>) -> Result<()> {
        ensure!(
            !actions.is_empty() && actions.len() <= 12,
            "Input needs clarification or exceeds twelve actions"
        );
        let existing = self.tasks.len() as u64;
        let mut affected = Vec::new();
        for action in actions {
            let dependency_ids = action.dependencies;
            ensure!(
                dependency_ids.iter().all(|id| *id > 0 && *id <= existing),
                "Unknown dependency"
            );
            let task_id = match action.kind {
                ActionKind::Create => {
                    ensure!(
                        action.task.is_none()
                            && !action.text.trim().is_empty()
                            && !action.title.trim().is_empty(),
                        "Invalid create action"
                    );
                    let id = self.tasks.len() as u64 + 1;
                    let mut dependencies = dependency_ids;
                    dependencies.sort_unstable();
                    dependencies.dedup();
                    self.tasks.push(Task {
                        id,
                        title: action.title,
                        requirements: vec![Input {
                            text: action.text,
                            ..input.clone()
                        }],
                        revision: 1,
                        priority: action.priority,
                        dependencies,
                        status: Status::Queued,
                        error: None,
                        run: None,
                        attempts: vec![],
                        deliveries: vec![],
                    });
                    id
                }
                ActionKind::Revise | ActionKind::Prioritize => {
                    let id = action.task.context("Input needs a task ID")?;
                    ensure!(
                        id <= existing && dependency_ids.is_empty(),
                        "Invalid task update"
                    );
                    let task = self.task_mut(id)?;
                    if matches!(action.kind, ActionKind::Revise) {
                        ensure!(!action.text.trim().is_empty(), "Empty revision");
                        task.revise(Input {
                            text: action.text,
                            task: Some(id),
                            ..input.clone()
                        });
                    } else {
                        task.priority = action.priority;
                    }
                    id
                }
            };
            if !affected.contains(&task_id) {
                affected.push(task_id);
            }
        }
        let entry = self.message_mut(&input.id)?;
        entry.status = Status::Accepted;
        entry.tasks = affected;
        Ok(())
    }

    pub fn dependencies(&self, task: &Task) -> Option<Vec<(u64, String)>> {
        task.dependencies
            .iter()
            .map(|id| {
                let dependency = self.task(*id).ok()?;
                let delivery = dependency.deliveries.last()?;
                (dependency.status == Status::Accepted && self.current(dependency))
                    .then(|| (*id, delivery.sha.clone()))
            })
            .collect()
    }

    pub fn current(&self, task: &Task) -> bool {
        task.deliveries.last().is_some_and(|current| {
            current.revision == task.revision
                && self.dependencies(task).as_ref() == Some(&current.dependencies)
        })
    }

    pub fn accept(&mut self, id: u64, revision: u64, sha: &str) -> Result<()> {
        let task = self.task(id)?;
        ensure!(
            matches!(task.status, Status::Review | Status::Accepted),
            "Task has no reviewable candidate"
        );
        ensure!(
            self.current(task)
                && task
                    .deliveries
                    .last()
                    .is_some_and(|delivery| delivery.revision == revision && delivery.sha == sha),
            "Candidate is stale"
        );
        self.task_mut(id)?.status = Status::Accepted;
        Ok(())
    }

    pub fn reserve(&mut self, limit: u64) -> Result<()> {
        ensure!(self.turns < limit, "Model turn budget exhausted");
        self.turns += 1;
        Ok(())
    }
}

impl Task {
    fn revise(&mut self, input: Input) {
        self.requirements.push(input);
        self.revision += 1;
        if self.run.is_none() {
            self.status = Status::Queued;
            self.error = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(id: &str, task: Option<u64>, candidate: Option<&str>) -> Input {
        Input {
            id: id.into(),
            text: id.into(),
            task,
            candidate: candidate.map(str::to_owned),
        }
    }

    fn create(text: &str, dependencies: Vec<u64>) -> Action {
        Action {
            kind: ActionKind::Create,
            task: None,
            title: text.into(),
            text: text.into(),
            priority: false,
            dependencies,
        }
    }

    #[tokio::test]
    async fn old_review_cannot_unlock_a_dependency_after_feedback() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path();
        let directory = repo.join("state");
        let a = input("export", None, None);
        let b = input("preview", None, None);
        let feedback = input("fix filename", Some(1), Some("a1"));
        let store = Store::open(&directory, repo).await?;
        store
            .update(|state| {
                state.submit(a.clone())?;
                state.apply(&a, vec![create("Export", vec![])])?;
                state.submit(b.clone())?;
                state.apply(&b, vec![create("Preview", vec![1])])?;
                let task = state.task_mut(1)?;
                task.deliveries.push(Delivery {
                    revision: 1,
                    sha: "a1".into(),
                    worktree: repo.into(),
                    summary: String::new(),
                    dependencies: vec![],
                });
                task.status = Status::Review;
                state.accept(1, 1, "a1")?;
                assert!(state.dependencies(state.task(2)?).is_some());
                state.submit(feedback.clone())?;
                state.submit(feedback)?;
                Ok(())
            })
            .await?;
        drop(store);
        let store = Store::open(&directory, repo).await?;
        let state = store.read().await?;
        assert_eq!(state.task(1)?.revision, 2);
        assert_eq!(state.messages.len(), 3);
        assert!(state.dependencies(state.task(2)?).is_none());
        let result = store.update(|state| state.accept(1, 1, "a1")).await;
        assert!(result.is_err());
        Ok(())
    }
}

pub struct Store(SqlitePool);

impl Store {
    pub async fn open(directory: &Path, repo: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(directory.join("native.sqlite"))
                    .create_if_missing(true)
                    .busy_timeout(Duration::from_secs(5)),
            )
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS project (id INTEGER PRIMARY KEY, state TEXT NOT NULL)",
        )
        .execute(&pool)
        .await?;
        let project = Project {
            repo: repo.into(),
            turns: 0,
            messages: vec![],
            tasks: vec![],
        };
        sqlx::query("INSERT OR IGNORE INTO project VALUES (1, ?)")
            .bind(serde_json::to_string(&project)?)
            .execute(&pool)
            .await?;
        let store = Self(pool);
        ensure!(
            store.read().await?.repo == repo,
            "State directory belongs to another repository"
        );
        Ok(store)
    }

    pub async fn read(&self) -> Result<Project> {
        let value: String = sqlx::query_scalar("SELECT state FROM project WHERE id=1")
            .fetch_one(&self.0)
            .await?;
        Ok(serde_json::from_str(&value)?)
    }

    pub async fn update<R>(&self, apply: impl FnOnce(&mut Project) -> Result<R>) -> Result<R> {
        let mut tx = self.0.begin_with("BEGIN IMMEDIATE").await?;
        let value: String = sqlx::query_scalar("SELECT state FROM project WHERE id=1")
            .fetch_one(&mut *tx)
            .await?;
        let mut project = serde_json::from_str(&value)?;
        let result = apply(&mut project)?;
        sqlx::query("UPDATE project SET state=? WHERE id=1")
            .bind(serde_json::to_string(&project)?)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(result)
    }
}
