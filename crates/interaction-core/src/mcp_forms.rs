//! Typed answers to flat MCP forms. Provider callback identifiers stay separate.

use crate::InteractionError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const MAX_FIELDS: usize = 32;
const MAX_CHOICES: usize = 64;
const MAX_LABEL_BYTES: usize = 4096;
const MAX_VALUE_BYTES: usize = 32 * 1024;
const MAX_ANSWER_BYTES: usize = 64 * 1024;
const MAX_EXACT_INTEGER: u64 = (1 << 53) - 1;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpForm {
  pub server_name: String,
  pub message: String,
  pub fields: Vec<McpFormField>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpFormField {
  pub name: String,
  pub title: Option<String>,
  pub description: Option<String>,
  pub required: bool,
  pub default: Option<McpFormValue>,
  pub kind: McpFormFieldKind,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpFormFieldKind {
  Boolean,
  String {
    min_length: Option<usize>,
    max_length: Option<usize>,
  },
  Integer {
    minimum: Option<f64>,
    maximum: Option<f64>,
  },
  Number {
    minimum: Option<f64>,
    maximum: Option<f64>,
  },
  Choice {
    options: Vec<McpFormChoice>,
  },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpFormChoice {
  pub value: String,
  pub label: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
pub enum McpFormValue {
  Boolean(bool),
  Integer(i64),
  Number(f64),
  String(String),
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpFormResponse {
  /// Absent optional fields remain absent. A default is a hint to the caller.
  Accept {
    values: BTreeMap<String, McpFormValue>,
  },
  Decline,
  Cancel,
}

impl McpForm {
  pub fn validate(&self) -> Result<(), InteractionError> {
    let mut names = BTreeSet::new();
    if !valid_name(&self.server_name)
      || self.message.trim().is_empty()
      || !valid_label(&self.message)
      || self.fields.is_empty()
      || self.fields.len() > MAX_FIELDS
      || self.fields.iter().any(|field| {
        !valid_name(&field.name)
          || !names.insert(&field.name)
          || field.title.as_deref().is_some_and(|value| !valid_label(value))
          || field.description.as_deref().is_some_and(|value| !valid_label(value))
          || !field.kind.is_valid()
          || field
            .default
            .as_ref()
            .is_some_and(|value| !value.is_valid() || !field.kind.accepts(value))
      })
    {
      return Err(InteractionError::invalid("Invalid MCP form definition"));
    }
    Ok(())
  }

  pub fn validate_response(&self, response: &McpFormResponse) -> Result<(), InteractionError> {
    response.validate_payload()?;
    let McpFormResponse::Accept { values } = response else {
      return Ok(());
    };
    for field in &self.fields {
      match values.get(&field.name) {
        Some(value) if field.kind.accepts(value) => {}
        None if !field.required => {}
        Some(_) => return Err(InteractionError::invalid("MCP form answer does not match its field")),
        None => return Err(InteractionError::invalid("A required MCP form field has no answer")),
      }
    }
    if values
      .keys()
      .any(|name| !self.fields.iter().any(|field| &field.name == name))
    {
      return Err(InteractionError::invalid("MCP form answer contains an unknown field"));
    }
    Ok(())
  }
}

impl McpFormResponse {
  /// Check values before hashing or retaining the response.
  pub fn validate_payload(&self) -> Result<(), InteractionError> {
    let Self::Accept { values } = self else {
      return Ok(());
    };
    if values.len() > MAX_FIELDS
      || values
        .iter()
        .any(|(name, value)| !valid_name(name) || !value.is_valid())
      || values
        .values()
        .filter_map(|value| match value {
          McpFormValue::String(value) => Some(value.len()),
          _ => None,
        })
        .sum::<usize>()
        > MAX_ANSWER_BYTES
    {
      return Err(InteractionError::invalid(
        "MCP form answer exceeds its supported limits",
      ));
    }
    Ok(())
  }
}

impl McpFormValue {
  fn is_valid(&self) -> bool {
    match self {
      Self::Boolean(_) => true,
      Self::Integer(value) => value.unsigned_abs() <= MAX_EXACT_INTEGER,
      Self::Number(value) => value.is_finite(),
      Self::String(value) => value.len() <= MAX_VALUE_BYTES,
    }
  }
}

impl McpFormFieldKind {
  fn is_valid(&self) -> bool {
    match self {
      Self::Boolean => true,
      Self::String { min_length, max_length } => {
        min_length.is_none_or(|minimum| minimum <= max_length.unwrap_or(MAX_VALUE_BYTES).min(MAX_VALUE_BYTES))
      }
      Self::Integer { minimum, maximum } | Self::Number { minimum, maximum } => {
        minimum.is_none_or(f64::is_finite)
          && maximum.is_none_or(f64::is_finite)
          && minimum.is_none_or(|minimum| maximum.is_none_or(|maximum| minimum <= maximum))
      }
      Self::Choice { options } => {
        let mut values = BTreeSet::new();
        !options.is_empty()
          && options.len() <= MAX_CHOICES
          && options
            .iter()
            .all(|choice| valid_label(&choice.value) && valid_label(&choice.label) && values.insert(&choice.value))
      }
    }
  }

  fn accepts(&self, value: &McpFormValue) -> bool {
    use McpFormValue::*;
    match (self, value) {
      (Self::Boolean, Boolean(_)) => true,
      (Self::String { min_length, max_length }, String(value)) => {
        let length = value.chars().count();
        min_length.is_none_or(|minimum| length >= minimum) && max_length.is_none_or(|maximum| length <= maximum)
      }
      (Self::Choice { options }, String(value)) => options.iter().any(|choice| &choice.value == value),
      (Self::Integer { minimum, maximum } | Self::Number { minimum, maximum }, Integer(value)) => {
        in_range(*value as f64, *minimum, *maximum)
      }
      (Self::Number { minimum, maximum }, Number(value)) => in_range(*value, *minimum, *maximum),
      _ => false,
    }
  }
}

fn in_range(value: f64, minimum: Option<f64>, maximum: Option<f64>) -> bool {
  minimum.is_none_or(|minimum| value >= minimum) && maximum.is_none_or(|maximum| value <= maximum)
}

fn valid_name(value: &str) -> bool {
  !value.is_empty() && value.len() <= 256 && value.trim() == value && !value.chars().any(char::is_control)
}

fn valid_label(value: &str) -> bool {
  value.len() <= MAX_LABEL_BYTES
    && !value
      .chars()
      .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn form() -> McpForm {
    McpForm {
      server_name: "fixture".into(),
      message: "Choose the settings".into(),
      fields: vec![
        McpFormField {
          name: "count".into(),
          title: None,
          description: None,
          required: true,
          default: None,
          kind: McpFormFieldKind::Integer {
            minimum: Some(1.0),
            maximum: Some(5.0),
          },
        },
        McpFormField {
          name: "note".into(),
          title: None,
          description: None,
          required: false,
          default: Some(McpFormValue::String("offered default".into())),
          kind: McpFormFieldKind::String {
            min_length: None,
            max_length: Some(20),
          },
        },
      ],
    }
  }

  #[test]
  fn answers_keep_optional_omission_and_distinct_decline_and_cancel() {
    let form = form();
    assert!(form.validate().is_ok());
    let response = McpFormResponse::Accept {
      values: BTreeMap::from([("count".into(), McpFormValue::Integer(4))]),
    };
    assert!(form.validate_response(&response).is_ok());
    assert_eq!(
      serde_json::to_value(response).unwrap(),
      serde_json::json!({"action":"accept","values":{"count":4}})
    );
    assert!(form.validate_response(&McpFormResponse::Decline).is_ok());
    assert!(form.validate_response(&McpFormResponse::Cancel).is_ok());
    assert_ne!(McpFormResponse::Decline, McpFormResponse::Cancel);
  }

  #[test]
  fn rejects_wrong_types_bounds_missing_required_and_unknown_fields() {
    let form = form();
    for values in [
      BTreeMap::new(),
      BTreeMap::from([("count".into(), McpFormValue::Number(4.5))]),
      BTreeMap::from([("count".into(), McpFormValue::Integer(6))]),
      BTreeMap::from([("count".into(), McpFormValue::Integer(i64::MAX))]),
      BTreeMap::from([("count".into(), McpFormValue::Number(f64::NAN))]),
      BTreeMap::from([
        ("count".into(), McpFormValue::Integer(4)),
        ("extra".into(), McpFormValue::Boolean(true)),
      ]),
    ] {
      assert!(form.validate_response(&McpFormResponse::Accept { values }).is_err());
    }
    let mut invalid = form.clone();
    invalid.fields[0].default = Some(McpFormValue::Boolean(true));
    assert!(invalid.validate().is_err());
  }
}
