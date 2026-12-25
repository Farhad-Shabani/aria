//! Which project a question names. A project is a git repo directly under a
//! configured root, named by its folder. Matching is a closed vocabulary:
//! a name counts when it appears as whole words anywhere in the utterance.

use std::fs::{File, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use aria_kit::cancel::CancelToken;
use aria_platform::volume::{self, Mounts};
use rustix::fs::{Mode, OFlags};

use crate::chat::ChatConfig;
use aria_primitives::private_fs::{self, PRIVATE_FILE_MODE};

const FOCUS_DIRECTORY: &str = ".aria";
const FOCUS_FILE: &str = "project";
/// Longer than any path this writes.
const MAX_FOCUS_BYTES: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub(crate) name: String,
    pub path: PathBuf,
}

/// The repos a question may name, and the one later chats fall back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Projects {
    home: PathBuf,
    known: Vec<Project>,
    focused: Option<Project>,
}

impl Projects {
    /// Reads nothing on a network volume, where a hung mount would block past any cancel.
    pub fn focused_path(
        home: &Path,
        config: &ChatConfig,
        mounts: &Mounts,
        cancel: &CancelToken,
    ) -> Result<Option<PathBuf>, ProjectsError> {
        check_cancelled(cancel)?;
        let saved = load_focus(home);
        check_cancelled(cancel)?;
        let Some(saved) = saved.map_err(ProjectsError::Focus)? else {
            return Ok(None);
        };
        let Some(path) = focused_child(&saved, &config.project_roots, mounts, cancel)? else {
            return Ok(None);
        };
        // Linked worktrees use a file for `.git`.
        let git = local(mounts, &path.join(".git"));
        check_cancelled(cancel)?;
        Ok(git?.map(|_| path))
    }

    pub fn load_with(home: &Path, config: &ChatConfig) -> Result<Self, ProjectsError> {
        let known = discover(&config.project_roots)?;
        let focused = load_focus(home)
            .map_err(ProjectsError::Focus)?
            .and_then(|path| known.iter().find(|project| project.path == path))
            .cloned();
        Ok(Self {
            home: home.to_path_buf(),
            known,
            focused,
        })
    }

    pub fn mentioned(&self, utterance: &str) -> Mention {
        match mentioned(&self.known, utterance) {
            Ok(None) => Mention::None,
            Ok(Some(project)) => Mention::One(project),
            Err(candidates) => Mention::Several(Ambiguous { candidates }),
        }
    }

    pub fn focused(&self) -> Option<&Project> {
        self.focused.as_ref()
    }

    /// The project to keep for later chats.
    pub fn focus(&self, project: Project) -> Focus {
        Focus::on(&self.home, project)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectsError {
    #[error("project discovery cancelled")]
    Cancelled,

    #[error(transparent)]
    Discover(#[from] DiscoverError),

    #[error("the project focus file is unusable; remove ~/.aria/project")]
    Focus(#[source] io::Error),

    #[error("the project folder is on a network volume")]
    Network,
}

/// What an utterance says about projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mention {
    None,
    One(Project),
    Several(Ambiguous),
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoverError {
    #[error("failed to list projects under {}", root.display())]
    Unreadable {
        root: PathBuf,
        #[source]
        source: io::Error,
    },

    /// Two repos that speech cannot tell apart.
    #[error("projects {} and {} share the name {name}", first.display(), second.display())]
    SameName {
        name: String,
        first: PathBuf,
        second: PathBuf,
    },
}

fn check_cancelled(cancel: &CancelToken) -> Result<(), ProjectsError> {
    if cancel.is_cancelled() {
        return Err(ProjectsError::Cancelled);
    }
    Ok(())
}

/// The canonical `path`, or `None` when it can't be read.
fn local(mounts: &Mounts, path: &Path) -> Result<Option<PathBuf>, ProjectsError> {
    match mounts.canonicalize(path) {
        Ok(path) => Ok(Some(path)),
        Err(volume::Error::Io(_)) => Ok(None),
        Err(volume::Error::Network) => Err(ProjectsError::Network),
    }
}

fn focused_child(
    saved: &Path,
    roots: &[PathBuf],
    mounts: &Mounts,
    cancel: &CancelToken,
) -> Result<Option<PathBuf>, ProjectsError> {
    let Some(name) = saved.file_name() else {
        return Ok(None);
    };
    let readable = local(mounts, saved);
    check_cancelled(cancel)?;
    readable?;
    let resolve = |child: &Path| -> Result<Option<PathBuf>, ProjectsError> {
        let path = mounts.canonicalize(child);
        check_cancelled(cancel)?;
        Ok(path.ok().filter(|path| path == saved))
    };
    for root in roots {
        if let Some(path) = resolve(&root.join(name))? {
            return Ok(Some(path));
        }
    }

    // The saved path omits the symlink's name. Only direct links under a root qualify.
    let mut skipped_root = false;
    for root in roots {
        let with_root = |source| DiscoverError::Unreadable {
            root: root.clone(),
            source,
        };
        let folder = mounts.canonicalize(root);
        check_cancelled(cancel)?;
        let folder = match folder {
            Ok(folder) => folder,
            Err(volume::Error::Io(error)) => return Err(with_root(error).into()),
            Err(volume::Error::Network) => {
                skipped_root = true;
                continue;
            }
        };
        let entries = std::fs::read_dir(folder);
        check_cancelled(cancel)?;
        for entry in entries.map_err(with_root)? {
            check_cancelled(cancel)?;
            let entry = entry.map_err(with_root)?;
            let kind = entry.file_type();
            check_cancelled(cancel)?;
            if kind.map_err(with_root)?.is_symlink()
                && let Some(path) = resolve(&entry.path())?
            {
                return Ok(Some(path));
            }
        }
        check_cancelled(cancel)?;
    }
    if skipped_root {
        return Err(ProjectsError::Network);
    }
    Ok(None)
}

fn is_repo(path: &Path) -> bool {
    // Linked worktrees use a file for `.git`.
    path.join(".git").exists()
}

fn discover(roots: &[PathBuf]) -> Result<Vec<Project>, DiscoverError> {
    let mut projects: Vec<Project> = Vec::new();
    for root in roots {
        let with_root = |source| DiscoverError::Unreadable {
            root: root.clone(),
            source,
        };
        for entry in std::fs::read_dir(root).map_err(with_root)? {
            let path = entry.map_err(with_root)?.path();
            if !is_repo(&path) {
                continue;
            }
            let path = path.canonicalize().map_err(with_root)?;
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if projects.iter().any(|known| known.path == path) {
                continue;
            }
            if let Some(twin) = projects
                .iter()
                .find(|known| fold(&known.name) == fold(name))
            {
                return Err(DiscoverError::SameName {
                    name: name.to_owned(),
                    first: twin.path.clone(),
                    second: path,
                });
            }
            projects.push(Project {
                name: name.to_owned(),
                path,
            });
        }
    }
    Ok(projects)
}

/// The one project the utterance names. A shorter name inside a longer
/// hit does not count, so "writ delegation" is `Writ-delegation` alone.
fn mentioned(projects: &[Project], utterance: &str) -> Result<Option<Project>, Vec<Project>> {
    let words = words(utterance);
    let mut hits: Vec<(&Project, usize, usize)> = Vec::new();
    for project in projects {
        let folded = fold(&project.name);
        if folded.is_empty() {
            continue;
        }
        for start in 0..words.len() {
            let mut run = String::new();
            for (end, word) in words.iter().enumerate().skip(start) {
                run.push_str(word);
                if run.len() >= folded.len() {
                    if run == folded {
                        hits.push((project, start, end + 1));
                    }
                    break;
                }
            }
        }
    }
    // Earliest first, longest first among equals, so a hit is covered
    // when an earlier one already reached its end.
    hits.sort_by_key(|&(_, start, end)| (start, std::cmp::Reverse(end)));
    let mut reach = 0;
    let mut named: Vec<&Project> = Vec::new();
    for &(project, _, end) in &hits {
        if end > reach && !named.contains(&project) {
            named.push(project);
        }
        reach = reach.max(end);
    }
    match named.as_slice() {
        [] => Ok(None),
        [project] => Ok(Some((*project).clone())),
        _ => Err(named.into_iter().cloned().collect()),
    }
}

fn words(utterance: &str) -> Vec<String> {
    utterance
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn fold(name: &str) -> String {
    words(name).concat()
}

/// Two or more projects named at once, in spoken order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ambiguous {
    candidates: Vec<Project>,
}

impl Ambiguous {
    pub fn names(&self) -> Vec<&str> {
        self.candidates
            .iter()
            .map(|project| project.name.as_str())
            .collect()
    }

    /// The candidate the answer names, if exactly one.
    pub fn pick(&self, answer: &str) -> Option<Project> {
        mentioned(&self.candidates, answer).ok().flatten()
    }
}

/// The project later chats fall back to, and where it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Focus {
    directory: PathBuf,
    project: Project,
}

impl Focus {
    fn on(home: &Path, project: Project) -> Self {
        Self {
            directory: home.join(FOCUS_DIRECTORY),
            project,
        }
    }

    pub fn project(&self) -> &Project {
        &self.project
    }

    /// Replaces the file whole, private to this user, never through a link.
    pub fn store(&self) -> io::Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(&self.directory)?;
        temporary
            .as_file()
            .set_permissions(Permissions::from_mode(PRIVATE_FILE_MODE))?;
        temporary.write_all(self.project.path.as_os_str().as_encoded_bytes())?;
        temporary
            .persist(self.directory.join(FOCUS_FILE))
            .map_err(|error| error.error)?;
        Ok(())
    }
}

/// The path the focus file holds. Only a private regular file of this
/// user counts; a link, a pipe, or anything oversized is refused.
fn load_focus(home: &Path) -> io::Result<Option<PathBuf>> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let path = home.join(FOCUS_DIRECTORY).join(FOCUS_FILE);
    let file = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(descriptor) => File::from(descriptor),
        Err(error) if error == rustix::io::Errno::NOENT => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = private_fs::verify_file(&file).map_err(io::Error::other)?;
    if metadata.len() > MAX_FOCUS_BYTES {
        return Err(io::Error::other("the focus file is too large to be a path"));
    }
    let mut path = String::new();
    file.take(MAX_FOCUS_BYTES).read_to_string(&mut path)?;
    Ok(Some(PathBuf::from(path.trim_end())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(name: &str) -> Project {
        Project {
            name: name.to_owned(),
            path: PathBuf::from("/repos").join(name),
        }
    }

    fn repo(root: &Path, name: &str) {
        std::fs::create_dir_all(root.join(name).join(".git")).unwrap();
    }

    fn registry() -> Vec<Project> {
        vec![
            project("Writ"),
            project("Writ-delegation"),
            project("Hevy"),
            project("bar"),
            project("Aria-Watch"),
        ]
    }

    #[test]
    fn a_name_anywhere_in_the_utterance_routes() {
        let found = mentioned(&registry(), "in hevy, why does the build fail?").unwrap();
        assert_eq!(found, Some(project("Hevy")));
    }

    #[test]
    fn hyphens_and_case_fold_both_ways() {
        let projects = registry();
        assert_eq!(
            mentioned(&projects, "run the aria watch tests").unwrap(),
            Some(project("Aria-Watch"))
        );
        assert_eq!(
            mentioned(&projects, "run the AriaWatch tests").unwrap(),
            Some(project("Aria-Watch"))
        );
    }

    #[test]
    fn a_name_inside_a_longer_word_is_a_miss() {
        assert_eq!(mentioned(&registry(), "paint the barn").unwrap(), None);
    }

    #[test]
    fn the_longest_name_wins() {
        let found = mentioned(&registry(), "in writ delegation, list the tests").unwrap();
        assert_eq!(found, Some(project("Writ-delegation")));
    }

    #[test]
    fn the_same_name_twice_is_one_hit() {
        let found = mentioned(&registry(), "hevy, is hevy building?").unwrap();
        assert_eq!(found, Some(project("Hevy")));
    }

    #[test]
    fn two_names_are_ambiguous_in_spoken_order() {
        let candidates = mentioned(&registry(), "compare the hevy and writ builds").unwrap_err();
        let ambiguous = Ambiguous { candidates };

        assert_eq!(ambiguous.names(), ["Hevy", "Writ"]);
        assert_eq!(ambiguous.pick("hevy please"), Some(project("Hevy")));
        assert_eq!(ambiguous.pick("bar"), None);
    }

    #[test]
    fn nothing_named_is_none() {
        let projects = registry();
        assert_eq!(
            mentioned(&projects, "why does the build fail?").unwrap(),
            None
        );
        assert_eq!(mentioned(&projects, "").unwrap(), None);
    }

    #[test]
    fn discovery_keeps_repos_and_worktrees_only() {
        let root = tempfile::tempdir().unwrap();
        repo(root.path(), "repo");
        std::fs::create_dir(root.path().join("worktree")).unwrap();
        std::fs::write(root.path().join("worktree/.git"), "gitdir: elsewhere").unwrap();
        std::fs::create_dir(root.path().join("plain")).unwrap();
        std::fs::write(root.path().join("file"), "").unwrap();
        let other = tempfile::tempdir().unwrap();
        repo(other.path(), "second");

        let mut names: Vec<String> =
            discover(&[root.path().to_path_buf(), other.path().to_path_buf()])
                .unwrap()
                .into_iter()
                .map(|project| project.name)
                .collect();
        names.sort();

        assert_eq!(names, ["repo", "second", "worktree"]);
    }

    #[test]
    fn one_repo_under_two_roots_counts_once() {
        let root = tempfile::tempdir().unwrap();
        repo(root.path(), "repo");
        let roots = [root.path().to_path_buf(), root.path().to_path_buf()];

        assert_eq!(discover(&roots).unwrap().len(), 1);
    }

    #[test]
    fn two_repos_with_one_spoken_name_are_refused() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        repo(first.path(), "aria-bar");
        repo(second.path(), "AriaBar");
        let roots = [first.path().to_path_buf(), second.path().to_path_buf()];

        let error = discover(&roots).unwrap_err();

        assert!(matches!(error, DiscoverError::SameName { name, .. } if name == "AriaBar"));
    }

    #[test]
    fn a_missing_root_names_itself() {
        let error = discover(&[PathBuf::from("/definitely/not/here")]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "failed to list projects under /definitely/not/here"
        );
    }

    fn config(root: &Path) -> ChatConfig {
        ChatConfig {
            workdir: None,
            project_roots: vec![root.to_path_buf()],
            timeout: std::time::Duration::from_secs(30),
            delivery_timeout: std::time::Duration::from_secs(1),
        }
    }

    fn save_focus(home: &Path, path: &Path) {
        std::fs::create_dir_all(home.join(".aria")).unwrap();
        let project = Project {
            name: path.file_name().unwrap().to_str().unwrap().to_owned(),
            path: path.canonicalize().unwrap(),
        };
        Focus::on(home, project).store().unwrap();
    }

    fn focused_path(
        home: &Path,
        config: &ChatConfig,
        cancel: &CancelToken,
    ) -> Result<Option<PathBuf>, ProjectsError> {
        Projects::focused_path(home, config, &Mounts::load().unwrap(), cancel)
    }

    #[test]
    fn a_focused_repo_is_found_without_reading_a_network_volume() {
        let home = tempfile::tempdir().unwrap();
        let base = home.path().canonicalize().unwrap();
        let (code, share) = (base.join("code"), base.join("share"));
        repo(&code, "Writ");
        repo(&code, "nested/Hevy");
        repo(&share, "Aria");
        let mounts = Mounts::from_network([share.clone()]);
        let config = ChatConfig {
            project_roots: vec![share.clone(), code.clone()],
            ..config(&code)
        };
        let focused = |repo: &Path| {
            save_focus(home.path(), repo);
            Projects::focused_path(home.path(), &config, &mounts, &CancelToken::never())
        };

        assert_eq!(
            focused(&code.join("Writ")).unwrap(),
            Some(code.join("Writ"))
        );
        assert!(matches!(
            focused(&share.join("Aria")),
            Err(ProjectsError::Network)
        ));
        let nested = code.join("nested/Hevy");
        assert!(
            matches!(focused(&nested), Err(ProjectsError::Network)),
            "only the unread root could still link to it"
        );
        std::os::unix::fs::symlink(&nested, code.join("alias")).unwrap();
        assert_eq!(focused(&nested).unwrap(), Some(nested));
    }

    #[test]
    fn no_focus_needs_no_project_roots_to_be_readable() {
        let home = tempfile::tempdir().unwrap();
        let config = config(&home.path().join("missing"));
        assert_eq!(
            focused_path(home.path(), &config, &CancelToken::never()).unwrap(),
            None
        );
    }

    #[test]
    fn focus_ignores_spoken_name_conflicts_but_requires_a_git_entry() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("code");
        let worktree = root.join("Writ");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: elsewhere").unwrap();
        repo(&root, "Wri-t");
        save_focus(home.path(), &worktree);
        let config = config(&root);
        let focused = || focused_path(home.path(), &config, &CancelToken::never());

        assert_eq!(focused().unwrap(), Some(worktree.canonicalize().unwrap()));
        std::fs::remove_file(worktree.join(".git")).unwrap();
        assert_eq!(focused().unwrap(), None);
    }

    #[test]
    fn a_nested_repo_only_stays_in_focus_while_linked_directly_under_a_root() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aria")).unwrap();
        let root = home.path().join("code");
        repo(&root, "nested/Writ");
        let target = root.join("nested/Writ");
        let link = root.join("alias");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let config = config(&root);
        let projects = Projects::load_with(home.path(), &config).unwrap();
        let Mention::One(project) = projects.mentioned("Writ") else {
            panic!("voice discovery missed the linked repo");
        };
        projects.focus(project).store().unwrap();
        let focused = || focused_path(home.path(), &config, &CancelToken::never());

        assert_eq!(focused().unwrap(), Some(target.canonicalize().unwrap()));
        std::fs::remove_file(link).unwrap();
        assert_eq!(focused().unwrap(), None);
    }

    #[test]
    fn a_replacement_link_does_not_redirect_focus_to_another_repo() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("code");
        repo(&root, "Writ");
        let original = root.join("Writ");
        save_focus(home.path(), &original);
        let outside = home.path().join("outside");
        std::fs::rename(&original, &outside).unwrap();
        std::os::unix::fs::symlink(outside, original).unwrap();

        assert_eq!(
            focused_path(home.path(), &config(&root), &CancelToken::never()).unwrap(),
            None
        );
    }

    #[test]
    fn cancellation_interrupts_the_search_for_a_link_to_an_outside_repo() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let home = tempfile::tempdir().unwrap();
        repo(home.path(), "outside");
        save_focus(home.path(), &home.path().join("outside"));
        let root = home.path().join("code");
        for i in 0..32 {
            repo(&root, &i.to_string());
        }
        let config = config(&root);
        let checks = AtomicUsize::new(0);
        let cancel = CancelToken::from_fn(move || checks.fetch_add(1, Ordering::Relaxed) >= 10);

        assert!(matches!(
            focused_path(home.path(), &config, &cancel),
            Err(ProjectsError::Cancelled)
        ));
        assert_eq!(
            focused_path(home.path(), &config, &CancelToken::never()).unwrap(),
            None
        );
    }

    #[test]
    fn the_focus_round_trips_as_a_private_file() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aria")).unwrap();

        assert_eq!(load_focus(home.path()).unwrap(), None);
        Focus::on(home.path(), project("Hevy")).store().unwrap();

        assert_eq!(
            load_focus(home.path()).unwrap(),
            Some(PathBuf::from("/repos/Hevy"))
        );
        let mode = std::fs::metadata(home.path().join(".aria/project"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, PRIVATE_FILE_MODE);
    }

    #[test]
    fn a_linked_or_shared_focus_file_is_refused() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".aria")).unwrap();
        let focus = home.path().join(".aria/project");

        std::os::unix::fs::symlink("/etc/hosts", &focus).unwrap();
        assert!(load_focus(home.path()).is_err());

        std::fs::remove_file(&focus).unwrap();
        std::fs::write(&focus, "/repos/Hevy").unwrap();
        std::fs::set_permissions(&focus, Permissions::from_mode(0o644)).unwrap();
        assert!(load_focus(home.path()).is_err());
    }
}
