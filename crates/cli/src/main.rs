mod args;
mod browser;
mod hub;
mod reading;
mod runtime;
mod session_control;
mod tools;

use args::{AppendTarget, Command, DaemonCommand};
use tokn_session_client::{AppendAction, AppendSessionRequest, CreateSessionRequest, append_session, create_session};
use tokn_session_render::render_session_list;
use tokn_session_service::local::LocalSession;
use tokn_session_source::catalog::SessionCatalog;

fn main() {
  if let Err(err) = run() {
    eprintln!("error: {err}");
    std::process::exit(1);
  }
}

fn run() -> Result<(), String> {
  let cli = args::parse(std::env::args().skip(1).collect())?;

  match cli.command {
    Command::Daemon(action) => {
      let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
      match action {
        DaemonCommand::Serve => runtime.block_on(tokn_session_daemon::serve()),
        DaemonCommand::Start => runtime.block_on(tokn_session_daemon::ensure()).map(drop),
        DaemonCommand::Stop => runtime.block_on(tokn_session_daemon::stop()),
      }
    }
    Command::HubQr(options) => hub::qr(&options),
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
      let sessions = SessionCatalog::recent_session_headers(source, session_dir, limit)?;
      print!("{}", render_session_list(&sessions));
      Ok(())
    }
    Command::Show {
      source,
      session,
      format,
      scope,
      session_dir,
    } => reading::show(source, session_dir, &session, scope, format),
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
      let selected = LocalSession::resolve(source, session_dir, &session)?;
      let runtime = reading::runtime()?;
      let selection = reading::with_history(&runtime, selected);
      let loaded = runtime.block_on(selection.follow())?.latest()?.display;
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
    } => create_session(CreateSessionRequest {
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
      append_session(AppendSessionRequest {
        source,
        executor,
        cwd,
        action,
      })
    }
  }
}
