use std::path::{Path, PathBuf};
use std::time::Instant;

use aria_primitives::cancel::CancelToken;
use cidre::{arc, ax, cf, cg};

use super::element;
use crate::volume::{self, Mounts};

/// The folder of `process`'s focused window, only while that window is
/// `pinned`, the one the press started in.
pub(super) fn working_folder(
    process: u32,
    pinned: cg::WindowId,
    deadline: Instant,
    cancel: &CancelToken,
) -> Result<PathBuf, &'static str> {
    let window = focused_window(process, deadline)?;
    pinned_folder(pinned, element::window_number(&window), || {
        window_folder(&window, deadline, cancel)
    })
}

// The document comes from the window whose number matched, even if another
// window has focus by then.
fn pinned_folder(
    pinned: cg::WindowId,
    read: Option<cg::WindowId>,
    folder: impl FnOnce() -> Result<PathBuf, &'static str>,
) -> Result<PathBuf, &'static str> {
    if read != Some(pinned) {
        return Err("another window is in front");
    }
    folder()
}

/// The number of `process`'s frontmost window, as the WindowServer lists
/// it, so a hung app can't stall the read.
pub(super) fn front_window(process: u32) -> Option<cg::WindowId> {
    let pid = i64::from(process);
    let windows = cg::WindowList::info(
        cg::WindowListOpt::ON_SCREEN_ONLY | cg::WindowListOpt::EXCLUDE_DESKTOP_ELEMENTS,
        cg::WINDOW_ID_NULL,
    )?;
    windows.iter().find_map(|window| {
        let number = |key| window.get(key)?.try_as_number()?.to_i64();
        let normal = number(cg::window_keys::layer()) == Some(0);
        if !normal || number(cg::window_keys::owner_pid()) != Some(pid) {
            return None;
        }
        cg::WindowId::try_from(number(cg::window_keys::number())?).ok()
    })
}

fn window_folder(
    window: &ax::UiElement,
    deadline: Instant,
    cancel: &CancelToken,
) -> Result<PathBuf, &'static str> {
    element::limit(window, deadline)?;
    let document = window
        .attr_value(ax::attr::document())
        .map_err(|_| "the window names no document")?;
    let url = document
        .try_as_string()
        .ok_or("the document is not a URL")?
        .to_string();
    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    let mounts = Mounts::load().map_err(|_| "the mount table can't be read")?;
    document_folder(&url, &mounts)
}

fn focused_window(process: u32, deadline: Instant) -> Result<arc::R<ax::UiElement>, &'static str> {
    let pid = i32::try_from(process).map_err(|_| "process id out of range")?;
    let application = ax::UiElement::with_app_pid(pid);
    element::limit(&application, deadline)?;
    let window = application
        .attr_value(ax::attr::focused_window())
        .map_err(|_| "no focused window")?;
    element::ui_element(&window)
        .map(ax::UiElement::retained)
        .ok_or("the focused window is not an element")
}

// A URL with a host names a file on another machine.
fn document_folder(url: &str, mounts: &Mounts) -> Result<PathBuf, &'static str> {
    if !(url.starts_with("file:///") || url.starts_with("file://localhost/")) {
        return Err("the document is not a file on this Mac");
    }
    let path = cf::Url::from_str(url)
        .and_then(|url| url.fs_path_posix())
        .ok_or("the document URL is malformed")?;
    let path = mounts
        .canonicalize(Path::new(&path.to_string()))
        .map_err(|error| match error {
            volume::Error::Network => "the document is on a network volume",
            volume::Error::Io(error) => unreadable(&error),
        })?;
    let metadata = std::fs::metadata(&path).map_err(|error| unreadable(&error))?;
    if metadata.is_dir() {
        return Ok(path);
    }
    path.parent()
        .map(Path::to_path_buf)
        .ok_or("the document has no folder")
}

fn unreadable(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            "the document doesn't exist"
        }
        _ => "the document can't be read",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_pinned_windows_document_gives_a_folder() {
        let folder = || Ok(PathBuf::from("/Users/a/project"));

        assert_eq!(
            pinned_folder(7, Some(7), folder),
            Ok(PathBuf::from("/Users/a/project"))
        );
        assert_eq!(
            pinned_folder(7, Some(9), folder),
            Err("another window is in front")
        );
        assert_eq!(
            pinned_folder(7, None, folder),
            Err("another window is in front")
        );
    }

    #[test]
    fn a_document_gives_its_folder_only_as_a_file_on_this_mac() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let root = root.path().canonicalize().expect("a canonical folder");
        let folder = root.join("two words");
        std::fs::create_dir(&folder).expect("a folder");
        let file = folder.join("notes.md");
        std::fs::write(&file, "").expect("a file");
        let url = |path: &Path| format!("file://{}", path.display()).replace(' ', "%20");
        let mounts = Mounts::load().expect("the mount table");
        let folder_of = |url: &str| document_folder(url, &mounts);

        assert_eq!(folder_of(&url(&folder)), Ok(folder.clone()));
        assert_eq!(folder_of(&url(&file)), Ok(folder.clone()));
        assert_eq!(
            folder_of(&url(&folder.join("gone.md"))),
            Err("the document doesn't exist")
        );
        let elsewhere = [
            "https://example.com/notes.md".to_owned(),
            format!("file://example.com{}", file.display()),
        ];
        for url in elsewhere {
            assert_eq!(
                folder_of(&url),
                Err("the document is not a file on this Mac"),
                "{url}"
            );
        }
    }

    #[test]
    fn a_document_behind_a_locked_folder_is_unreadable_not_gone() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("a temporary directory");
        let locked = root.path().join("locked");
        std::fs::create_dir(&locked).expect("a folder");
        std::fs::write(locked.join("notes.md"), "").expect("a file");
        let mode = |mode| std::fs::set_permissions(&locked, PermissionsExt::from_mode(mode));
        mode(0o000).expect("a locked folder");
        let url = format!("file://{}/notes.md", locked.display());

        let folder = document_folder(&url, &Mounts::load().expect("the mount table"));

        mode(0o755).expect("an unlocked folder");
        assert_eq!(folder, Err("the document can't be read"));
    }

    #[test]
    fn a_document_on_a_network_volume_is_refused_unread() {
        let root = tempfile::tempdir().expect("a temporary directory");
        let share = root.path().canonicalize().expect("a folder").join("share");
        let url = format!("file://{}/notes.md", share.display());

        assert_eq!(
            document_folder(&url, &Mounts::from_network([share])),
            Err("the document is on a network volume")
        );
    }
}
