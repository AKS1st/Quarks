use super::*;

struct OrganizationEngine<'a> {
    release_tool: &'a Notify,
    release_fix: &'a Notify,
    release_experiment: &'a Notify,
    namespace: &'static str,
    sequence: usize,
    cwd: PathBuf,
    request: Value,
}

impl Execution for OrganizationEngine<'_> {
    async fn thread(&mut self, cwd: &Path, _routing: bool) -> Result<String> {
        self.cwd = cwd.to_path_buf();
        self.sequence += 1;
        Ok(format!("{}-{}", self.namespace, self.sequence))
    }

    async fn dispatch(
        &mut self,
        _thread: &str,
        prompt: String,
        _schema: Option<Value>,
    ) -> Result<String> {
        self.request = serde_json::from_str(prompt.split_once('\n').context("Fixture prompt")?.1)?;
        Ok(format!("turn-{}", self.sequence))
    }

    async fn history(&mut self, _thread: &str) -> Result<(bool, Vec<Value>)> {
        anyhow::bail!("Unexpected team recovery")
    }

    async fn wait(&mut self, _thread: &str, _turn: &str) -> Result<(Value, String)> {
        let completed = json!({"status": "completed"});
        if let Some(message) = self.request["message"].as_str() {
            return Ok((
                completed,
                json!({"actions":[{
                    "kind":"create", "title":message, "text":message, "task":null,
                    "priority":false, "dependencies":[], "team":"research"
                }]})
                .to_string(),
            ));
        }
        let title = self.request["title"].as_str().context("Task title")?;
        let tool = self.cwd.join("lag-tool.txt");
        if self.request["candidate"].is_string() {
            let verdict = if title == "滞后分析工具" && std::fs::read_to_string(tool)? != "v1.1"
            {
                "changes"
            } else {
                "pass"
            };
            return Ok((
                completed,
                json!({"verdict":verdict,"evidence":"Checked candidate fixture"}).to_string(),
            ));
        }
        assert_eq!(
            std::fs::read_to_string(self.cwd.join("data.csv"))?,
            "snapshot 1"
        );
        match title {
            "研究 BTC 信息传播时差" => {
                std::fs::write(self.cwd.join("baseline.txt"), "v1.0 snapshot 1")?;
                let manifest = self.cwd.join(handoff_path(1, 1));
                std::fs::create_dir_all(manifest.parent().context("Manifest directory")?)?;
                std::fs::write(manifest, json!({
                    "tool_title":"滞后分析工具", "tool_requirements":"Implement lag analysis",
                    "research_title":"计算跨币种时差", "research_requirements":"Run with the accepted lag tool"
                }).to_string())?;
            }
            "滞后分析工具" => {
                if self.request["requirements"]
                    .as_array()
                    .context("Requirements")?
                    .len()
                    == 1
                {
                    self.release_tool.notified().await;
                    std::fs::write(tool, "broken")?;
                } else {
                    self.release_fix.notified().await;
                    std::fs::write(tool, "v1.1")?;
                }
            }
            "研究 S 型非线性因子" => {
                assert!(!tool.exists());
                self.release_experiment.notified().await;
                assert!(!tool.exists());
                std::fs::write(self.cwd.join("curve.txt"), "v1.0 snapshot 1")?;
            }
            "计算跨币种时差" => {
                assert_eq!(std::fs::read_to_string(tool)?, "v1.1");
                assert_eq!(
                    std::fs::read_to_string(self.cwd.join("baseline.txt"))?,
                    "v1.0 snapshot 1"
                );
                std::fs::write(self.cwd.join("lag.txt"), "v1.1 snapshot 1")?;
            }
            _ => anyhow::bail!("Unexpected task {title}"),
        }
        Ok((completed, "Done".to_owned()))
    }
}

#[tokio::test]
async fn organization_routes_in_parallel_and_releases_a_verified_tool() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo)?;
    git(&repo, &["init", "-q"])?;
    std::fs::write(repo.join("data.csv"), "snapshot 1")?;
    git(&repo, &["add", "data.csv"])?;
    git(&repo, &["commit", "-m", "v1.0"])?;
    let baseline = git(&repo, &["rev-parse", "HEAD"])?;
    let manager = WorktreeManager::new(WorktreeSettings::for_cli(temp.path(), None)?);
    let directory = temp.path().join("state");
    let store = Store::open(&directory, &repo).await?;
    store
        .update(|project| {
            project.stable = Some(baseline.clone());
            project.auto_review = true;
            Ok(())
        })
        .await?;
    let release_tool = Notify::new();
    let release_fix = Notify::new();
    let release_experiment = Notify::new();
    let engine = |namespace| OrganizationEngine {
        release_tool: &release_tool,
        release_fix: &release_fix,
        release_experiment: &release_experiment,
        namespace,
        sequence: 0,
        cwd: PathBuf::new(),
        request: Value::Null,
    };
    let submit = |id: &str, text: &str| Input {
        id: id.to_owned(),
        text: text.to_owned(),
        task: None,
        candidate: None,
    };
    let mut dev = engine("dev");
    let mut research = engine("research");
    let scenario = async {
        let mut initial_manager = engine("manager-a");
        let dev_run = tokio::select! {
            result = async {
                store.update(|state| state.submit(submit("btc", "研究 BTC 信息传播时差"))).await?;
                wait_task(&store, 2, Status::Running, 1).await
            } => result?,
            result = serve(&mut initial_manager, &store, &manager, 24, Lane::Manager) => {
                result?;
                anyhow::bail!("Initial Manager stopped early");
            }
        };
        let reopened = Store::open(&directory, &repo).await?;
        let mut resumed_manager = engine("manager-b");
        let validate = async {
            reopened
                .update(|s| s.submit(submit("curve", "研究 S 型非线性因子")))
                .await?;
            let experiment = wait_task(&reopened, 4, Status::Running, 1)
                .await?
                .run
                .context("Research run")?;
            let state = reopened.read().await?;
            let dev = state
                .task(2)?
                .run
                .as_ref()
                .context("Development still runs")?;
            assert_eq!(
                dev.thread,
                dev_run.run.context("Original developer run")?.thread
            );
            assert_ne!(dev.worktree, experiment.worktree);
            assert_eq!(experiment.base.as_ref(), Some(&baseline));
            assert!(state.dependencies(state.task(3)?).is_none());

            release_tool.notify_one();
            let fixing = wait_task(&reopened, 2, Status::Running, 2).await?;
            assert_eq!(fixing.reviews[0].verdict.as_deref(), Some("changes"));
            let state = reopened.read().await?;
            assert!(state.dependencies(state.task(3)?).is_none());
            assert_eq!(
                state
                    .task(4)?
                    .run
                    .as_ref()
                    .context("Independent study still runs")?
                    .thread,
                experiment.thread
            );
            release_fix.notify_one();
            let tool = wait_task(&reopened, 2, Status::Accepted, 2).await?;
            let state = reopened.read().await?;
            assert_eq!(tool.reviews[0].verdict.as_deref(), Some("changes"));
            assert_eq!(tool.reviews[1].verdict.as_deref(), Some("pass"));
            let accepted = &tool.deliveries[1].sha;
            let still_running = state.task(4)?.run.as_ref().context("Research still runs")?;
            assert_eq!(still_running.thread, experiment.thread);
            assert_eq!(still_running.base, experiment.base);
            assert_eq!(still_running.worktree, experiment.worktree);

            let original = state
                .task(1)?
                .deliveries
                .last()
                .context("Baseline candidate")?;
            let run = state
                .dependencies(state.task(3)?)
                .context("Tool release unlocked continuation")?;
            assert_eq!(run, vec![(1, original.sha.clone()), (2, accepted.clone())]);
            reopened.update(|s| s.promote(2, accepted)).await?;
            release_experiment.notify_one();
            let resumed = wait_task(&reopened, 3, Status::Accepted, 1).await?;
            let independent = wait_task(&reopened, 4, Status::Accepted, 1).await?;
            assert_eq!(resumed.attempts.len(), 1);
            assert_eq!(resumed.attempts[0].dependencies, run);
            assert_eq!(resumed.attempts[0].base.as_ref(), Some(&baseline));
            assert_eq!(independent.attempts.len(), 1);
            assert_eq!(independent.attempts[0].base, Some(baseline.clone()));
            assert_eq!(git(&repo, &["status", "--short"])?, "");
            let state = reopened.read().await?;
            assert_eq!(state.tasks.len(), 4);
            let source = &state.task(1)?.deliveries[0].sha;
            reopened
                .update(|s| {
                    s.handoff(
                        1,
                        1,
                        source,
                        Handoff {
                            tool_title: "滞后分析工具".into(),
                            tool_requirements: "Implement lag analysis".into(),
                            research_title: "计算跨币种时差".into(),
                            research_requirements: "Run with the accepted lag tool".into(),
                        },
                    )
                })
                .await?;
            assert_eq!(reopened.read().await?.tasks.len(), 4);
            assert_eq!(resumed.tool_releases, vec![(2, accepted.clone())]);
            reopened
                .update(|s| {
                    s.submit(Input {
                        id: "next-tool-version".into(),
                        text: "Add a separate feature".into(),
                        task: Some(2),
                        candidate: Some(accepted.clone()),
                    })?;
                    assert!(s.current(s.task(3)?));
                    assert!(s.current(s.task(4)?));
                    Ok(())
                })
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            result = validate => result,
            result = serve(&mut resumed_manager, &reopened, &manager, 24, Lane::Manager) => {
                result?;
                anyhow::bail!("Resumed Manager stopped early");
            }
        }
    };
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(150), scenario) => result??,
        result = serve(&mut dev, &store, &manager, 24, Lane::Team(Team::Development)) => result?,
        result = serve(&mut research, &store, &manager, 24, Lane::Team(Team::Research)) => result?,
    }
    Ok(())
}
