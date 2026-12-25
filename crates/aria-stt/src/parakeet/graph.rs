use std::path::Path;

use sha2::{Digest, Sha256};

use super::{ENCODER_FILE, ENCODER_WEIGHTS_FILE};

// `scripts/parakeet-graph.py` removes input shapes so ONNX Runtime spends
// less time searching for reusable buffers during loading.
const SIMPLIFIED: &[u8] = include_bytes!("encoder-graph.onnx");

// Other encoder graphs may store their weights in a different order.
const SIMPLIFIED_FROM: &str = "4f04458dbde6d477c578de713e378243434b5ec86b17685a286228ce135a030f";
const SIMPLIFIED_FROM_BYTES: u64 = 879_150;

pub(super) fn simplified(directory: &Path) -> Option<&'static [u8]> {
    let path = directory.join(ENCODER_FILE);
    // Check the size first to avoid reading large custom graphs.
    let bytes = path.metadata().ok()?.len();
    if bytes != SIMPLIFIED_FROM_BYTES || !loads_from_memory(directory) {
        return None;
    }
    // Let the model loader report file errors.
    let installed = std::fs::read(path).ok()?;
    let digest: String = Sha256::digest(&installed)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    (digest == SIMPLIFIED_FROM).then_some(SIMPLIFIED)
}

// For an in-memory graph, ONNX Runtime needs a UTF-8 folder path and rejects
// weights linked outside that folder, as in Hugging Face's cache.
fn loads_from_memory(directory: &Path) -> bool {
    directory.to_str().is_some()
        && directory.canonicalize().is_ok_and(|folder| {
            directory
                .join(ENCODER_WEIGHTS_FILE)
                .canonicalize()
                .is_ok_and(|weights| weights.starts_with(folder))
        })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use aria_kit::transcription::Transcription;

    use super::super::{Device, MODEL, Parakeet};
    use super::*;

    #[test]
    fn the_simplified_graph_was_made_from_the_one_aria_downloads() {
        let encoder = MODEL
            .iter()
            .find(|file| file.file_name == ENCODER_FILE)
            .unwrap();

        assert_eq!(encoder.sha256, SIMPLIFIED_FROM);
        assert_eq!(encoder.bytes, SIMPLIFIED_FROM_BYTES);
        assert!(
            SIMPLIFIED
                .windows(SIMPLIFIED_FROM.len())
                .any(|bytes| bytes == SIMPLIFIED_FROM.as_bytes())
        );
    }

    #[test]
    fn another_graph_of_the_same_size_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(ENCODER_WEIGHTS_FILE), b"weights").unwrap();
        std::fs::File::create(directory.path().join(ENCODER_FILE))
            .unwrap()
            .set_len(SIMPLIFIED_FROM_BYTES)
            .unwrap();

        assert!(loads_from_memory(directory.path()));
        assert!(simplified(directory.path()).is_none());
    }

    #[test]
    fn weights_linked_from_elsewhere_need_the_graph_file() {
        let elsewhere = tempfile::tempdir().unwrap();
        let weights = elsewhere.path().join(ENCODER_WEIGHTS_FILE);
        std::fs::write(&weights, b"weights").unwrap();
        let linked = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&weights, linked.path().join(ENCODER_WEIGHTS_FILE)).unwrap();

        assert!(loads_from_memory(elsewhere.path()));
        assert!(!loads_from_memory(linked.path()));
    }

    fn quickest_load(directory: &Path, device: Device) -> (Duration, Parakeet) {
        (0..3)
            .map(|_| {
                let started = Instant::now();
                let model = Parakeet::load(directory, device).unwrap();
                (started.elapsed(), model)
            })
            .min_by_key(|(took, _)| *took)
            .unwrap()
    }

    #[test]
    #[ignore = "requires ARIA_TEST_PARAKEET_MODEL and real native inference"]
    fn the_simplified_graph_loads_faster_and_hears_the_same() {
        let installed =
            PathBuf::from(std::env::var("ARIA_TEST_PARAKEET_MODEL").expect("set the model folder"));
        assert!(simplified(&installed).is_some());
        let original = tempfile::tempdir().unwrap();
        for file in MODEL {
            std::fs::copy(
                installed.join(file.file_name),
                original.path().join(file.file_name),
            )
            .unwrap();
        }
        // An empty `producer_version` changes the file, not what it computes.
        let path = original.path().join(ENCODER_FILE);
        let mut graph = std::fs::read(&path).unwrap();
        graph.extend([0x1a, 0]);
        std::fs::write(&path, graph).unwrap();
        assert!(simplified(original.path()).is_none());

        let device = if Device::Gpu.is_supported() {
            Device::Gpu
        } else {
            Device::Cpu
        };
        let (original_took, original) = quickest_load(original.path(), device);
        let (simplified_took, simplified) = quickest_load(&installed, device);
        let hear = |model| {
            Transcription::complete(model)
                .transcribe_file(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../aria-kit/tests/fixtures/speech.wav"
                ))
                .unwrap()
                .into_text()
        };

        // Every file linked from another folder, as in Hugging Face's cache.
        let linked = tempfile::tempdir().unwrap();
        let target = installed.canonicalize().unwrap();
        for file in MODEL {
            std::os::unix::fs::symlink(
                target.join(file.file_name),
                linked.path().join(file.file_name),
            )
            .unwrap();
        }
        let linked = Parakeet::load(linked.path(), device).unwrap();

        let heard = hear(simplified);
        assert!(!heard.is_empty());
        assert_eq!(heard, hear(original));
        assert_eq!(heard, hear(linked));
        assert!(
            simplified_took * 4 < original_took * 3,
            "simplified {simplified_took:?}, original {original_took:?}"
        );
    }
}
