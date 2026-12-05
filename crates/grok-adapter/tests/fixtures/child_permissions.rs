//! Synthetic Grok Build ACP parent routing and child-origin witnesses.
use super::{field, prompt_terminal, queue_snapshot, reply, send};
use std::{
  io::{self, BufRead, Write},
  path::{Path, PathBuf},
};

const PARENT: &str = "fixture-session";
const CHILD: &str = "fixture-child";
const OTHER_PARENT: &str = "fixture-other-parent";
const CHILD_PROMPT: &str = "fixture-child-prompt";
const SHARED_TOOL: &str = "fixture-shared-tool";
const CHILD_ATTEMPT: &str = "at1.fixture-current";
const STABLE_CHILD: &str = "fixture-stable-child";

fn notification(session: &str, update: &str) {
  send(&format!(
    r#"{{"jsonrpc":"2.0","method":"_x.ai/session_notification","params":{{"sessionId":"{session}","update":{update}}}}}"#
  ));
}

fn tool_update(session: &str, prompt: &str, tool: &str) {
  send(&format!(
    r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"{session}","_meta":{{"promptId":"{prompt}"}},"update":{{"sessionUpdate":"tool_call","toolCallId":"{tool}","status":"pending"}}}}}}"#
  ));
}

fn child_pending(tool: &str) {
  notification(
    CHILD,
    &format!(r#"{{"sessionUpdate":"pending_interaction","tool_call_id":"{tool}","kind":"permission"}}"#),
  );
}

fn resolved(session: &str, tool: &str) {
  notification(
    session,
    &format!(r#"{{"sessionUpdate":"interaction_resolved","tool_call_id":"{tool}"}}"#),
  );
}

fn spawn() {
  notification(
    PARENT,
    &format!(
      r#"{{"sessionUpdate":"subagent_spawned","parent_session_id":"{PARENT}","child_session_id":"{CHILD}","subagent_id":"{STABLE_CHILD}","attempt_id":"{CHILD_ATTEMPT}"}}"#
    ),
  );
}

fn finish(attempt: &str) {
  notification(
    PARENT,
    &format!(
      r#"{{"sessionUpdate":"subagent_finished","child_session_id":"{CHILD}","subagent_id":"{STABLE_CHILD}","attempt_id":"{attempt}","status":"cancelled"}}"#
    ),
  );
}

fn permission(id: &str, origin: &str, tool: &str, title: &str) {
  // The outer ACP request is routed to the parent even for the child. The
  // tool metadata gives the requesting session, and both scopes may reuse IDs.
  send(&format!(
    r#"{{"jsonrpc":"2.0","id":{id},"method":"session/request_permission","params":{{"sessionId":"{PARENT}","toolCall":{{"toolCallId":"{tool}","title":"{title}","rawInput":{{"path":"fixture.txt"}},"_meta":{{"x.ai/tool":"fixture_read","x.ai/requestingSessionId":"{origin}"}}}},"options":[{{"optionId":"{title}-once","name":"Allow once","kind":"allow_once"}},{{"optionId":"{title}-always","name":"Always allow","kind":"allow_always"}},{{"optionId":"{title}-deny","name":"Deny","kind":"reject_once"}}]}}}}"#
  ));
}

fn roster(id: &str, parent: &str, trace: &Path) {
  let mode = std::fs::read_to_string(trace.with_file_name("roster-mode")).unwrap_or_default();
  if parent == OTHER_PARENT || mode == "empty" {
    return reply(id, r#"{"result":{"subagents":[]}}"#);
  }
  assert_eq!(parent, PARENT);
  let stable = if mode == "replaced" {
    "fixture-other-stable-child"
  } else {
    STABLE_CHILD
  };
  reply(
    id,
    &format!(
      r#"{{"result":{{"subagents":[{{"subagentId":"{stable}","parentSessionId":"{PARENT}","childSessionId":"{CHILD}","subagentType":"explore","description":"Inspect the fixture"}}]}}}}"#
    ),
  );
}

pub(super) fn run(scenario: &str) {
  let trace_path = PathBuf::from(std::env::var("ACP_FIXTURE_TRACE").unwrap());
  let mut trace = std::fs::OpenOptions::new()
    .create(true)
    .append(true)
    .open(&trace_path)
    .unwrap();
  let mut session_count = 0;
  let mut prompt = None;
  let duplicate_envelope = scenario == "child-permissions-duplicate-envelope";
  for line in io::stdin().lock().lines() {
    let line = line.unwrap();
    let id = field(&line, "id");
    if !line.contains(r#""method""#) {
      if duplicate_envelope {
        writeln!(trace, "unexpected-response:{id}").unwrap();
        panic!("A reused native envelope must not produce a reverse reply");
      }
      match id {
        "71" => {
          assert!(line.contains(r#""id":71"#));
          assert!(line.contains(r#""optionId":"Parent-once""#));
          writeln!(trace, "answered:71:Parent-once").unwrap();
          resolved(PARENT, SHARED_TOOL);
          queue_snapshot(PARENT, None, &[]);
          prompt_terminal(&prompt.take().unwrap(), "end_turn", false);
        }
        "child-fixture-rpc" => {
          assert!(line.contains(r#""id":"child-fixture-rpc""#));
          assert!(line.contains(r#""optionId":"Child-once""#));
          writeln!(trace, "answered:child-fixture-rpc:Child-once").unwrap();
          resolved(CHILD, SHARED_TOOL);
          permission(r#""late-fixture-rpc""#, CHILD, SHARED_TOOL, "Late");
        }
        "wrong-origin-rpc" | "missing-witness-rpc" | "late-fixture-rpc" => {
          assert!(line.contains(r#""outcome":"cancelled""#));
          writeln!(trace, "cancelled:{id}").unwrap();
        }
        _ => panic!("Unexpected reverse reply {id}"),
      }
      continue;
    }
    let method = field(&line, "method");
    writeln!(trace, "{method}").unwrap();
    match method {
      "initialize" => {
        let version = if scenario == "child-permissions-other-version" {
          "1.0.97"
        } else {
          "1.0.96"
        };
        reply(
          id,
          &format!(
            r#"{{"protocolVersion":1,"_meta":{{"grokShell":true,"agentVersion":"{version}"}},"agentCapabilities":{{"loadSession":true,"sessionCapabilities":{{"resume":{{}}}}}}}}"#
          ),
        );
      }
      "session/new" => {
        session_count += 1;
        let session = match session_count {
          1 => PARENT,
          2 => OTHER_PARENT,
          _ => panic!("Unexpected session creation"),
        };
        reply(id, &format!(r#"{{"sessionId":"{session}"}}"#));
      }
      "session/prompt" => {
        assert!(prompt.is_none());
        assert_eq!(field(&line, "sessionId"), PARENT);
        let native_prompt = field(&line, "promptId");
        prompt = Some((id.to_owned(), native_prompt.to_owned()));
        queue_snapshot(PARENT, Some(native_prompt), &[]);
        tool_update(PARENT, native_prompt, SHARED_TOOL);
        permission("71", PARENT, SHARED_TOOL, "Parent");
        spawn();
        tool_update(CHILD, CHILD_PROMPT, SHARED_TOOL);
        child_pending(SHARED_TOOL);
        if duplicate_envelope {
          permission(r#""child-fixture-rpc""#, CHILD, SHARED_TOOL, "Child");
          permission(
            r#""child-fixture-rpc""#,
            "fixture-unknown-origin",
            SHARED_TOOL,
            "Duplicate",
          );
          continue;
        }
        permission(r#""wrong-origin-rpc""#, "fixture-unknown-origin", SHARED_TOOL, "Wrong");
        tool_update(CHILD, CHILD_PROMPT, "fixture-missing-witness");
        permission(r#""missing-witness-rpc""#, CHILD, "fixture-missing-witness", "Missing");
        permission(r#""child-fixture-rpc""#, CHILD, SHARED_TOOL, "Child");
        finish("at1.fixture-previous");
        resolved("fixture-unknown-origin", SHARED_TOOL);
      }
      "_x.ai/subagent/list_running" => roster(id, field(&line, "sessionId"), &trace_path),
      _ => panic!("Unexpected native method {method}"),
    }
  }
}
