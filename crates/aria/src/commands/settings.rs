use anyhow::Context;
use clap::Subcommand;

#[derive(Subcommand)]
pub(super) enum SettingsCommand {
    /// Print each setting: its value, set or default, where it comes from,
    /// and whether it applies live or after a restart
    Show {
        /// One key, such as tts.rate
        key: Option<String>,
        /// Print JSON instead
        #[arg(long)]
        json: bool,
    },
    /// Write keys to settings.toml in one change, whether or not the daemon
    /// runs. A switch takes on or off; other values read as TOML
    Set {
        /// KEY VALUE, repeated for keys that need each other
        #[arg(required = true, num_args = 2.., value_names = ["KEY", "VALUE"])]
        pairs: Vec<String>,
        /// Print JSON instead
        #[arg(long)]
        json: bool,
    },
    /// Remove a key from settings.toml, so its default applies
    Reset {
        key: String,
        /// Print JSON instead
        #[arg(long)]
        json: bool,
    },
    /// Create settings.toml if it is missing, and print its path
    Create,
    /// Check settings.toml without a daemon
    Check {
        /// Print JSON instead
        #[arg(long)]
        json: bool,
    },
    /// Print where settings.toml is, past any symlink
    Path,
    /// Print a JSON Schema for settings.toml, for editors
    Schema,
}

pub(super) fn run(command: SettingsCommand) -> anyhow::Result<()> {
    match command {
        SettingsCommand::Show { key, json } => {
            let pending = aria_daemon::restart_required_keys()
                .context("cannot read the running daemon's settings status")?;
            let rows = aria_settings::command::show(&pending, key.as_deref())?;
            if json {
                let rows = rows.iter().map(row_json).collect();
                outln!("{}", serde_json::Value::Array(rows))?;
            } else {
                print_rows(&rows)?;
            }
            Ok(())
        }
        SettingsCommand::Set { pairs, json } => {
            report_write(aria_settings::command::set(&pairs)?, json)
        }
        SettingsCommand::Reset { key, json } => {
            report_write(aria_settings::command::reset(&key)?, json)
        }
        SettingsCommand::Check { json } => {
            let fault = aria_settings::command::validate()?;
            if json {
                let report = serde_json::json!({
                    "valid": fault.is_none(),
                    "error": fault.as_ref().map(fault_json),
                });
                outln!("{report}")?;
            } else if let Some(fault) = &fault {
                eprintln!("settings.toml is invalid: {fault}");
            } else {
                outln!("settings.toml is valid")?;
            }
            if fault.is_some() {
                std::process::exit(1);
            }
            Ok(())
        }
        SettingsCommand::Create => {
            outln!("{}", aria_settings::command::create()?.display())?;
            Ok(())
        }
        SettingsCommand::Path => {
            outln!("{}", aria_settings::command::path()?.display())?;
            Ok(())
        }
        SettingsCommand::Schema => {
            outln!(
                "{}",
                serde_json::to_string_pretty(&aria_settings::command::schema())?
            )?;
            Ok(())
        }
    }
}

fn apply_label(apply: aria_settings::Apply) -> &'static str {
    match apply {
        aria_settings::Apply::Live => "live",
        aria_settings::Apply::Restart => "restart",
    }
}

/// Text unquoted, everything else as JSON, absent as a dash.
fn value_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "-".to_owned(),
        serde_json::Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

fn print_rows(rows: &[aria_settings::command::Row]) -> anyhow::Result<()> {
    let values: Vec<String> = rows.iter().map(|row| value_text(&row.value)).collect();
    let key_width = rows
        .iter()
        .map(|row| row.path().len())
        .max()
        .unwrap_or_default();
    let value_width = values.iter().map(String::len).max().unwrap_or_default();
    for (row, value) in rows.iter().zip(&values) {
        let state = if row.set { "set" } else { "default" };
        let pending = if row.restart_required {
            ", restart required"
        } else {
            ""
        };
        let unavailable = row.streaming_unavailable.map_or(String::new(), |reason| {
            format!(", delivers complete: {}", reason_text(reason))
        });
        outln!(
            "{key:key_width$}  {value:value_width$}  {state}, {apply}{pending}{unavailable}",
            key = row.path(),
            apply = apply_label(row.apply()),
        )?;
    }
    if let [row] = rows {
        outln!("{}", row.description())?;
    }
    Ok(())
}

fn row_json(row: &aria_settings::command::Row) -> serde_json::Value {
    let mut json = serde_json::json!({
        "key": row.path(),
        "value": row.value,
        "state": if row.set { "set" } else { "default" },
        "apply": apply_label(row.apply()),
        "restart_required": row.restart_required,
        "description": row.description(),
        "offered": row.is_offered(),
    });
    if let Some(reason) = row.streaming_unavailable {
        json["streaming_unavailable"] = reason_id(reason).into();
    }
    json
}

fn reason_id(reason: aria_settings::StreamingUnavailable) -> &'static str {
    match reason {
        aria_settings::StreamingUnavailable::Copy => "copy",
        aria_settings::StreamingUnavailable::Platform => "platform",
        aria_settings::StreamingUnavailable::Model => "model",
    }
}

fn reason_text(reason: aria_settings::StreamingUnavailable) -> &'static str {
    match reason {
        aria_settings::StreamingUnavailable::Copy => "copy output can't stream",
        aria_settings::StreamingUnavailable::Platform => "delivery here pastes",
        aria_settings::StreamingUnavailable::Model => {
            "the speech model decodes only the finished recording"
        }
    }
}

fn fault_json(fault: &aria_settings::SettingsFault) -> serde_json::Value {
    serde_json::json!({
        "message": fault.message,
        "line": fault.position.map(|position| position.line),
        "column": fault.position.map(|position| position.column),
    })
}

fn refusal_json(refusal: &aria_settings::command::WriteRefusal) -> serde_json::Value {
    let mut json = fault_json(&refusal.fault);
    json["reason"] = refusal_reason_id(refusal.reason).into();
    json["depends_on"] = refusal.depends_on.map(aria_settings::Key::path).into();
    json
}

fn refusal_reason_id(reason: aria_settings::command::RefusalReason) -> &'static str {
    match reason {
        aria_settings::command::RefusalReason::Arguments => "arguments",
        aria_settings::command::RefusalReason::Value => "value",
        aria_settings::command::RefusalReason::FileInvalid => "file_invalid",
        aria_settings::command::RefusalReason::FileReadOnly => "file_read_only",
        aria_settings::command::RefusalReason::FileBusy => "file_busy",
    }
}

/// `applied`, `applied, restart key changed`, or the refusal, which exits 1.
fn report_write(outcome: aria_settings::command::Outcome, json: bool) -> anyhow::Result<()> {
    let (restart_key_changed, refusal) = match &outcome {
        aria_settings::command::Outcome::Applied {
            restart_key_changed,
        } => (*restart_key_changed, None),
        aria_settings::command::Outcome::Refused(refusal) => (false, Some(refusal)),
    };
    if json {
        let report = serde_json::json!({
            "applied": refusal.is_none(),
            "restart_key_changed": restart_key_changed,
            "error": refusal.map(refusal_json),
        });
        outln!("{report}")?;
    } else if let Some(refusal) = refusal {
        eprintln!("refused: {}", refusal.fault);
    } else if restart_key_changed {
        outln!("applied, restart key changed")?;
    } else {
        outln!("applied")?;
    }
    if refusal.is_some() {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Cli, Command};
    use clap::Parser;

    #[test]
    fn settings_commands_parse() {
        let parse = |args: &[&str]| {
            let Command::Settings { command } = Cli::try_parse_from(args).unwrap().command else {
                panic!("{args:?} is a settings command");
            };
            command
        };
        assert!(matches!(
            parse(&["aria", "settings", "show"]),
            SettingsCommand::Show {
                key: None,
                json: false
            }
        ));
        assert!(matches!(
            parse(&["aria", "settings", "show", "tts.rate", "--json"]),
            SettingsCommand::Show { key: Some(key), json: true } if key == "tts.rate"
        ));
        assert!(matches!(
            parse(&["aria", "settings", "set", "phone.enabled", "on", "--json"]),
            SettingsCommand::Set { pairs, json: true } if pairs == ["phone.enabled", "on"]
        ));
        assert!(matches!(
            parse(&["aria", "settings", "set", "shortcuts.ask", "{ key_code = 49, shift = true }"]),
            SettingsCommand::Set { pairs, .. } if pairs[1] == "{ key_code = 49, shift = true }"
        ));
        assert!(matches!(
            parse(&["aria", "settings", "reset", "memory.enabled"]),
            SettingsCommand::Reset { key, json: false } if key == "memory.enabled"
        ));
        assert!(matches!(
            parse(&["aria", "settings", "reset", "--json", "--", "wake.threshold"]),
            SettingsCommand::Reset { key, json: true } if key == "wake.threshold"
        ));
        assert!(matches!(
            parse(&["aria", "settings", "check", "--json"]),
            SettingsCommand::Check { json: true }
        ));
        assert!(matches!(
            parse(&["aria", "settings", "create"]),
            SettingsCommand::Create
        ));
        assert!(matches!(
            parse(&["aria", "settings", "path"]),
            SettingsCommand::Path
        ));
        assert!(matches!(
            parse(&["aria", "settings", "schema"]),
            SettingsCommand::Schema
        ));
        for args in [
            vec!["aria", "settings", "set", "phone.enabled"],
            vec!["aria", "settings", "reset"],
            vec!["aria", "settings", "show", "a", "b"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn json_names_why_streaming_is_unavailable_only_where_it_is() {
        let row = |streaming_unavailable| aria_settings::command::Row {
            key: aria_settings::Key::DictationDeliveryMode,
            set: false,
            value: serde_json::Value::Null,
            restart_required: false,
            streaming_unavailable,
        };

        assert_eq!(
            row_json(&row(Some(aria_settings::StreamingUnavailable::Model)))["streaming_unavailable"],
            "model"
        );
        assert!(row_json(&row(None)).get("streaming_unavailable").is_none());
    }

    #[test]
    fn phone_pairing_parses_as_the_app_sends_it() {
        assert!(matches!(
            Cli::try_parse_from(["aria", "settings", "set", "phone.enabled", "off"])
                .unwrap()
                .command,
            Command::Settings {
                command: SettingsCommand::Set { pairs, json: false }
            } if pairs == ["phone.enabled", "off"]
        ));
    }
}
