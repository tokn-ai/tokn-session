use std::{
  collections::HashSet,
  io::{BufRead, Read, Write},
};

use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use crate::{
  managed::{
    Answer, Attention, Interaction, InteractionKind, MAX_ANSWER_LENGTH, PermissionDecision, PiAnswer, PiDialog,
    Question, QuestionAnswer, RpcAnswer,
  },
  terminal_text,
};

const MAX_MENU_BYTES: usize = 16 * 1024;
const CONFIRM: &str = "Send this answer? Type yes to confirm: ";

#[derive(Clone, Copy)]
enum Request<'a> {
  Rpc(&'a Interaction),
  Pi(&'a PiDialog),
}

pub(super) fn prompt(attention: &Attention, input: impl BufRead, output: impl Write) -> Result<Option<Answer>> {
  let mut terminal = Terminal { input, output };
  if let Some(reason) = attention.unavailable_reason {
    writeln!(terminal.output, "Worker input is unavailable. {}", label(reason))?;
    return Ok(None);
  }
  let native = attention.interactions.iter().filter(|item| !item.response_pending);
  if native
    .clone()
    .any(|item| item.questions.iter().any(|question| question.is_secret))
  {
    writeln!(
      terminal.output,
      "Secret questions require protected JSON input with project answer JOB."
    )?;
  }
  if attention
    .pi_dialog
    .as_ref()
    .is_some_and(|dialog| dialog.kind == "editor")
  {
    writeln!(
      terminal.output,
      "Use project answer JOB with JSON input for the Pi editor."
    )?;
  }

  let requests: Vec<_> = native
    .filter(|item| actionable_rpc(item))
    .map(Request::Rpc)
    .chain(
      attention
        .pi_dialog
        .as_ref()
        .filter(|dialog| actionable_pi(dialog))
        .map(Request::Pi),
    )
    .collect();
  let request = match requests.as_slice() {
    [] => {
      writeln!(terminal.output, "No pending worker requests can be answered here.")?;
      return Ok(None);
    }
    [request] => *request,
    _ => {
      writeln!(terminal.output, "Pending worker requests")?;
      for (index, request) in requests.iter().enumerate() {
        let (kind, title) = request.heading();
        writeln!(terminal.output, "  {}. {kind} — {}", index + 1, label(title))?;
      }
      let Some(index) = terminal.choose(requests.len(), "Choose a request (q to cancel): ")? else {
        return Ok(None);
      };
      requests[index]
    }
  };

  let (kind, title) = request.heading();
  writeln!(terminal.output, "{kind} — {}", label(title))?;
  let answer = match request {
    Request::Rpc(interaction) => {
      let runtime_id = verified_id(&attention.runtime_id, "runtime")?;
      let instance_id = verified_id(&attention.instance_id, "instance")?;
      terminal.rpc(interaction)?.map(|response| Answer::Rpc {
        request_id: Uuid::new_v4(),
        runtime_id,
        instance_id,
        interaction_id: interaction.interaction_id.clone(),
        response,
      })
    }
    Request::Pi(dialog) => terminal.pi(dialog)?.map(|response| Answer::Pi {
      request_id: Uuid::new_v4(),
      dialog_id: dialog.dialog_id.clone(),
      response,
    }),
  };
  let Some(answer) = answer else {
    return Ok(None);
  };
  if let Answer::Rpc {
    response: RpcAnswer::Permission { decision },
    ..
  } = &answer
  {
    writeln!(terminal.output, "Selected response: {}", permission_label(*decision))?;
  }
  let confirmed = terminal
    .line(CONFIRM, MAX_MENU_BYTES)?
    .is_some_and(|line| line.trim() == "yes");
  Ok(confirmed.then_some(answer))
}

impl Request<'_> {
  fn heading(&self) -> (&str, &str) {
    match self {
      Self::Rpc(item) if item.kind == InteractionKind::Permission => ("Permission request", &item.title),
      Self::Rpc(item) => ("Worker questions", &item.title),
      Self::Pi(dialog) => ("Pi dialog", &dialog.title),
    }
  }
}

fn actionable_rpc(item: &Interaction) -> bool {
  if item.interaction_id.is_empty() {
    return false;
  }
  match item.kind {
    InteractionKind::Permission => !item.permission_decisions.is_empty(),
    InteractionKind::Question => {
      let mut ids = HashSet::new();
      !item.questions.is_empty()
        && item.questions.iter().all(|question| {
          !question.is_secret
            && !question.question_id.is_empty()
            && ids.insert(question.question_id.as_str())
            && (!question.options.is_empty() || question.allows_free_text)
        })
    }
    _ => false,
  }
}

fn actionable_pi(dialog: &PiDialog) -> bool {
  !dialog.dialog_id.is_empty()
    && match dialog.kind.as_str() {
      "confirm" | "input" => true,
      "select" => !dialog.options.is_empty(),
      _ => false,
    }
}

fn verified_id(id: &Option<String>, kind: &str) -> Result<String> {
  id.as_ref()
    .filter(|id| !id.is_empty())
    .cloned()
    .with_context(|| format!("The pending requests lack a verified {kind} ID"))
}

struct Terminal<I, O> {
  input: I,
  output: O,
}

impl<I: BufRead, O: Write> Terminal<I, O> {
  fn line(&mut self, prompt: &str, limit: usize) -> Result<Option<String>> {
    write!(self.output, "{prompt}")?;
    self.output.flush()?;

    let mut bytes = Vec::new();
    (&mut self.input)
      .take((limit + 2) as u64)
      .read_until(b'\n', &mut bytes)?;
    if bytes.last() != Some(&b'\n') {
      ensure!(bytes.len() <= limit, "Worker answer input exceeded the line limit");
      return Ok(None);
    }
    bytes.pop();
    if bytes.last() == Some(&b'\r') {
      bytes.pop();
    }
    ensure!(bytes.len() <= limit, "Worker answer input exceeded the line limit");
    ensure!(!bytes.contains(&0), "Worker answer input contains a NUL character");
    Ok(Some(
      String::from_utf8(bytes).context("Worker answer input is not valid UTF-8")?,
    ))
  }

  fn choose(&mut self, count: usize, prompt: &str) -> Result<Option<usize>> {
    loop {
      let Some(line) = self.line(prompt, MAX_MENU_BYTES)? else {
        return Ok(None);
      };
      if line.trim() == "q" {
        return Ok(None);
      }
      if let Some(choice) = option_index(line.trim(), count) {
        return Ok(Some(choice));
      }
      writeln!(self.output, "Choose a number from 1 to {count}.")?;
    }
  }

  fn rpc(&mut self, item: &Interaction) -> Result<Option<RpcAnswer>> {
    if let Some(details) = &item.details {
      self.details(details)?;
    }
    if item.kind == InteractionKind::Permission {
      for (index, decision) in item.permission_decisions.iter().enumerate() {
        writeln!(self.output, "  {}. {}", index + 1, permission_label(*decision))?;
      }
      return Ok(
        self
          .choose(
            item.permission_decisions.len(),
            "Choose a permission response (q to cancel): ",
          )?
          .map(|index| RpcAnswer::Permission {
            decision: item.permission_decisions[index],
          }),
      );
    }

    let mut answers = Vec::with_capacity(item.questions.len());
    for (index, question) in item.questions.iter().enumerate() {
      writeln!(
        self.output,
        "Question {} of {} — {}",
        index + 1,
        item.questions.len(),
        label(&question.prompt)
      )?;
      let Some(answer) = self.question(question)? else {
        return Ok(None);
      };
      answers.push(answer);
    }
    Ok(Some(RpcAnswer::Answers { answers }))
  }

  fn question(&mut self, question: &Question) -> Result<Option<QuestionAnswer>> {
    let option_count = question.options.len();
    let mut answer = QuestionAnswer {
      question_id: question.question_id.clone(),
      answers: Vec::new(),
      custom: None,
    };
    if option_count > 0 {
      for (index, option) in question.options.iter().enumerate() {
        write!(self.output, "  {}. {}", index + 1, label(&option.label))?;
        if let Some(description) = &option.description {
          write!(self.output, " — {}", label(description))?;
        }
        writeln!(self.output)?;
      }
      if question.allows_free_text {
        writeln!(self.output, "  {}. Write an answer", option_count + 1)?;
      }
      let count = option_count + usize::from(question.allows_free_text);
      let choices = if question.multiple {
        self.choose_multiple(question, count)?
      } else {
        self
          .choose(count, "Choose an answer (q to cancel): ")?
          .map(|index| vec![index])
      };
      let Some(choices) = choices else {
        return Ok(None);
      };
      answer.answers = choices
        .into_iter()
        .filter_map(|index| question.options.get(index))
        .map(|option| option.label.clone())
        .collect();
    }
    if answer.answers.is_empty() {
      let Some(written) = self.written_answer("Write an answer: ", false)? else {
        return Ok(None);
      };
      answer.custom = Some(written);
    } else if question.allows_free_text && question.allows_option_notes {
      let Some(note) = self.written_answer("Add a note (Enter to skip): ", true)? else {
        return Ok(None);
      };
      if !note.trim().is_empty() {
        answer.custom = Some(note);
      }
    }
    Ok(Some(answer))
  }

  fn choose_multiple(&mut self, question: &Question, count: usize) -> Result<Option<Vec<usize>>> {
    loop {
      let Some(line) = self.line(
        "Choose answer numbers separated by commas (q to cancel): ",
        MAX_MENU_BYTES,
      )?
      else {
        return Ok(None);
      };
      if line.trim() == "q" {
        return Ok(None);
      }
      let choices = line
        .split(',')
        .map(|part| option_index(part.trim(), count))
        .collect::<Option<Vec<_>>>();
      let mut labels = HashSet::new();
      if let Some(choices) = choices
        && (choices.len() == 1
          || choices.iter().all(|choice| {
            question
              .options
              .get(*choice)
              .is_some_and(|option| labels.insert(option.label.as_str()))
          }))
      {
        return Ok(Some(choices));
      }
      writeln!(
        self.output,
        "Choose distinct options or choose to write an answer by itself."
      )?;
    }
  }

  fn written_answer(&mut self, prompt: &str, allow_empty: bool) -> Result<Option<String>> {
    loop {
      let Some(line) = self.line(prompt, 4 * MAX_ANSWER_LENGTH)? else {
        return Ok(None);
      };
      if line.chars().count() <= MAX_ANSWER_LENGTH && (allow_empty || !line.trim().is_empty()) {
        return Ok(Some(line));
      }
      writeln!(self.output, "Enter up to {MAX_ANSWER_LENGTH} characters.")?;
    }
  }

  fn pi(&mut self, dialog: &PiDialog) -> Result<Option<PiAnswer>> {
    if let Some(message) = &dialog.message {
      self.details(message)?;
    }
    let mut answer = PiAnswer {
      value: None,
      confirmed: None,
      cancelled: false,
    };
    match dialog.kind.as_str() {
      "confirm" => {
        writeln!(self.output, "  1. Yes\n  2. No")?;
        let Some(index) = self.choose(2, "Choose a confirmation (q to cancel): ")? else {
          return Ok(None);
        };
        answer.confirmed = Some(index == 0);
      }
      "select" => {
        for (index, option) in dialog.options.iter().enumerate() {
          writeln!(self.output, "  {}. {}", index + 1, label(option))?;
        }
        let Some(index) = self.choose(dialog.options.len(), "Choose an option (q to cancel): ")? else {
          return Ok(None);
        };
        answer.value = Some(dialog.options[index].clone());
      }
      "input" => {
        let Some(value) = self.line("Enter a value: ", MAX_ANSWER_LENGTH)? else {
          return Ok(None);
        };
        answer.value = Some(value);
      }
      _ => anyhow::bail!("This Pi dialog requires the existing JSON answer command"),
    }
    Ok(Some(answer))
  }

  fn details(&mut self, text: &str) -> Result<()> {
    for line in text.lines() {
      writeln!(self.output, "  | {}", label(line))?;
    }
    Ok(())
  }
}

fn permission_label(decision: PermissionDecision) -> &'static str {
  match decision {
    PermissionDecision::AllowOnce => "Allow once",
    PermissionDecision::Deny => "Deny",
  }
}

fn option_index(text: &str, count: usize) -> Option<usize> {
  text
    .parse::<usize>()
    .ok()?
    .checked_sub(1)
    .filter(|index| *index < count)
}

fn label(text: &str) -> String {
  terminal_text(text).replace('\n', "\\n").replace('\t', "\\t")
}

#[cfg(test)]
mod tests {
  use serde_json::{Value, json};

  use super::*;

  fn rpc(interactions: Vec<Value>) -> Attention {
    Attention {
      runtime_id: Some("runtime/key".into()),
      instance_id: Some("instance:1".into()),
      interactions: interactions
        .into_iter()
        .map(|item| serde_json::from_value(item).unwrap())
        .collect(),
      ..Attention::default()
    }
  }

  fn permission(id: &str, title: &str, pending: bool, decisions: &[&str]) -> Value {
    json!({
      "interaction_id": id, "kind": "permission", "title": title,
      "details": "Inspect fixture\n1. Untrusted detail\n\u{1b}[2J", "questions": [],
      "permission_decisions": decisions, "response_pending": pending,
    })
  }

  fn questions(id: &str, title: &str, questions: Vec<Value>) -> Value {
    json!({
      "interaction_id": id, "kind": "question", "title": title,
      "details": "Additional request context", "questions": questions,
      "permission_decisions": [], "response_pending": false,
    })
  }

  fn question(id: &str, options: &[&str], free_text: bool, notes: bool, multiple: bool) -> Value {
    json!({
      "question_id": id, "prompt": format!("Question for {id}"), "options": options.iter().map(|label| {
        json!({"label": label, "description": "Choose for the fixture"})
      }).collect::<Vec<_>>(),
      "allows_free_text": free_text, "allows_option_notes": notes, "multiple": multiple,
    })
  }

  fn ask(attention: &Attention, input: &[u8]) -> Result<(Option<Answer>, String)> {
    let mut output = Vec::new();
    let answer = prompt(attention, input, &mut output)?;
    Ok((answer, String::from_utf8(output)?))
  }

  #[test]
  fn single_permission_preserves_native_order_identity_and_safe_details() -> Result<()> {
    let attention = rpc(vec![permission(
      "permission:exact",
      "Tool\nrequest",
      false,
      &["deny", "allow_once"],
    )]);
    let (answer, output) = ask(&attention, b"2\nyes\n")?;
    let Some(Answer::Rpc {
      request_id,
      runtime_id,
      instance_id,
      interaction_id,
      response,
    }) = answer
    else {
      anyhow::bail!("expected an exact permission answer");
    };
    assert_eq!(request_id.get_version_num(), 4);
    assert_eq!(
      (runtime_id.as_str(), instance_id.as_str(), interaction_id.as_str()),
      ("runtime/key", "instance:1", "permission:exact")
    );
    assert!(matches!(
      response,
      RpcAnswer::Permission {
        decision: PermissionDecision::AllowOnce
      }
    ));
    assert!(!output.contains("Choose a request"));
    assert!(!output.contains('\u{1b}'));
    assert!(output.contains("Permission request — Tool\\nrequest"));
    assert!(output.contains("\n  | 1. Untrusted detail\n"));
    assert!(output.contains("  1. Deny\n  2. Allow once\n"));
    assert!(output.ends_with(&format!("Selected response: Allow once\n{CONFIRM}")));
    Ok(())
  }

  #[test]
  fn picks_an_actionable_request_and_answers_every_question_together_without_echoing_text() -> Result<()> {
    let attention = rpc(vec![
      permission("already-sent", "Waiting on acknowledgement", true, &["allow_once"]),
      permission("permission", "A second request", false, &["allow_once"]),
      questions(
        "group:original",
        "Grouped options",
        vec![
          question("multi", &["Alpha", "Beta\nnext"], true, true, true),
          question("custom", &["Option"], true, false, false),
          question("line", &[], true, false, false),
        ],
      ),
    ]);
    let (answer, output) = ask(
      &attention,
      b"2\n1,1\n2,1\n  private note  \n2\nq\nprivate answer\nyes\n",
    )?;
    let Some(Answer::Rpc {
      interaction_id,
      response: RpcAnswer::Answers { answers },
      ..
    }) = answer
    else {
      anyhow::bail!("expected a grouped answer");
    };
    assert_eq!(interaction_id, "group:original");
    assert_eq!(
      serde_json::to_value(answers)?,
      json!([
        {"question_id": "multi", "answers": ["Beta\nnext", "Alpha"], "custom": "  private note  "},
        {"question_id": "custom", "answers": [], "custom": "q"},
        {"question_id": "line", "answers": [], "custom": "private answer"},
      ])
    );
    assert!(output.contains("  2. Worker questions — Grouped options"));
    assert!(output.contains("\n  | Additional request context\n"));
    assert!(output.contains("Beta\\nnext — Choose for the fixture"));
    assert!(output.contains("Choose distinct options"));
    for hidden in ["Waiting on acknowledgement", "private note", "private answer"] {
      assert!(!output.contains(hidden));
    }
    assert_eq!(output.matches(CONFIRM).count(), 1);
    Ok(())
  }

  #[test]
  fn quits_without_a_completed_confirmation_and_rejects_unbounded_input() -> Result<()> {
    let attention = rpc(vec![permission("request", "Tool", false, &["allow_once", "deny"])]);
    for input in [b"q\n".as_slice(), b"1\n", b"1\nyes", b"1\nno\n", b"1\ny\n"] {
      assert!(ask(&attention, input)?.0.is_none());
    }
    let longer = vec![b'1'; MAX_MENU_BYTES + 3];
    assert!(
      ask(&attention, &longer)
        .err()
        .unwrap()
        .to_string()
        .contains("line limit")
    );
    let (answer, _) = ask(&attention, b"3\r\n1\r\nyes\r\n")?;
    assert!(answer.is_some());
    Ok(())
  }

  #[test]
  fn leaves_secret_groups_and_multiline_pi_editors_for_protected_json_input() -> Result<()> {
    let mut secret = question("secret", &["PRIVATE SECRET OPTION"], true, false, false);
    secret["is_secret"] = json!(true);
    let mut attention = rpc(vec![questions(
      "request",
      "PRIVATE SECRET GROUP",
      vec![question("normal", &["Allow"], false, false, false), secret],
    )]);
    attention.pi_dialog = Some(PiDialog {
      dialog_id: "editor".into(),
      kind: "editor".into(),
      title: "PRIVATE DRAFT".into(),
      message: None,
      options: Vec::new(),
    });
    let (answer, output) = ask(&attention, b"private typed secret\nyes\n")?;
    assert!(answer.is_none());
    assert!(output.contains("Secret questions require protected JSON input"));
    assert!(output.contains("JSON input for the Pi editor"));
    for hidden in ["PRIVATE", "private typed secret", "Additional request context", CONFIRM] {
      assert!(!output.contains(hidden));
    }
    Ok(())
  }

  #[test]
  fn pi_uses_the_exact_dialog_for_confirmation_selection_and_line_input() -> Result<()> {
    let mut attention = Attention::default();
    for (kind, input, expected) in [
      (
        "confirm",
        b"2\nyes\n".as_slice(),
        json!({"value": null, "confirmed": false, "cancelled": false}),
      ),
      (
        "select",
        b"1\nyes\n",
        json!({"value": "Original option", "confirmed": null, "cancelled": false}),
      ),
      (
        "input",
        b"  typed value  \nyes\n",
        json!({"value": "  typed value  ", "confirmed": null, "cancelled": false}),
      ),
    ] {
      attention.pi_dialog = Some(PiDialog {
        dialog_id: "dialog:exact".into(),
        kind: kind.into(),
        title: "Pi fixture".into(),
        message: Some("Inspect your options".into()),
        options: vec!["Original option".into()],
      });
      let (answer, output) = ask(&attention, input)?;
      let Some(Answer::Pi {
        request_id,
        dialog_id,
        response,
      }) = answer
      else {
        anyhow::bail!("expected an exact Pi answer");
      };
      assert_eq!(dialog_id, "dialog:exact");
      assert_eq!(request_id.get_version_num(), 4);
      assert_eq!(serde_json::to_value(response)?, expected);
      assert!(!output.contains("typed value"));
    }
    Ok(())
  }
}
