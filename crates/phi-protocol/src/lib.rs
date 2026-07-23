use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: String,
    pub usage: String,
    pub description: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelSpec {
    pub provider: String,
    pub id: String,
    pub model: String,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub context_window: u64,
    pub compaction_token_limit: u64,
    #[serde(default)]
    pub strict_json_schema_capable: bool,
    #[serde(default)]
    pub function_tools: bool,
    #[serde(default)]
    pub hosted_tools: Vec<String>,
    #[serde(default)]
    pub reasoning: Vec<PickerOptionSpec>,
    #[serde(default)]
    pub default_reasoning: String,
    #[serde(default)]
    pub service_tiers: Vec<PickerOptionSpec>,
    #[serde(default)]
    pub default_service_tier: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum PickerOptionSpec {
    Simple(String),
    Detailed { id: String, description: String },
}

impl PickerOptionSpec {
    pub fn id(&self) -> &str {
        match self {
            Self::Simple(id) | Self::Detailed { id, .. } => id,
        }
    }

    pub fn description(&self) -> &str {
        match self {
            Self::Simple(_) => "",
            Self::Detailed { description, .. } => description,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandInvocation {
    pub name: String,
    pub arguments: String,
}

impl CommandInvocation {
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.strip_prefix('/')?;
        let (name, arguments) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        (!name.is_empty()).then(|| Self {
            name: name.to_owned(),
            arguments: arguments.trim().to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slash_command_and_preserves_arguments() {
        assert_eq!(
            CommandInvocation::parse("/model   gpt-5.6-luna"),
            Some(CommandInvocation {
                name: "model".into(),
                arguments: "gpt-5.6-luna".into(),
            })
        );
        assert_eq!(CommandInvocation::parse("hello"), None);
        assert_eq!(CommandInvocation::parse("/"), None);
    }
}
