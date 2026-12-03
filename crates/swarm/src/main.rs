mod board;
mod dispatch;
mod managed;
mod runs;
mod worker;
mod worktree;

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde::Serialize;
use uuid::Uuid;

use crate::board::{Board, Task, validate_slug};
use crate::dispatch::{Observation, Submission};
use crate::runs::{Outcome, Run, Runs, TaskRuns};
use crate::worker::Worker;

const MAX_JOBS: usize = 8;
const MAX_PROMPT_BYTES: usize = 96 * 1024;

#[derive(Parser)]
#[command(version, about = "Experimental task board and local agent dispatch")]
struct Cli {
  #[arg(long, global = true, default_value = ".swarm")]
  workspace: PathBuf,
  /// Private run history directory outside the shared board and Git checkouts.
  #[arg(long, global = true, env = "TOKN_SWARM_STATE_DIR")]
  state_dir: Option<PathBuf>,
  /// Tokn session executable or a command name on PATH.
  #[arg(long, global = true, env = "TOKN_SWARM_SESSION_BIN", default_value = "tokn-session")]
  tokn_session: PathBuf,
  /// Override the Grok launcher passed through to Tokn's --executor option.
  #[arg(long, global = true, env = "TOKN_SWARM_GROK_EXECUTOR")]
  grok_executor: Option<String>,
  #[arg(long, global = true)]
  json: bool,
  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand)]
enum Command {
  /// Initialize a shareable workspace with a project brief.
  Init {
    #[arg(long)]
    brief: String,
  },
  /// Add a task to the shared board.
  Add {
    task: String,
    #[arg(long)]
    assignee: String,
    #[arg(long)]
    prompt: String,
  },
  /// Transfer a task and leave a shared handoff note.
  Handoff {
    task: String,
    #[arg(long = "as")]
    actor: String,
    #[arg(long)]
    to: String,
    #[arg(long)]
    note: String,
  },
  /// Close a task and share a completion note with teammates.
  Complete {
    task: String,
    #[arg(long = "as")]
    actor: String,
    #[arg(long)]
    note: String,
  },
  /// Show the shared task board.
  Status,
  /// Preview the repository, checkout, and base before dispatching a worker.
  Target {
    #[arg(long)]
    cwd: PathBuf,
    #[arg(long)]
    base: String,
  },
  /// Dispatch a task through the local Tokn daemon.
  Dispatch {
    task: String,
    #[arg(long = "as")]
    actor: String,
    #[arg(long, value_parser = ["pi", "opencode", "grok", "codex", "zcode", "qoder", "dsh"])]
    source: String,
    #[arg(long)]
    cwd: PathBuf,
    #[arg(long)]
    base: String,
    /// Require the worktree to still be at the inspected commit.
    #[arg(long)]
    expect_head: Option<String>,
    /// Create or replay a particular dispatch. The default reuses the task's latest managed request.
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Reconnect to a dispatched job and inspect its receipt, session, and current worktree.
  Job {
    task: String,
    #[arg(long = "as")]
    actor: String,
    #[arg(long)]
    request_id: Option<Uuid>,
  },
  /// Start a new Grok session for each selected task, in parallel.
  Run {
    #[arg(long = "as")]
    actor: String,
    /// A task ID and its working directory. Pass this option once per task.
    #[arg(long = "job", required = true, value_name = "TASK=DIR", value_parser = parse_job)]
    jobs: Vec<Job>,
  },
  /// Send a follow-up in the native session from your most recent attempt if it completed.
  Continue {
    #[arg(long = "as")]
    actor: String,
    task: String,
    #[arg(long)]
    prompt: String,
  },
  /// Inspect a teammate's local attempts and native session IDs.
  Runs {
    #[arg(long = "as")]
    actor: String,
  },
}

#[derive(Clone)]
struct Job {
  task: String,
  cwd: PathBuf,
}

fn parse_job(value: &str) -> Result<Job, String> {
  let (task, directory) = value.split_once('=').ok_or_else(|| "expected TASK=DIR".to_owned())?;
  validate_slug(task).map_err(|error| error.to_string())?;
  if directory.is_empty() {
    return Err("working directory must be supplied".into());
  }
  Ok(Job {
    task: task.to_owned(),
    cwd: directory.into(),
  })
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
  let Cli {
    workspace,
    state_dir,
    tokn_session,
    grok_executor,
    json,
    command,
  } = Cli::parse();
  if let Command::Init { brief } = command {
    let board = Board::init(&workspace, &brief)?;
    return if json {
      print_json(&board.project_id())
    } else {
      print_line(format_args!("Initialized {}", workspace.display()))
    };
  }
  if let Command::Target { cwd, base } = command {
    let target = worktree::inspect(&cwd, &base)?;
    return if json {
      print_json(&target)
    } else {
      print_line(format_args!("{}", target_text(&target)))
    };
  }

  let workspace = workspace
    .canonicalize()
    .context("cannot open workspace, run tokn-swarm init first")?;
  let board = Board::open(&workspace)?;
  let worker = Worker {
    tokn_session,
    grok_executor,
  };
  let local_runs = |actor: &str| {
    let state_dir = state_dir
      .clone()
      .or_else(|| dirs::home_dir().map(|home| home.join(".tokn/swarm")))
      .context("set --state-dir when your home directory is unavailable")?;
    Runs::open(&state_dir, board.project_id(), &workspace, actor)
  };

  match command {
    Command::Init { .. } | Command::Target { .. } => unreachable!(),
    Command::Add { task, assignee, prompt } => print_task(&board.add_task(&task, &assignee, &prompt)?, json),
    Command::Handoff { task, actor, to, note } => print_task(&board.handoff(&task, &actor, &to, &note)?, json),
    Command::Complete { task, actor, note } => print_task(&board.complete(&task, &actor, &note)?, json),
    Command::Status => {
      let tasks = board.tasks()?;
      if json {
        print_json(&tasks)
      } else {
        if tasks.is_empty() {
          print_line(format_args!("No tasks yet"))?;
        }
        for task in tasks {
          print_task(&task, false)?;
        }
        Ok(())
      }
    }
    Command::Runs { actor } => print_runs(&local_runs(&actor)?.list()?, json),
    Command::Dispatch {
      task,
      actor,
      source,
      cwd,
      base,
      expect_head,
      request_id,
    } => {
      let target = worktree::inspect(&cwd, &base)?;
      ensure!(
        expect_head.is_none_or(|expected| expected == target.head),
        "worktree HEAD changed since preview"
      );
      let runs = local_runs(&actor)?;
      let history = runs.lock(&task)?;
      let task = assigned_task(&board, &task, &actor)?;
      let prompt = compose_prompt(&board.brief()?, &task, None)?;
      let request_id = match request_id {
        Some(id) => id,
        None => runs
          .managed(&task.id, None)?
          .and_then(|run| run.managed.map(|managed| managed.request_id))
          .unwrap_or_else(Uuid::new_v4),
      };
      if !json {
        writeln!(
          io::stderr().lock(),
          "Task {}  {}  request {request_id}\n{}",
          task.id,
          source,
          target_text(&target)
        )?;
      }
      let submission = Submission {
        task: &task.id,
        request_id,
        provider: &source,
        target,
        prompt: &prompt,
      };
      let run = dispatch::submit(&worker.tokn_session, &history, submission).await?;
      print_runs(std::slice::from_ref(&run), json)
    }
    Command::Job {
      task,
      actor,
      request_id,
    } => {
      let record = local_runs(&actor)?
        .managed(&task, request_id)?
        .context("no locally recorded managed dispatch for this task")?;
      let job = dispatch::observe(&worker.tokn_session, record).await?;
      print_job(&job, json)
    }
    Command::Run { actor, jobs } => {
      let runs = local_runs(&actor)?;
      let outcomes = run_batch(&board, &runs, &worker, &actor, jobs)?;
      print_runs(&outcomes, json)?;
      ensure!(
        outcomes.iter().all(|record| record.outcome == Outcome::Completed),
        "one or more Grok turns did not complete"
      );
      Ok(())
    }
    Command::Continue { actor, task, prompt } => {
      validate_slug(&actor)?;
      ensure!(!prompt.trim().is_empty(), "follow-up prompt must have text");
      let runs = local_runs(&actor)?;
      let history = runs.lock(&task)?;
      let task = assigned_task(&board, &task, &actor)?;
      let previous = history
        .latest()?
        .filter(|record| record.outcome == Outcome::Completed && record.managed.is_none())
        .context("the latest local attempt must be completed to continue")?;
      let session = previous
        .session_id
        .as_deref()
        .context("the completed attempt has no native Grok session ID")?;
      ensure!(
        checked_directory(&previous.cwd)? == previous.cwd,
        "the saved working directory moved"
      );
      let prompt = compose_prompt(&board.brief()?, &task, Some(&prompt))?;
      let outcome = run_turn(
        &worker,
        &history,
        &task.id,
        previous.cwd.clone(),
        Some(&previous),
        Some(session),
        &prompt,
      )?;
      print_runs(std::slice::from_ref(&outcome), json)?;
      ensure!(
        outcome.outcome == Outcome::Completed,
        "the Grok follow-up did not complete"
      );
      Ok(())
    }
  }
}

fn run_batch(board: &Board, runs: &Runs, worker: &Worker, actor: &str, mut jobs: Vec<Job>) -> Result<Vec<Run>> {
  ensure!(jobs.len() <= MAX_JOBS, "select at most {MAX_JOBS} tasks per batch");
  let mut task_ids = HashSet::new();
  let mut directories = Vec::new();
  for job in &mut jobs {
    ensure!(task_ids.insert(job.task.clone()), "duplicate task {}", job.task);
    job.cwd = checked_directory(&job.cwd)?;
    ensure!(
      directories
        .iter()
        .all(|other: &PathBuf| !other.starts_with(&job.cwd) && !job.cwd.starts_with(other)),
      "parallel jobs require separate, non-overlapping working directories"
    );
    directories.push(job.cwd.clone());
  }

  let brief = board.brief()?;
  let mut prepared = Vec::new();
  for job in jobs {
    let history = runs.lock(&job.task)?;
    let task = assigned_task(board, &job.task, actor)?;
    let previous = history.latest()?;
    let prompt = compose_prompt(&brief, &task, None)?;
    prepared.push((job, history, previous, prompt));
  }

  thread::scope(|scope| {
    let handles: Vec<_> = prepared
      .into_iter()
      .map(|(job, history, previous, prompt)| {
        scope.spawn(move || run_turn(worker, &history, &job.task, job.cwd, previous.as_ref(), None, &prompt))
      })
      .collect();
    let results: Vec<_> = handles
      .into_iter()
      .map(|handle| {
        handle
          .join()
          .map_err(|_| anyhow::anyhow!("worker thread failed"))
          .and_then(|result| result)
      })
      .collect();
    results.into_iter().collect()
  })
}

fn run_turn(
  worker: &Worker,
  history: &TaskRuns,
  task: &str,
  cwd: PathBuf,
  previous: Option<&Run>,
  session: Option<&str>,
  prompt: &str,
) -> Result<Run> {
  let mut record = history.begin(task, cwd, previous, session)?;
  let directory = record.cwd.clone();
  let result = worker.turn(&directory, session, prompt, |id| {
    record.session_id = Some(id.to_owned());
    history.save(&record)
  });
  match result {
    Ok(response) => {
      ensure!(
        record.session_id.is_some(),
        "Grok completed with no recorded session ID"
      );
      record.outcome = Outcome::Completed;
      record.response = Some(response);
    }
    Err(error) => {
      record.outcome = Outcome::Failed;
      record.error = Some(format!("{error:#}"));
    }
  }
  history.save(&record)?;
  Ok(record)
}

fn checked_directory(path: &Path) -> Result<PathBuf> {
  let canonical = path
    .canonicalize()
    .with_context(|| format!("cannot open working directory {}", path.display()))?;
  ensure!(canonical.is_dir(), "{} is not a working directory", canonical.display());
  Ok(canonical)
}

fn assigned_task(board: &Board, id: &str, actor: &str) -> Result<Task> {
  let task = board.task(id)?;
  ensure!(task.assignee == actor, "task {id} is assigned to {}", task.assignee);
  ensure!(task.completion.is_none(), "task {id} is already complete");
  Ok(task)
}

fn compose_prompt(brief: &str, task: &Task, follow_up: Option<&str>) -> Result<String> {
  let mut prompt = format!(
    "Project brief\n{brief}\n\nTask {} for {}\n{}",
    task.id, task.assignee, task.prompt
  );
  for handoff in &task.handoffs {
    prompt.push_str(&format!(
      "\n\nHandoff from {} to {}\n{}",
      handoff.from, handoff.to, handoff.note
    ));
  }
  if let Some(follow_up) = follow_up {
    ensure!(!follow_up.contains('\0'), "follow-up prompt contains a NUL character");
    prompt.push_str("\n\nFollow-up\n");
    prompt.push_str(follow_up);
  }
  if prompt.len() > MAX_PROMPT_BYTES {
    bail!("combined brief, task, handoffs and follow-up exceed {MAX_PROMPT_BYTES} bytes");
  }
  Ok(prompt)
}

fn print_task(task: &Task, json: bool) -> Result<()> {
  if json {
    return print_json(task);
  }
  print_line(format_args!(
    "{}  {}\n{}",
    task.id,
    task.assignee,
    terminal_text(&task.prompt)
  ))?;
  for handoff in &task.handoffs {
    print_line(format_args!(
      "  {} → {}  {}",
      handoff.from,
      handoff.to,
      terminal_text(&handoff.note)
    ))?;
  }
  if let Some(completion) = &task.completion {
    print_line(format_args!(
      "  Completed by {}  {}",
      completion.by,
      terminal_text(&completion.note)
    ))?;
  }
  Ok(())
}

fn print_runs(runs: &[Run], json: bool) -> Result<()> {
  if json {
    return print_json(runs);
  }
  if runs.is_empty() {
    return print_line(format_args!("No local attempts yet"));
  }
  for run in runs {
    let session = run.session_id.as_deref().map(terminal_text).unwrap_or_default();
    print_line(format_args!(
      "{} #{}  {:?}  {}",
      run.task_id, run.attempt, run.outcome, session
    ))?;
    if let Some(binding) = &run.managed {
      print_line(format_args!("  {}  request {}", binding.provider, binding.request_id))?;
      if let Some(receipt) = &binding.receipt {
        print_line(format_args!("  Daemon receipt {:?}", receipt.status))?;
      }
    }
    if let Some(detail) = run.response.as_deref().or(run.error.as_deref()) {
      print_line(format_args!("{}", terminal_text(detail)))?;
    }
  }
  Ok(())
}

fn print_job(job: &Observation, json: bool) -> Result<()> {
  if json {
    return print_json(job);
  }
  print_runs(std::slice::from_ref(&job.run), false)?;
  if let Some(receipt) = &job.receipt {
    print_line(format_args!(
      "Daemon now  {:?}  native ID {}",
      receipt.status,
      receipt.session_id.as_deref().unwrap_or("pending")
    ))?;
    if let Some(detail) = receipt.last_turn_error.as_ref().or(receipt.message.as_ref()) {
      print_line(format_args!("{}", terminal_text(detail)))?;
    }
  } else if let Some(error) = &job.daemon_error {
    print_line(format_args!("Daemon observation unavailable  {}", terminal_text(error)))?;
  } else {
    print_line(format_args!("Daemon has no receipt for this request"))?;
  }
  if let Some(live) = &job.live {
    print_line(format_args!("Session control  {}", terminal_text(&live.message)))?;
  } else if let Some(error) = &job.live_error {
    print_line(format_args!("Session control unavailable  {}", terminal_text(error)))?;
  }
  if let Some(target) = &job.worktree {
    print_line(format_args!("{}", target_text(target)))?;
  } else if let Some(error) = &job.worktree_error {
    print_line(format_args!(
      "Worktree observation unavailable  {}",
      terminal_text(error)
    ))?;
    if let Some(binding) = &job.run.managed {
      print_line(format_args!("Saved dispatch target\n{}", target_text(&binding.target)))?;
    }
  }
  Ok(())
}

fn target_text(target: &worktree::WorktreeTarget) -> String {
  terminal_text(&format!(
    "Repository  {}\nWorktree    {}\nCheckout    {}  {}  {}\nBase        {}  {}",
    target.git_common_dir.display(),
    target.worktree.display(),
    target.branch.as_deref().unwrap_or("detached"),
    target.head,
    if target.dirty { "dirty" } else { "clean" },
    target.base_ref,
    target.base_head,
  ))
}

fn terminal_text(text: &str) -> String {
  text
    .chars()
    .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
    .collect()
}

fn print_json(value: &(impl Serialize + ?Sized)) -> Result<()> {
  let mut output = io::stdout().lock();
  serde_json::to_writer_pretty(&mut output, value)?;
  writeln!(output)?;
  Ok(())
}

fn print_line(value: std::fmt::Arguments<'_>) -> Result<()> {
  writeln!(io::stdout().lock(), "{value}")?;
  Ok(())
}
