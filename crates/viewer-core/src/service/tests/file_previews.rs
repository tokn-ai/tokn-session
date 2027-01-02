use super::*;
use std::fs;

fn links(text: &str) -> Vec<crate::model::MessageFileLink> {
  let event = message_event(text);
  event_summary(std::slice::from_ref(&event), 0, &event).file_links
}

fn fixture(cwd: &Path, text: &str) -> (ViewerService, LoadSessionFileRequest) {
  let events = vec![message_event(text), message_event("Other message")];
  fixture_with_events(cwd, events, links(text).remove(0).file_id)
}

fn fixture_with_events(
  cwd: &Path,
  events: Vec<AgentEvent>,
  file_id: String,
) -> (ViewerService, LoadSessionFileRequest) {
  let cwd = cwd.to_str().unwrap();
  let mut session = loaded_session(events);
  session.reference.cwd = Some(cwd.into());
  let mut header = session_header("fixture", None, cwd, "2026-06-01T00:00:00Z");
  header.path = Path::new(cwd).join("fixture.jsonl");
  fs::write(&header.path, r#"{"type":"session_meta","payload":{"id":"fixture"}}"#).unwrap();
  session.reference.path = header.path.clone();
  let key = encode_session_key(&locator_for_header(ViewerProvider::Codex, &header)).unwrap();
  let repository = FakeRepository {
    listings: HashMap::new(),
    loaded: Mutex::new(Some(session)),
  };
  let service = service_with_indexed_headers(Arc::new(repository), vec![(ViewerProvider::Codex, vec![header])]);
  let request = LoadSessionFileRequest {
    session_key: key,
    event_key: encode_event_key(0),
    file_id,
  };
  (service, request)
}

#[test]
fn structured_tools_bind_to_the_exact_recorded_path_and_keep_output_separate() {
  let directory = tempfile::tempdir().unwrap();
  let path = "actual%20name.rs";
  fs::write(directory.path().join(path), "current bytes").unwrap();
  for (kind, summary) in [
    (
      ToolKind::FileRead,
      ToolSummary::FileRead {
        path: Some(path.into()),
      },
    ),
    (
      ToolKind::FileEdit,
      ToolSummary::FileEdit {
        path: Some(path.into()),
        added: None,
        removed: None,
      },
    ),
    (
      ToolKind::FileWrite,
      ToolSummary::FileWrite {
        path: Some(path.into()),
        bytes: None,
      },
    ),
  ] {
    let events = vec![
      tool_call(Provider::Codex, "file", "op", kind, Some(summary), Phase::Started, None),
      tool_call(
        Provider::Codex,
        "file",
        "op",
        kind,
        None,
        Phase::Finished,
        Some(json!("recorded output")),
      ),
    ];
    let projection = project(&events);
    let card = tool_operation_event_summary(0, projection.tool(0).unwrap());
    let file_id = card.tool.unwrap().file_id.unwrap();
    let (service, request) = fixture_with_events(directory.path(), events, file_id);
    assert!(
      matches!(service.load_session_file(request), Ok(SessionFilePreview::Text {text, ..}) if text == "current bytes")
    );
  }
}

#[test]
fn file_references_are_bounded_complete_source_spans() {
  let text =
    "\u{feff}📁 Changes in [`lexer`](src/lexer.rs:12) and `README.md`.\n\n[notes][id]\n\n[id]: <docs/a b.md#L1-L4>";
  let utf16: Vec<_> = text.encode_utf16().collect();
  let found = links(text);
  assert_eq!(found.len(), 3);
  for (link, expected) in found
    .iter()
    .zip(["[`lexer`](src/lexer.rs:12)", "`README.md`", "[notes][id]"])
  {
    assert_eq!(String::from_utf16(&utf16[link.start..link.end]).unwrap(), expected);
  }
  assert_eq!(links(&"[A](a.rs) ".repeat(70)).len(), 64);
  assert_eq!(links("`Makefile:3` and [build](Dockerfile:4)").len(), 2);
  assert_ne!(links("[A](a.rs)")[0].file_id, links("[A](b.rs)")[0].file_id);
  for value in [
    "[web](https://example.com/code.rs)",
    "[s](javascript:alert(1))",
    "[s](javascript:1)",
    "[x](data:text/html,x)",
    "[x](file://remote/private.log)",
    "[x](//remote/private.log)",
    "[x](../secret)",
    "[x](%2e%2e/secret)",
    "[x](bad%00.txt)",
    "[x](bad%ZZ.txt)",
    "![image](a.png)",
    "[`file.rs`](https://example.com)",
    "`cargo test`",
    "`obj.field`",
    "`src.run()`",
    "```rs\n`src/test.rs`\n[x](a.txt)\n```",
    "<a href='a.txt'>test</a>",
    "[x](a.rs#L4-L1)",
    "[x](a.rs:0)",
  ] {
    assert!(links(value).is_empty(), "{value}");
  }
  let mut hidden = message_event("[private](a.md)");
  if let AgentEvent::Message(message) = &mut hidden {
    message.provenance = Some(MessageProvenance {
      source: json!({}),
      display: Some(false),
      native: None,
      surface_op: None,
      source_event_seqs: None,
    });
  }
  assert!(
    event_summary(std::slice::from_ref(&hidden), 0, &hidden)
      .file_links
      .is_empty()
  );
}

#[test]
fn reads_current_project_file_only_from_the_matching_message() {
  let dir = tempfile::tempdir().unwrap();
  let (service, request) = fixture(dir.path(), "[report](./report%20one.txt#L2-L3)");
  let file = dir.path().join("report one.txt");
  // Discovery works before the file is created. Every open reads current bytes.
  for contents in ["one\ntwo\nthree", "edited"] {
    fs::write(&file, contents).unwrap();
    let SessionFilePreview::Text {
      path,
      text,
      line,
      end_line,
    } = service.load_session_file(request.clone()).unwrap()
    else {
      panic!("expected text")
    };
    assert_eq!(path, "report one.txt");
    assert_eq!(text, contents);
    assert_eq!((line, end_line), (Some(2), Some(3)));
  }
  let shared = service
    .scoped_to_sessions(std::slice::from_ref(&request.session_key))
    .unwrap();
  assert!(shared.load_session_file(request.clone()).is_err());
  for wrong in [
    LoadSessionFileRequest {
      event_key: encode_event_key(1),
      ..request.clone()
    },
    LoadSessionFileRequest {
      event_key: "window.v1.6f6c64.event.v1.0".into(),
      ..request.clone()
    },
    LoadSessionFileRequest {
      file_id: file.to_string_lossy().into_owned(),
      ..request.clone()
    },
    LoadSessionFileRequest {
      session_key: key_for("unknown"),
      ..request.clone()
    },
  ] {
    assert!(service.load_session_file(wrong).is_err());
  }
  let mut forged = serde_json::to_value(request).unwrap();
  forged["path"] = json!("unrelated.txt");
  assert!(serde_json::from_value::<LoadSessionFileRequest>(forged).is_err());
}

#[test]
fn handles_absolute_references_inline_locations_and_rasters() {
  let dir = tempfile::tempdir().unwrap();
  let source = dir.path().join("foo.rs");
  fs::write(&source, "fn main() {}").unwrap();
  let url = url::Url::from_file_path(&source).unwrap();
  for link in [
    format!("[source]({url}#L11)"),
    "`foo.rs:11:2`".into(),
    format!("[foo](<{}:11>)", source.to_string_lossy().replace('\\', "/")),
  ] {
    let (service, request) = fixture(dir.path(), &link);
    assert!(
      matches!(
        service.load_session_file(request),
        Ok(SessionFilePreview::Text { line: Some(11), .. })
      ),
      "{link}"
    );
  }
  let (service, request) = fixture(dir.path(), "[screenshot](screen.png)");
  let file = dir.path().join("screen.png");
  fs::write(&file, "<svg onload='alert(1)'></svg>").unwrap();
  assert!(service.load_session_file(request.clone()).is_err());
  image::DynamicImage::new_rgb8(3, 2).save(&file).unwrap();
  let SessionFilePreview::Image { image, .. } = service.load_session_file(request).unwrap() else {
    panic!("expected image")
  };
  assert_eq!((image.width, image.height), (3, 2));
  assert_eq!(image.mime_type, "image/png");
}

#[test]
fn rejects_outside_hidden_missing_oversized_and_binary_files() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().join("project");
  fs::create_dir(&root).unwrap();
  fs::write(dir.path().join("other.txt"), "outside").unwrap();
  fs::write(root.join(".env"), "private").unwrap();
  fs::write(root.join("binary"), b"\0binary").unwrap();
  fs::write(root.join("huge.txt"), vec![b'a'; 512 * 1024 + 1]).unwrap();
  #[cfg(unix)]
  {
    std::os::unix::fs::symlink(dir.path().join("other.txt"), root.join("escaped.txt")).unwrap();
    std::os::unix::fs::symlink(dir.path(), root.join("outside")).unwrap();
  }
  for path in [
    dir.path().join("other.txt"),
    ".env".into(),
    "absent.txt".into(),
    "binary".into(),
    "huge.txt".into(),
    "escaped.txt".into(),
    "outside/other.txt".into(),
  ] {
    let (service, request) = fixture(
      &root,
      &format!("[file](<{}>)", path.to_string_lossy().replace('\\', "/")),
    );
    assert!(service.load_session_file(request).is_err(), "{}", path.display());
  }
}
