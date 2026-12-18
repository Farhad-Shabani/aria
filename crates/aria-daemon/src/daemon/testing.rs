//! A daemon on a thread of the test process, driven through `DaemonSession`.
//! Under `cfg(test)` its home is its spool directory and the run is
//! unattended, so it never touches the real `~/.aria` or plays a sound. It
//! runs on demand, so it loads no model until a press and exits soon after
//! it goes idle.

use std::path::Path;

use crate::daemon::config::WakeWordOverride;
use aria_platform::runtime::{PreparedRuntimePaths, RuntimePaths};
use aria_voice::dictation::DictationExecutor;

use super::assembly;
use super::host::{DaemonLifetime, SpawnedRuntime, spawn_server};
use super::hosted::Hosting;
use super::server::Server;
use super::session::DaemonSession;
use super::shutdown::ShutdownSignal;

pub(in crate::daemon) struct HostedDaemon {
    _directory: tempfile::TempDir,
    paths: PreparedRuntimePaths,
    runtime: SpawnedRuntime,
}

pub(in crate::daemon) fn client_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the client runtime builds")
}

impl HostedDaemon {
    /// The real assembly, reading `config(home)` as its `settings.toml`.
    pub(in crate::daemon) fn configured(config: impl FnOnce(&Path) -> String) -> Self {
        Self::configured_with(Hosting::default(), config)
    }

    /// The real assembly lent `hosting`, reading `config(home)` as its
    /// `settings.toml`.
    pub(in crate::daemon) fn configured_with(
        hosting: Hosting,
        config: impl FnOnce(&Path) -> String,
    ) -> Self {
        Self::serve(|paths| {
            let home = paths.directory();
            std::fs::create_dir_all(home.join(".aria")).expect("the settings directory is created");
            std::fs::write(aria_settings::default_path(home), config(home))
                .expect("the settings are written");
            assembly::build(
                paths,
                DaemonLifetime::OnDemand,
                WakeWordOverride::Inherit,
                hosting,
            )
        })
    }

    /// Presses run `executor` in place of capture, a model, and delivery.
    pub(in crate::daemon) fn scripted(executor: impl DictationExecutor) -> Self {
        Self::serve(|paths| assembly::build_scripted(paths, Box::new(executor)))
    }

    pub(in crate::daemon) fn chatting(assistants: super::chat::AssistantOverrides) -> Self {
        Self::serve(|paths| assembly::build_chatting(paths, assistants))
    }

    fn serve(
        build: impl FnOnce(&PreparedRuntimePaths) -> Result<Server, super::DaemonError>,
    ) -> Self {
        let directory = tempfile::tempdir().expect("the runtime directory is created");
        let paths = RuntimePaths::in_directory(directory.path().to_path_buf())
            .prepare()
            .expect("the runtime directory is usable");
        let server = build(&paths).expect("the daemon builds");
        // `new`, not `install`, so the test process keeps its own signal handlers.
        let shutdown = ShutdownSignal::new().expect("the shutdown pipe opens");
        let runtime = spawn_server(server, shutdown).expect("the daemon spawns");
        Self {
            _directory: directory,
            paths,
            runtime,
        }
    }

    pub(in crate::daemon) fn session(&self) -> DaemonSession {
        DaemonSession::connect_at(&self.paths).expect("a session connects")
    }

    #[cfg(feature = "latency-bench")]
    pub(in crate::daemon) fn home(&self) -> &Path {
        self.paths.directory()
    }

    pub(in crate::daemon) fn settings_path(&self) -> std::path::PathBuf {
        aria_settings::default_path(self.paths.directory())
    }

    /// A raw gRPC channel, for calls a `DaemonSession` can't make.
    pub(in crate::daemon) async fn channel(&self) -> tonic::transport::Channel {
        tonic::transport::Endpoint::from_shared(format!(
            "unix://{}",
            self.paths.socket_path().display()
        ))
        .expect("the endpoint parses")
        .connect()
        .await
        .expect("the daemon accepts")
    }

    pub(in crate::daemon) fn stop(self) {
        self.runtime.stop().expect("the daemon stops cleanly");
    }

    pub(in crate::daemon) fn join(self) {
        self.runtime.join().expect("the daemon exits cleanly");
    }
}

pub(in crate::daemon) fn code(status: &tonic::Status) -> aria_settings::rpc::RpcErrorCode {
    crate::ipc::protocol::rpc_failure(status)
        .expect("an RpcError")
        .code
}
