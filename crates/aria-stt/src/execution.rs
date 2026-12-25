use aria_kit::backend::onnx::without_environment_providers;
use parakeet_rs::ExecutionConfig;

/// Runs on every core the machine offers. The bindings' own default is four
/// threads.
pub(crate) fn on_cpu() -> ExecutionConfig {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    ExecutionConfig::new()
        .with_intra_threads(threads)
        .with_custom_configure(without_environment_providers)
}
