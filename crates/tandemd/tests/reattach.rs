//! Startup re-attach of a shim-held session that fails after the shim answered (review A6): the
//! shim must be retired, not left running with its record deleted.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use tandem_proto::{
    AccountInfo, HarnessKind, HarnessRef, InteractionMode, Rpc, RpcOk, RuntimeMode, Selection,
    ThreadId,
};
use tandem_store::{CommitBatch, ProjectionOp, ShimRow, Store, StoreOptions};
use tandem_wire::PeerInfo;
use tandem_wire::transport::memory_pair;
use tandemd::Daemon;
use tandemd::accounts::{AccountsConfig, default_account_id};
use tandemd::actor::task::ActorConfig;
use tandemd::client::{Client, hello};
use tandemd::harness::{Caps, Harness, HarnessError, SessionHandle, SessionSpec};
use tandemd::serve::open_daemon_with;
use tandemd::transport::TandemPaths;

/// A harness whose sessions run under shims but whose re-attach always fails (the trait's
/// default `reattach`), like a driver after a shim handshake change or a refused lease.
struct NoReattach;

fn harness_ref() -> HarnessRef {
    HarnessRef {
        kind: HarnessKind::Acp,
        agent: Some("noreattach".into()),
    }
}

impl Harness for NoReattach {
    fn harness(&self) -> HarnessRef {
        harness_ref()
    }

    fn capabilities(&self, _account: &AccountInfo) -> Caps {
        Caps::default()
    }

    fn open(&self, _spec: SessionSpec) -> BoxFuture<'_, Result<SessionHandle, HarnessError>> {
        Box::pin(async { Err(HarnessError::Unsupported("open")) })
    }
}

/// `tandem-shim` from this workspace, rebuilt when stale (cargo is a no-op when up to date).
fn shim_binary() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let status = std::process::Command::new(cargo)
        .args(["build", "-p", "tandem-shim", "--bin", "tandem-shim"])
        .current_dir(&root)
        .status()
        .expect("running cargo build -p tandem-shim");
    assert!(status.success(), "cargo build -p tandem-shim failed");
    let bin = Path::new(env!("CARGO_BIN_EXE_tandemd")).with_file_name("tandem-shim");
    assert!(bin.is_file(), "no tandem-shim at {}", bin.display());
    bin
}

fn daemon(root: &Path) -> Daemon {
    let paths = TandemPaths::new(root.join("tandem"));
    paths.ensure_dirs().unwrap();
    let cfg = AccountsConfig::sandboxed(root, root.join("nope"), root.join("nope"));
    open_daemon_with(
        &paths,
        vec![Arc::new(NoReattach) as Arc<dyn Harness>],
        ActorConfig::default(),
        cfg,
    )
    .unwrap()
}

async fn connect(d: &Daemon) -> Client {
    let (ours, theirs) = memory_pair(64 * 1024);
    let d = d.clone();
    tokio::spawn(async move { d.serve(theirs, PeerInfo::Memory).await });
    Client::connect(ours, hello("test", Vec::new()))
        .await
        .unwrap()
}

/// Stops the test's shim (and with it its child) if the test fails before it is retired.
struct KillOnDrop(u32);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &self.0.to_string()])
            .stderr(std::process::Stdio::null())
            .status();
    }
}

async fn live(socket: &Path) -> bool {
    tokio::net::UnixStream::connect(socket).await.is_ok()
}

#[test]
fn a_failed_reattach_retires_the_still_running_shim() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();

    // A previous daemon made the thread (its own runtime, gone before the next one starts).
    let thread_id: ThreadId = {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let root = root.clone();
        rt.block_on(async move {
            let d = daemon(&root);
            let c = connect(&d).await;
            let RpcOk::Thread { thread } = c
                .call(Rpc::ThreadCreate {
                    project_id: None,
                    title: Some("t".into()),
                    selection: Some(Selection {
                        harness: harness_ref(),
                        account_id: None,
                        model: None,
                        effort: None,
                        mode: RuntimeMode::ApprovalRequired,
                        interaction: InteractionMode::Default,
                    }),
                    worktree: false,
                })
                .await
                .unwrap()
            else {
                panic!()
            };
            thread.thread_id
        })
    };

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        // Its CLI kept running under a shim, recorded for re-attach.
        let socket = root.join("s.sock");
        let child = jsonl_rpc::ChildSpec {
            program: "sleep".into(),
            args: vec!["300".into()],
            env: vec![],
            cwd: None,
            parent_death_signal: None,
            fd_files: Vec::new(),
        };
        let mut launch = tandem_shim::ShimLaunch::new(shim_binary(), &socket, child);
        launch.systemd_scope = false;
        let shim_pid = launch.start().await.unwrap();
        let _guard = KillOnDrop(shim_pid);
        assert!(live(&socket).await);
        let store = Store::open(
            TandemPaths::new(root.join("tandem")).db(),
            StoreOptions::default(),
        )
        .unwrap();
        store
            .commit(CommitBatch {
                projection_ops: vec![ProjectionOp::UpsertShim(ShimRow {
                    thread_id,
                    harness: harness_ref(),
                    account_id: default_account_id(&harness_ref()),
                    socket: socket.display().to_string(),
                    shim_pid,
                    child_pid: 0,
                    native_session_id: Some("native".into()),
                    stdout_offset: 0,
                    replay: serde_json::json!({}),
                    driver: serde_json::json!({}),
                    updated_ms: 0,
                })],
                ..CommitBatch::default()
            })
            .await
            .unwrap()
            .unwrap();
        drop(store);

        let d = daemon(&root);
        assert_eq!(d.reattach_shims(&[]).await, vec![thread_id]);
        let start = Instant::now();
        while live(&socket).await {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "the shim of a failed re-attach is still running"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let store = Store::open(
            TandemPaths::new(root.join("tandem")).db(),
            StoreOptions::default(),
        )
        .unwrap();
        assert_eq!(store.shim(thread_id).await.unwrap(), None);
    });
}
