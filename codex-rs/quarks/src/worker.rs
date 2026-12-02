use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use codex_app_server_client::TypedRequestError;
use codex_worktree::{CreateWorktree, WorktreeManager};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::Execution;
use crate::project::{
    Action, Delivery, Handoff, Input, Project, Review, Run, Status, Store, Task, Team,
};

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

#[derive(Clone, Copy)]
pub enum Lane {
    Manager,
    Team(Team),
    #[cfg(test)]
    Combined,
}

impl Lane {
    fn routes(self) -> bool {
        match self {
            Self::Manager => true,
            Self::Team(_) => false,
            #[cfg(test)]
            Self::Combined => true,
        }
    }

    fn owns(self, task: &Task) -> bool {
        match self {
            Self::Manager => false,
            Self::Team(team) => team == task.team,
            #[cfg(test)]
            Self::Combined => true,
        }
    }
}

pub async fn serve(
    engine: &mut impl Execution,
    store: &Store,
    manager: &WorktreeManager,
    budget: u64,
    lane: Lane,
) -> Result<()> {
    loop {
        let project = store.read().await?;
        if let Some(task) = project
            .tasks
            .iter()
            .find(|task| lane.owns(task) && task.status == Status::Running)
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
        if lane.routes()
            && let Some(entry) = project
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
            lane.owns(task)
                && matches!(task.status, Status::Review | Status::Accepted)
                && !project.current(task)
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
        if project.auto_review
            && project.turns < budget
            && let Some(task) = project.tasks.iter().find(|task| {
                lane.owns(task)
                    && task.status == Status::Review
                    && task.deliveries.last().is_some_and(|delivery| {
                        !task.reviews.iter().any(|review| review.sha == delivery.sha)
                    })
            })
        {
            verify(engine, store, manager, &project.repo, task, budget).await?;
            continue;
        }
        let next = project
            .tasks
            .iter()
            .filter(|task| lane.owns(task) && task.status == Status::Queued)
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

async fn verify(
    engine: &mut impl Execution,
    store: &Store,
    worktrees: &WorktreeManager,
    repo: &Path,
    task: &Task,
    budget: u64,
) -> Result<()> {
    let candidate = task.deliveries.last().context("No candidate to review")?;
    let reserved = store
        .update(|state| {
            let current = state.task(task.id)?;
            if current.status != Status::Review
                || !state.current(current)
                || current
                    .deliveries
                    .last()
                    .is_none_or(|latest| latest.sha != candidate.sha)
                || state.turns >= budget
            {
                return Ok(false);
            }
            state.reserve(budget)?;
            state.task_mut(task.id)?.reviews.push(Review {
                sha: candidate.sha.clone(),
                verdict: None,
                evidence: None,
            });
            Ok(true)
        })
        .await?;
    if !reserved {
        return Ok(());
    }
    let outcome = async {
        let review_tree = worktrees.create(&CreateWorktree {
            source_cwd: repo.into(),
            base: Some(candidate.sha.clone()),
        })?;
        let thread = engine.thread(&review_tree.cwd, true).await?;
        let prompt = format!(
            "Independently review this Quarks delivery in the read-only candidate worktree. Inspect the actual files and \
             run available non-writing checks. A completion summary is not evidence. Use pass only with specific verified \
             evidence for the requirements, changes for a concrete defect, and manual if you cannot verify it. Use changes \
             only for work this task is responsible for. A declared tool gap may leave the follow-up computation pending if \
             the baseline artifact and handoff are valid and no missing computations are represented as completed.\n{}",
            json!({"title": task.title, "requirements": task.requirements, "candidate": candidate.sha})
        );
        let schema = json!({
            "type": "object", "additionalProperties": false, "required": ["verdict", "evidence"],
            "properties": {"verdict": {"type": "string", "enum": ["pass", "changes", "manual"]},
                           "evidence": {"type": "string"}}
        });
        let turn = engine.dispatch(&thread, prompt, Some(schema)).await?;
        let (result, response) = engine.wait(&thread, &turn).await?;
        ensure!(result["status"] == "completed", "Review turn {}", result["status"]);
        let response: Value = serde_json::from_str(&response)?;
        let evidence = response["evidence"].as_str().filter(|text| !text.trim().is_empty())
            .context("Reviewer did not provide evidence")?;
        let verdict = response["verdict"].as_str()
            .filter(|value| matches!(*value, "pass" | "changes" | "manual")).context("Invalid review verdict")?;
        Ok::<_, anyhow::Error>((verdict.to_owned(), evidence.to_owned()))
    }.await;
    let (verdict, evidence) =
        outcome.unwrap_or_else(|error| ("manual".into(), format!("{error:#}")));
    store
        .update(|state| {
            let current = state.task(task.id)?;
            let actionable = current.status == Status::Review
                && state.current(current)
                && current
                    .deliveries
                    .last()
                    .is_some_and(|latest| latest.sha == candidate.sha);
            let current = state.task_mut(task.id)?;
            let review = current
                .reviews
                .last_mut()
                .context("Review reservation disappeared")?;
            review.verdict = Some(verdict.clone());
            review.evidence = Some(evidence.clone());
            if actionable && verdict == "changes" {
                let prefix = format!("quarks-review:{}:", task.id);
                if current
                    .requirements
                    .iter()
                    .filter(|input| input.id.starts_with(&prefix))
                    .count()
                    < 2
                {
                    state.submit(Input {
                        id: format!("{prefix}{}", candidate.sha),
                        text: format!("Independent review requested changes: {evidence}"),
                        task: Some(task.id),
                        candidate: Some(candidate.sha.clone()),
                    })?;
                }
            } else if actionable && verdict == "pass" {
                state.accept(task.id, candidate.revision, &candidate.sha)?;
            }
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
                "id": task.id, "title": task.title, "status": task.status, "team": task.team,
                "dependencies": task.dependencies, "revision": task.revision,
                "requirements": task.requirements.iter().map(|item| &item.text).collect::<Vec<_>>(),
            })
        })
        .collect();
    let prompt = format!(
        "Classify this developer inbox message. Do not use tools. Split distinct requests. \
         Use create for new work, revise for an unambiguous existing task, and prioritize for \
         an explicit scheduling change. Assign research for experiments, data analysis and validation of hypotheses; \
         use development for tooling and other work. Create up to 32 actions. For a new task, \
         assign a unique key. Put only existing numeric task IDs in dependencies; put keys of prerequisites \
         created by this response in after, even if they occur later in the list. For revise and prioritize \
         use the existing ID and leave key null and both dependency arrays empty. When a change to an upstream \
         task applies to its descendants through existing dependencies, revise only the upstream task. A request to \
         carry a new setting forward or update earlier drafts to match it is not an independent downstream change. For independent work \
         do not depend on the latest unrelated development release. Research can report tool gaps itself. \
         Preserve exact requirements and literals. Return empty actions if the referent is unclear.\n{}",
        json!({"tasks": known, "message": input.text})
    );
    let schema = json!({
        "type":"object", "additionalProperties":false, "required":["actions"],
        "properties":{"actions":{"type":"array","items":{
            "type":"object","additionalProperties":false,
            "required":["kind","title","text","task","priority","dependencies","key","after","team"],
            "properties":{
                "kind":{"type":"string","enum":["create","revise","prioritize"]},
                "title":{"type":"string"},"text":{"type":"string"},
                "task":{"type":["integer","null"]},"priority":{"type":"boolean"},
                "dependencies":{"type":"array","items":{"type":"integer"}},
                "key":{"type":["string","null"]},
                "after":{"type":"array","items":{"type":"string"}},
                "team":{"type":"string","enum":["development","research"]}
            }
        }}}
    });
    let thread = engine
        .manager_thread(&project.repo, project.manager_thread.as_deref())
        .await?;
    if project.manager_thread.as_deref() != Some(&thread) {
        store
            .update(|state| {
                state.manager_thread = Some(thread.clone());
                Ok(())
            })
            .await?;
    }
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
    let stable = match task.base.clone().or(store.read().await?.stable) {
        Some(sha) => sha,
        None => git(repo, &["rev-parse", "HEAD"])?,
    };
    let base = task
        .deliveries
        .last()
        .filter(|delivery| delivery.dependencies == dependencies)
        .map(|delivery| delivery.sha.clone())
        .unwrap_or_else(|| stable.clone());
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
        base: Some(stable),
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
            state.pin_tools(task.id, &run.dependencies)?;
            let current = state.task_mut(task.id)?;
            current.status = Status::Running;
            current.base.clone_from(&run.base);
            current.run = Some(run.clone());
            Ok(true)
        })
        .await?;
    if !reserved {
        return Ok(());
    }
    let handoff = if task.team == Team::Research {
        format!(
            "If a missing capability requires the development team, save independent findings as a tracked artifact \
         and write {} with four string fields: tool_title, tool_requirements, research_title, \
         research_requirements. Describe the exact needed deliverable and the continuation.",
            handoff_path(task.id, run.revision)
        )
    } else {
        String::new()
    };
    let prompt = format!(
        "Implement this Quarks task in the current worktree. Follow repository instructions. \
         Requirements are in chronological order. Later requirements take precedence where they conflict. \
         Make the smallest change that satisfies the current requirements. Run relevant local checks and \
         summarize results. Do not commit, push, merge, or edit other worktrees. \
         Use this worktree for writable environments and outputs. Use pinned data and tool inputs. {}\n{}",
        handoff,
        json!({"title": task.title, "team": task.team, "requirements": task.requirements,
               "stableCommit": run.base, "dependencyCommits": run.dependencies})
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
    if !active
        && (history.is_empty()
            || history
                .iter()
                .all(|turn| matches!(turn["status"].as_str(), Some("inProgress" | "interrupted"))))
    {
        store
            .update(|state| {
                let task = state.task_mut(id)?;
                task.attempts.push(run.clone());
                task.run = None;
                task.status = Status::Queued;
                task.error = None;
                Ok(())
            })
            .await?;
        return Ok(());
    }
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
    let handoff = if let Some(delivery) = &delivery
        && store.read().await?.task(id)?.team == Team::Research
    {
        read_handoff(run, id, &delivery.sha)
    } else {
        Ok(None)
    };
    store
        .update(|state| {
            let task = state.task(id)?;
            let stale = task.revision != run.revision
                || state.dependencies(task).as_ref() != Some(&run.dependencies);
            let task = state.task_mut(id)?;
            task.status = if stale {
                Status::Queued
            } else if delivery.is_some() && handoff.is_ok() {
                Status::Review
            } else {
                Status::Blocked
            };
            task.error = handoff
                .as_ref()
                .err()
                .map(|error| format!("Invalid research handoff: {error:#}"))
                .or_else(|| {
                    delivery.is_none().then(|| {
                        format!(
                            "Execution {} without a candidate. {summary}",
                            result["status"]
                        )
                    })
                });
            let sha = delivery.as_ref().map(|item| item.sha.clone());
            task.deliveries.extend(delivery);
            task.attempts.push(run.clone());
            task.run = None;
            if !stale && let (Some(sha), Ok(Some(handoff))) = (sha, handoff) {
                state.handoff(id, run.revision, &sha, handoff)?;
            }
            Ok(())
        })
        .await
}

fn handoff_path(id: u64, revision: u64) -> String {
    format!(".quarks/handoffs/T{id}-r{revision}.json")
}

fn read_handoff(run: &Run, id: u64, sha: &str) -> Result<Option<Handoff>> {
    let path = handoff_path(id, run.revision);
    if git(
        &run.worktree,
        &["diff", "--name-only", &run.head, sha, "--", &path],
    )?
    .is_empty()
    {
        return Ok(None);
    }
    let data = git(&run.worktree, &["show", &format!("{sha}:{path}")])?;
    ensure!(data.len() <= 16_384, "Handoff exceeds 16 KiB");
    let handoff: Handoff = serde_json::from_str(&data)?;
    ensure!(
        [
            &handoff.tool_title,
            &handoff.tool_requirements,
            &handoff.research_title,
            &handoff.research_requirements,
        ]
        .iter()
        .all(|text| !text.trim().is_empty()),
        "Handoff fields are required"
    );
    Ok(Some(handoff))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ActionKind;
    use codex_worktree::WorktreeSettings;
    use std::path::PathBuf;
    use tokio::sync::Notify;

    mod novel;
    mod organization;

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
            result = serve(&mut engine, &store, &manager, 6, Lane::Combined) => {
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
            base: None,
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
                        key: None,
                        after: vec![],
                        team: Team::Development,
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
