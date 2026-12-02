mod engine;
mod mobile;
mod project;
mod worker;

use std::fs::OpenOptions;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use codex_arg0::arg0_dispatch_or_else;
use codex_worktree::WorktreeManager;
use uuid::Uuid;

use crate::engine::{DEFAULT_MODEL, Engine};
use crate::project::{Input, Status, Store, Team};
use crate::worker::{Lane, git};

#[derive(Parser)]
#[command(name = "quarks", about = "Quarks project inbox and scheduler", version)]
struct Cli {
    /// Git project. Defaults to the current working directory.
    #[arg(long, global = true, default_value = ".")]
    repo: PathBuf,
    /// Project state directory. Defaults to quarks under the Git directory.
    #[arg(long, global = true)]
    state: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Run the project scheduler and embedded execution engine.
    Serve {
        #[arg(long, default_value_t = 24)]
        max_turns: u64,
        /// Optional engine configuration and credentials directory.
        #[arg(long)]
        engine_home: Option<PathBuf>,
        /// Enable ChatGPT remote control using a dedicated engine home.
        #[arg(long, requires = "engine_home")]
        mobile: bool,
        /// Separate directory for candidate worktrees.
        #[arg(long)]
        worktree_root: Option<PathBuf>,
        /// Baseline commit for team execution, pinned on first start (defaults to HEAD).
        #[arg(long)]
        stable_ref: Option<String>,
        /// Persistently enable or disable independent agent review and bounded rework.
        #[arg(long)]
        auto_review: Option<bool>,
        /// Windows sandbox implementation for this launch.
        #[arg(long, value_parser = ["elevated", "unelevated", "mxc"])]
        windows_sandbox: Option<String>,
        /// Luna model advertised by the effective model provider.
        #[arg(long, default_value = DEFAULT_MODEL, value_parser = ["gpt-6-luna", "gpt-5.6-luna"])]
        model: String,
    },
    /// Generate a short-lived manual pairing code for the running mobile host.
    Pair,
    /// Save an instruction or feedback in the project inbox.
    Submit {
        text: String,
        #[arg(long)]
        id: Option<String>,
        #[arg(long, value_parser = parse_task)]
        task: Option<u64>,
        #[arg(long, requires = "task")]
        candidate: Option<String>,
    },
    /// List saved inputs, tasks and candidates.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Accept the current candidate at a given task revision.
    Accept {
        #[arg(value_parser = parse_task)]
        task: u64,
        revision: u64,
        candidate: String,
    },
    /// Set an accepted development commit as the baseline for future tasks.
    Promote {
        #[arg(value_parser = parse_task)]
        task: u64,
        candidate: String,
    },
    /// Requeue a blocked task or message.
    Retry {
        #[arg(value_parser = parse_task, long, conflicts_with = "input")]
        task: Option<u64>,
        #[arg(long, required_unless_present = "task")]
        input: Option<String>,
    },
}

fn parse_task(value: &str) -> Result<u64> {
    Ok(value.strip_prefix('T').unwrap_or(value).parse()?)
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(windows)]
    {
        let mut control_break = tokio::signal::windows::ctrl_break()?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = control_break.recv() => {}
        }
    }
    #[cfg(not(windows))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn main() -> Result<()> {
    arg0_dispatch_or_else(|paths| async move {
        let cli = Cli::parse();
        let repo = PathBuf::from(git(&cli.repo, &["rev-parse", "--show-toplevel"])?);
        let directory = match cli.state {
            Some(path) => std::path::absolute(path)?,
            None => PathBuf::from(git(&repo, &["rev-parse", "--absolute-git-dir"])?).join("quarks"),
        };
        let store = Store::open(&directory, &repo).await?;
        match cli.command {
            Action::Serve {
                max_turns,
                engine_home,
                mobile,
                worktree_root,
                stable_ref,
                auto_review,
                windows_sandbox,
                model,
            } => {
                ensure!(max_turns > 0, "Model turn budget must be positive");
                let lock = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(directory.join("native-service.lock"))?;
                lock.try_lock()
                    .context("Another Quarks service may hold this project")?;
                let requested = stable_ref
                    .map(|reference| {
                        git(
                            &repo,
                            &[
                                "rev-parse",
                                "--verify",
                                "--end-of-options",
                                &format!("{reference}^{{commit}}"),
                            ],
                        )
                    })
                    .transpose()?;
                store
                    .update(|project| {
                        if let Some(pinned) = &project.stable {
                            ensure!(
                                requested.as_ref().is_none_or(|sha| sha == pinned),
                                "Project baseline is already pinned to {pinned}"
                            );
                        } else {
                            project.stable = Some(match requested {
                                Some(sha) => sha,
                                None => git(&repo, &["rev-parse", "HEAD"])?,
                            });
                        }
                        if let Some(enabled) = auto_review {
                            project.auto_review = enabled;
                        }
                        for message in &mut project.messages {
                            if message.status == Status::Running {
                                message.status = Status::Queued;
                            }
                        }
                        for task in &mut project.tasks {
                            task.reviews.retain(|review| review.verdict.is_some());
                        }
                        Ok(())
                    })
                    .await?;
                let mut engine =
                    Engine::start(paths, &repo, engine_home, windows_sandbox, model, mobile)
                        .await?;
                let mobile_thread = engine.prepare_mobile(&store, &repo).await?;
                let mut settings = engine.worktrees.settings().clone();
                if let Some(root) = worktree_root {
                    settings.root = std::path::absolute(root)?;
                }
                let worktrees = WorktreeManager::new(settings);
                let (events, _) = tokio::sync::broadcast::channel(256);
                let mut routing = engine.execution(events.subscribe());
                let mut development = engine.execution(events.subscribe());
                let mut research = engine.execution(events.subscribe());
                println!("Quarks running for {}", repo.display());
                let outcome = tokio::select! {
                    result = engine.forward_events(&events, &store, mobile_thread.as_deref()) => result,
                    result = worker::serve(&mut routing, &store, &worktrees, max_turns, Lane::Manager) => result,
                    result = worker::serve(&mut development, &store, &worktrees, max_turns, Lane::Team(Team::Development)) => result,
                    result = worker::serve(&mut research, &store, &worktrees, max_turns, Lane::Team(Team::Research)) => result,
                    signal = shutdown_signal() => signal.context("Listen for shutdown"),
                };
                let shutdown = engine.shutdown().await;
                outcome.and(shutdown)?;
            }
            Action::Pair => {
                let pairing = mobile::pair(&store).await?;
                println!(
                    "{}",
                    pairing
                        .manual_pairing_code
                        .context("Manual code not issued")?
                );
                println!("Expires at Unix time {}", pairing.expires_at);
            }
            Action::Submit {
                text,
                id,
                task,
                candidate,
            } => {
                let input = Input {
                    id: id.unwrap_or_else(|| Uuid::new_v4().to_string()),
                    text,
                    task,
                    candidate,
                };
                let entry = store.update(|project| project.submit(input)).await?;
                println!("{}", serde_json::to_string_pretty(&entry)?);
            }
            Action::Status { json } => {
                let project = store.read().await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&project)?);
                    return Ok(());
                }
                println!("Model turns reserved: {}", project.turns);
                if let Some(sha) = &project.stable {
                    println!("Stable baseline: {sha}");
                }
                for entry in &project.messages {
                    if entry.status != Status::Accepted {
                        println!(
                            "Input {} · {:?} · {}",
                            entry.input.id, entry.status, entry.input.text
                        );
                        if let Some(error) = &entry.error {
                            println!("  {error}");
                        }
                    }
                }
                for task in &project.tasks {
                    println!(
                        "T{} · {:?} · {:?} · {} (revision {})",
                        task.id, task.team, task.status, task.title, task.revision
                    );
                    if task.status == Status::Queued && project.dependencies(task).is_none() {
                        println!(
                            "  Waiting for accepted dependencies: {:?}",
                            task.dependencies
                        );
                    }
                    if let Some(candidate) = task.deliveries.last() {
                        println!(
                            "  Candidate {} (revision {})",
                            candidate.sha, candidate.revision
                        );
                        println!("  Worktree: {}", candidate.worktree.display());
                        if !candidate.summary.is_empty() {
                            println!("  {}", candidate.summary);
                        }
                    }
                    if let Some(error) = &task.error {
                        println!("  {error}");
                    }
                }
            }
            Action::Accept {
                task,
                revision,
                candidate,
            } => {
                store
                    .update(|project| project.accept(task, revision, &candidate))
                    .await?;
                println!("Accepted T{task} revision {revision}: {candidate}");
            }
            Action::Promote { task, candidate } => {
                store
                    .update(|project| project.promote(task, &candidate))
                    .await?;
                println!("Stable baseline: {candidate}");
            }
            Action::Retry { task, input } => {
                store
                    .update(|project| {
                        if let Some(id) = task {
                            let task = project.task_mut(id)?;
                            ensure!(
                                task.status == Status::Blocked && task.run.is_none(),
                                "Task has no settled blocked run to retry"
                            );
                            task.status = Status::Queued;
                            task.error = None;
                        } else if let Some(id) = input {
                            let message = project.message_mut(&id)?;
                            ensure!(message.status == Status::Blocked, "Input is not blocked");
                            message.status = Status::Queued;
                            message.error = None;
                        }
                        Ok(())
                    })
                    .await?;
                println!("Requeued");
            }
        }
        Ok(())
    })
}
