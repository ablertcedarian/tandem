//! SSH path end to end against a loopback sshd (SPEC §9): host-key confirmation through the
//! askpass sidecar, passphrase prompt, our own ControlMaster, bootstrap probe, signed upload,
//! `tandemd attach --stdio`, a real handshake and RPCs, reuse of a live master without
//! prompts, reuse of the user's own ControlMaster, reconnect with resume, port forwards and
//! the refusal paths.

mod support;

use std::sync::Arc;
use std::time::Duration;

use tandem_client::bootstrap::AttachedStream;
use tandem_client::client::{Client, Connector, Session, SessionEvent, StreamBox, hello};
use tandem_client::env::{Progress, SshEnvConfig, SshEnvironment};
use tandem_client::ssh::SshError;
use tandem_proto::{ClientKind, Rpc, RpcOk, ServerMsg};
use tokio::sync::mpsc;

use support::*;

macro_rules! sshd_or_skip {
    () => {
        match Sshd::start() {
            Some(s) => s,
            None => {
                eprintln!("SKIP: no sshd on this machine");
                return;
            }
        }
    };
}

fn env_for(sshd: &Sshd, askpass: Arc<tandem_client::askpass::AskpassServer>) -> SshEnvironment {
    let (artifacts, pk) = signed_artifacts(&sshd.path().join("artifacts"));
    let mut cfg = SshEnvConfig::new(ALIAS, sshd.ssh_options(), artifacts);
    cfg.public_key = pk;
    cfg.remote_home = Some(sshd.remote_home());
    cfg.deadline = Duration::from_secs(60);
    SshEnvironment::new(cfg, askpass)
}

async fn attach_logged(env: &SshEnvironment) -> (Result<AttachedStream, SshError>, Vec<Progress>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let r = env.attach(Some(tx)).await;
    let mut steps = Vec::new();
    while let Ok(p) = rx.try_recv() {
        steps.push(p);
    }
    (r, steps)
}

async fn handshake(stream: AttachedStream) -> Client {
    tokio::time::timeout(
        Duration::from_secs(30),
        Client::connect(stream, hello("ssh-e2e", ClientKind::Desktop, Vec::new())),
    )
    .await
    .expect("handshake in time")
    .expect("welcome")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_connect_uploads_then_reconnects_without_prompts() {
    let sshd = sshd_or_skip!();
    let (askpass, prompts) = start_askpass(sshd.path());
    let log = scripted_user(prompts, Some(sshd.host_fingerprint.clone()));
    let env = env_for(&sshd, askpass.clone());

    let (stream, steps) = attach_logged(&env).await;
    let stream = stream.expect("first attach");
    // The host key was confirmed through the compare dialog, the passphrase typed once.
    {
        let l = log.lock().unwrap();
        assert_eq!(
            l.host_keys,
            vec![(ALIAS.to_string(), Some(sshd.host_fingerprint.clone()))]
        );
        assert_eq!(l.passphrases, 1);
        assert!(l.other.is_empty(), "{:?}", l.other);
    }
    assert!(sshd.known_hosts().contains("[127.0.0.1]"), "host key saved");
    assert!(
        steps.contains(&Progress::Uploading {
            bytes: std::fs::metadata(tandemd_binary()).unwrap().len()
        }),
        "{steps:?}"
    );
    assert!(
        matches!(steps[1], Progress::Master { reused: false, .. }),
        "{steps:?}"
    );
    // No user ControlPath configured, so the master got ours.
    assert!(env.own_control_path().await.is_some());

    let c = handshake(stream).await;
    assert!(!c.welcome.daemon_id.is_empty());
    let created = c
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("over ssh".into()),
            selection: None,
            worktree: false,
        })
        .await
        .expect("thread.create");
    assert!(matches!(created, RpcOk::Thread { .. }));
    let listed = c
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: false,
            cursor: None,
            limit: None,
        })
        .await;
    assert!(listed.is_ok(), "{listed:?}");
    drop(c);

    // Reconnect on the same environment: master alive, no prompts, no upload.
    let (stream, steps) = attach_logged(&env).await;
    let c = handshake(stream.expect("reattach")).await;
    assert!(
        !steps
            .iter()
            .any(|s| matches!(s, Progress::Uploading { .. })),
        "{steps:?}"
    );
    drop(c);

    // An app restart (fresh environment, same state dir): the master is found by
    // `ssh -O check`, the probe confirms the installed hash, nothing is uploaded or asked.
    let env2 = env_for(&sshd, askpass.clone());
    let (stream, steps) = attach_logged(&env2).await;
    let c = handshake(stream.expect("restart attach")).await;
    assert!(
        matches!(steps[1], Progress::Master { reused: true, .. }),
        "{steps:?}"
    );
    assert!(
        steps
            .iter()
            .any(|s| matches!(s, Progress::Probed { have: true, .. })),
        "{steps:?}"
    );
    assert!(
        !steps
            .iter()
            .any(|s| matches!(s, Progress::Uploading { .. }))
    );
    {
        let l = log.lock().unwrap();
        assert_eq!(l.host_keys.len(), 1);
        assert_eq!(l.passphrases, 1);
    }
    drop(c);

    // Port forward on the master: a "dev server" on the remote reached from a local port.
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_port = server.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut s, _) = server.accept().await.unwrap();
        let mut buf = [0u8; 5];
        s.read_exact(&mut buf).await.unwrap();
        s.write_all(&buf).await.unwrap();
    });
    let local = env2.forward(0, remote_port).await.expect("forward");
    assert_ne!(local, 0);
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", local))
            .await
            .unwrap();
        s.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
    }
    env2.cancel_forward(local, remote_port)
        .await
        .expect("cancel");
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", local))
            .await
            .is_err()
    );

    // The registry the desktop's port chips and the OAuth loopback use (review B5). The
    // "remote" is this machine, so the remote port is taken locally: `Prefer` falls back to
    // another port, `Same` (an OAuth redirect must keep its port) refuses.
    let echo = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dev_port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut s, _)) = echo.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4];
                if s.read_exact(&mut buf).await.is_ok() {
                    let _ = s.write_all(&buf).await;
                }
            });
        }
    });
    use tandem_client::env::LocalPort;
    let err = env2
        .open_forward(dev_port, LocalPort::Same)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("in use"), "{err}");
    let a = env2
        .open_forward(dev_port, LocalPort::Prefer)
        .await
        .expect("forward");
    assert_ne!(a, dev_port);
    let again = env2
        .open_forward(dev_port, LocalPort::Prefer)
        .await
        .unwrap();
    assert_eq!(again, a, "an open forward is reused");
    // `Same` never answers with the fallback port: the OAuth redirect would go nowhere.
    let err = env2
        .open_forward(dev_port, LocalPort::Same)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("in use"), "{err}");
    assert_eq!(
        env2.forwards().await,
        [(dev_port, a)],
        "the dev forward stays"
    );
    // Once the port is free here, `Same` moves a fallback forward onto it.
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let oauth_port = held.local_addr().unwrap().port();
    let b = env2
        .open_forward(oauth_port, LocalPort::Prefer)
        .await
        .unwrap();
    assert_ne!(b, oauth_port);
    drop(held);
    assert_eq!(
        env2.open_forward(oauth_port, LocalPort::Same)
            .await
            .unwrap(),
        oauth_port
    );
    assert!(env2.forwards().await.contains(&(oauth_port, oauth_port)));
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", b))
            .await
            .is_err(),
        "the fallback forward was cancelled"
    );
    env2.close_forward(oauth_port).await.unwrap();
    assert_eq!(env2.forwards().await, [(dev_port, a)]);
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", a))
            .await
            .unwrap();
        s.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
    }
    // A free remote-side port number is kept as is with `Same` (the OAuth case). Nothing listens
    // behind it, but the local listener is the master's.
    let free = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    assert_eq!(
        env2.open_forward(free, LocalPort::Same).await.unwrap(),
        free
    );
    env2.close_forward(free).await.unwrap();
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", free))
            .await
            .is_err()
    );
    // Disconnect closes whatever is left.
    env2.close_all_forwards().await;
    assert!(env2.forwards().await.is_empty());
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", a))
            .await
            .is_err()
    );
    env2.shutdown().await;
    stop_remote_daemon(&sshd);
}

/// The remote daemon was started by `attach` in the test's home; stop it.
fn stop_remote_daemon(sshd: &Sshd) {
    let _ = std::process::Command::new("pkill")
        .args(["-f", "--"])
        .arg(format!("--home {}", sshd.remote_home()))
        .status();
}

/// The connect deadline counts network time only: a user who takes longer than the whole
/// deadline to compare the fingerprint and type the passphrase still connects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_deadline_pauses_while_the_user_answers_prompts() {
    let sshd = sshd_or_skip!();
    let (askpass, prompts) = start_askpass(sshd.path());
    let log = slow_scripted_user(
        prompts,
        Some(sshd.host_fingerprint.clone()),
        Duration::from_millis(2500),
    );
    let (artifacts, pk) = signed_artifacts(&sshd.path().join("artifacts"));
    let mut cfg = SshEnvConfig::new(ALIAS, sshd.ssh_options(), artifacts);
    cfg.public_key = pk;
    cfg.remote_home = Some(sshd.remote_home());
    // Two prompts x 2.5 s of thinking > 4 s, plus the upload (exempt, stall-budgeted).
    cfg.deadline = Duration::from_secs(4);
    let env = SshEnvironment::new(cfg, askpass.clone());
    let (r, _) = attach_logged(&env).await;
    let client = handshake(r.expect("attach despite slow answers")).await;
    assert_eq!(log.lock().unwrap().host_keys.len(), 1);
    assert_eq!(log.lock().unwrap().passphrases, 1);
    assert_eq!(askpass.waiting(&tandem_client::ssh::conn_id(ALIAS)), 0);
    drop(client);
    env.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_or_unknown_host_keys_never_connect() {
    let sshd = sshd_or_skip!();
    let (askpass, prompts) = start_askpass(sshd.path());
    // The user's comparison fails (wrong expected fingerprint): cancel.
    let log = scripted_user(prompts, Some("SHA256:not-the-key".into()));
    let env = env_for(&sshd, askpass);
    let (r, _) = attach_logged(&env).await;
    let err = r.expect_err("must not connect");
    assert!(matches!(err, SshError::HostKey { .. }), "{err:?}");
    assert_eq!(log.lock().unwrap().host_keys.len(), 1);
    assert_eq!(log.lock().unwrap().passphrases, 0);
    assert!(sshd.known_hosts().is_empty());

    // A changed host key is refused outright, with no prompt at all.
    std::fs::write(
        sshd.path().join("known_hosts"),
        format!(
            "[127.0.0.1]:{} ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGq2nJ0bVdS3rG5z1H9y2QjvGQyMIN4eJdXz2K0n9Yt1\n",
            sshd.port
        ),
    )
    .unwrap();
    let (askpass, prompts) = start_askpass(sshd.path());
    let log = scripted_user(prompts, Some(sshd.host_fingerprint.clone()));
    let env = env_for(&sshd, askpass);
    let (r, _) = attach_logged(&env).await;
    let err = r.expect_err("must not connect");
    assert!(matches!(err, SshError::HostKeyChanged { .. }), "{err:?}");
    assert!(log.lock().unwrap().host_keys.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_users_own_control_master_is_reused_and_left_alone() {
    let sshd = sshd_or_skip!();
    // The user's config has ControlMaster/ControlPath; they already have a master up.
    let cfg_path = sshd.path().join("ssh_config");
    let mut cfg = std::fs::read_to_string(&cfg_path).unwrap();
    cfg.push_str(&format!(
        "  ControlMaster auto\n  ControlPath {}/user-%C\n  ControlPersist 120\n",
        sshd.path().display()
    ));
    std::fs::write(&cfg_path, cfg).unwrap();
    let (askpass, prompts) = start_askpass(sshd.path());
    let log = scripted_user(prompts, Some(sshd.host_fingerprint.clone()));
    // "The user" starts their master (through the same askpass, as their terminal would).
    let mut c = tokio::process::Command::new("ssh");
    c.arg("-F")
        .arg(&cfg_path)
        .args(["-f", "-N", "-M", ALIAS])
        .stdin(std::process::Stdio::null());
    askpass.register(
        "user",
        tandem_client::askpass::HostIdentity::label_only(ALIAS),
    );
    for (k, v) in askpass.env("user") {
        c.env(k, v);
    }
    assert!(c.status().await.unwrap().success());
    assert_eq!(log.lock().unwrap().passphrases, 1);

    let env = env_for(&sshd, askpass);
    let (stream, steps) = attach_logged(&env).await;
    let client = handshake(stream.expect("attach")).await;
    assert!(
        matches!(steps[1], Progress::Master { reused: true, .. }),
        "{steps:?}"
    );
    assert!(
        env.own_control_path().await.is_none(),
        "kept the user's ControlPath"
    );
    assert_eq!(log.lock().unwrap().passphrases, 1, "no new prompt");
    drop(client);
    // We never stop the user's master.
    env.shutdown().await;
    let st = std::process::Command::new("ssh")
        .arg("-F")
        .arg(&cfg_path)
        .args(["-O", "check", ALIAS])
        .output()
        .unwrap();
    assert!(st.status.success());
    let _ = std::process::Command::new("ssh")
        .arg("-F")
        .arg(&cfg_path)
        .args(["-O", "exit", ALIAS])
        .output();
    stop_remote_daemon(&sshd);
}

/// Connector for [`Session`] that also exposes the attach child's pid, so the test can cut
/// the connection like a network drop would.
struct EnvConnector {
    env: Arc<SshEnvironment>,
    pids: Arc<std::sync::Mutex<Vec<u32>>>,
}

impl Connector for EnvConnector {
    fn connect(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::io::Result<Box<dyn StreamBox>>> + Send + '_>,
    > {
        Box::pin(async move {
            let s = self
                .env
                .attach(None)
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            if let Some(pid) = s.pid() {
                self.pids.lock().unwrap().push(pid);
            }
            Ok(Box::new(s) as Box<dyn StreamBox>)
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_connection_reconnects_and_resumes() {
    let sshd = sshd_or_skip!();
    let (askpass, prompts) = start_askpass(sshd.path());
    let _log = scripted_user(prompts, Some(sshd.host_fingerprint.clone()));
    let env = Arc::new(env_for(&sshd, askpass));
    let pids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut s = Session::start(
        Arc::new(EnvConnector {
            env: env.clone(),
            pids: pids.clone(),
        }),
        "resume-test",
    );
    match s.next_within(Duration::from_secs(60)).await {
        Some(SessionEvent::Connected { attempt: 0, .. }) => {}
        other => panic!("{other:?}"),
    }
    let RpcOk::Thread { thread } = s
        .call(Rpc::ThreadCreate {
            project_id: None,
            title: Some("before".into()),
            selection: None,
            worktree: false,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let tid = thread.thread_id;
    s.call(Rpc::Subscribe {
        thread_id: tid,
        from_seq: None,
    })
    .await
    .unwrap();

    // Cut the attach channel, as a network drop would, and wait until the session notices.
    let pid = *pids.lock().unwrap().last().unwrap();
    let _ = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
    loop {
        match s.next_within(Duration::from_secs(40)).await {
            Some(SessionEvent::Disconnected { .. }) => break,
            Some(_) => {}
            None => panic!("no disconnect seen"),
        }
    }
    // A mutation issued while the connection is down is delivered once after the reconnect.
    let caller = s.caller();
    let rename = tokio::spawn(async move {
        caller
            .call(Rpc::ThreadRename {
                thread_id: tid,
                title: "after".into(),
            })
            .await
    });
    let mut renamed_events = 0;
    let mut reconnected = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    while renamed_events == 0 {
        let ev = tokio::time::timeout_at(deadline, s.next())
            .await
            .expect("thread.renamed after reconnect")
            .expect("session alive");
        match ev {
            SessionEvent::Connected { .. } => reconnected = true,
            SessionEvent::Message(m) => {
                if let ServerMsg::Event(e) = &m.msg
                    && e.thread_id == tid
                    && matches!(e.event, tandem_proto::Event::ThreadRenamed { .. })
                {
                    renamed_events += 1;
                }
            }
            SessionEvent::Disconnected { .. } => {}
        }
    }
    assert!(reconnected);
    rename.await.unwrap().expect("rename acked");
    // Nothing else arrives for it: the op ran exactly once.
    while let Some(ev) = s.next_within(Duration::from_millis(500)).await {
        if let SessionEvent::Message(m) = ev
            && let ServerMsg::Event(e) = &m.msg
            && matches!(e.event, tandem_proto::Event::ThreadRenamed { .. })
        {
            renamed_events += 1;
        }
    }
    assert_eq!(renamed_events, 1);
    assert!(pids.lock().unwrap().len() >= 2, "reconnected");
    let RpcOk::ThreadPage { threads, .. } = s
        .call(Rpc::ThreadList {
            project_id: None,
            include_archived: false,
            cursor: None,
            limit: None,
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    let t = threads.iter().find(|t| t.thread_id == tid).unwrap();
    assert_eq!(t.title, "after");
    s.close();
    env.shutdown().await;
    stop_remote_daemon(&sshd);
}
