//! Settings schemas rendered as generic forms.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// One setting a connector declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigField {
    /// Stable key, e.g. `base_url`.
    pub key: String,
    /// Form label.
    pub label: String,
    /// One-line help, shown under the field.
    pub help: Option<String>,
    /// Input type and constraints.
    pub kind: ConfigFieldKind,
    /// Whether a value must be present.
    pub required: bool,
    /// Value used when the field is missing.
    pub default: Option<Value>,
}

/// Input type of a config field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConfigFieldKind {
    /// Free text.
    Text,
    /// Secret text, stored encrypted and never rendered back.
    Secret,
    /// Checkbox.
    Bool,
    /// Whole number within optional bounds.
    Integer {
        /// Smallest accepted value.
        min: Option<i64>,
        /// Largest accepted value.
        max: Option<i64>,
    },
    /// One of a fixed list.
    Select {
        /// Allowed options.
        options: Vec<ConfigOption>,
    },
    /// Absolute `http` or `https` URL.
    Url,
}

/// One select option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigOption {
    /// Stored value.
    pub value: String,
    /// Label shown to the user.
    pub label: String,
}

/// The settings a connector declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSchema {
    /// Fields, in form order.
    pub fields: Vec<ConfigField>,
}

/// Validated input split into what may be stored in the clear and what must be encrypted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConfigValues {
    /// Non-secret values.
    pub public: Map<String, Value>,
    /// Secret values, encrypted by the host before storage.
    pub secrets: Vec<(String, String)>,
}

/// One rejected field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFieldError {
    /// The field key.
    pub key: String,
    /// What is wrong.
    pub message: String,
}

impl ConfigSchema {
    /// Validates `input` against every field, rejecting unknown keys.
    pub fn validate(
        &self,
        input: &Map<String, Value>,
    ) -> Result<ConfigValues, Vec<ConfigFieldError>> {
        let mut errors = Vec::new();
        let mut values = ConfigValues::default();
        for key in input.keys() {
            if !self.fields.iter().any(|field| &field.key == key) {
                errors.push(ConfigFieldError {
                    key: key.clone(),
                    message: "unknown setting".to_owned(),
                });
            }
        }
        for field in &self.fields {
            if field.kind == ConfigFieldKind::Secret {
                let value = input
                    .get(&field.key)
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if value.is_empty() {
                    if field.required {
                        errors.push(missing(field));
                    }
                } else {
                    values.secrets.push((field.key.clone(), value.to_owned()));
                }
                continue;
            }
            let supplied = input.get(&field.key);
            let value = match supplied {
                Some(Value::String(text)) if text.is_empty() && !field.required => {
                    if let Some(default) = &field.default {
                        default.clone()
                    } else {
                        continue;
                    }
                }
                Some(value) => value.clone(),
                None => {
                    if let Some(default) = &field.default {
                        default.clone()
                    } else {
                        if field.required {
                            errors.push(missing(field));
                        }
                        continue;
                    }
                }
            };
            match check(field, &value) {
                Ok(value) => {
                    values.public.insert(field.key.clone(), value);
                }
                Err(message) => errors.push(ConfigFieldError {
                    key: field.key.clone(),
                    message,
                }),
            }
        }
        if errors.is_empty() {
            Ok(values)
        } else {
            Err(errors)
        }
    }
}

fn missing(field: &ConfigField) -> ConfigFieldError {
    ConfigFieldError {
        key: field.key.clone(),
        message: "is required".to_owned(),
    }
}

fn check(field: &ConfigField, value: &Value) -> Result<Value, String> {
    match &field.kind {
        ConfigFieldKind::Text => value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| Value::from(text.to_owned()))
            .ok_or_else(|| "must be text".to_owned()),
        ConfigFieldKind::Url => {
            let text = value.as_str().ok_or_else(|| "must be a URL".to_owned())?;
            let rest = text
                .strip_prefix("https://")
                .or_else(|| text.strip_prefix("http://"));
            match rest {
                Some(rest) if !rest.is_empty() && !rest.starts_with('/') => {
                    Ok(Value::from(text.to_owned()))
                }
                _ => Err("must be an absolute http or https URL".to_owned()),
            }
        }
        ConfigFieldKind::Bool => value
            .as_bool()
            .map(Value::from)
            .ok_or_else(|| "must be true or false".to_owned()),
        ConfigFieldKind::Integer { min, max } => {
            let number = value
                .as_i64()
                .ok_or_else(|| "must be a whole number".to_owned())?;
            if min.is_some_and(|min| number < min) {
                return Err(format!("must be at least {}", min.unwrap_or_default()));
            }
            if max.is_some_and(|max| number > max) {
                return Err(format!("must be at most {}", max.unwrap_or_default()));
            }
            Ok(Value::from(number))
        }
        ConfigFieldKind::Select { options } => {
            let text = value.as_str().ok_or_else(|| "must be text".to_owned())?;
            if options.iter().any(|option| option.value == text) {
                Ok(Value::from(text.to_owned()))
            } else {
                Err("is not one of the options".to_owned())
            }
        }
        ConfigFieldKind::Secret => Err("secrets are validated separately".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> ConfigSchema {
        ConfigSchema {
            fields: vec![
                ConfigField {
                    key: "name".to_owned(),
                    label: "Name".to_owned(),
                    help: None,
                    kind: ConfigFieldKind::Text,
                    required: true,
                    default: None,
                },
                ConfigField {
                    key: "token".to_owned(),
                    label: "Token".to_owned(),
                    help: None,
                    kind: ConfigFieldKind::Secret,
                    required: false,
                    default: None,
                },
                ConfigField {
                    key: "limit".to_owned(),
                    label: "Limit".to_owned(),
                    help: None,
                    kind: ConfigFieldKind::Integer {
                        min: Some(1),
                        max: Some(10),
                    },
                    required: false,
                    default: Some(json!(5)),
                },
                ConfigField {
                    key: "mode".to_owned(),
                    label: "Mode".to_owned(),
                    help: None,
                    kind: ConfigFieldKind::Select {
                        options: vec![ConfigOption {
                            value: "a".to_owned(),
                            label: "A".to_owned(),
                        }],
                    },
                    required: false,
                    default: Some(json!("a")),
                },
                ConfigField {
                    key: "url".to_owned(),
                    label: "URL".to_owned(),
                    help: None,
                    kind: ConfigFieldKind::Url,
                    required: false,
                    default: None,
                },
            ],
        }
    }

    fn input(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn applies_defaults_and_keeps_secrets_out_of_the_clear() {
        let values = schema()
            .validate(&input(&json!({"name": "x", "token": "shh"})))
            .unwrap();
        assert_eq!(values.public["name"], json!("x"));
        assert_eq!(values.public["limit"], json!(5));
        assert_eq!(values.public["mode"], json!("a"));
        assert!(!values.public.contains_key("token"));
        assert_eq!(values.secrets, vec![("token".to_owned(), "shh".to_owned())]);
    }

    #[test]
    fn blank_secret_keeps_the_stored_one() {
        let values = schema()
            .validate(&input(&json!({"name": "x", "token": ""})))
            .unwrap();
        assert_eq!(values.secrets, Vec::<(String, String)>::new());
    }

    #[test]
    fn blank_optional_values_are_left_out() {
        let values = schema()
            .validate(&input(&json!({"name": "x", "url": ""})))
            .unwrap();
        assert_eq!(values.public["name"], json!("x"));
        assert!(!values.public.contains_key("url"));

        let errors = schema().validate(&input(&json!({"name": ""}))).unwrap_err();
        assert!(errors.iter().any(|error| error.key == "name"));
    }

    #[test]
    fn rejects_missing_unknown_and_invalid_values() {
        let cases = [
            (json!({}), "name"),
            (json!({"name": "x", "nope": 1}), "nope"),
            (json!({"name": "x", "limit": 0}), "limit"),
            (json!({"name": "x", "limit": 11}), "limit"),
            (json!({"name": "x", "mode": "b"}), "mode"),
            (json!({"name": "x", "url": "ftp://x"}), "url"),
            (json!({"name": "x", "url": "/relative"}), "url"),
        ];
        for (value, key) in cases {
            let errors = schema().validate(&input(&value)).unwrap_err();
            assert!(
                errors.iter().any(|error| error.key == key),
                "expected an error for {key}: {errors:?}"
            );
        }
    }
}
