//! The pinned ZCode broker indexes answers by the form's wire property order.
use super::*;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Map;
use tokn_interaction_core::mcp_forms::{
  McpForm, McpFormChoice, McpFormField, McpFormFieldKind, McpFormResponse, McpFormValue,
};

const FREE_TEXT: &str = "__zcode_free_text__";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RequestedSchema {
  #[serde(rename = "type")]
  kind: String,
  properties: Map<String, Value>,
  #[serde(default)]
  required: Vec<String>,
  #[serde(rename = "additionalProperties")]
  _additional_properties: Option<bool>,
  #[serde(rename = "title")]
  _title: Option<String>,
  #[serde(rename = "description")]
  _description: Option<String>,
}

pub(super) fn parse_callback(params: &CallbackParams, property_order: &[String]) -> Option<McpForm> {
  let schema = params.schema.as_ref()?;
  let request_id = params.request_id.strip_prefix("mcp-elicit-")?;
  let id = uuid::Uuid::parse_str(request_id).ok()?;
  if id.get_version_num() != 4
    || id.hyphenated().to_string() != request_id
    || schema["interaction"] != "mcp_elicitation"
    || params.tool_call_id.is_none()
    || params.turn_id.is_none()
    || params.origin.is_some()
  {
    return None;
  }
  let server_name = schema["serverName"].as_str()?;
  let message = params.input["message"].as_str()?;
  let requested_schema = schema.get("requestedSchema")?;
  if params.input["serverName"] != server_name
    || params.prompt.as_deref() != Some(message)
    || params.input.get("requestedSchema") != Some(requested_schema)
  {
    return None;
  }
  let schema = RequestedSchema::deserialize(requested_schema).ok()?;
  let questions = params.questions.as_deref()?;
  let mut required = HashSet::new();
  if schema.kind != "object"
    || schema.properties.len() != property_order.len()
    || questions.len() != property_order.len()
    || schema
      .required
      .iter()
      .any(|name| !schema.properties.contains_key(name) || !required.insert(name.as_str()))
  {
    return None;
  }
  let fields = property_order
    .iter()
    .zip(questions)
    .map(|(name, question)| {
      // The pinned broker writes result fields into an ordinary JS object.
      if name == "__proto__" {
        return None;
      }
      let field = parse_field(
        name,
        schema.properties.get(name)?.as_object()?,
        required.contains(name.as_str()),
      )?;
      matches_question(&field, message, question).then_some(field)
    })
    .collect::<Option<Vec<_>>>()?;
  let form = McpForm {
    server_name: server_name.to_owned(),
    message: message.to_owned(),
    fields,
  };
  form.validate().ok()?;
  Some(form)
}

fn parse_field(name: &str, field: &Map<String, Value>, required: bool) -> Option<McpFormField> {
  let (kind, supported): (_, &[&str]) = match field.get("type")?.as_str()? {
    "boolean" => (McpFormFieldKind::Boolean, &[]),
    "string" if field.contains_key("enum") => {
      let values: Vec<String> = optional(field, "enum")??;
      let labels: Option<Vec<String>> = optional(field, "enumNames")?;
      let options = values
        .into_iter()
        .enumerate()
        .map(|(index, value)| {
          let label = labels
            .as_ref()
            .and_then(|labels| labels.get(index))
            .cloned()
            .unwrap_or_else(|| value.clone());
          (value != FREE_TEXT).then_some(McpFormChoice { value, label })
        })
        .collect::<Option<_>>()?;
      (McpFormFieldKind::Choice { options }, &["enum", "enumNames"])
    }
    "string" => (
      McpFormFieldKind::String {
        min_length: optional(field, "minLength")?,
        max_length: optional(field, "maxLength")?,
      },
      &["minLength", "maxLength"],
    ),
    "integer" => (
      McpFormFieldKind::Integer {
        minimum: optional(field, "minimum")?,
        maximum: optional(field, "maximum")?,
      },
      &["minimum", "maximum"],
    ),
    "number" => (
      McpFormFieldKind::Number {
        minimum: optional(field, "minimum")?,
        maximum: optional(field, "maximum")?,
      },
      &["minimum", "maximum"],
    ),
    _ => return None,
  };
  if field.keys().any(|key| {
    !matches!(key.as_str(), "type" | "default" | "title" | "description") && !supported.contains(&key.as_str())
  }) {
    return None;
  }
  let default = optional(field, "default")?;
  if matches!(&default, Some(McpFormValue::String(value)) if value == FREE_TEXT) {
    return None;
  }
  Some(McpFormField {
    name: name.to_owned(),
    title: optional(field, "title")?,
    description: optional(field, "description")?,
    required,
    default,
    kind,
  })
}

fn optional<T: DeserializeOwned>(field: &Map<String, Value>, name: &str) -> Option<Option<T>> {
  field.get(name).map(T::deserialize).transpose().ok()
}

fn matches_question(field: &McpFormField, message: &str, question: &NativeQuestion) -> bool {
  let header = field.title.as_deref().unwrap_or(&field.name);
  let expected = field
    .description
    .clone()
    .unwrap_or_else(|| format!("{message}\n\n{header}"));
  if question.multi_select
    || question.header != header
    || question.question != expected
    || !display_text(&question.header, 4096)
    || !display_text(&question.question, 8194)
    || question.options.iter().any(|option| {
      option.description.is_some()
        || option.preview.is_some()
        || !display_text(&option.label, 4096)
        || !display_text(&option.value, 4096)
    })
  {
    return false;
  }
  let options = question
    .options
    .iter()
    .map(|option| (option.value.as_str(), option.label.as_str()));
  match &field.kind {
    McpFormFieldKind::Boolean => options.eq([("true", "Yes"), ("false", "No")]),
    McpFormFieldKind::Choice { options: choices } => options.eq(
      choices
        .iter()
        .map(|choice| (choice.value.as_str(), choice.label.as_str())),
    ),
    _ => options.eq([(FREE_TEXT, "Type your answer")]),
  }
}

pub(super) fn answer(form: &McpForm, response: McpFormResponse) -> Result<Value, InteractionError> {
  form.validate_response(&response)?;
  match response {
    McpFormResponse::Accept { values } => {
      let mut content = Map::new();
      for (index, field) in form.fields.iter().enumerate() {
        if let Some(value) = values.get(&field.name) {
          let value = match value {
            McpFormValue::Boolean(value) => value.to_string(),
            McpFormValue::Integer(value) => value.to_string(),
            McpFormValue::Number(value) => value.to_string(),
            McpFormValue::String(value) if value != FREE_TEXT => value.clone(),
            McpFormValue::String(_) => {
              return Err(InteractionError::invalid(
                "Answer collides with ZCode's free-text marker",
              ));
            }
          };
          content.insert(format!("answer_{index}"), Value::String(value));
        }
      }
      Ok(json!({"action":"accept", "content":content}))
    }
    McpFormResponse::Decline => Ok(json!({"action":"decline"})),
    McpFormResponse::Cancel => Ok(json!({"action":"cancel"})),
  }
}
