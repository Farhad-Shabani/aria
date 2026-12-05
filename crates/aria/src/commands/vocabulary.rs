use std::io;
use std::path::PathBuf;

use aria_daemon::DaemonSession;
use aria_indexer::dictionary::{AddWordOutcome, RemoveWordOutcome};
use aria_indexer::{Activity, Failure, Status};
use aria_platform::volume::{self, Mounts};
use clap::Subcommand;

use super::runtime_paths;

#[derive(Subcommand)]
pub(super) enum VocabularyCommand {
    /// Show whether a directory has a prepared vocabulary
    Status { directory: Option<PathBuf> },
    /// Rescan file and folder names to prepare a directory's vocabulary
    Refresh { directory: Option<PathBuf> },
    /// Drop the names Aria keeps for a directory's project
    Forget { directory: Option<PathBuf> },
    /// Add a word to your dictionary
    Add { word: String },
    /// Remove a word from your dictionary
    Remove { word: String },
    /// List the words in your dictionary
    List,
}

pub(super) fn run(command: VocabularyCommand) -> anyhow::Result<()> {
    let paths = runtime_paths()?;
    let session = DaemonSession::connect_at(&paths)?;
    let status = match command {
        VocabularyCommand::Add { word } => {
            match session.add_word(&word)? {
                AddWordOutcome::Added => println!("Added {}", word.trim()),
                AddWordOutcome::AlreadyListed => {
                    println!("{} is already in the dictionary", word.trim());
                }
            }
            return Ok(());
        }
        VocabularyCommand::Remove { word } => {
            match session.remove_word(&word)? {
                RemoveWordOutcome::Removed => println!("Removed {}", word.trim()),
                RemoveWordOutcome::NotListed => println!("{} isn't in the dictionary", word.trim()),
            }
            return Ok(());
        }
        VocabularyCommand::List => {
            let words = session.list_words()?;
            if words.is_empty() {
                println!("Your dictionary is empty");
            }
            for word in words {
                println!("{word}");
            }
            return Ok(());
        }
        VocabularyCommand::Status { directory } => {
            session.vocabulary_status(directory.map(vocabulary_dir).transpose()?.as_ref())?
        }
        VocabularyCommand::Refresh { directory } => {
            session.vocabulary_refresh(directory.map(vocabulary_dir).transpose()?.as_ref())?
        }
        VocabularyCommand::Forget { directory } => {
            session.vocabulary_forget(directory.map(vocabulary_dir).transpose()?.as_ref())?
        }
    };
    let Status::Folder {
        project_root,
        list,
        activity,
    } = status
    else {
        println!("Disabled");
        return Ok(());
    };
    match &project_root {
        Some(root) => println!("Project: {}", root.display()),
        None => println!("Project: none"),
    }
    let state = match (activity, &list) {
        (Activity::Refreshing, _) => "Refreshing",
        (Activity::Failed(Failure::Limit), _) => "TooLarge",
        (Activity::Idle, Some(list)) if !list.is_stale => "Ready",
        (_, Some(_)) => "Stale",
        (_, None) => "Unavailable",
    };
    match &list {
        Some(list) => println!(
            "{state}: {} of {} names{}{}",
            list.terms,
            list.found,
            list.parts.map_or_else(String::new, |parts| format!(
                ", {} of {} parts",
                parts.ready, parts.total
            )),
            if list.completeness.is_partial() {
                ", partial"
            } else {
                ""
            },
        ),
        None => println!("{state}"),
    }
    if let Activity::Failed(failure) = activity {
        let cause = match failure {
            Failure::Limit => "vocabulary refresh exceeded a resource limit",
            Failure::Refresh => "vocabulary refresh failed",
            Failure::Evicted => "vocabulary list was dropped to free memory",
        };
        anyhow::bail!("{cause}; the previous list stays in use when available");
    }
    Ok(())
}

pub(super) fn vocabulary_dir(path: PathBuf) -> anyhow::Result<aria_settings::Directory> {
    let path = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    };
    let path = canonical_or_given(path, &Mounts::load()?)?;
    Ok(aria_settings::Directory::new(path)?)
}

/// The folder's canonical path. A missing folder, or one on a network volume
/// this never reads, goes as given for the daemon to report.
fn canonical_or_given(path: PathBuf, mounts: &Mounts) -> io::Result<PathBuf> {
    match mounts.canonicalize(&path) {
        Ok(canonical) => Ok(canonical),
        Err(volume::Error::Network) => Ok(path),
        Err(volume::Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(volume::Error::Io(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_folder_on_a_network_volume_goes_unread_as_given() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let share = root.join("share");
        std::fs::create_dir_all(share.join("project")).unwrap();
        symlink(&share, root.join("link")).unwrap();
        let given = root.join("link/project");

        assert_eq!(
            canonical_or_given(given.clone(), &Mounts::load().unwrap()).unwrap(),
            share.join("project")
        );
        assert_eq!(
            canonical_or_given(given.clone(), &Mounts::from_network([share])).unwrap(),
            given
        );
    }
}
