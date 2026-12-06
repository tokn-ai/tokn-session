//! Standalone std-only ACP peer, compiled by adapter tests with the active Rust toolchain.
use std::io::{self, BufRead, Write};

mod child_permissions;
mod questions;

fn send(value: &str) {
  println!("{value}");
  io::stdout().flush().unwrap();
}
fn field<'a>(line: &'a str, field: &str) -> &'a str {
  let needle = format!("\"{field}\":");
  let start = line.find(&needle).expect("required fixture field") + needle.len();
  let value = line[start..].trim_start();
  if let Some(value) = value.strip_prefix('"') { &value[..value.find('"').unwrap()] }
  else { &value[..value.find([',', '}']).unwrap_or(value.len())] }
}
fn reply(id: &str, value: &str) { send(&format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{value}}}")); }
fn update(value: &str) { send(&format!("{{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{{\"sessionId\":\"fixture-session\",\"update\":{value}}}}}")); }
fn permission(id: u32) {
  let scenario = std::env::var("ACP_FIXTURE_SCENARIO").unwrap_or_default();
  let preview = if scenario == "missing-preview" { "" } else { ",\"rawInput\":{\"command\":\"write fixture.txt\"}" };
  let broad = if scenario == "broad-option" { "{\"optionId\":\"enable-always-approve\",\"name\":\"Enable always-approve\",\"kind\":\"allow_once\"}," } else { "" };
  send(&format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"session/request_permission\",\"params\":{{\"sessionId\":\"fixture-session\",\"toolCall\":{{\"toolCallId\":\"fixture-tool\",\"title\":\"Write fixture\"{preview}}},\"options\":[{broad}{{\"optionId\":\"native-once\",\"name\":\"Allow once\",\"kind\":\"allow_once\"}},{{\"optionId\":\"native-always\",\"name\":\"Always\",\"kind\":\"allow_always\"}},{{\"optionId\":\"native-deny\",\"name\":\"Deny\",\"kind\":\"reject_once\"}}]}}}}"));
}
fn config(current: &str, grouped: bool) -> String {
  let values = "[{\"value\":\"model-a\",\"name\":\"A\"},{\"value\":\"model-b\",\"name\":\"B\"}]";
  let options = if grouped { format!("[{{\"group\":\"fixture-group\",\"name\":\"Fixture group\",\"options\":{values}}}]") } else { values.into() };
  format!("[{{\"id\":\"opaque-engine-selector\",\"name\":\"Model\",\"category\":\"model\",\"type\":\"select\",\"currentValue\":\"{current}\",\"options\":{options}}},{{\"id\":\"future-option\",\"name\":\"Future option\",\"type\":\"future\"}}]")
}

fn queue_snapshot(session: &str, running: Option<&str>, queued: &[&str]) {
  let entries = queued
    .iter()
    .map(|id| format!(r#"{{"id":"{id}","text":"private queue entry text","owner":"private queue owner"}}"#))
    .collect::<Vec<_>>()
    .join(",");
  let running = running.map_or_else(|| String::from("null"), |id| format!(r#""{id}""#));
  send(&format!(
    r#"{{"jsonrpc":"2.0","method":"_x.ai/queue/changed","params":{{"sessionId":"{session}","runningPromptId":{running},"runningText":"private queue running text","entries":[{entries}]}}}}"#
  ));
}

fn prompt_update(prompt: &str, update: &str) {
  send(&format!(
    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"fixture-session","_meta":{{"promptId":"{prompt}"}},"update":{update}}}}}"#
  ));
}

fn prompt_terminal((rpc, prompt): &(String, String), stop: &str, removed: bool) {
  let completion = if removed { r#","completionKind":"removedFromQueue""# } else { "" };
  reply(rpc, &format!(
    r#"{{"stopReason":"{stop}","_meta":{{"sessionId":"fixture-session","promptId":"{prompt}"{completion}}}}}"#
  ));
}

fn queue_peer(scenario: &str) {
  let observe_admission = scenario == "queue";
  let mut prompts: Vec<(String, String)> = Vec::new();
  let mut stopped = false;
  for line in io::stdin().lock().lines() {
    let line = line.unwrap();
    if !line.contains(r#""method""#) {
      match field(&line, "id") {
        "71" => assert!(line.contains(r#""cancelled""#)),
        "81" => {
          assert!(line.contains(r#""optionId":"native-once""#));
          let (_, second) = &prompts[1];
          prompt_update(second, r#"{"sessionUpdate":"tool_call_update","toolCallId":"fixture-tool","status":"completed"}"#);
          let (_, third) = &prompts[2];
          queue_snapshot("fixture-session", Some(third), &[]);
          prompt_update(third, r#"{"sessionUpdate":"tool_call","toolCallId":"fixture-tool","status":"pending"}"#);
          permission(91);
          prompt_terminal(&prompts[1], "end_turn", false);
        }
        "91" => {
          assert!(line.contains(r#""optionId":"native-once""#));
          prompt_terminal(&prompts[2], "end_turn", false);
          queue_snapshot("fixture-session", Some("subagent-completed-fixture"), &["outside-fixture-prompt"]);
        }
        other => panic!("Unexpected fixture permission response: {other}"),
      }
      continue;
    }
    match field(&line, "method") {
      "initialize" => reply(
        field(&line, "id"),
        r#"{"protocolVersion":1,"_meta":{"grokShell":true,"agentVersion":"1.0.96"},"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{}}}}"#,
      ),
      "session/new" => reply(field(&line, "id"), r#"{"sessionId":"fixture-session"}"#),
      "session/prompt" => {
        prompts.push((field(&line, "id").into(), field(&line, "promptId").into()));
        let (_, first) = &prompts[0];
        match prompts.len() {
          1 => {
            queue_snapshot("fixture-session", Some(first), &[]);
            prompt_update(first, r#"{"sessionUpdate":"tool_call","toolCallId":"fixture-tool","status":"pending"}"#);
            permission(71);
          }
          2 if !observe_admission => {
            let (_, second) = &prompts[1];
            queue_snapshot("foreign-session", Some(second), &[]);
            prompt_terminal(&prompts[1], "cancelled", true);
          }
          2 => queue_snapshot("fixture-session", Some(first), &[&prompts[1].1]),
          3 => queue_snapshot("fixture-session", Some(first), &[&prompts[1].1, &prompts[2].1]),
          _ => panic!("Unexpected extra native prompt"),
        }
      }
      "session/cancel" => {
        assert!(!stopped, "Unexpected duplicate cancellation");
        stopped = true;
        if observe_admission {
          let (_, second) = &prompts[1];
          queue_snapshot("fixture-session", Some(second), &[&prompts[2].1]);
          prompt_update(second, r#"{"sessionUpdate":"tool_call","toolCallId":"fixture-tool","status":"pending"}"#);
          permission(81);
        } else if scenario == "queue-no-admission" {
          queue_snapshot("fixture-session", None, &[]);
        }
        prompt_terminal(&prompts[0], "cancelled", false);
      }
      other => panic!("Unexpected method {other}"),
    }
  }
}

fn plugin_peer(scenario: &str) {
  let trace = std::path::PathBuf::from(std::env::var("ACP_FIXTURE_TRACE").unwrap());
  let args: Vec<_> = std::env::args().skip(1).collect();
  let mut prefix = vec!["--no-auto-update"];
  if scenario == "plugins-web-policy" {
    prefix.push("--disable-web-search");
  }
  prefix.extend(["agent", "--no-leader", "--plugin-dir"]);
  assert_eq!(&args[..prefix.len()], prefix.as_slice());
  assert_eq!(args.len(), prefix.len() + 2);
  assert_eq!(args.last().unwrap(), "stdio");
  let plugin_root = std::path::Path::new(&args[prefix.len()]);
  assert!(plugin_root.is_absolute());
  let private_agent = plugin_root.join("agents/reviewer.md");
  assert!(private_agent.is_file());
  let plugin_root_json = format!("{:?}", args[prefix.len()]);
  std::fs::write(trace.with_file_name("plugin-path.json"), &plugin_root_json).unwrap();
  for line in io::stdin().lock().lines() {
    let line = line.unwrap();
    let method = field(&line, "method");
    let id = field(&line, "id");
    let mut log = std::fs::OpenOptions::new().create(true).append(true).open(&trace).unwrap();
    writeln!(log, "{method}").unwrap();
    match method {
      "initialize" => {
        let version = if scenario == "plugins-other-version" { "1.0.97" } else { "1.0.96" };
        let grok_shell = scenario != "plugins-non-shell";
        reply(id, &format!(
          r#"{{"protocolVersion":1,"_meta":{{"grokShell":{grok_shell},"agentVersion":"{version}"}},"agentCapabilities":{{"sessionCapabilities":{{"resume":{{}}}}}}}}"#
        ));
      }
      "session/new" | "session/resume" => {
        assert!(line.contains(r#""yoloMode":false"#));
        assert!(line.contains(r#""autoMode":false"#));
        assert!(!line.contains("pluginDirs"));
        if method == "session/resume" {
          assert!(line.contains(r#""sessionId":"fixture-session""#));
        }
        reply(id, r#"{"sessionId":"fixture-session","_meta":{"sessionId":"fixture-session"}}"#);
      }
      "_x.ai/plugins/list" => {
        assert!(line.contains(r#""sessionId":"fixture-session""#));
        let root = if scenario == "plugins-wrong-root" { r#""/unrelated""# } else { &plugin_root_json };
        let conflict = if scenario == "plugins-conflict" {
          r#","conflict":"Same name under the project""#
        } else {
          ""
        };
        reply(id, &format!(
          r#"{{"result":{{"plugins":[{{"name":"unrelated"}},{{"name":"tokn-session","root":{root},"scope":"cli","enabled":true,"trusted":true,"agentCount":1,"agentNames":["reviewer"],"skillCount":0,"hookCount":0,"mcpServerCount":0{conflict}}}]}}}}"#
        ));
      }
      _ => panic!("Unexpected native method: {method}"),
    }
  }
  assert!(private_agent.is_file(), "the plugin directory must survive until child shutdown");
  let mut log = std::fs::OpenOptions::new().append(true).open(&trace).unwrap();
  writeln!(log, "closed").unwrap();
}

fn web_policy_peer(scenario: &str) {
  let args: Vec<_> = std::env::args().skip(1).collect();
  if scenario == "web-policy-inherit" {
    assert_eq!(args, ["--no-auto-update", "agent", "--no-leader", "stdio"]);
  } else {
    assert_eq!(args, ["--no-auto-update", "--disable-web-search", "agent", "--no-leader", "stdio"]);
  }
  if scenario == "web-policy-verified" {
    assert_eq!(std::env::var("GROK_WEB_FETCH").unwrap(), "true");
    let config = std::env::var_os("GROK_CONFIG_PATH").unwrap();
    assert_eq!(std::fs::read_to_string(config).unwrap(), "[features]\nweb_fetch = true\n");
  }
  let trace = std::env::var_os("ACP_FIXTURE_TRACE").unwrap();
  let mut trace = std::fs::File::create(trace).unwrap();
  let mut lines = io::stdin().lock().lines();
  let initialize = lines.next().unwrap().unwrap();
  assert_eq!(field(&initialize, "method"), "initialize");
  writeln!(trace, "initialize").unwrap();
  let handshake = match scenario {
    "web-policy-inherit" | "web-policy-missing-version" => r#"{"protocolVersion":1,"_meta":{"grokShell":true}}"#,
    "web-policy-unknown-version" => r#"{"protocolVersion":1,"_meta":{"grokShell":true,"agentVersion":"1.0.97"}}"#,
    "web-policy-missing-shell" => r#"{"protocolVersion":1,"_meta":{"agentVersion":"1.0.96"}}"#,
    "web-policy-incompatible-acp" => r#"{"protocolVersion":2,"_meta":{"grokShell":true,"agentVersion":"1.0.96"}}"#,
    "web-policy-verified" => r#"{"protocolVersion":1,"_meta":{"grokShell":true,"agentVersion":"1.0.96"}}"#,
    _ => unreachable!(),
  };
  reply(field(&initialize, "id"), handshake);
  assert!(lines.next().is_none(), "Policy verification runs before any native session request");
  writeln!(trace, "closed").unwrap();
}

fn main() {
  let scenario = std::env::var("ACP_FIXTURE_SCENARIO").unwrap_or_default();
  if scenario.starts_with("child-permissions") {
    return child_permissions::run(&scenario);
  }
  if scenario.starts_with("questions-") {
    return questions::run(&scenario);
  }
  if matches!(scenario.as_str(), "queue" | "queue-no-admission" | "queue-stop-without-snapshot") {
    return queue_peer(&scenario);
  }
  if scenario.starts_with("plugins") {
    return plugin_peer(&scenario);
  }
  if scenario.starts_with("web-policy") {
    return web_policy_peer(&scenario);
  }
  let mut prompt = String::new();
  let mut prompt_count = 0;
  let mut mcp_replacements = 0;
  let mut initial_mcp_lists = 0;
  let mut subagent_cancelled = false;
  for line in io::stdin().lock().lines() {
    let line = line.unwrap();
    if !line.contains("\"method\"") {
      let id = field(&line, "id");
      if scenario == "unknown" {
        assert_eq!(id, "70");
        assert!(line.contains("-32601"));
        reply(&prompt, "{\"stopReason\":\"end_turn\"}");
      } else if id == "72" || id == "73" || id == "74" {
        // An identical business request with a different envelope must not replace the original.
        assert!(line.contains("\"cancelled\""));
      } else {
        assert_eq!(id, "71");
        if scenario == "cancel" { assert!(line.contains("\"cancelled\"")); }
        else if scenario == "missing-preview" { assert!(line.contains("\"optionId\":\"native-deny\"")); }
        else { assert!(line.contains("\"optionId\":\"native-once\"")); }
        if scenario != "cancel" {
          update("{\"sessionUpdate\":\"tool_call_update\",\"toolCallId\":\"fixture-tool\",\"status\":\"completed\"}");
          permission(73); // Retired IDs cannot resurrect.
        }
        reply(&prompt, if scenario == "cancel" { "{\"stopReason\":\"cancelled\"}" } else { "{\"stopReason\":\"end_turn\"}" });
      }
      continue;
    }
    let method = field(&line, "method");
    if let Ok(path) = std::env::var("ACP_FIXTURE_TRACE") {
      let mut trace = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
      writeln!(trace,"{method}").unwrap();
    }
    if method == "session/cancel" {
      assert!(!prompt.is_empty(), "Stop must never precede prompt dispatch");
      if scenario == "cancel" { permission(74); }
      if scenario != "cancel" { reply(&prompt, "{\"stopReason\":\"cancelled\"}"); }
      continue;
    }
    let id = field(&line, "id");
    match method {
      "initialize" => {
        let args: Vec<_> = std::env::args().skip(1).collect();
        assert_eq!(args, ["--no-auto-update", "agent", "--no-leader", "stdio"]);
        assert!(line.contains("\"terminal\":false"));
        assert!(line.contains("\"readTextFile\":false"));
        assert!(!line.contains("elicitation"));
        if scenario=="no-resume" { reply(id,"{\"protocolVersion\":1,\"agentCapabilities\":{\"loadSession\":true}}"); continue; }
        if scenario.starts_with("mcp") || scenario.starts_with("subagents") {
          reply(id, "{\"protocolVersion\":1,\"_meta\":{\"grokShell\":true},\"agentCapabilities\":{\"mcpCapabilities\":{\"http\":true},\"sessionCapabilities\":{\"resume\":{}}}}");
          continue;
        }
        reply(id, "{\"protocolVersion\":1,\"agentInfo\":{\"name\":\"fixture\",\"version\":\"1\"},\"agentCapabilities\":{\"loadSession\":true,\"sessionCapabilities\":{\"resume\":{}},\"promptCapabilities\":{\"image\":true}}}");
      }
      "_x.ai/mcp/list" => {
        assert!(line.contains("\"sessionId\":\"fixture-session\""));
        if scenario=="mcp-unsupported" {
          send(&format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32601,\"message\":\"Unknown command\"}}}}"));
        } else if scenario == "mcp-initial-collision" {
          reply(id, r#"{"result":{"sessionMcpResolved":true,"servers":[{"type":"stdio","name":"docs","command":"another-configured-mcp","session":{"enabled":true,"status":"ready"}}]}}"#);
        } else if scenario == "mcp-initial" {
          initial_mcp_lists += 1;
          let endpoint = match initial_mcp_lists {
            1 => r#""command":"another-configured-mcp","session":{"enabled":true,"status":"initializing"}"#,
            _ => r#""command":"","session":{"enabled":true,"status":"ready"}"#,
          };
          reply(id, &format!(r#"{{"result":{{"sessionMcpResolved":true,"servers":[{{"type":"stdio","name":"docs",{endpoint}}}]}}}}"#));
        } else if scenario == "mcp-initial-http" {
          reply(id, r#"{"result":{"sessionMcpResolved":true,"servers":[{"type":"http","name":"docs","url":"https://localhost/mcp","session":{"enabled":true,"status":"ready"}}]}}"#);
        } else if mcp_replacements == 1 {
          reply(id, "{\"result\":{\"sessionMcpResolved\":true,\"servers\":[{\"type\":\"stdio\",\"name\":\"docs\",\"command\":\"private-marker\",\"env\":[{\"name\":\"TEST\",\"value\":\"private-marker\"}],\"session\":{\"enabled\":true,\"status\":\"ready\",\"tools\":[{\"name\":\"echo\",\"enabled\":true}]}}]}}");
        } else {
          reply(id, "{\"result\":{\"sessionMcpResolved\":true,\"servers\":[]}}");
        }
      }
      "_x.ai/session/update_mcp_servers" => {
        assert!(line.contains("\"sessionId\":\"fixture-session\""));
        mcp_replacements += 1;
        if mcp_replacements == 1 {
          assert!(line.contains("\"mcpServers\":[{\"args\":[\"--test\"],\"command\":"));
          assert!(line.contains("\"env\":[{\"name\":\"TEST\",\"value\":\"fixture\"}],\"name\":\"docs\"}"));
        } else {
          assert!(line.contains("\"mcpServers\":[]"));
        }
        if scenario == "mcp-ambiguous" { reply(id, "{\"result\":{\"ok\":false}}"); }
        else { reply(id, "{\"result\":{\"ok\":true}}"); }
      }
      "_x.ai/subagent/list_running" => {
        assert!(line.contains("\"sessionId\":\"fixture-session\""));
        let parent = if scenario == "subagents-foreign" { "foreign-session" } else { "fixture-session" };
        if subagent_cancelled {
          reply(id, "{\"result\":{\"subagents\":[]}}");
        } else {
          reply(id, &format!("{{\"result\":{{\"subagents\":[{{\"subagentId\":\"fixture-agent\",\"parentSessionId\":\"{parent}\",\"childSessionId\":\"fixture-child\",\"subagentType\":\"explore\",\"description\":\"Read the fixture\"}}]}}}}"));
        }
      }
      "_x.ai/subagent/cancel" => {
        assert!(line.contains("\"subagentId\":\"fixture-agent\""));
        assert!(!subagent_cancelled);
        subagent_cancelled = true;
        reply(id, "{\"result\":{\"subagentId\":\"fixture-agent\",\"cancelled\":true,\"outcome\":{\"kind\":\"cancelled\"}}}");
      }
      "session/new" | "session/resume" => {
        assert!(line.contains("\"yoloMode\":false"));
        assert!(line.contains("\"autoMode\":false"));
        if matches!(scenario.as_str(), "mcp-initial" | "mcp-initial-collision") {
          assert!(line.contains(r#""mcpServers":[{"args":["--test"],"command":"fixture-mcp","env":[{"name":"TEST","value":"fixture"}],"name":"docs"}]"#));
        } else if scenario == "mcp-initial-http" {
          assert!(line.contains(r#""mcpServers":[{"headers":[{"name":"Authorization","value":"Bearer fixture"}],"name":"docs","type":"http","url":"https://localhost/mcp"}]"#));
        }
        if method == "session/resume" { assert!(line.contains("\"sessionId\":\"fixture-session\"")); }
        let identity = if method == "session/new" { "\"sessionId\":\"fixture-session\"," } else { "" };
        let extra = if scenario == "prefer-standard" { ",\"models\":{\"ignoredVendorLegacyShape\":true}" }
          else if scenario == "wrong-resume-meta" { ",\"_meta\":{\"sessionId\":\"different-session\"}" } else { "" };
        let identity = if scenario == "wrong-resume" { "\"sessionId\":\"different-session\"," } else { identity };
        reply(id,&format!("{{{identity}\"configOptions\":{}{extra}}}",config("model-a",scenario=="grouped-model")));
        // A delayed lifecycle update cannot prove prompt admission or enter the live overlay.
        update("{\"sessionUpdate\":\"available_commands_update\",\"availableCommands\":[]}");
      }
      "session/set_config_option" => {
        assert!(line.contains("\"configId\":\"opaque-engine-selector\""));
        assert!(line.contains("\"value\":\"model-b\""));
        if scenario == "incomplete-config-result" { reply(id,"{}"); }
        else { reply(id,&format!("{{\"configOptions\":{}}}",config(if scenario=="wrong-config-result" { "model-a" } else { "model-b" },scenario=="grouped-model"))); }
      }
      "session/prompt" => {
        prompt_count += 1;
        assert_eq!(prompt_count, 1, "No automatic prompt retry");
        assert!(line.contains("\"prompt\":["));
        prompt = id.into();
        if scenario == "image" { assert!(line.contains("\"type\":\"image\"")); assert!(line.contains("\"mimeType\":\"image/png\"")); }
        if scenario == "lost" { return; }
        if scenario == "malformed-reject" { send(&format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32602}}}}")); continue; }
        if scenario == "auth" { send(&format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"Authentication required\"}}}}")); continue; }
        if scenario == "zero" { reply(id, "{\"stopReason\":\"refusal\"}"); continue; }
        update("{\"sessionUpdate\":\"agent_message_chunk\",\"content\":{\"type\":\"text\",\"text\":\"fixture output\"}}");
        if scenario == "config-update" {
          update(&format!("{{\"sessionUpdate\":\"config_option_update\",\"configOptions\":{}}}",config("model-b",true)));
        }
        match scenario.as_str() {
          "broad-option" | "missing-preview" => permission(71),
          "permission" => { permission(71); permission(72); }
          "cancel" => permission(71),
          "unknown" => send("{\"jsonrpc\":\"2.0\",\"id\":70,\"method\":\"fs/read_text_file\",\"params\":{}}"),
          "stop-order" | "mcp-running" => {},
          _ => reply(id, "{\"stopReason\":\"end_turn\"}"),
        }
      }
      _ => panic!("Unexpected native method: {method}"),
    }
  }
}
