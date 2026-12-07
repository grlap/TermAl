// Reading a tool call's arguments: required and optional strings and
// numbers, path identifiers, an agent command name and the canonical
// write policy, and copying an optional string into a request body.
// New file, split from delegation_mcp.rs.

use crate::wire::DelegationWritePolicy;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

pub(super) fn required_string(value: Option<&Value>, label: &str) -> Result<String> {
    optional_string(value)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{label} is required"))
}

pub(super) fn required_u64(value: Option<&Value>, label: &str) -> Result<u64> {
    value
        .and_then(Value::as_u64)
        .with_context(|| format!("{label} must be a non-negative integer"))
}

pub(super) fn optional_nonempty_string(
    value: Option<&Value>,
    label: &str,
) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .with_context(|| format!("{label} must be a non-empty string"))?;
    if value.trim().is_empty() {
        bail!("{label} must be a non-empty string");
    }
    // Preserve the exact caller value. The board store includes stateStamp in
    // its idempotency request hash, so trimming here would make an MCP retry
    // disagree with the equivalent raw-HTTP request.
    Ok(Some(value.to_owned()))
}

pub(crate) fn required_path_identifier(value: Option<&Value>, label: &str) -> Result<String> {
    let value = required_string(value, label)?;
    if value
        .chars()
        .any(|ch| ch == '/' || ch == '?' || ch == '#' || ch == '%' || ch == '\\' || ch.is_control())
    {
        bail!("{label} must not contain /, \\, ?, #, %, or control characters");
    }
    if value == "." || value == ".." {
        bail!("{label} must not be . or ..");
    }
    Ok(value)
}

pub(super) fn required_agent_command_name(value: Option<&Value>) -> Result<String> {
    let value = required_string(value, "command")?;
    if value
        .chars()
        .any(|ch| ch == '/' || ch == '?' || ch == '#' || ch == '\\' || ch.is_control())
    {
        bail!("command must not contain /, \\, ?, #, or control characters");
    }
    if value == "." || value == ".." {
        bail!("command must not be . or ..");
    }
    Ok(value)
}

pub(crate) fn optional_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(super) fn insert_optional_string(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<&Value>,
) -> bool {
    if let Some(value) = optional_string(value) {
        object.insert(key.to_owned(), Value::String(value));
        true
    } else {
        false
    }
}

pub(super) fn required_path_identifier_array(
    value: Option<&Value>,
    label: &str,
) -> Result<Vec<String>> {
    let array = value
        .and_then(Value::as_array)
        .with_context(|| format!("{label} must be an array"))?;
    let mut values = Vec::new();
    for item in array {
        values.push(required_path_identifier(Some(item), label)?);
    }
    if values.is_empty() {
        bail!("{label} must not be empty");
    }
    Ok(values)
}

pub(super) fn optional_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

pub(super) fn canonical_mcp_write_policy(value: Option<Value>) -> Result<Value> {
    let value = value.unwrap_or_else(|| json!({ "kind": "readOnly" }));
    let policy: DelegationWritePolicy = serde_json::from_value(value)
        .context("writePolicy must use the canonical tagged object shape")?;
    serde_json::to_value(policy).context("failed to encode canonical writePolicy")
}
