use crate::outcome::invalid;
use crate::ToolDispatchError;
use serde_json::{Map, Value};

pub(crate) struct Arguments {
    values: Map<String, Value>,
}

impl Arguments {
    pub(crate) fn parse(tool: &str, arguments: &Value) -> Result<Self, ToolDispatchError> {
        match arguments {
            Value::Object(values) => Ok(Self {
                values: values.clone(),
            }),
            _ => Err(invalid(tool, "arguments must be a JSON object")),
        }
    }

    pub(crate) fn reject_unknown(
        &self,
        tool: &str,
        allowed: &[&str],
    ) -> Result<(), ToolDispatchError> {
        if let Some(unexpected) = self
            .values
            .keys()
            .find(|key| !allowed.contains(&key.as_str()))
        {
            return Err(invalid(tool, format!("unexpected argument '{unexpected}'")));
        }
        Ok(())
    }

    pub(crate) fn require_str(&self, tool: &str, key: &str) -> Result<String, ToolDispatchError> {
        match self.values.get(key) {
            Some(Value::String(value)) => Ok(value.clone()),
            Some(_) => Err(invalid(tool, format!("'{key}' must be a string"))),
            None => Err(invalid(tool, format!("missing required argument '{key}'"))),
        }
    }

    pub(crate) fn optional_str(
        &self,
        tool: &str,
        key: &str,
    ) -> Result<Option<String>, ToolDispatchError> {
        match self.values.get(key) {
            None => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(invalid(tool, format!("'{key}' must be a string"))),
        }
    }

    pub(crate) fn optional_i64(
        &self,
        tool: &str,
        key: &str,
    ) -> Result<Option<i64>, ToolDispatchError> {
        match self.values.get(key) {
            None => Ok(None),
            Some(Value::Number(number)) => number
                .as_i64()
                .map(Some)
                .ok_or_else(|| invalid(tool, format!("'{key}' must be an integer"))),
            Some(_) => Err(invalid(tool, format!("'{key}' must be an integer"))),
        }
    }
}
