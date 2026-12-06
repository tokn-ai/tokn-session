//! Std-only peer for the pinned flat reverse question RPC.
use super::{field, prompt_terminal, prompt_update, queue_snapshot, reply, send};
use std::{
  io::{self, BufRead, Write},
  path::{Path, PathBuf},
  time::{Duration, Instant},
};

const ROOT: &str = "fixture-session";
const CHILD: &str = "fixture-child";
const QUESTION_TOOL: &str = "fixture-question-tool";
const QUESTIONS: &str = r#"[
  {"question":"Pick a fixture color?","id":"native-color","multiSelect":false,"options":[
    {"label":"Blue","description":"First color"},
    {"label":"Gold","description":"Second color","preview":"Gold fixture preview"}]},
  {"question":"Pick fixture shapes?","multiSelect":true,"options":[
    {"label":"Circle","description":"First shape"},{"label":"Square","description":"Second shape"},
    {"label":"Triangle","description":"Third shape"}]},
  {"question":"Write a fixture note?","options":[{"label":"Short note","description":"A preset note"}]}
]"#;

fn pending(session: &str, tool: &str, kind: &str) {
  notify(
    session,
    &format!(r#"{{"sessionUpdate":"pending_interaction","tool_call_id":"{tool}","kind":"{kind}"}}"#),
  );
}

fn resolved(tool: &str) {
  notify(
    ROOT,
    &format!(r#"{{"sessionUpdate":"interaction_resolved","tool_call_id":"{tool}"}}"#),
  );
}

fn notify(session: &str, update: &str) {
  send(&format!(
    r#"{{"jsonrpc":"2.0","method":"_x.ai/session_notification","params":{{"sessionId":"{session}","update":{update}}}}}"#
  ));
}

fn tool_start(prompt: &str, tool: &str) {
  prompt_update(
    prompt,
    &format!(
      r#"{{"sessionUpdate":"tool_call","toolCallId":"{tool}","title":"Ask user question","status":"pending","_meta":{{"x.ai/tool":"ask_user_question"}}}}"#
    ),
  );
}

fn question_params(session: &str, tool: &str, questions: &str) -> String {
  format!(r#"{{"sessionId":"{session}","toolCallId":"{tool}","questions":{questions},"mode":"default"}}"#)
}

fn question(id: &str, params: &str) {
  let frame = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"_x.ai/ask_user_question","params":{params}}}"#);
  // The fixture strings contain source line breaks. Every native frame is one line.
  send(&frame.replace('\n', ""));
}

fn approval() {
  send(&format!(
    r#"{{"jsonrpc":"2.0","id":71,"method":"session/request_permission","params":{{"sessionId":"{ROOT}","toolCall":{{"toolCallId":"{QUESTION_TOOL}","title":"Permit the fixture question","rawInput":{{"fixture":true}},"_meta":{{"x.ai/requestingSessionId":"{ROOT}"}}}},"options":[{{"kind":"allow_once","optionId":"fixture-permit","name":"Allow once"}},{{"kind":"reject_once","optionId":"fixture-deny","name":"Deny"}}]}}}}"#
  ));
}

fn show_accepted_question(prompt: &str) {
  // A malformed callback explicitly refers to its own active tool witness.
  let tool = "fixture-malformed";
  tool_start(prompt, tool);
  pending(ROOT, tool, "question");
  let payload = question_params(ROOT, tool, QUESTIONS);
  question(
    r#""wrapped-question""#,
    &format!(r#"{{"method":"x.ai/ask_user_question","params":{payload}}}"#),
  );
  let duplicate = r#"[{"question":"Repeated?","options":[]},{"question":"Repeated?","options":[]}]"#;
  question(r#""ambiguous-question""#, &question_params(ROOT, tool, duplicate));
  resolved(tool);

  // A live tool from another generation is not eligible in the root's current prompt.
  let tool = "fixture-foreign-prompt";
  tool_start("fixture-previous-prompt", tool);
  pending(ROOT, tool, "question");
  question(r#""foreign-prompt""#, &question_params(ROOT, tool, QUESTIONS));

  // Even a native child with spawn and tool witnesses has no question route.
  notify(
    ROOT,
    r#"{"sessionUpdate":"subagent_spawned","parent_session_id":"fixture-session","subagent_id":"fixture-agent","child_session_id":"fixture-child","attempt_id":"at1.fixture-question"}"#,
  );
  send(
    r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"fixture-child","_meta":{"promptId":"fixture-child-prompt"},"update":{"sessionUpdate":"tool_call","toolCallId":"fixture-question-tool","status":"pending"}}}"#,
  );
  pending(CHILD, QUESTION_TOOL, "question");
  question(r#""child-question""#, &question_params(CHILD, QUESTION_TOOL, QUESTIONS));
  question(
    r#""foreign-session""#,
    &question_params("fixture-other-session", QUESTION_TOOL, QUESTIONS),
  );

  pending(ROOT, QUESTION_TOOL, "question");
  let payload = question_params(ROOT, QUESTION_TOOL, QUESTIONS);
  question("83", &payload);
  question("83", &payload); // Identical retransmission retains its original envelope.
  question(r#""new-envelope""#, &payload);
}

fn finish(trace_path: &Path, prompt: &(String, String)) {
  // A reverse reply write alone is not proof that the question or turn ended.
  let deadline = Instant::now() + Duration::from_secs(10);
  while !trace_path.with_file_name("finish-question").is_file() {
    assert!(
      Instant::now() < deadline,
      "Test must release native question completion"
    );
    std::thread::sleep(Duration::from_millis(10));
  }
  resolved(QUESTION_TOOL);
  prompt_update(
    &prompt.1,
    r#"{"sessionUpdate":"tool_call_update","toolCallId":"fixture-question-tool","status":"completed"}"#,
  );
  queue_snapshot(ROOT, None, &[]);
  prompt_terminal(prompt, "end_turn", false);
}

pub(super) fn run(scenario: &str) {
  let accept = scenario == "questions-accept";
  let trace_path = PathBuf::from(std::env::var("ACP_FIXTURE_TRACE").unwrap());
  let mut trace = std::fs::OpenOptions::new()
    .create(true)
    .append(true)
    .open(&trace_path)
    .unwrap();
  let mut prompt: Option<(String, String)> = None;
  let mut session_count = 0;
  for line in io::stdin().lock().lines() {
    let line = line.unwrap();
    let id = field(&line, "id");
    if !line.contains(r#""method""#) {
      match id {
        "71" if accept => {
          assert!(line.contains(r#""id":71"#));
          assert!(line.contains(r#""optionId":"fixture-permit""#));
          writeln!(trace, "permission:71").unwrap();
          resolved(QUESTION_TOOL);
          show_accepted_question(&prompt.as_ref().unwrap().1);
        }
        "83" if accept => {
          assert!(line.contains(r#""id":83"#));
          assert!(line.contains(r#""outcome":"accepted""#));
          assert!(line.contains(r#""Pick a fixture color?":["Gold"]"#));
          assert!(line.contains(r#""Pick fixture shapes?":["Circle","Triangle"]"#));
          assert!(line.contains(r#""Write a fixture note?":["Other"]"#));
          assert!(line.contains(r#""preview":"Gold fixture preview""#));
          assert!(line.contains(r#""notes":"Disposable fixture note""#));
          assert!(!line.contains("native-color"));
          writeln!(trace, "answered:83").unwrap();
          finish(&trace_path, &prompt.take().unwrap());
        }
        "question-cancel-rpc" if !accept => {
          assert!(line.contains(r#""id":"question-cancel-rpc""#));
          assert!(line.contains(r#""result":{"outcome":"cancelled"}"#));
          writeln!(trace, "answered:question-cancel-rpc").unwrap();
          finish(&trace_path, &prompt.take().unwrap());
        }
        "wrong-phase" | "wrapped-question" | "ambiguous-question" | "foreign-prompt" | "child-question"
        | "foreign-session" | "new-envelope" => {
          assert!(line.contains(r#""result":{"outcome":"cancelled"}"#));
          writeln!(trace, "refused:{id}").unwrap();
        }
        _ => panic!("Unexpected fixture reverse response {id}"),
      }
      continue;
    }
    let method = field(&line, "method");
    writeln!(trace, "{method}").unwrap();
    match method {
      "initialize" => reply(
        id,
        r#"{"protocolVersion":1,"_meta":{"grokShell":true,"agentVersion":"1.0.96"},"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{}}}}"#,
      ),
      "session/new" => {
        session_count += 1;
        let session = match session_count {
          1 => ROOT,
          2 => "fixture-other-session",
          _ => panic!("No additional native sessions are expected"),
        };
        reply(id, &format!(r#"{{"sessionId":"{session}"}}"#));
      }
      "session/prompt" => {
        assert!(prompt.is_none());
        assert_eq!(field(&line, "sessionId"), ROOT);
        let native_prompt = field(&line, "promptId");
        prompt = Some((id.to_owned(), native_prompt.to_owned()));
        queue_snapshot(ROOT, Some(native_prompt), &[]);
        tool_start(native_prompt, QUESTION_TOOL);
        pending(ROOT, QUESTION_TOOL, "permission");
        if accept {
          approval();
          question(r#""wrong-phase""#, &question_params(ROOT, QUESTION_TOOL, QUESTIONS));
        } else {
          resolved(QUESTION_TOOL);
          pending(ROOT, QUESTION_TOOL, "question");
          question(
            r#""question-cancel-rpc""#,
            &question_params(ROOT, QUESTION_TOOL, QUESTIONS),
          );
        }
      }
      _ => panic!("Unexpected fixture ACP method {method}"),
    }
  }
}
