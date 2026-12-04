//! Standalone std-only ACP peer, compiled by adapter tests with the active Rust toolchain.
use std::io::{self, BufRead, Write};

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

fn main() {
  let scenario = std::env::var("ACP_FIXTURE_SCENARIO").unwrap_or_default();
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
