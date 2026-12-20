use std::collections::HashSet;
use std::process::Command;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use serde::{Deserialize, Serialize};

use super::{AssistantError, process::run_cli};
use aria_settings::{LocalProvider, config::AssistantId, is_valid_model_id, rpc::RpcErrorCode};

pub struct ModelGroup {
    pub assistant_id: AssistantId,
    pub status: super::AssistantStatus,
    pub sources: Vec<ModelSource>,
}

pub struct ModelSource {
    pub server: Option<LocalProvider>,
    pub models: Result<Vec<AssistantModel>, RpcErrorCode>,
    pub saved_alias: Option<(String, String)>,
}

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssistantModel {
    pub id: String,
    pub name: String,
}

impl AssistantModel {
    pub fn is_valid(&self) -> bool {
        !self.id.is_empty()
            && is_valid_model_id(&self.id)
            && !self.name.is_empty()
            && self.name.len() <= 200
            && !self.name.chars().any(char::is_control)
    }
}

pub(super) fn discover(
    mut command: Command,
    input: &str,
    parse: fn(&str) -> Result<Vec<AssistantModel>, AssistantError>,
    cancel: &CancelToken,
) -> Result<Vec<AssistantModel>, AssistantError> {
    let directory = tempfile::tempdir().map_err(AssistantError::RunDirectory)?;
    command.current_dir(directory.path());
    let output = run_cli(&mut command, input, |_| {}, cancel, DISCOVERY_TIMEOUT)?;
    if !output.status.success() {
        return output.reply(Err(AssistantError::Malformed(
            "model discovery did not finish".to_owned(),
        )));
    }
    let models = parse(&output.stdout)?;
    let mut ids = HashSet::new();
    for model in &models {
        if !ids.insert(&model.id) || !model.is_valid() {
            return Err(AssistantError::Malformed(
                "the model list contains an invalid entry".to_owned(),
            ));
        }
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_discovered_model_ids_are_refused() {
        let result = discover(
            Command::new("true"),
            "",
            |_| {
                Ok(vec![
                    AssistantModel {
                        id: "same".into(),
                        name: "First".into(),
                    },
                    AssistantModel {
                        id: "same".into(),
                        name: "Second".into(),
                    },
                ])
            },
            &CancelToken::never(),
        );
        assert!(matches!(result, Err(AssistantError::Malformed(_))));
    }
}
