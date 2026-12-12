use aria_bench_driver::Build;

pub(crate) fn build() -> Build {
    Build {
        label: option_env!("ARIA_BENCH_DRIVER_LABEL").map(str::to_owned),
        commit: option_env!("ARIA_BENCH_DRIVER_COMMIT").map(str::to_owned),
        dirty: option_env!("ARIA_BENCH_DRIVER_DIRTY").map(|dirty| dirty == "true"),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    }
}
