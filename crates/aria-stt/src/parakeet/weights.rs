use std::fs::File;
use std::io;
use std::path::Path;

use memmap2::{MmapOptions, MmapRaw};
use rustix::fs::fcntl_rdadvise;

/// The most to ask for at once. `F_RDADVISE` counts bytes in a C `int`, which
/// the full-precision encoder's weights overflow.
const LONGEST_READ: u64 = 1 << 30;

/// Reads a model's weight files ahead and keeps them mapped while its GPU
/// session loads.
///
/// ONNX Runtime touches the weights a page at a time, so a file that macOS has
/// dropped from memory comes back in small reads. Asking for all of it at once
/// reads it at the disk's full speed.
///
/// ONNX Runtime maps each tensor on its own, privately, and unmaps it once the
/// GPU has a copy. macOS walks every cached page of the file for the first
/// private map of it, so hundreds of tensors repeat that walk over the whole
/// file. While another private map stays open, the later ones skip it.
pub(super) struct HeldWeights {
    _maps: Vec<MmapRaw>,
}

impl HeldWeights {
    pub(super) fn map(directory: &Path) -> Self {
        // This only saves time, so a file that can't be held is skipped. The
        // load itself reports one it needs and can't read.
        let maps = directory
            .read_dir()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "data")
            })
            .filter(|path| path.is_file())
            .filter_map(|path| {
                let file = File::open(path).ok()?;
                let _ = read_ahead(&file);
                map_privately(&file).ok()
            })
            .collect();
        Self { _maps: maps }
    }
}

fn read_ahead(file: &File) -> io::Result<()> {
    let length = file.metadata()?.len();
    let mut from = 0;
    while from < length {
        let count = LONGEST_READ.min(length - from);
        fcntl_rdadvise(file, from, count)?;
        from += count;
    }
    Ok(())
}

#[allow(unsafe_code, reason = "mapping a file has no safe binding")]
fn map_privately(file: &File) -> io::Result<MmapRaw> {
    // SAFETY: the map becomes raw at once, so no reference into it exists for a
    // change to the file underneath to invalidate.
    unsafe { MmapOptions::new().map_copy(file) }.map(MmapRaw::from)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::FileExt;
    use std::time::{Duration, Instant};

    use super::*;

    const TENSORS: usize = 200;

    fn time_to_map_each_tensor(file: &File) -> Duration {
        let started = Instant::now();
        for _ in 0..TENSORS {
            drop(map_privately(file).unwrap());
        }
        started.elapsed()
    }

    #[test]
    fn a_file_that_cannot_be_held_is_skipped() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("encoder-model.onnx.data"), b"weights").unwrap();
        std::fs::create_dir(directory.path().join("cache.data")).unwrap();
        std::os::unix::fs::symlink("/missing", directory.path().join("gone.data")).unwrap();

        assert_eq!(HeldWeights::map(directory.path())._maps.len(), 1);
    }

    /// How much of `map` from the byte `from` on is in memory.
    #[allow(unsafe_code, reason = "mincore has no safe binding")]
    fn share_in_memory(map: &MmapRaw, from: usize) -> f64 {
        let length = map.len() - from;
        let mut pages = vec![0; length.div_ceil(rustix::param::page_size())];
        // SAFETY: the range is the end of one live map, and `pages` has a byte
        // for each of its pages.
        let status =
            unsafe { libc::mincore(map.as_ptr().add(from).cast(), length, pages.as_mut_ptr()) };
        assert_eq!(status, 0);
        let present = pages.iter().filter(|&&page| page != 0).count();
        present as f64 / pages.len() as f64
    }

    #[test]
    fn weights_dropped_from_memory_are_read_ahead_to_the_end() {
        // Past what one request can count. Only the end takes disk space.
        const END: usize = 2 << 30;
        let directory = tempfile::tempdir().unwrap();
        let written = directory.path().join("written");
        let file = File::create(&written).unwrap();
        file.write_all_at(&vec![1_u8; 64 << 20], END as u64)
            .unwrap();
        file.sync_all().unwrap();
        // APFS copies by cloning, and none of a new clone is in memory yet.
        let path = directory.path().join("encoder-model.onnx.data");
        std::fs::copy(&written, &path).unwrap();
        let watched = map_privately(&File::open(&path).unwrap()).unwrap();
        assert!(share_in_memory(&watched, END) < 0.1);

        let _weights = HeldWeights::map(directory.path());

        let deadline = Instant::now() + Duration::from_secs(10);
        while share_in_memory(&watched, END) < 0.9 {
            assert!(Instant::now() < deadline, "the weights were never read");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn held_weights_make_each_later_map_cheap() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("encoder-model.onnx.data");
        // Written, so every page is cached, as a model's are after a load.
        std::fs::write(&path, vec![1_u8; 128 << 20]).unwrap();
        let file = File::open(&path).unwrap();

        // The quickest of a few rounds, so a busy machine can't decide it.
        let (alone, held) = (0..5)
            .map(|_| {
                let alone = time_to_map_each_tensor(&file);
                let weights = HeldWeights::map(directory.path());
                let held = time_to_map_each_tensor(&file);
                drop(weights);
                (alone, held)
            })
            .reduce(|best, round| (best.0.min(round.0), best.1.min(round.1)))
            .unwrap();

        assert!(held * 4 < alone, "held {held:?}, alone {alone:?}");
    }
}
