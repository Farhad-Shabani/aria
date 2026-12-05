use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// `path` must be canonical. A volume root is on another device than its
/// parent. A bind mount of a folder on the same device is not found.
pub fn is_volume_root(path: &Path) -> io::Result<bool> {
    let Some(parent) = path.parent() else {
        return Ok(true);
    };
    Ok(std::fs::metadata(path)?.dev() != std::fs::metadata(parent)?.dev())
}
