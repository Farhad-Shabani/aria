use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use aria_kit::cancel::{CancelToken, Deadline};
use aria_platform::volume::{self, Mounts};
use rustix::fs::{AtFlags, CWD, FileType};

use super::discover::{Rules, open_directory};

pub(crate) const MAX_MEMBERS: usize = 40;
/// A group's parts at most: its own names and each member's.
pub const MAX_PARTS: usize = MAX_MEMBERS + 1;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the project lookup was cancelled")]
    Cancelled,
    #[error("the project lookup ran out of time")]
    OutOfTime,
    #[error("the found path is not a folder")]
    NotAFolder,
    #[error("the folder is on a network volume")]
    Network,
    #[error(transparent)]
    MountTable(#[from] volume::LoadError),
    #[error("the project folder could not be read")]
    Unreadable(#[source] io::Error),
}

impl From<volume::Error> for Error {
    fn from(error: volume::Error) -> Self {
        match error {
            volume::Error::Network => Self::Network,
            volume::Error::Io(error) => Self::Unreadable(error),
        }
    }
}

/// Which folder a path names, whatever its spelling. APFS gives a folder
/// two canonical paths, as `/Users/me` and `/System/Volumes/Data/Users/me`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Identity {
    dev: u64,
    ino: u64,
}

impl Identity {
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        fs::metadata(path).map(|metadata| Self::from(&metadata))
    }
}

impl From<&fs::Metadata> for Identity {
    fn from(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

/// Equality uses folder identity. Debug output hides the path.
#[derive(Clone)]
pub struct ProjectRoot {
    path: PathBuf,
    identity: Identity,
}

impl ProjectRoot {
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn identity(&self) -> Identity {
        self.identity
    }

    /// Whether the folder this root named is no longer at its path: removed,
    /// replaced by another folder, cut off by a file on its path, or now
    /// behind a network volume. An error means it can't tell.
    pub(crate) fn is_gone(&self, mounts: &Mounts) -> io::Result<bool> {
        if matches!(mounts.canonicalize(&self.path), Err(volume::Error::Network)) {
            return Ok(true);
        }
        match Identity::of(&self.path) {
            Ok(identity) => Ok(identity != self.identity),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
}

impl PartialEq for ProjectRoot {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
    }
}

impl Eq for ProjectRoot {}

impl Hash for ProjectRoot {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.identity.hash(state);
    }
}

impl fmt::Debug for ProjectRoot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProjectRoot(..)")
    }
}

/// A repo, or a group with the repos one level below it.
#[derive(Clone, Debug)]
pub struct Project {
    root: ProjectRoot,
    members: Vec<ProjectRoot>,
}

impl Project {
    pub fn root(&self) -> &ProjectRoot {
        &self.root
    }

    /// A group's member repos in name order. Empty for a repo.
    pub fn members(&self) -> &[ProjectRoot] {
        &self.members
    }

    /// The roots whose names make up the project's: its own, then its
    /// members'.
    pub(crate) fn parts(&self) -> impl Iterator<Item = &ProjectRoot> {
        std::iter::once(&self.root).chain(&self.members)
    }
}

impl PartialEq for Project {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
    }
}

impl Eq for Project {}

impl Hash for Project {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.root.hash(state);
    }
}

/// Turns a found folder into its project. It refuses the home folder, `/`
/// and volume roots, which hold too much to scan as one project. It takes
/// only folders and repos the user owns, so another account can't plant a
/// `.git` above a found folder and choose what dictation types.
#[derive(Clone)]
pub struct ProjectResolver {
    home: PathBuf,
    uid: u32,
}

impl ProjectResolver {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            uid: rustix::process::getuid().as_raw(),
        }
    }

    /// The nearest repo at or above `found`, else a group at `found`.
    /// `Ok(None)` when either is forbidden or another account owns it.
    pub fn resolve(
        &self,
        found: &Path,
        deadline: Deadline,
        cancel: &CancelToken,
    ) -> Result<Option<Project>, Error> {
        self.resolve_with(found, Search::Upward, Mounts::load()?, deadline, cancel)
    }

    /// Resolve only this folder, without searching its ancestors.
    pub(crate) fn resolve_root(
        &self,
        folder: &Path,
        deadline: Deadline,
        cancel: &CancelToken,
    ) -> Result<Option<Project>, Error> {
        self.resolve_with(folder, Search::Here, Mounts::load()?, deadline, cancel)
    }

    fn resolve_with(
        &self,
        found: &Path,
        search: Search,
        mounts: Mounts,
        deadline: Deadline,
        cancel: &CancelToken,
    ) -> Result<Option<Project>, Error> {
        let check = || {
            if cancel.is_cancelled() {
                Err(Error::Cancelled)
            } else if deadline.expired() {
                Err(Error::OutOfTime)
            } else {
                Ok(())
            }
        };
        check()?;
        let found = mounts.canonicalize(found)?;
        let forbidden = Forbidden::load(&self.home, mounts).map_err(Error::Unreadable)?;
        let metadata = fs::metadata(&found).map_err(Error::Unreadable)?;
        if !metadata.is_dir() {
            return Err(Error::NotAFolder);
        }
        let identity = Identity::from(&metadata);
        if forbidden.holds(&found, identity) {
            return Ok(None);
        }
        let reach = match search {
            Search::Upward => usize::MAX,
            Search::Here => 1,
        };
        // As git does, the search stops where ownership changes.
        for folder in found.ancestors().take(reach) {
            check()?;
            let metadata = fs::metadata(folder).map_err(Error::Unreadable)?;
            if metadata.uid() != self.uid {
                break;
            }
            match marker(folder, self.uid).map_err(Error::Unreadable)? {
                Marker::Absent => {}
                Marker::Foreign => return Ok(None),
                Marker::Owned => {
                    let identity = Identity::from(&metadata);
                    if forbidden.holds(folder, identity) {
                        return Ok(None);
                    }
                    let root = ProjectRoot {
                        path: folder.to_path_buf(),
                        identity,
                    };
                    return Ok(Some(Project {
                        root,
                        members: Vec::new(),
                    }));
                }
            }
        }
        if metadata.uid() != self.uid {
            return Ok(None);
        }
        let mut members = Vec::new();
        for child in allowed_children(&found, &forbidden, check)? {
            let child = child?;
            if members.len() == MAX_MEMBERS {
                break;
            }
            // A child whose `.git` can't be looked up is left out, as the
            // walk leaves it out.
            if is_owned_repo(&child.path, self.uid).unwrap_or(false) {
                members.push(child);
            }
        }
        Ok(Some(Project {
            root: ProjectRoot {
                path: found,
                identity,
            },
            members,
        }))
    }
}

#[derive(Clone, Copy)]
enum Search {
    Upward,
    Here,
}

/// `found`'s child folders in name order, without hidden, forbidden or
/// unreadable ones. Each is checked only when taken, so nothing looks inside
/// a forbidden folder and a group stops reading once it has its members.
fn allowed_children(
    found: &Path,
    forbidden: &Forbidden,
    check: impl Fn() -> Result<(), Error>,
) -> Result<impl Iterator<Item = Result<ProjectRoot, Error>>, Error> {
    let directory = open_directory(found).map_err(Error::Unreadable)?;
    let ignores = Rules::read(&directory, Path::new("."), &check, &mut 0, &mut 0)?;
    let mut names: Vec<OsString> = Vec::new();
    for entry in fs::read_dir(found).map_err(Error::Unreadable)? {
        check()?;
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        if name.as_bytes().starts_with(b".")
            || match &ignores {
                Rules::Absent => false,
                Rules::Present(rules) => rules.matched(&name, true).is_ignore(),
                Rules::Unreadable | Rules::Stopped => true,
            }
        {
            continue;
        }
        // Where the listing gives no entry type, finding it reads the
        // entry, and for a mount point that reaches its volume.
        if forbidden.holds_path(&found.join(&name)) {
            continue;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names.into_iter().filter_map(move |name| {
        if let Err(error) = check() {
            return Some(Err(error));
        }
        let path = found.join(name);
        let identity = Identity::of(&path).ok()?;
        (!forbidden.holds(&path, identity)).then_some(Ok(ProjectRoot { path, identity }))
    }))
}

/// The folders no project takes in: the home folder and volume roots.
pub(crate) struct Forbidden {
    home: Identity,
    mounts: Mounts,
}

impl Forbidden {
    /// A home it can't identify could be any folder, so this fails.
    pub(crate) fn load(home: &Path, mounts: Mounts) -> io::Result<Self> {
        Ok(Self {
            home: Identity::of(home)?,
            mounts,
        })
    }

    /// Whether canonical `path` is forbidden by its place alone, as every
    /// mount point is. It reads nothing, so it can run before an entry is
    /// read.
    pub(crate) fn holds_path(&self, path: &Path) -> bool {
        self.mounts.is_mount_point(path)
    }

    /// `path` is canonical, and `dev` and `ino` identify the folder there.
    pub(crate) fn contains(&self, path: &Path, dev: u64, ino: u64) -> bool {
        self.holds(path, Identity { dev, ino })
    }

    pub(crate) fn holds(&self, path: &Path, identity: Identity) -> bool {
        identity == self.home || self.holds_path(path)
    }
}

/// What a folder's `.git` says about who owns the repo there.
enum Marker {
    Absent,
    Owned,
    Foreign,
}

fn marker(folder: &Path, uid: u32) -> io::Result<Marker> {
    Ok(match marker_owner(CWD, folder)? {
        None => Marker::Absent,
        Some(owner) if owner == uid => Marker::Owned,
        Some(_) => Marker::Foreign,
    })
}

/// The account that owns `folder`'s `.git` folder or file, or none when it
/// has neither. `folder` is relative to `parent`, or absolute. A lookup that
/// fails for another reason than a missing marker is an error, so an
/// unreadable marker never reads as absent.
fn marker_owner(parent: impl AsFd, folder: &Path) -> io::Result<Option<u32>> {
    match rustix::fs::statat(parent, folder.join(".git"), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(metadata) => Ok(matches!(
            FileType::from_raw_mode(metadata.st_mode),
            FileType::RegularFile | FileType::Directory
        )
        .then_some(metadata.st_uid)),
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn is_owned_repo(folder: &Path, uid: u32) -> io::Result<bool> {
    Ok(fs::metadata(folder)?.uid() == uid && matches!(marker(folder, uid)?, Marker::Owned))
}

/// A folder holding a `.git` folder or file is a repo of its own: another
/// project's files, or a copy of this one. `folder` is relative to `parent`,
/// or absolute.
pub(super) fn is_repo(parent: impl AsFd, folder: &Path) -> io::Result<bool> {
    Ok(marker_owner(parent, folder)?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    fn repo(path: &Path) {
        fs::create_dir_all(path.join(".git")).unwrap();
    }

    fn home_folder(base: &Path) -> PathBuf {
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        home
    }

    fn canonical(path: &Path) -> PathBuf {
        path.canonicalize().unwrap()
    }

    fn resolve(home: &Path, found: &Path) -> Option<Project> {
        ProjectResolver::new(home.to_path_buf())
            .resolve(found, Deadline::never(), &CancelToken::never())
            .unwrap()
    }

    fn paths(roots: &[ProjectRoot]) -> Vec<PathBuf> {
        roots
            .iter()
            .map(|root| root.as_path().to_path_buf())
            .collect()
    }

    /// Restores a folder's mode on drop, so the tempdir can be removed.
    struct Mode<'a>(&'a Path);

    impl<'a> Mode<'a> {
        fn set(path: &'a Path, mode: u32) -> Self {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            Self(path)
        }
    }

    impl Drop for Mode<'_> {
        fn drop(&mut self) {
            fs::set_permissions(self.0, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn a_folder_under_a_repo_resolves_to_the_repo() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("aria");
        repo(&root);
        fs::create_dir_all(root.join("crates/aria-kit")).unwrap();

        let project = resolve(&home_folder(temp.path()), &root.join("crates/aria-kit")).unwrap();

        assert_eq!(project.root().as_path(), canonical(&root));
        assert!(project.members().is_empty());
    }

    #[test]
    fn a_worktree_git_file_makes_its_folder_the_root() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("outer");
        repo(&outer);
        let worktree = outer.join("worktree");
        fs::create_dir_all(worktree.join("src")).unwrap();
        fs::write(worktree.join(".git"), "gitdir: /elsewhere\n").unwrap();

        let project = resolve(&home_folder(temp.path()), &worktree.join("src")).unwrap();

        assert_eq!(project.root().as_path(), canonical(&worktree));
    }

    #[test]
    fn a_repo_it_may_search_but_not_list_is_still_the_root() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("outer");
        repo(&outer);
        let nested = outer.join("nested");
        repo(&nested);
        fs::create_dir(nested.join("src")).unwrap();
        let _mode = Mode::set(&nested, 0o111);

        let project = resolve(&home_folder(temp.path()), &nested.join("src")).unwrap();

        assert_eq!(project.root().as_path(), canonical(&nested));
    }

    #[test]
    fn a_group_skips_ignored_repos_without_changing_direct_selection() {
        let temp = tempfile::tempdir().unwrap();
        let home = home_folder(temp.path());
        let group = temp.path().join("workspace");
        let private = group.join("private");
        repo(&private);
        repo(&group.join("public"));
        fs::write(group.join(".gitignore"), "/*\n!/public/\n").unwrap();

        let project = resolve(&home, &group).unwrap();
        assert_eq!(paths(project.members()), [canonical(&group).join("public")]);
        assert_eq!(
            resolve(&home, &private).unwrap().root().as_path(),
            canonical(&private)
        );
    }

    #[test]
    fn a_group_takes_its_first_forty_child_repos_in_name_order() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("workspace");
        for index in (0..45).rev() {
            repo(&group.join(format!("repo-{index:02}")));
        }
        repo(&group.join("plain/deeper-repo"));
        repo(&group.join(".hidden-repo"));

        let project = resolve(&home_folder(temp.path()), &group).unwrap();

        assert_eq!(project.root().as_path(), canonical(&group));
        let expected: Vec<PathBuf> = (0..40)
            .map(|index| canonical(&group).join(format!("repo-{index:02}")))
            .collect();
        assert_eq!(paths(project.members()), expected);
    }

    #[test]
    fn a_home_that_is_a_repo_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        repo(&home);
        fs::create_dir_all(home.join("Documents/notes")).unwrap();

        assert_eq!(resolve(&home, &home.join("Documents/notes")), None);
    }

    #[test]
    fn a_symlink_to_home_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        fs::create_dir(&home).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&home, &link).unwrap();

        assert_eq!(resolve(&home, &link), None);
    }

    #[test]
    fn a_group_above_home_skips_it_without_looking_inside() {
        let temp = tempfile::tempdir().unwrap();
        let users = temp.path().join("Users");
        let home = users.join("me");
        repo(&home);
        repo(&users.join("shared"));

        let project = resolve(&home, &users).unwrap();

        assert_eq!(paths(project.members()), [canonical(&users).join("shared")]);
    }

    fn resolve_as_another_user(home: &Path, found: &Path) -> Option<Project> {
        ProjectResolver {
            home: home.to_path_buf(),
            uid: rustix::process::getuid().as_raw().wrapping_add(1),
        }
        .resolve(found, Deadline::never(), &CancelToken::never())
        .unwrap()
    }

    #[test]
    fn a_repo_marker_another_user_owns_is_foreign() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        repo(&root);
        let uid = rustix::process::getuid().as_raw();

        assert!(matches!(marker(&root, uid), Ok(Marker::Owned)));
        assert!(matches!(
            marker(&root, uid.wrapping_add(1)),
            Ok(Marker::Foreign)
        ));
        assert!(matches!(marker(temp.path(), uid), Ok(Marker::Absent)));
    }

    #[test]
    fn a_folder_another_user_owns_makes_no_group() {
        let temp = tempfile::tempdir().unwrap();
        let users = temp.path().join("Users");
        repo(&users.join("shared"));
        let home = home_folder(temp.path());

        assert!(resolve(&home, &users).is_some());
        assert_eq!(resolve_as_another_user(&home, &users), None);
    }

    #[test]
    fn a_home_it_cannot_identify_resolves_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        repo(&root);
        let resolver = ProjectResolver::new(temp.path().join("missing-home"));

        assert!(matches!(
            resolver.resolve(&root, Deadline::never(), &CancelToken::never()),
            Err(Error::Unreadable(_))
        ));
    }

    #[test]
    fn a_folder_on_a_network_volume_is_refused_unread() {
        let temp = tempfile::tempdir().unwrap();
        let share = canonical(temp.path()).join("share");
        repo(&share.join("repo"));
        let resolver = ProjectResolver::new(home_folder(temp.path()));

        let resolved = resolver.resolve_with(
            &share.join("repo"),
            Search::Upward,
            Mounts::from_network([share.clone()]),
            Deadline::never(),
            &CancelToken::never(),
        );

        assert!(matches!(resolved, Err(Error::Network)), "{resolved:?}");
    }

    fn resolve_root(home: &Path, folder: &Path) -> Option<Project> {
        ProjectResolver::new(home.to_path_buf())
            .resolve_root(folder, Deadline::never(), &CancelToken::never())
            .unwrap()
    }

    #[test]
    fn a_root_inside_a_repo_is_a_group_of_its_own() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path().join("outer");
        repo(&outer);
        let folder = outer.join("corpus");
        repo(&folder.join("member"));
        fs::create_dir_all(folder.join("src")).unwrap();
        let home = home_folder(temp.path());

        let project = resolve_root(&home, &folder).unwrap();

        assert_eq!(project.root().as_path(), canonical(&folder));
        assert_eq!(
            paths(project.members()),
            [canonical(&folder).join("member")]
        );
        assert_eq!(
            resolve(&home, &folder).unwrap().root().as_path(),
            canonical(&outer)
        );
    }

    #[test]
    fn a_root_holding_a_repo_is_that_repo() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        repo(&root);
        repo(&root.join("vendored"));

        let project = resolve_root(&home_folder(temp.path()), &root).unwrap();

        assert_eq!(project.root().as_path(), canonical(&root));
        assert!(project.members().is_empty());
    }

    #[test]
    fn a_root_keeps_the_rules_for_home_ownership_and_network_volumes() {
        let temp = tempfile::tempdir().unwrap();
        let home = home_folder(temp.path());
        let folder = temp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let foreign = ProjectResolver {
            home: home.clone(),
            uid: rustix::process::getuid().as_raw().wrapping_add(1),
        };
        let share = canonical(temp.path()).join("share");
        fs::create_dir(&share).unwrap();

        assert_eq!(resolve_root(&home, &home), None);
        assert_eq!(
            foreign
                .resolve_root(&folder, Deadline::never(), &CancelToken::never())
                .unwrap(),
            None
        );
        let resolved = ProjectResolver::new(home).resolve_with(
            &share,
            Search::Here,
            Mounts::from_network([share.clone()]),
            Deadline::never(),
            &CancelToken::never(),
        );
        assert!(matches!(resolved, Err(Error::Network)), "{resolved:?}");
    }

    #[test]
    fn a_root_now_behind_a_network_volume_is_gone() {
        let temp = tempfile::tempdir().unwrap();
        let share = canonical(temp.path()).join("share");
        repo(&share.join("repo"));
        let root = resolve(&home_folder(temp.path()), &share.join("repo"))
            .unwrap()
            .root()
            .clone();

        assert!(!root.is_gone(&Mounts::load().unwrap()).unwrap());
        assert!(root.is_gone(&Mounts::from_network([share])).unwrap());
    }

    #[test]
    fn a_file_is_not_a_found_folder() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("notes.txt");
        fs::write(&file, "").unwrap();
        let resolver = ProjectResolver::new(home_folder(temp.path()));

        assert!(matches!(
            resolver.resolve(&file, Deadline::never(), &CancelToken::never()),
            Err(Error::NotAFolder)
        ));
    }

    #[test]
    fn an_unreadable_child_is_not_a_member() {
        let temp = tempfile::tempdir().unwrap();
        let users = temp.path().join("Users");
        let other = users.join("other");
        repo(&other);
        repo(&users.join("shared"));
        let _mode = Mode::set(&other, 0o000);

        let project = resolve(&home_folder(temp.path()), &users).unwrap();

        assert_eq!(paths(project.members()), [canonical(&users).join("shared")]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn another_spelling_of_a_folder_is_the_same_folder() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let root = temp.path().join("repo");
        fs::create_dir(&home).unwrap();
        repo(&root);
        let data = Path::new("/System/Volumes/Data");
        let alias = |path: &Path| data.join(canonical(path).strip_prefix("/").unwrap());
        if !alias(&home).exists() {
            return;
        }

        assert_eq!(resolve(&home, &alias(&home)), None);
        let direct = resolve(&home, &root).unwrap();
        let aliased = resolve(&home, &alias(&root)).unwrap();
        assert_ne!(direct.root().as_path(), aliased.root().as_path());
        assert_eq!(direct.root(), aliased.root());
    }

    #[test]
    fn the_root_and_volume_roots_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let mut refused = vec!["/", "/dev"];
        if cfg!(target_os = "macos") {
            refused.push("/System/Volumes/Data");
        }
        for folder in refused {
            assert_eq!(resolve(temp.path(), Path::new(folder)), None, "{folder}");
        }
    }

    #[test]
    fn a_spent_deadline_or_a_cancel_ends_the_lookup() {
        let temp = tempfile::tempdir().unwrap();
        let resolver = ProjectResolver::new(home_folder(temp.path()));
        let cancelled = CancelToken::new();
        cancelled.cancel();

        assert!(matches!(
            resolver.resolve(
                temp.path(),
                Deadline::after(Duration::ZERO),
                &CancelToken::never()
            ),
            Err(Error::OutOfTime)
        ));
        assert!(matches!(
            resolver.resolve(temp.path(), Deadline::never(), &cancelled),
            Err(Error::Cancelled)
        ));
    }

    #[test]
    fn a_project_root_debug_shows_no_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("private-repo");
        repo(&root);

        let project = resolve(&home_folder(temp.path()), &root).unwrap();

        assert_eq!(format!("{:?}", project.root()), "ProjectRoot(..)");
    }
}
