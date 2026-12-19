use aria_bench_driver::{AgreementProfile, Build};

pub(crate) fn build(agreement: Option<AgreementProfile>) -> Build {
    let label = option_env!("ARIA_BENCH_DRIVER_LABEL");
    Build {
        label: match agreement {
            Some(profile) => Some(format!("{} {profile}", label.unwrap_or("unlabeled"))),
            None => label.map(str::to_owned),
        },
        commit: option_env!("ARIA_BENCH_DRIVER_COMMIT").map(str::to_owned),
        dirty: option_env!("ARIA_BENCH_DRIVER_DIRTY").map(|dirty| dirty == "true"),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    }
}

#[cfg(feature = "latency-bench")]
pub(crate) const fn profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}
