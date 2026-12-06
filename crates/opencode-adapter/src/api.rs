use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Dialect {
  LegacyV2,
  Current,
}

pub(super) fn has_session_tool_denials(document: &Value) -> bool {
  let paths = &document["paths"];
  if !paths["/api/session/{sessionID}"]["get"].is_object() {
    return false;
  }
  let permissions =
    &paths["/api/session"]["post"]["requestBody"]["content"]["application/json"]["schema"]["properties"]["permissions"];
  let is_ruleset = |schema: &Value| schema["$ref"] == "#/components/schemas/Permission.Ruleset";
  is_ruleset(permissions)
    || permissions["anyOf"]
      .as_array()
      .is_some_and(|items| items.iter().any(is_ruleset))
}

pub(super) async fn discover(transport: &Transport) -> Result<(Dialect, Value, Option<String>), InteractionError> {
  if let Some(health) = transport.optional_json(&["api", "health"]).await? {
    if health["healthy"] != true {
      return Err(InteractionError::unavailable(
        "OpenCode native V2 endpoint is not healthy",
      ));
    }
    let document = transport.json(&["doc"]).await?;
    let version = transport
      .json::<Value>(&["global", "health"])
      .await
      .ok()
      .and_then(|value| value["version"].as_str().map(str::to_owned));
    return Ok((Dialect::LegacyV2, document, version));
  }
  let info: Value = transport.json(&["api", "info"]).await?;
  let version = info["version"]
    .as_str()
    .filter(|version| !version.is_empty())
    .ok_or_else(|| InteractionError::unsupported("OpenCode server identity is unavailable"))?
    .to_owned();
  let document = transport.json(&["openapi.json"]).await?;
  Ok((Dialect::Current, document, Some(version)))
}
