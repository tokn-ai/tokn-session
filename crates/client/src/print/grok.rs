use super::{PrintAction, PrintSessionRequest, action_prompt, executor_from_env, split_command_line};
use crate::Source;
use std::{
  collections::BTreeMap,
  path::{Path, PathBuf},
};
use tokn_grok_adapter::{GrokAdapter, LaunchOptions};
use tokn_interaction_core::InteractionAdapter;
use tokn_session_grok::{GrokSessionSource, session_path, verify_session_path};

pub(super) fn run(request: PrintSessionRequest) -> Result<(), String> {
  let executor = request
    .executor
    .or_else(|| executor_from_env(Source::Grok))
    .unwrap_or_else(|| "grok".into());
  let mut argv = split_command_line(&executor)?.into_iter();
  let executable = PathBuf::from(argv.next().ok_or("Grok Build executor cannot be empty")?);
  let arguments: Vec<_> = argv.collect();
  if arguments.iter().any(|argument| argument.contains("{prompt}")) {
    return Err("Grok Build sends prompts over ACP; executor prompt placeholders are unsupported".into());
  }
  let directory = request
    .cwd
    .unwrap_or(std::env::current_dir().map_err(|error| error.to_string())?)
    .canonicalize()
    .map_err(|_| "Grok Build project folder is unavailable")?;
  let prompt = action_prompt(&request.action).to_owned();
  if prompt.trim().is_empty() {
    return Err("Grok Build requires a nonempty prompt".into());
  }
  let source = GrokSessionSource::new(None);
  let root = source.session_root()?;
  let home = root
    .parent()
    .and_then(Path::to_str)
    .ok_or("Grok Build home path is unavailable or is not UTF-8")?;
  let options = LaunchOptions {
    runtime_id: "cli:grok".into(),
    executable,
    arguments,
    directory: directory.clone(),
    environment: BTreeMap::from([("GROK_HOME".into(), home.to_owned())]),
  };
  let resume = resolve_resume(&request.action, &directory, &root, &source)?;
  std::thread::spawn(move || {
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .map_err(|error| format!("could not start Grok Build ACP client: {error}"))?;
    runtime.block_on(run_acp(options, resume, prompt))
  })
  .join()
  .map_err(|_| "Grok Build ACP client stopped unexpectedly".to_owned())?
}

fn resolve_resume(
  action: &PrintAction,
  directory: &Path,
  root: &Path,
  source: &GrokSessionSource,
) -> Result<Option<String>, String> {
  let id = match action {
    PrintAction::Create { .. } => return Ok(None),
    PrintAction::Session { session_id, .. } => session_id.clone(),
    PrintAction::Continue { .. } => {
      let catalog = source.list_session_header_catalog()?;
      if !catalog.complete {
        return Err("Grok Build history is incomplete; use an exact --session ID".into());
      }
      catalog
        .headers
        .into_iter()
        .filter(|header| verify_session_path(root, directory, &header.id, &header.path).is_ok())
        .max_by(|a, b| a.updated_at_ms.cmp(&b.updated_at_ms).then_with(|| a.id.cmp(&b.id)))
        .map(|header| header.id)
        .ok_or("No saved Grok Build root session matches this project")?
    }
  };
  let history = session_path(root, directory, &id)?;
  verify_session_path(root, directory, &id, &history)?;
  Ok(Some(id))
}

async fn run_acp(options: LaunchOptions, resume: Option<String>, prompt: String) -> Result<(), String> {
  let adapter = GrokAdapter::launch(options).await.map_err(|error| error.to_string())?;
  let result = async {
    let events = adapter.subscribe();
    let created = match resume {
      Some(id) => adapter.resume_session(&id).await,
      None => adapter.create_session(None).await,
    }
    .map_err(|error| error.to_string())?;
    super::acp::run_prompt(&adapter, events, created.target, prompt, Source::Grok, "Grok Build").await
  }
  .await;
  let closed = adapter.close().await.map_err(|error| error.to_string());
  result.and(closed)
}
