use std::process::Command;

#[test]
fn tool_list_and_json_group_the_same_executables() {
  let home = tempfile::tempdir().unwrap();
  let list = |args: &[&str]| {
    let output = Command::new(env!("CARGO_BIN_EXE_tokn-session"))
      .args(["tools", "list"])
      .args(args)
      .env("HOME", home.path())
      .env("USERPROFILE", home.path())
      .env("PATH", home.path())
      .output()
      .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
  };
  let text = list(&[]);
  let (tokn, rest) = text.strip_prefix("Tokn\n").unwrap().split_once("\nAgents\n").unwrap();
  let (agents, common) = rest.split_once("\nCommon tools\n").unwrap();
  let inventory: serde_json::Value = serde_json::from_str(&list(&["--json"])).unwrap();
  let tools = inventory["tools"].as_array().unwrap();

  for (section, group, id) in [
    (tokn, "tokn", "tokn-session"),
    (agents, "agents", "codex"),
    (common, "common", "node"),
  ] {
    let tool = tools.iter().find(|tool| tool["id"] == id).unwrap();
    assert_eq!(tool["group"], group);
    assert!(section.contains(&format!("{} ({id})", tool["name"].as_str().unwrap())));
  }
}
