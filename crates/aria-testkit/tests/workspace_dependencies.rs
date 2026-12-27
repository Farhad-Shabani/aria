use std::collections::{BTreeMap, BTreeSet};
use std::io::Seek;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use aria_primitives::process::{ChildProcess, WaitOutcome};
use serde::Deserialize;

const APACHE: &str = "Apache-2.0";
const GPL: &str = "GPL-3.0-only";

#[derive(Deserialize)]
struct Workspace {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    license: Option<String>,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    kind: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tier {
    Primitives,
    Kit,
    Testkit,
    Engine,
    BenchSpeaker,
    Web,
    Provider,
    Platform,
    Settings,
    Domain,
    VoiceDomain,
    Daemon,
    Cli,
    BenchDriver,
    Bench,
}

impl Tier {
    const fn license(self) -> &'static str {
        match self {
            Self::Primitives
            | Self::Kit
            | Self::Testkit
            | Self::Engine
            | Self::BenchSpeaker
            | Self::Web => APACHE,
            Self::Provider
            | Self::Platform
            | Self::Settings
            | Self::Domain
            | Self::VoiceDomain
            | Self::Daemon
            | Self::Cli
            | Self::BenchDriver
            | Self::Bench => GPL,
        }
    }

    fn allows(self, dep: Self, is_dev: bool) -> bool {
        if self.license() == APACHE && dep.license() != APACHE {
            return false;
        }
        if is_dev && dep == Self::Testkit && !matches!(self, Self::Primitives | Self::Kit) {
            return true;
        }
        match self {
            Self::Primitives => false,
            Self::Kit | Self::Testkit | Self::Provider => dep == Self::Primitives,
            Self::Engine | Self::Platform | Self::BenchSpeaker | Self::Web => {
                matches!(dep, Self::Primitives | Self::Kit)
            }
            Self::Settings => matches!(
                dep,
                Self::Primitives | Self::Kit | Self::Provider | Self::Platform
            ),
            Self::Domain => matches!(
                dep,
                Self::Primitives | Self::Kit | Self::Provider | Self::Platform | Self::Settings
            ),
            Self::VoiceDomain => matches!(
                dep,
                Self::Primitives
                    | Self::Kit
                    | Self::Engine
                    | Self::Provider
                    | Self::Platform
                    | Self::Settings
            ),
            Self::Daemon => matches!(
                dep,
                Self::Primitives
                    | Self::Kit
                    | Self::Engine
                    | Self::Provider
                    | Self::Platform
                    | Self::Settings
                    | Self::Domain
                    | Self::VoiceDomain
            ),
            Self::Cli => matches!(
                dep,
                Self::Primitives
                    | Self::Kit
                    | Self::Engine
                    | Self::Provider
                    | Self::Platform
                    | Self::Settings
                    | Self::Domain
                    | Self::VoiceDomain
                    | Self::Daemon
            ),
            Self::BenchDriver => matches!(
                dep,
                Self::Primitives
                    | Self::Kit
                    | Self::Testkit
                    | Self::Engine
                    | Self::BenchSpeaker
                    | Self::Provider
                    | Self::Platform
                    | Self::Settings
                    | Self::Domain
                    | Self::VoiceDomain
                    | Self::Daemon
            ),
            Self::Bench => matches!(
                dep,
                Self::Primitives
                    | Self::Kit
                    | Self::Testkit
                    | Self::Engine
                    | Self::BenchSpeaker
                    | Self::Provider
                    | Self::Platform
                    | Self::Settings
                    | Self::Domain
                    | Self::VoiceDomain
                    | Self::BenchDriver
            ),
        }
    }
}

const CRATES: &[(&str, Tier)] = &[
    ("aria-primitives", Tier::Primitives),
    ("aria-kit", Tier::Kit),
    ("aria-testkit", Tier::Testkit),
    ("aria-stt", Tier::Engine),
    ("aria-tts", Tier::Engine),
    ("aria-wake", Tier::Engine),
    ("aria-speaker", Tier::Engine),
    ("aria-segmentation", Tier::Engine),
    ("aria-bench-speaker", Tier::BenchSpeaker),
    ("aria-web", Tier::Web),
    ("aria-provider", Tier::Provider),
    ("aria-platform", Tier::Platform),
    ("aria-settings", Tier::Settings),
    ("aria-assistant", Tier::Domain),
    ("aria-indexer", Tier::Domain),
    ("aria-voice", Tier::VoiceDomain),
    ("aria-daemon", Tier::Daemon),
    ("aria", Tier::Cli),
    ("aria-bench-driver", Tier::BenchDriver),
    ("aria-bench", Tier::Bench),
];

/// Targeted crate-to-crate edges narrower than allowing a whole tier.
const EXTRA_ALLOWED: &[(&str, &str)] = &[
    ("aria-bench-speaker", "aria-speaker"),
    ("aria-web", "aria-stt"),
];

fn boundary_violations(workspace: &Workspace) -> Vec<String> {
    let members: BTreeSet<&str> = workspace
        .packages
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    let mut tiers = BTreeMap::new();
    let mut violations = Vec::new();
    for &(name, tier) in CRATES {
        if tiers.insert(name, tier).is_some() {
            violations.push(format!("duplicate rule for package: {name}"));
        }
        if !members.contains(name) {
            violations.push(format!("stale rule for missing package: {name}"));
        }
    }
    for &(from, to) in EXTRA_ALLOWED {
        match (tiers.get(from), tiers.get(to)) {
            (Some(&from_tier), Some(&to_tier)) => {
                if from_tier.license() == APACHE && to_tier.license() != APACHE {
                    violations.push(format!(
                        "extra edge crosses license boundary: {from} -> {to}"
                    ));
                }
            }
            _ => violations.push(format!("stale extra edge: {from} -> {to}")),
        }
    }
    for package in &workspace.packages {
        let Some(&tier) = tiers.get(package.name.as_str()) else {
            violations.push(format!("unclassified package: {}", package.name));
            continue;
        };
        if package.license.as_deref() != Some(tier.license()) {
            violations.push(format!(
                "license mismatch for {}: expected {}, got {}",
                package.name,
                tier.license(),
                package.license.as_deref().unwrap_or("<none>")
            ));
        }
        for dependency in &package.dependencies {
            if !members.contains(dependency.name.as_str()) {
                continue;
            }
            let Some(&dep_tier) = tiers.get(dependency.name.as_str()) else {
                continue;
            };
            let is_dev = dependency.kind.as_deref() == Some("dev");
            let extra = EXTRA_ALLOWED.contains(&(package.name.as_str(), dependency.name.as_str()));
            if !extra && !tier.allows(dep_tier, is_dev) {
                let kind = if is_dev { " (dev)" } else { "" };
                violations.push(format!("{}{kind} -> {}", package.name, dependency.name));
            }
        }
    }
    violations
}

#[test]
fn boundary_check_catches_unclassified_license_dev_and_cross_domain_violations() {
    let mut packages: Vec<Package> = CRATES
        .iter()
        .map(|&(name, tier)| Package {
            name: name.to_owned(),
            license: Some(tier.license().to_owned()),
            dependencies: Vec::new(),
        })
        .collect();
    packages.push(Package {
        name: "aria-new".to_owned(),
        license: Some(GPL.to_owned()),
        dependencies: Vec::new(),
    });
    for package in &mut packages {
        match package.name.as_str() {
            "aria-web" => {
                package.license = Some(GPL.to_owned());
                package.dependencies.push(Dependency {
                    name: "aria-platform".to_owned(),
                    kind: Some("dev".to_owned()),
                });
            }
            "aria-assistant" => {
                package.dependencies.push(Dependency {
                    name: "aria-voice".to_owned(),
                    kind: None,
                });
            }
            _ => {}
        }
    }
    assert_eq!(
        boundary_violations(&Workspace { packages }),
        vec![
            "license mismatch for aria-web: expected Apache-2.0, got GPL-3.0-only",
            "aria-web (dev) -> aria-platform",
            "aria-assistant -> aria-voice",
            "unclassified package: aria-new",
        ]
    );
}

#[test]
fn workspace_respects_dependency_boundaries() {
    let mut output = tempfile::tempfile().unwrap();
    let mut command = Command::new(env!("CARGO"));
    command
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ])
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .stdin(Stdio::null())
        .stdout(output.try_clone().unwrap())
        .stderr(Stdio::inherit());
    let mut process = ChildProcess::spawn(&mut command).expect("cargo metadata should start");
    assert!(
        matches!(
            process.wait_until(Instant::now() + Duration::from_secs(30), || false).unwrap(),
            WaitOutcome::Exited(status) if status.success()
        ),
        "cargo metadata failed or timed out"
    );
    output.rewind().unwrap();
    let workspace = serde_json::from_reader(output).expect("cargo metadata should be valid JSON");
    assert_eq!(boundary_violations(&workspace), Vec::<String>::new());
}
