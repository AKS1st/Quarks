use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use codex_app_server_client::TypedRequestError;
use codex_worktree::{CreateWorktree, WorktreeManager};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::Execution;
use crate::project::{Action, Delivery, Input, Project, Run, Status, Store, Task};

pub fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let result = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "user.name=Quarks",
            "-c",
            "user.email=quarks@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .context("Start Git")?;
    ensure!(
        result.status.success(),
        "git {}: {}",
        args[0],
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

pub async fn serve(
    engine: &mut impl Execution,
    store: &Store,
    manager: &WorktreeManager,
    budget: u64,
) -> Result<()> {
    loop {
        let project = store.read().await?;
        if let Some(task) = project
            .tasks
            .iter()
            .find(|task| task.status == Status::Running)
        {
            let run = task
                .run
                .as_ref()
                .context("Running task has no dispatch record")?;
            if let Err(error) = recover(engine, store, task.id, run).await {
                // Keep the dispatch record so a potentially live turn cannot be retried.
                store
                    .update(|state| {
                        let task = state.task_mut(task.id)?;
                        task.status = Status::Blocked;
                        task.error = Some(format!("Dispatch needs reconciliation: {error:#}"));
                        Ok(())
                    })
                    .await?;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
            continue;
        }
        if let Some(message) = project
            .messages
            .iter()
            .find(|entry| entry.status == Status::Running)
        {
            block_input(
                store,
                &message.input.id,
                "Routing was interrupted. Retry the saved input.",
            )
            .await?;
            continue;
        }
        if let Some(entry) = project
            .messages
            .iter()
            .find(|entry| entry.status == Status::Queued)
        {
            if let Err(error) = route(engine, store, &project, &entry.input, budget).await {
                block_input(store, &entry.input.id, &format!("{error:#}")).await?;
            }
            continue;
        }
        if let Some(task) = project.tasks.iter().find(|task| {
            matches!(task.status, Status::Review | Status::Accepted) && !project.current(task)
        }) {
            store
                .update(|state| {
                    if !state.current(state.task(task.id)?) {
                        state.task_mut(task.id)?.status = Status::Queued;
                    }
                    Ok(())
                })
                .await?;
            continue;
        }
        let next = project
            .tasks
            .iter()
            .filter(|task| task.status == Status::Queued)
            .filter_map(|task| Some((task, project.dependencies(task)?)))
            .min_by_key(|(task, _)| (!task.priority, task.id));
        if let Some((task, dependencies)) = next {
            if let Err(error) = dispatch(
                engine,
                store,
                manager,
                &project.repo,
                task,
                dependencies,
                budget,
            )
            .await
            {
                store
                    .update(|state| {
                        let task = state.task_mut(task.id)?;
                        task.error = Some(format!("{error:#}"));
                        if task.run.is_none() {
                            task.status = Status::Blocked;
                        }
                        Ok(())
                    })
                    .await?;
            }
            continue;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

async fn block_input(store: &Store, id: &str, error: &str) -> Result<()> {
    store
        .update(|state| {
            let entry = state.message_mut(id)?;
            entry.status = Status::Blocked;
            entry.error = Some(error.into());
            Ok(())
        })
        .await
}

#[derive(Deserialize)]
struct Routing {
    actions: Vec<Action>,
}

async fn route(
    engine: &mut impl Execution,
    store: &Store,
    project: &Project,
    input: &Input,
    budget: u64,
) -> Result<()> {
    store
        .update(|state| {
            state.reserve(budget)?;
            state.message_mut(&input.id)?.status = Status::Running;
            Ok(())
        })
        .await?;
    let known: Vec<_> = project
        .tasks
        .iter()
        .map(|task| {
            json!({
                "id": task.id, "title": task.title, "status": task.status,
            })
        })
        .collect();
    let prompt = format!(
        "Classify this developer inbox message. Do not use tools. Split distinct requests. \
         Use create for new work, revise for an unambiguous existing task, and prioritize for \
         an explicit scheduling change. For create, list only existing task IDs for explicit \
         acceptance dependencies. For revise and prioritize, use the existing ID with empty dependencies. \
         Preserve exact requirements and literals. Return empty actions if the referent is unclear.\n{}",
        json!({"tasks": known, "message": input.text})
    );
    let schema = json!({
        "type":"object", "additionalProperties":false, "required":["actions"],
        "properties":{"actions":{"type":"array","items":{
            "type":"object","additionalProperties":false,
            "required":["kind","title","text","task","priority","dependencies"],
            "properties":{
                "kind":{"type":"string","enum":["create","revise","prioritize"]},
                "title":{"type":"string"},"text":{"type":"string"},
                "task":{"type":["integer","null"]},"priority":{"type":"boolean"},
                "dependencies":{"type":"array","items":{"type":"integer"}}
            }
        }}}
    });
    let thread = engine.thread(&project.repo, true).await?;
    let turn = engine.dispatch(&thread, prompt, Some(schema)).await?;
    let (result, answer) = engine.wait(&thread, &turn).await?;
    ensure!(
        result["status"] == "completed",
        "Routing turn {}",
        result["status"]
    );
    let routing: Routing = serde_json::from_str(&answer).context("Parse routing result")?;
    store
        .update(|state| state.apply(input, routing.actions))
        .await
}

async fn dispatch(
    engine: &mut impl Execution,
    store: &Store,
    manager: &WorktreeManager,
    repo: &Path,
    task: &Task,
    dependencies: Vec<(u64, String)>,
    budget: u64,
) -> Result<()> {
    ensure!(
        store.read().await?.turns < budget,
        "Model turn budget exhausted"
    );
    let base = task
        .deliveries
        .last()
        .filter(|delivery| delivery.dependencies == dependencies)
        .map(|delivery| delivery.sha.clone())
        .unwrap_or(git(repo, &["rev-parse", "HEAD"])?);
    let worktree = manager.create(&CreateWorktree {
        source_cwd: repo.into(),
        base: Some(base),
    })?;
    for (_, sha) in &dependencies {
        git(&worktree.cwd, &["merge", "--no-edit", sha])?;
    }
    let head = git(&worktree.cwd, &["rev-parse", "HEAD"])?;
    let thread = engine.thread(&worktree.cwd, false).await?;
    let mut run = Run {
        worktree: worktree.cwd,
        head,
        thread,
        turn: None,
        revision: task.revision,
        dependencies,
    };
    let reserved = store
        .update(|state| {
            let current = state.task(task.id)?;
            if current.revision != run.revision
                || state.dependencies(current).as_ref() != Some(&run.dependencies)
            {
                return Ok(false);
            }
            state.reserve(budget)?;
            let current = state.task_mut(task.id)?;
            current.status = Status::Running;
            current.run = Some(run.clone());
            Ok(true)
        })
        .await?;
    if !reserved {
        return Ok(());
    }
    let prompt = format!(
        "Implement this Quarks task in the current worktree. Follow repository instructions. \
         Requirements are in chronological order. Later requirements take precedence where they conflict. \
         Make the smallest change that satisfies the current requirements. Run relevant local checks and \
         summarize results. Do not commit, push, merge, or edit other worktrees.\n{}",
        json!({"title": task.title, "requirements": task.requirements, "dependencyCommits": run.dependencies})
    );
    let turn = match engine.dispatch(&run.thread, prompt, None).await {
        Ok(turn) => turn,
        Err(error)
            if matches!(
                error.downcast_ref::<TypedRequestError>(),
                Some(TypedRequestError::Server { .. })
            ) =>
        {
            return finish(
                store,
                task.id,
                &run,
                &json!({"status": "rejected"}),
                format!("{error:#}"),
            )
            .await;
        }
        Err(error) => return Err(error),
    };
    run.turn = Some(turn.clone());
    store
        .update(|state| {
            state.task_mut(task.id)?.run = Some(run.clone());
            Ok(())
        })
        .await?;
    let (result, summary) = engine.wait(&run.thread, &turn).await?;
    finish(store, task.id, &run, &result, summary).await
}

async fn recover(engine: &mut impl Execution, store: &Store, id: u64, run: &Run) -> Result<()> {
    let (active, history) = engine.history(&run.thread).await?;
    let [result] = history.as_slice() else {
        anyhow::bail!("Cannot identify the dispatched turn");
    };
    ensure!(
        run.turn.as_ref().is_none_or(|turn| result["id"] == *turn),
        "Unexpected turn in task thread"
    );
    if result["status"] == "inProgress" {
        ensure!(
            active,
            "The saved turn is incomplete and the thread is no longer active"
        );
        return Ok(());
    }
    let answer = result["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .rev()
                .find(|item| item["type"] == "agentMessage")
        })
        .and_then(|item| item["text"].as_str())
        .unwrap_or_default()
        .to_owned();
    finish(store, id, run, result, answer).await
}

async fn finish(store: &Store, id: u64, run: &Run, result: &Value, summary: String) -> Result<()> {
    let delivery = if result["status"] == "completed" {
        git(&run.worktree, &["add", "--all"])?;
        if !git(&run.worktree, &["diff", "--cached", "--name-only"])?.is_empty() {
            git(
                &run.worktree,
                &[
                    "commit",
                    "-m",
                    &format!("Quarks T{id} revision {}", run.revision),
                ],
            )?;
        }
        let sha = git(&run.worktree, &["rev-parse", "HEAD"])?;
        (sha != run.head).then_some(Delivery {
            revision: run.revision,
            sha,
            worktree: run.worktree.clone(),
            summary: summary.clone(),
            dependencies: run.dependencies.clone(),
        })
    } else {
        None
    };
    store
        .update(|state| {
            let task = state.task(id)?;
            let stale = task.revision != run.revision
                || state.dependencies(task).as_ref() != Some(&run.dependencies);
            let task = state.task_mut(id)?;
            task.status = if stale {
                Status::Queued
            } else if delivery.is_some() {
                Status::Review
            } else {
                Status::Blocked
            };
            task.error = delivery.is_none().then(|| {
                format!(
                    "Execution {} without a candidate. {summary}",
                    result["status"]
                )
            });
            task.deliveries.extend(delivery);
            task.attempts.push(run.clone());
            task.run = None;
            Ok(())
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ActionKind;
    use codex_worktree::WorktreeSettings;
    use std::path::PathBuf;
    use tokio::sync::Notify;

    mod novel;

    struct Fixture<'a> {
        release: &'a Notify,
        pause_once: Vec<String>,
        cwd: PathBuf,
        request: Value,
        sequence: u32,
    }

    impl Execution for Fixture<'_> {
        async fn thread(&mut self, cwd: &Path, _routing: bool) -> Result<String> {
            self.cwd = cwd.to_path_buf();
            self.sequence += 1;
            Ok(format!("thread-{}", self.sequence))
        }

        async fn dispatch(
            &mut self,
            _thread: &str,
            prompt: String,
            _schema: Option<Value>,
        ) -> Result<String> {
            let (_, data) = prompt
                .split_once('\n')
                .context("Expected fixture payload")?;
            self.request = serde_json::from_str(data)?;
            Ok(format!("turn-{}", self.sequence))
        }

        async fn history(&mut self, _thread: &str) -> Result<(bool, Vec<Value>)> {
            anyhow::bail!("Fixture did not expect a second dispatch or recovery");
        }

        async fn wait(&mut self, _thread: &str, _turn: &str) -> Result<(Value, String)> {
            let result = json!({"status":"completed"});
            if let Some(text) = self.request["message"].as_str() {
                return Ok((
                    result,
                    json!({"actions":[{
                        "kind":"create", "title":text, "text":text, "task":null,
                        "priority":false, "dependencies":[]
                    }]})
                    .to_string(),
                ));
            }
            let title = self.request["title"]
                .as_str()
                .context("Expected fixture task")?;
            let requirements = self.request["requirements"]
                .as_array()
                .context("Expected task requirements")?;
            if let Some(index) = self.pause_once.iter().position(|item| item == title) {
                self.pause_once.remove(index);
                self.release.notified().await;
            }
            let text = requirements
                .last()
                .and_then(|item| item["text"].as_str())
                .context("Expected revision text")?;
            let content = if let Some(chapter) = title.strip_prefix("draft-") {
                novel::draft(&self.cwd, chapter)?
            } else if let Some(chapter) = title.strip_prefix("review-") {
                novel::review(&self.cwd, chapter.parse()?)?
            } else {
                text.to_owned()
            };
            std::fs::write(self.cwd.join(format!("{title}.txt")), content)?;
            Ok((result, text.to_owned()))
        }
    }

    async fn wait_task(store: &Store, id: u64, status: Status, revision: u64) -> Result<Task> {
        loop {
            let state = store.read().await?;
            if let Ok(task) = state.task(id) {
                ensure!(
                    task.status != Status::Blocked,
                    "Fixture task blocked: {:?}",
                    task.error
                );
                if task.status == status && task.revision == revision {
                    return Ok(task.clone());
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn scheduler_handles_feedback_during_an_independent_worktree_run() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo)?;
        git(&repo, &["init", "-q"])?;
        git(&repo, &["commit", "--allow-empty", "-m", "Base"])?;
        std::fs::write(repo.join("personal.txt"), "local")?;
        let manager = WorktreeManager::new(WorktreeSettings::for_cli(temp.path(), None)?);
        let directory = temp.path().join("state");
        let store = Store::open(&directory, &repo).await?;
        let release_theme = Notify::new();
        let mut engine = Fixture {
            release: &release_theme,
            pause_once: vec!["theme".into()],
            cwd: PathBuf::new(),
            request: Value::Null,
            sequence: 0,
        };
        let input = |id: &str, text: &str, task, candidate| Input {
            id: id.into(),
            text: text.into(),
            task,
            candidate,
        };
        let scenario = async {
            store
                .update(|state| state.submit(input("a", "export", None, None)))
                .await?;
            let a1 = wait_task(&store, 1, Status::Review, 1).await?.deliveries[0]
                .sha
                .clone();
            store
                .update(|state| state.submit(input("b", "theme", None, None)))
                .await?;
            let active_b = wait_task(&store, 2, Status::Running, 1)
                .await?
                .run
                .context("Running B")?;
            let feedback = input("a-fix", "with month", Some(1), Some(a1.clone()));
            store
                .update(|state| {
                    state.submit(feedback.clone())?;
                    state.submit(feedback)?;
                    assert!(state.accept(1, 1, &a1).is_err());
                    assert_eq!(
                        state
                            .task(2)?
                            .run
                            .as_ref()
                            .context("B remains active")?
                            .thread,
                        active_b.thread
                    );
                    Ok(())
                })
                .await?;
            release_theme.notify_one();
            let b1 = wait_task(&store, 2, Status::Review, 1).await?.deliveries[0]
                .sha
                .clone();
            store
                .update(|state| state.submit(input("b-fix", "light", Some(2), Some(b1))))
                .await?;
            let a2 = wait_task(&store, 1, Status::Review, 2).await?.deliveries[1]
                .sha
                .clone();
            let b2 = wait_task(&store, 2, Status::Review, 2).await?.deliveries[1]
                .sha
                .clone();
            Ok::<_, anyhow::Error>((a2, b2))
        };
        let (a2, b2) = tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(15), scenario) => result??,
            result = serve(&mut engine, &store, &manager, 6) => {
                result?;
                anyhow::bail!("Fixture scheduler stopped early");
            },
        };
        drop(store);
        let store = Store::open(&directory, &repo).await?;
        store
            .update(|state| {
                assert_eq!(state.turns, 6);
                assert_eq!(state.messages.len(), 4);
                state.accept(1, 2, &a2)?;
                state.accept(2, 2, &b2)?;
                Ok(())
            })
            .await?;
        assert_eq!(
            git(&repo, &["show", &format!("{a2}:export.txt")])?,
            "with month"
        );
        assert_eq!(git(&repo, &["show", &format!("{b2}:theme.txt")])?, "light");
        assert!(git(&repo, &["ls-tree", "--name-only", &a2, "theme.txt"])?.is_empty());
        assert!(git(&repo, &["ls-tree", "--name-only", &b2, "export.txt"])?.is_empty());
        assert_eq!(git(&repo, &["status", "--short"])?, "?? personal.txt");
        Ok(())
    }

    #[tokio::test]
    async fn running_task_candidate_preserves_new_feedback() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo)?;
        git(&repo, &["init", "-q"])?;
        git(&repo, &["commit", "--allow-empty", "-m", "Base"])?;
        std::fs::write(repo.join("personal.txt"), "local")?;
        let manager = WorktreeManager::new(WorktreeSettings::for_cli(temp.path(), None)?);
        let worktree = manager.create(&CreateWorktree {
            source_cwd: repo.clone(),
            base: None,
        })?;
        let run = Run {
            revision: 1,
            worktree: worktree.cwd,
            head: worktree.head_sha,
            thread: "thread".into(),
            turn: Some("turn".into()),
            dependencies: vec![],
        };
        let state = temp.path().join("state");
        let store = Store::open(&state, &repo).await?;
        let input = Input {
            id: "first".into(),
            text: "Export".into(),
            task: None,
            candidate: None,
        };
        store
            .update(|state| {
                state.submit(input.clone())?;
                state.apply(
                    &input,
                    vec![Action {
                        kind: ActionKind::Create,
                        task: None,
                        title: "Export".into(),
                        text: "Export".into(),
                        priority: false,
                        dependencies: vec![],
                    }],
                )?;
                state.reserve(2)?;
                let task = state.task_mut(1)?;
                task.status = Status::Running;
                task.run = Some(run.clone());
                state.submit(Input {
                    id: "feedback".into(),
                    text: "Add month".into(),
                    task: Some(1),
                    candidate: None,
                })?;
                Ok(())
            })
            .await?;
        std::fs::write(run.worktree.join("export.txt"), "export")?;
        drop(store);
        let store = Store::open(&state, &repo).await?;
        let recovered = store.read().await?;
        let run = recovered.task(1)?.run.as_ref().context("Saved dispatch")?;
        finish(
            &store,
            1,
            run,
            &json!({"status":"completed"}),
            "Exported".into(),
        )
        .await?;
        let project = store.read().await?;
        let task = project.task(1)?;
        assert_eq!(task.status, Status::Queued);
        assert_eq!(task.requirements.len(), 2);
        assert_eq!(task.deliveries[0].revision, 1);
        assert_eq!(project.turns, 1);
        assert_eq!(git(&repo, &["status", "--short"])?, "?? personal.txt");
        Ok(())
    }
}
