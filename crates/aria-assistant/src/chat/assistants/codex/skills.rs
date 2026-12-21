use std::path::Path;

use serde::Deserialize;

use crate::chat::{Step, assistants::skills};

// Codex reports command results, not skill calls. Match the returned instructions
// to a single skill path without guessing which shell or reader produced them.
pub(super) fn read_step(line: &str, home: &Path) -> Option<Step> {
    #[derive(Deserialize)]
    struct Completed {
        item: CommandResult,
    }
    #[derive(Deserialize)]
    struct CommandResult {
        status: String,
        exit_code: i32,
        command: String,
        aggregated_output: String,
    }
    if !line.contains("SKILL.md") {
        return None;
    }
    let Completed { item } = serde_json::from_str(line).ok()?;
    if item.status != "completed"
        || item.exit_code != 0
        || item.aggregated_output.len() as u64 > skills::MAX_SKILL_BYTES
    {
        return None;
    }
    let (folder, tail) = item.command.split_once("/SKILL.md")?;
    if folder.contains(['\n', ';', '|', '&', '<', '>', '`', '$'])
        || !tail.trim_matches([' ', '\'', '"']).is_empty()
    {
        return None;
    }
    let (owner, name) = folder.rsplit_once("/skills/")?;
    let in_codex_home = home.is_absolute()
        && home.to_str().is_some_and(|path| {
            owner
                .strip_suffix(path)
                .is_some_and(|prefix| prefix.ends_with([' ', '\'', '"']))
        });
    if !(owner.ends_with("/.agents") || in_codex_home) || !skills::valid_name(name) {
        return None;
    }
    let (header, _) = skills::parse(name, &item.aggregated_output)?;
    header.name.map(|name| Step::skill(&name))
}
