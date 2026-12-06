use std::process::{Command, Output};

fn coordinator() -> Command {
  let mut command = Command::new(env!("CARGO_BIN_EXE_tokn-coordinator"));
  for name in [
    "TOKN_COORDINATOR_STATE_DIR",
    "TOKN_COORDINATOR_SESSION_BIN",
    "TOKN_COORDINATOR_GROK_EXECUTOR",
    "TOKN_SWARM_STATE_DIR",
    "TOKN_SWARM_SESSION_BIN",
    "TOKN_SWARM_GROK_EXECUTOR",
  ] {
    command.env_remove(name);
  }
  command
}

fn successful(command: &mut Command) -> Output {
  let output = command.output().unwrap();
  assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
  output
}

#[test]
fn help_identifies_the_coordinator_and_its_environment_variables() {
  let output = successful(coordinator().arg("--help"));
  let help = String::from_utf8(output.stdout).unwrap();
  assert!(help.contains("Usage: tokn-coordinator"));
  for name in [
    "TOKN_COORDINATOR_STATE_DIR",
    "TOKN_COORDINATOR_SESSION_BIN",
    "TOKN_COORDINATOR_GROK_EXECUTOR",
  ] {
    assert!(help.contains(name), "Missing {name} from CLI help");
  }
}

#[test]
fn coordinator_reads_the_legacy_state_environment_with_flag_precedence() {
  let directory = tempfile::tempdir().unwrap();
  let board = directory.path().join(".swarm");
  let legacy = directory.path().join("legacy-state");
  let current = directory.path().join("coordinator-state");
  let selected = directory.path().join("selected-state");
  let output =
    successful(
      coordinator()
        .arg("--workspace")
        .arg(&board)
        .args(["--json", "init", "--brief", "Plan a task"]),
    );
  let project: uuid::Uuid = serde_json::from_slice(&output.stdout).unwrap();
  let actor_directory = |root: &std::path::Path| root.join(project.to_string()).join("fixture");

  successful(
    coordinator()
      .arg("--workspace")
      .arg(&board)
      .env("TOKN_SWARM_STATE_DIR", &legacy)
      .args(["--json", "runs", "--as", "fixture"]),
  );
  assert!(actor_directory(&legacy).is_dir());

  successful(
    coordinator()
      .arg("--workspace")
      .arg(&board)
      .env("TOKN_SWARM_STATE_DIR", directory.path().join("unused-legacy"))
      .env("TOKN_COORDINATOR_STATE_DIR", &current)
      .args(["--json", "runs", "--as", "fixture"]),
  );
  assert!(actor_directory(&current).is_dir());
  assert!(!directory.path().join("unused-legacy").exists());

  successful(
    coordinator()
      .arg("--workspace")
      .arg(&board)
      .arg("--state-dir")
      .arg(&selected)
      .env("TOKN_SWARM_STATE_DIR", directory.path().join("unused-legacy"))
      .env("TOKN_COORDINATOR_STATE_DIR", directory.path().join("unused-current"))
      .args(["--json", "runs", "--as", "fixture"]),
  );
  assert!(actor_directory(&selected).is_dir());
  assert!(!directory.path().join("unused-current").exists());
  assert!(!directory.path().join("unused-legacy").exists());
}
