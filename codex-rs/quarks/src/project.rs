use std::collections::{HashMap, HashSet};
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

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Team {
    #[default]
    Development,
    Research,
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
    #[serde(default)]
    pub base: Option<String>,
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
    #[serde(default)]
    pub team: Team,
    #[serde(default)]
    pub base: Option<String>,
    pub requirements: Vec<Input>,
    pub revision: u64,
    pub priority: bool,
    pub dependencies: Vec<u64>,
    #[serde(default)]
    pub tool_releases: Vec<(u64, String)>,
    pub status: Status,
    pub error: Option<String>,
    pub run: Option<Run>,
    pub attempts: Vec<Run>,
    pub deliveries: Vec<Delivery>,
    #[serde(default)]
    pub reviews: Vec<Review>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Review {
    pub sha: String,
    pub verdict: Option<String>,
    pub evidence: Option<String>,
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
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub team: Team,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Project {
    pub repo: PathBuf,
    pub turns: u64,
    pub messages: Vec<Message>,
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub stable: Option<String>,
    #[serde(default)]
    pub manager_thread: Option<String>,
    #[serde(default)]
    pub auto_review: bool,
    #[serde(default)]
    pub mobile_thread: Option<String>,
    #[serde(default)]
    pub mobile_socket: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    pub tool_title: String,
    pub tool_requirements: String,
    pub research_title: String,
    pub research_requirements: String,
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
            !actions.is_empty() && actions.len() <= 32,
            "Input needs clarification or exceeds 32 actions"
        );
        let existing = self.tasks.len() as u64;
        let input_order: HashMap<_, _> = self
            .messages
            .iter()
            .enumerate()
            .map(|(index, message)| (message.input.id.clone(), index))
            .collect();
        let mut keys = HashMap::new();
        let mut allocated = existing;
        for action in &actions {
            if matches!(action.kind, ActionKind::Create) {
                allocated += 1;
                if let Some(key) = &action.key {
                    ensure!(
                        !key.trim().is_empty() && keys.insert(key.clone(), allocated).is_none(),
                        "Duplicate or empty action key"
                    );
                }
            }
        }
        let mut pending = Vec::new();
        for action in &actions {
            if matches!(action.kind, ActionKind::Create) {
                let dependencies = action
                    .after
                    .iter()
                    .map(|key| keys.get(key).copied().context("Unknown action key"))
                    .collect::<Result<Vec<_>>>()?;
                pending.push(dependencies);
            }
        }
        let mut ready = HashSet::new();
        while ready.len() < pending.len() {
            let before = ready.len();
            for (index, dependencies) in pending.iter().enumerate() {
                if dependencies.iter().all(|id| ready.contains(id)) {
                    ready.insert(existing + index as u64 + 1);
                }
            }
            ensure!(ready.len() > before, "Batch contains a dependency cycle");
        }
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
                    dependencies.extend(&pending[(id - existing - 1) as usize]);
                    dependencies.sort_unstable();
                    dependencies.dedup();
                    self.tasks.push(Task {
                        id,
                        title: action.title,
                        team: action.team,
                        base: self.stable.clone(),
                        requirements: vec![Input {
                            text: action.text,
                            ..input.clone()
                        }],
                        revision: 1,
                        priority: action.priority,
                        dependencies,
                        tool_releases: vec![],
                        status: Status::Queued,
                        error: None,
                        run: None,
                        attempts: vec![],
                        deliveries: vec![],
                        reviews: vec![],
                    });
                    id
                }
                ActionKind::Revise | ActionKind::Prioritize => {
                    let id = action.task.context("Input needs a task ID")?;
                    ensure!(
                        id <= existing
                            && dependency_ids.is_empty()
                            && action.key.is_none()
                            && action.after.is_empty(),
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
                        task.requirements
                            .sort_by_key(|requirement| input_order.get(&requirement.id));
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
        self.dependency_snapshot(task, &mut HashMap::new())
    }

    fn dependency_snapshot(
        &self,
        task: &Task,
        current: &mut HashMap<u64, bool>,
    ) -> Option<Vec<(u64, String)>> {
        task.dependencies
            .iter()
            .map(|id| {
                if let Some(pinned) = task.tool_releases.iter().find(|(task_id, _)| task_id == id) {
                    return Some(pinned.clone());
                }
                let dependency = self.task(*id).ok()?;
                let delivery = dependency.deliveries.last()?;
                (dependency.status == Status::Accepted && self.is_current(dependency, current))
                    .then(|| (*id, delivery.sha.clone()))
            })
            .collect()
    }

    pub fn pin_tools(&mut self, task: u64, dependencies: &[(u64, String)]) -> Result<()> {
        if self.task(task)?.team == Team::Research {
            let pins = dependencies
                .iter()
                .filter(|(id, _)| {
                    self.task(*id)
                        .is_ok_and(|item| item.team == Team::Development)
                })
                .cloned()
                .collect();
            self.task_mut(task)?.tool_releases = pins;
        }
        Ok(())
    }

    pub fn current(&self, task: &Task) -> bool {
        self.is_current(task, &mut HashMap::new())
    }

    fn is_current(&self, task: &Task, memo: &mut HashMap<u64, bool>) -> bool {
        if let Some(current) = memo.get(&task.id) {
            return *current;
        }
        let current = task.deliveries.last().is_some_and(|delivery| {
            delivery.revision == task.revision
                && self.dependency_snapshot(task, memo).as_ref() == Some(&delivery.dependencies)
        });
        memo.insert(task.id, current);
        current
    }

    pub fn handoff(
        &mut self,
        source: u64,
        revision: u64,
        sha: &str,
        handoff: Handoff,
    ) -> Result<()> {
        let base = self.task(source)?.base.clone();
        let input = Input {
            id: format!("handoff:{source}:{revision}:{sha}"),
            text: format!(
                "Research T{source} requested a tool: {}",
                handoff.tool_title
            ),
            task: None,
            candidate: None,
        };
        if self.submit(input.clone())?.status == Status::Accepted {
            return Ok(());
        }
        self.apply(
            &input,
            vec![
                Action {
                    kind: ActionKind::Create,
                    task: None,
                    title: handoff.tool_title,
                    text: handoff.tool_requirements,
                    priority: false,
                    dependencies: vec![],
                    key: Some("tool".into()),
                    after: vec![],
                    team: Team::Development,
                },
                Action {
                    kind: ActionKind::Create,
                    task: None,
                    title: handoff.research_title,
                    text: handoff.research_requirements,
                    priority: false,
                    dependencies: vec![source],
                    key: None,
                    after: vec!["tool".into()],
                    team: Team::Research,
                },
            ],
        )?;
        let continuation = self
            .tasks
            .last_mut()
            .context("Missing research continuation")?;
        continuation.base = base;
        Ok(())
    }

    pub fn promote(&mut self, id: u64, sha: &str) -> Result<()> {
        let task = self.task(id)?;
        ensure!(
            task.team == Team::Development
                && task.status == Status::Accepted
                && self.current(task)
                && task
                    .deliveries
                    .last()
                    .is_some_and(|delivery| delivery.sha == sha),
            "Only a current, accepted development candidate can be promoted"
        );
        self.stable = Some(sha.to_owned());
        Ok(())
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
            key: None,
            after: vec![],
            team: Team::Development,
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

    #[tokio::test]
    async fn one_input_can_create_forward_edges_and_rejects_cycles_atomically() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path(), dir.path()).await?;
        let plan = input("plan", None, None);
        let mut actions = Vec::new();
        for index in 0..16 {
            let mut action = create(&format!("step-{index}"), vec![]);
            action.key = Some(format!("key-{index}"));
            if index < 15 {
                action.after = vec![format!("key-{}", index + 1)];
            }
            actions.push(action);
        }
        store
            .update(|state| {
                state.submit(plan.clone())?;
                state.apply(&plan, actions)
            })
            .await?;
        let cycle = input("cycle", None, None);
        store.update(|state| state.submit(cycle.clone())).await?;
        let mut cyclic = create("cycle", vec![1]);
        cyclic.key = Some("self".into());
        cyclic.after = vec!["self".into()];
        let error = store
            .update(|state| state.apply(&cycle, vec![cyclic]))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("dependency cycle"));
        let state = store.read().await?;
        assert_eq!(state.tasks.len(), 16);
        assert_eq!(state.tasks[0].dependencies, vec![2]);
        assert!(state.dependencies(&state.tasks[0]).is_none());
        assert!(state.dependencies(&state.tasks[15]).is_some());
        assert_eq!(state.messages[1].status, Status::Queued);
        Ok(())
    }

    #[test]
    fn routed_feedback_keeps_submission_order_when_direct_feedback_arrives_first() -> Result<()> {
        let mut project: Project = serde_json::from_value(serde_json::json!({
            "repo": ".", "turns": 0, "messages": [], "tasks": []
        }))?;
        let original = input("original", None, None);
        project.submit(original.clone())?;
        project.apply(&original, vec![create("first", vec![])])?;
        let older = input("older", None, None);
        project.submit(older.clone())?;
        project.submit(input("newer", Some(1), None))?;
        project.apply(
            &older,
            vec![Action {
                kind: ActionKind::Revise,
                task: Some(1),
                text: "older routed feedback".into(),
                ..create("first", vec![])
            }],
        )?;
        let ids: Vec<_> = project
            .task(1)?
            .requirements
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(ids, ["original", "older", "newer"]);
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
            stable: None,
            manager_thread: None,
            auto_review: false,
            mobile_thread: None,
            mobile_socket: None,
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
