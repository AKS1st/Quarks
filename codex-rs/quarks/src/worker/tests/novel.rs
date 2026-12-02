use super::*;

fn read(cwd: &Path, title: &str) -> Result<String> {
    Ok(std::fs::read_to_string(cwd.join(format!("{title}.txt")))?)
}

pub(super) fn draft(cwd: &Path, chapter: &str) -> Result<String> {
    let setting = read(cwd, "world")?;
    let clue = read(cwd, &format!("outline-{chapter}"))?;
    let prefix = format!("{setting}{clue}");
    Ok(format!(
        "{prefix}{}",
        "山".repeat(2000 - prefix.chars().count())
    ))
}

pub(super) fn review(cwd: &Path, chapter: usize) -> Result<String> {
    let world = read(cwd, "world")?;
    for number in 1..=chapter {
        let clue = read(cwd, &format!("outline-{number}"))?;
        let body = read(cwd, &format!("draft-{number}"))?;
        ensure!(body.chars().count() == 2000, "字数错误：第{number}章");
        let rest = body
            .strip_prefix(&world)
            .with_context(|| format!("设定冲突：第{number}章"))?;
        let rest = rest
            .strip_prefix(&clue)
            .with_context(|| format!("章纲冲突：第{number}章"))?;
        ensure!(rest.chars().all(|ch| ch == '山'), "新增线索：第{number}章");
    }
    Ok(format!("已审至第{chapter}章，设定为{world}"))
}

#[test]
fn novel_review_detects_stale_setting_and_unplanned_clue() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let cwd = dir.path();
    std::fs::write(cwd.join("world.txt"), "借月")?;
    for chapter in 1..=2 {
        std::fs::write(cwd.join(format!("outline-{chapter}.txt")), "铜铃")?;
        std::fs::write(
            cwd.join(format!("draft-{chapter}.txt")),
            draft(cwd, &chapter.to_string())?,
        )?;
    }
    let original = read(cwd, "draft-1")?;
    for (invalid, expected) in [
        (original.replace("借月", "燃血"), "设定冲突：第1章"),
        (original.replacen("山山", "秘钥", 1), "新增线索：第1章"),
        (format!("{original}山"), "字数错误：第1章"),
    ] {
        std::fs::write(cwd.join("draft-1.txt"), invalid)?;
        assert_eq!(review(cwd, 2).unwrap_err().to_string(), expected);
    }
    Ok(())
}

fn create(state: &mut Project, title: &str, text: &str, dependencies: Vec<u64>) -> Result<()> {
    let input = Input {
        id: title.into(),
        text: text.into(),
        task: None,
        candidate: None,
    };
    state.submit(input.clone())?;
    state.apply(
        &input,
        vec![Action {
            kind: ActionKind::Create,
            task: None,
            title: title.into(),
            text: text.into(),
            priority: false,
            dependencies,
            key: None,
            after: vec![],
            team: Team::Development,
        }],
    )
}

async fn approve(store: &Store, id: u64, revision: u64) -> Result<String> {
    let ready = wait_task(store, id, Status::Review, revision).await?;
    let sha = ready
        .deliveries
        .last()
        .context("Expected candidate")?
        .sha
        .clone();
    store.update(|s| s.accept(id, revision, &sha)).await?;
    Ok(sha)
}

async fn change(store: &Store, id: u64, text: &str) -> Result<()> {
    store
        .update(|s| {
            s.submit(Input {
                id: format!("change-{id}"),
                text: text.into(),
                task: Some(id),
                candidate: None,
            })
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn novel_replans_five_chapters_across_two_live_edits() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo)?;
    git(&repo, &["init", "-q"])?;
    git(&repo, &["commit", "--allow-empty", "-m", "Base"])?;
    let manager = WorktreeManager::new(WorktreeSettings::for_cli(temp.path(), None)?);
    let store = Store::open(&temp.path().join("state"), &repo).await?;
    store
        .update(|s| {
            create(s, "world", "燃血", vec![])?;
            let mut outlines = vec![1];
            for chapter in 1..=5 {
                let outline = 3 * chapter - 1;
                create(s, &format!("outline-{chapter}"), "铜铃", outlines.clone())?;
                outlines.push(outline);
                let mut deps = vec![1, outline];
                if chapter > 1 {
                    deps.push(outline - 1); // Previous chapter's continuity review
                }
                create(s, &format!("draft-{chapter}"), "依章纲写两千字", deps)?;
                create(
                    s,
                    &format!("review-{chapter}"),
                    "审设定和线索",
                    vec![outline + 1],
                )?;
            }
            Ok(())
        })
        .await?;
    let release = Notify::new();
    let mut engine = Fixture {
        release: &release,
        pause_once: vec!["draft-1".into(), "draft-3".into()],
        cwd: PathBuf::new(),
        request: Value::Null,
        sequence: 0,
    };
    let scenario = async {
        let world1 = approve(&store, 1, 1).await?;
        approve(&store, 2, 1).await?;
        wait_task(&store, 3, Status::Running, 1).await?;
        change(&store, 2, "玉简").await?;
        let s = store.read().await?;
        assert!(s.dependencies(s.task(6)?).is_none());
        assert!(s.task(6)?.attempts.is_empty() && s.task(6)?.run.is_none());
        release.notify_one();
        approve(&store, 2, 2).await?;
        let first = approve(&store, 3, 1).await?;
        let s = store.read().await?;
        let obsolete = &s.task(3)?.deliveries[0].sha;
        assert_ne!(obsolete, &first);
        assert!(store.update(|s| s.accept(3, 1, obsolete)).await.is_err());
        for id in 4..=8 {
            approve(&store, id, 1).await?;
        }
        wait_task(&store, 9, Status::Running, 1).await?;
        change(&store, 1, "借月").await?;
        let s = store.read().await?;
        for id in [3, 4, 6, 7] {
            assert!(!s.current(s.task(id)?));
        }
        assert!(store.update(|s| s.accept(1, 1, &world1)).await.is_err());
        release.notify_one();
        approve(&store, 1, 2).await?;
        for id in 2..=16 {
            approve(&store, id, if id == 2 { 2 } else { 1 }).await?;
        }
        let s = store.read().await?;
        assert!(
            s.tasks
                .iter()
                .all(|t| t.status == Status::Accepted && s.current(t))
        );
        assert_eq!(s.task(9)?.attempts.len(), 2);
        for id in [12, 15] {
            assert_eq!(s.task(id)?.attempts.len(), 1);
        }
        let final_delivery = s.task(16)?.deliveries.last().context("Final review")?;
        assert_eq!(
            review(&final_delivery.worktree, 5)?,
            "已审至第5章，设定为借月"
        );
        assert!(read(&final_delivery.worktree, "draft-1")?.starts_with("借月玉简"));
        assert!(git(&repo, &["status", "--short"])?.is_empty());
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(180), scenario) => result??,
        result = serve(&mut engine, &store, &manager, 48, Lane::Combined) => {
            result?;
            anyhow::bail!("Scheduler stopped before final review");
        },
    }
    Ok(())
}
