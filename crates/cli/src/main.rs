mod args;
mod browser;
mod runtime;
mod session_control;
mod tools;

use args::{AppendTarget, Command, Format, ShowScope};
use tokn_session_client::{AgentClient, AppendAction, AppendSessionRequest, CreateSessionRequest};
use tokn_session_render::{render_pretty, render_session_jsonl, render_session_list, render_session_tree};

fn main() {
  if std::env::args_os()
    .skip(1)
    .eq([tokn_opencode_adapter::COORDINATOR_BRIDGE_ARG])
  {
    if let Err(error) = tokn_opencode_adapter::run_coordinator_bridge() {
      eprintln!("OpenCode coordinator tool bridge stopped: {error}");
      std::process::exit(1);
    }
    return;
  }
  tokn_session_daemon::run_relay_child_if_requested();
  if let Err(err) = run() {
    eprintln!("error: {err}");
    std::process::exit(1);
  }
}

fn run() -> Result<(), String> {
  let cli = args::parse(std::env::args().skip(1).collect())?;

  match cli.command {
    Command::Daemon { stop } => {
      let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
      if stop {
        runtime.block_on(tokn_session_daemon::stop())
      } else {
        runtime.block_on(tokn_session_daemon::serve())
      }
    }
    Command::Runtime(command) => command.run(),
    Command::Tools(command) => command.run(),
    Command::Help => {
      println!("{}", args::help());
      Ok(())
    }
    Command::List {
      source,
      session_dir,
      limit,
    } => {
      let mut sessions = AgentClient::list_sessions(source, session_dir)?;
      if limit > 0 {
        sessions.truncate(limit);
      }
      print!("{}", render_session_list(&sessions));
      Ok(())
    }
    Command::Show {
      source,
      session,
      format,
      scope,
      session_dir,
    } => {
      match scope {
        ShowScope::SelfOnly => {
          let loaded = AgentClient::load_session(source, session_dir, &session)?;
          match format {
            Format::Pretty => print!("{}", render_pretty(&loaded)),
            Format::Jsonl => print!("{}", render_session_jsonl(&loaded)?),
          }
        }
        ShowScope::Tree => {
          let loaded = AgentClient::load_session_tree(source, session_dir, &session)?;
          print!("{}", render_session_tree(&loaded));
        }
      }
      Ok(())
    }
    Command::Resume {
      source,
      session,
      session_dir,
      control,
    } => browser::resume(source, session_dir, session, &control),
    Command::Control {
      kind,
      source,
      session,
      session_dir,
      text,
      control,
    } => {
      kind.ensure_supported(source)?;
      let loaded = AgentClient::load_session(source, session_dir, &session)?;
      let (target, _) = kind.prepare(&loaded)?;
      println!(
        "{}",
        session_control::submit(source, &loaded.reference, &control, target, text)?
      );
      Ok(())
    }
    Command::Create {
      source,
      prompt,
      executor,
      cwd,
    } => AgentClient::create_session(CreateSessionRequest {
      source,
      executor,
      cwd,
      prompt,
    }),
    Command::Append {
      source,
      target,
      prompt,
      executor,
      cwd,
    } => {
      let action = match target {
        AppendTarget::Continue => AppendAction::Continue { prompt },
        AppendTarget::Session(session_id) => AppendAction::Session { session_id, prompt },
      };
      AgentClient::append_session(AppendSessionRequest {
        source,
        executor,
        cwd,
        action,
      })
    }
  }
}
