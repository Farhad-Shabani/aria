use std::fs::File;
use std::io;
use std::path::Path;

use memmap2::{MmapMut, MmapOptions};

/// Keeps a model's weight files mapped while its GPU session loads.
///
/// ONNX Runtime maps each tensor on its own, privately, and unmaps it once the
/// GPU has a copy. macOS walks every cached page of the file for the first
/// private map of it, so hundreds of tensors repeat that walk over the whole
/// file. While another private map stays open, the later ones skip it.
pub(super) struct HeldWeights {
    _maps: Vec<MmapMut>,
}

impl HeldWeights {
    pub(super) fn map(directory: &Path) -> io::Result<Self> {
        let mut maps = Vec::new();
        for entry in directory.read_dir()? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "data")
            {
                maps.push(map_privately(&File::open(path)?)?);
            }
        }
        Ok(Self { _maps: maps })
    }
}

#[allow(unsafe_code, reason = "mapping a file has no safe binding")]
fn map_privately(file: &File) -> io::Result<MmapMut> {
    // SAFETY: nothing reads or writes through the map, so a change to the file
    // underneath it is never observed.
    unsafe { MmapOptions::new().map_copy(file) }
}

#[cfg(test)]
mod tests {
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
                let weights = HeldWeights::map(directory.path()).unwrap();
                let held = time_to_map_each_tensor(&file);
                drop(weights);
                (alone, held)
            })
            .reduce(|best, round| (best.0.min(round.0), best.1.min(round.1)))
            .unwrap();

        assert!(held * 4 < alone, "held {held:?}, alone {alone:?}");
    }
}
