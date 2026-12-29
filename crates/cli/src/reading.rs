//! Terminal I/O is synchronous. Only the shared service drives provider I/O.
use crate::args::{Format, ShowScope};
use std::{
  io::{self, BufWriter, Write},
  path::PathBuf,
};
use tokn_session_client::{AgentClient, Source};
use tokn_session_core::SessionTree;
use tokn_session_render::{
  render_items, render_section, render_session_header, render_tree_outline, write_observation,
};
use tokn_session_service::local::{LocalSession, SessionReport};

pub fn runtime() -> Result<tokio::runtime::Runtime, String> {
  tokio::runtime::Builder::new_multi_thread()
    .worker_threads(1)
    .enable_all()
    .build()
    .map_err(|e| e.to_string())
}

pub fn with_owner(runtime: &tokio::runtime::Runtime, selection: LocalSession) -> LocalSession {
  if selection.provider() == Source::Codex {
    return selection.with_codex_reader(tokn_session_daemon::DaemonClient::codex_reader(
      runtime.handle().clone(),
    ));
  }
  selection
}

fn report(selection: LocalSession) -> Result<SessionReport, String> {
  if selection.provider() != Source::Codex {
    return selection.report();
  }
  let runtime = runtime()?;
  with_owner(&runtime, selection).report()
}

pub fn show(
  provider: Source,
  root: Option<PathBuf>,
  selector: &str,
  scope: ShowScope,
  format: Format,
) -> Result<(), String> {
  let mut output = BufWriter::new(io::stdout().lock());
  match scope {
    ShowScope::SelfOnly => {
      let report = report(LocalSession::resolve(provider, root, selector)?)?;
      match format {
        Format::Jsonl => report.observations(|event| write_observation(&mut output, event))?,
        Format::Pretty => pretty(&mut output, report)?,
      }
    }
    ShowScope::Tree => {
      let tree = AgentClient::resolve_tree(provider, root.clone(), selector)?;
      write_text(&mut output, render_tree_outline(&tree))?;
      write_tree(&mut output, provider, &root, tree, 0)?;
    }
  }
  output.flush().map_err(|e| e.to_string())
}

fn write_tree(
  output: &mut impl Write,
  provider: Source,
  root: &Option<PathBuf>,
  tree: SessionTree,
  depth: usize,
) -> Result<(), String> {
  let report = report(LocalSession::selected(provider, root.clone(), tree.header)?)?;
  write_text(output, render_section(&report.header, report.history_status, depth))?;
  pretty(output, report)?;
  for child in tree.children {
    write_tree(output, provider, root, child, depth + 1)?;
  }
  Ok(())
}

fn pretty(output: &mut impl Write, report: SessionReport) -> Result<(), String> {
  write_text(output, render_session_header(&report.header, report.history_status))?;
  report.windows(|events| write_text(output, render_items(events)))
}

fn write_text(output: &mut impl Write, text: String) -> Result<(), String> {
  output.write_all(text.as_bytes()).map_err(|e| e.to_string())
}
