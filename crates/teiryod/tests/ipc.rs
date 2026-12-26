//! End-to-end IPC test: a real UnixListener, a stub provider adapter, and a
//! client speaking the actual handshake + framed bincode protocol.

use std::rc::Rc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use secrecy::SecretString;
use teiryo_core::{
    client_handshake, decode_frame, encode_frame, framed, Account, AccountId, AuthError,
    Authenticator, BarStyle, ConfigEdit, ConfigState, Credential, ErrorKind, ParseError, PollId,
    PollOutcome, PollSchedule, PollTrigger, ProbeError, Prober, ProviderAdapter, QuotaParser,
    QuotaUnit, QuotaWindow, RawResponse, RenderHint, Request, ResetKind, Response, Storage,
    WindowId, WindowPresenter, WindowScope, PROTOCOL_MAGIC, PROTOCOL_VERSION,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// The build commit these test clients announce.
const CLIENT_COMMIT: &str = "0123456789ab";

struct StubAdapter;

fn stub_account() -> Account {
    Account {
        id: AccountId::from("stub:one"),
        provider: "stub".into(),
        label: "one".into(),
    }
}

fn stub_window() -> QuotaWindow {
    QuotaWindow {
        id: WindowId::from("session"),
        label: "Session".into(),
        scope: WindowScope::AccountWide,
        reset_kind: ResetKind::Rolling(Duration::from_secs(5 * 3600)),
        unit: QuotaUnit::Percent,
        used: 37.0,
        limit: None,
        reset_at: None,
    }
}

#[async_trait]
impl Authenticator for StubAdapter {
    async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
        Ok(vec![stub_account()])
    }
    async fn credential_for(&self, _account: &Account) -> Result<Credential, AuthError> {
        Ok(Credential::ApiKey(SecretString::from("stub-key")))
    }
}

#[async_trait]
impl Prober for StubAdapter {
    async fn probe(
        &self,
        _account: &Account,
        _cred: &Credential,
    ) -> Result<RawResponse, ProbeError> {
        Ok(RawResponse {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
            fetched_at: chrono::Utc::now(),
        })
    }
}

impl QuotaParser for StubAdapter {
    fn parse(&self, _raw: &RawResponse) -> Result<Vec<QuotaWindow>, ParseError> {
        Ok(vec![stub_window()])
    }
}

impl WindowPresenter for StubAdapter {
    fn render_hint(&self, _window: &QuotaWindow) -> RenderHint {
        RenderHint {
            style: BarStyle::Percent,
            warn_threshold: 0.8,
            critical_threshold: 0.95,
            // Distinctive so the Status assertion proves the hint really
            // crosses the wire rather than being reconstructed client-side.
            note: Some("stub caveat".to_owned()),
        }
    }
}

impl ProviderAdapter for StubAdapter {
    fn id(&self) -> String {
        "stub".into()
    }
}

fn test_socket_path() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("teiryod-test-{}.sock", ulid::Ulid::new()))
}

/// A private directory holding this test's `config.toml`, seeded with `body`.
/// Its own directory because the daemon watches the *parent*, and a shared one
/// would make concurrently running tests wake each other's watchers.
fn test_config(body: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("teiryod-test-{}", ulid::Ulid::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, body).unwrap();
    path
}

async fn send_request(
    framed: &mut futures::stream::SplitSink<
        tokio_util::codec::Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec>,
        bytes::Bytes,
    >,
    request: &Request,
) {
    framed.send(encode_frame(request).unwrap()).await.unwrap();
}

async fn recv_response(
    framed: &mut futures::stream::SplitStream<
        tokio_util::codec::Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec>,
    >,
) -> Response {
    let frame = framed.next().await.expect("frame").expect("io");
    decode_frame(&frame).expect("decode")
}

type Sink = futures::stream::SplitSink<
    tokio_util::codec::Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec>,
    bytes::Bytes,
>;
type Source = futures::stream::SplitStream<
    tokio_util::codec::Framed<UnixStream, tokio_util::codec::LengthDelimitedCodec>,
>;

/// Long-poll until a config reload newer than `config_gen` arrives, skipping
/// polls that land first — one `AwaitUpdate` serves both clocks, so which one
/// fires first is a genuine race and not something to assert on.
async fn await_config(
    sink: &mut Sink,
    source: &mut Source,
    since: &mut PollId,
    config_gen: u64,
) -> ConfigState {
    loop {
        send_request(
            sink,
            &Request::AwaitUpdate {
                since: *since,
                config_gen,
                // Generous: the watcher debounces before re-reading.
                timeout_ms: 10_000,
            },
        )
        .await;
        match recv_response(source).await {
            Response::Config(state) => return state,
            Response::Update(event) => *since = event.id,
            other => panic!("expected a config wake-up, got {other:?}"),
        }
    }
}

#[test]
fn full_ipc_roundtrip() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let socket = test_socket_path();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let adapters: Vec<Rc<dyn ProviderAdapter>> = vec![Rc::new(StubAdapter)];
        // Long base interval: only the startup poll and manual polls fire.
        let config = test_config("poll_interval_secs = 3600\n");

        let server =
            tokio::task::spawn_local(teiryod::run(listener, storage, adapters, config.clone()));

        // Connect and handshake. The daemon answers with the commit it was
        // built from, the one its `-V` prints.
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        let daemon_commit = client_handshake(&mut stream, CLIENT_COMMIT)
            .await
            .expect("handshake");
        assert_eq!(daemon_commit, env!("TEIRYO_COMMIT_HASH"));
        let (mut sink, mut source) = framed(stream).split();

        // The startup poll arrives via AwaitUpdate from PollId::zero().
        send_request(
            &mut sink,
            &Request::AwaitUpdate {
                since: PollId::zero(),
                config_gen: u64::MAX,
                timeout_ms: 5_000,
            },
        )
        .await;
        let startup = match recv_response(&mut source).await {
            Response::Update(event) => event,
            other => panic!("expected startup Update, got {other:?}"),
        };
        assert_eq!(startup.provider, "stub");
        assert_eq!(startup.trigger, PollTrigger::Startup);
        assert!(matches!(startup.outcome, PollOutcome::Success { .. }));

        // Status now shows the account with its windows.
        send_request(
            &mut sink,
            &Request::Status {
                provider: None,
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Status(statuses) => {
                assert_eq!(statuses.len(), 1);
                assert_eq!(statuses[0].account, stub_account());
                assert_eq!(statuses[0].windows.len(), 1);
                assert_eq!(statuses[0].windows[0].window, stub_window());
                // The adapter's render hint reaches the client intact.
                assert_eq!(
                    statuses[0].windows[0].hint.note.as_deref(),
                    Some("stub caveat")
                );
                assert_eq!(statuses[0].windows[0].hint.critical_threshold, 0.95);
                assert_eq!(statuses[0].last_poll.as_ref().unwrap().id, startup.id);
                // The successful poll backing those windows is timestamped
                // separately from `last_poll`, and the schedule is exposed.
                assert_eq!(statuses[0].last_success, Some(startup.ts));
                assert_eq!(statuses[0].configured_interval_secs, 3600);
                assert_eq!(polling_secs(&statuses[0].schedule), Some(3600));
                let next = statuses[0].schedule.next_poll_at().expect("a deadline");
                let in_secs = (next - chrono::Utc::now()).num_seconds();
                // 3600 s jittered ±10%.
                assert!((3200..=3960).contains(&in_secs), "next poll in {in_secs}s");
            }
            other => panic!("expected Status, got {other:?}"),
        }

        // Manual poll: PollAccepted echoes the newest published id; the
        // triggered poll then arrives via AwaitUpdate { since: that id }.
        //
        // Spaced off the startup poll first: `AwaitUpdate { since }` orders by
        // ULID, and two ids minted inside one millisecond tie-break randomly,
        // so without this the manual poll can sort *below* `since` and the
        // wait times out instead of delivering it.
        tokio::time::sleep(Duration::from_millis(5)).await;
        send_request(
            &mut sink,
            &Request::PollNow {
                provider: "stub".into(),
                account: None,
            },
        )
        .await;
        let since = match recv_response(&mut source).await {
            Response::PollAccepted { poll_id } => {
                assert_eq!(poll_id, startup.id);
                poll_id
            }
            other => panic!("expected PollAccepted, got {other:?}"),
        };
        send_request(
            &mut sink,
            &Request::AwaitUpdate {
                since,
                config_gen: u64::MAX,
                timeout_ms: 5_000,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Update(event) => {
                assert!(event.id > since);
                assert!(matches!(event.trigger, PollTrigger::Manual { .. }));
            }
            other => panic!("expected manual Update, got {other:?}"),
        }

        // Unknown provider is a clean error.
        send_request(
            &mut sink,
            &Request::PollNow {
                provider: "nope".into(),
                account: None,
            },
        )
        .await;
        assert!(matches!(
            recv_response(&mut source).await,
            Response::Err(teiryo_core::ErrorKind::UnknownProvider, _)
        ));

        // History and RecentPolls reach storage.
        send_request(
            &mut sink,
            &Request::History {
                account: stub_account().id,
                window: None,
                since: chrono::Utc::now() - chrono::Duration::hours(1),
                until: None,
                max_points: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::History(page) => {
                assert!(page.snapshots.len() >= 2);
                // The page also says where the whole series starts, which is
                // what lets a client stop scrolling at the end of the data
                // rather than probing for it.
                let earliest = page.earliest.expect("stored snapshots have a start");
                assert!(page.snapshots.iter().all(|s| s.ts >= earliest));
            }
            other => panic!("expected History, got {other:?}"),
        }

        // The same query, downsampled: at most one point per window, and it
        // must be the newest reading rather than an arbitrary bucket peak.
        send_request(
            &mut sink,
            &Request::History {
                account: stub_account().id,
                window: Some(WindowId::from("session")),
                since: chrono::Utc::now() - chrono::Duration::hours(1),
                until: None,
                max_points: Some(1),
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::History(page) => {
                assert_eq!(page.snapshots.len(), 1);
                assert_eq!(page.snapshots[0].window, WindowId::from("session"));
                // Downsampling bounds the page, never the reported extent.
                assert!(page.earliest.is_some());
            }
            other => panic!("expected bounded History, got {other:?}"),
        }
        send_request(&mut sink, &Request::RecentPolls { limit: 10 }).await;
        match recv_response(&mut source).await {
            Response::RecentPolls(events) => assert!(events.len() >= 2),
            other => panic!("expected RecentPolls, got {other:?}"),
        }

        // Provider health.
        send_request(&mut sink, &Request::Providers).await;
        match recv_response(&mut source).await {
            Response::Providers(health) => {
                assert_eq!(health.len(), 1);
                assert_eq!(health[0].provider, "stub");
                assert_eq!(health[0].consecutive_failures, 0);
                assert_eq!(health[0].discovery_error, None);
                // Per-account rows, not just the provider-wide rollup.
                assert_eq!(health[0].accounts.len(), 1);
                let account = &health[0].accounts[0];
                assert_eq!(account.account, stub_account().id);
                assert_eq!(account.consecutive_failures, 0);
                assert_eq!(account.last_error, None);
                assert_eq!(polling_secs(&account.schedule), Some(3600));
                assert!(account.last_poll_ts.is_some());
            }
            other => panic!("expected Providers, got {other:?}"),
        }

        // Shutdown: Ack, then the server future completes.
        send_request(&mut sink, &Request::Shutdown).await;
        assert!(matches!(recv_response(&mut source).await, Response::Ack));
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server stopped")
            .expect("join");

        std::fs::remove_file(&socket).ok();
        std::fs::remove_dir_all(config.parent().unwrap()).ok();
    });
}

/// Settings over the wire, end to end: read them, change them, watch the
/// change reach the scheduler and the file, and see a bad hand edit reported
/// without disturbing what is running.
#[test]
fn settings_round_trip_and_hot_reload() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let socket = test_socket_path();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let adapters: Vec<Rc<dyn ProviderAdapter>> = vec![Rc::new(StubAdapter)];
        let config = test_config("# hand-written\npoll_interval_secs = 3600\n");

        let server =
            tokio::task::spawn_local(teiryod::run(listener, storage, adapters, config.clone()));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        client_handshake(&mut stream, CLIENT_COMMIT)
            .await
            .expect("handshake");
        let (mut sink, mut source) = framed(stream).split();

        // What the file says, plus the bounds a client needs to stay inside.
        send_request(&mut sink, &Request::GetConfig).await;
        let initial = match recv_response(&mut source).await {
            Response::Config(state) => state,
            other => panic!("expected Config, got {other:?}"),
        };
        assert_eq!(initial.path, config.to_string_lossy());
        assert_eq!(initial.effective.poll_interval_secs, Some(3600));
        assert_eq!(
            initial.effective.default_poll_interval_secs,
            teiryod::config::DEFAULT_POLL_INTERVAL.as_secs() as u32
        );
        assert_eq!(initial.effective.min_poll_interval_secs, 10);
        assert_eq!(initial.error, None);
        // A compiled-in provider gets a row even with nothing in the file, or
        // there would be no way to configure it from a client.
        let stub = &initial.effective.providers[0];
        assert_eq!(stub.provider, "stub");
        assert!(stub.enabled);
        assert_eq!(stub.poll_interval_secs, None);
        assert_eq!(stub.effective_poll_interval_secs, 3600);

        // A change reaches the reply, the file, and the scheduler alike.
        send_request(
            &mut sink,
            &Request::SetConfig(ConfigEdit::GlobalPollInterval(Some(30))),
        )
        .await;
        let applied = match recv_response(&mut source).await {
            Response::Config(state) => state,
            other => panic!("expected Config, got {other:?}"),
        };
        assert_eq!(applied.effective.poll_interval_secs, Some(30));
        assert!(applied.generation > initial.generation);
        let on_disk = std::fs::read_to_string(&config).unwrap();
        assert!(on_disk.contains("poll_interval_secs = 30"), "{on_disk}");
        assert!(
            on_disk.contains("# hand-written"),
            "comment lost: {on_disk}"
        );
        send_request(
            &mut sink,
            &Request::Status {
                provider: None,
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Status(statuses) => {
                assert_eq!(statuses[0].configured_interval_secs, 30);
                assert_eq!(polling_secs(&statuses[0].schedule), Some(30));
            }
            other => panic!("expected Status, got {other:?}"),
        }

        // Below the floor is refused, and refusing must not touch the file.
        let before = std::fs::read_to_string(&config).unwrap();
        send_request(
            &mut sink,
            &Request::SetConfig(ConfigEdit::GlobalPollInterval(Some(5))),
        )
        .await;
        match recv_response(&mut source).await {
            Response::Err(ErrorKind::BadRequest, message) => {
                assert!(message.contains("at least 10"), "{message}");
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
        assert_eq!(std::fs::read_to_string(&config).unwrap(), before);

        // Disabling parks the provider: the reported cadence goes to zero, and
        // a manual poll says why rather than silently queueing.
        send_request(
            &mut sink,
            &Request::SetConfig(ConfigEdit::ProviderEnabled {
                provider: "stub".into(),
                enabled: false,
            }),
        )
        .await;
        let disabled = match recv_response(&mut source).await {
            Response::Config(state) => state,
            other => panic!("expected Config, got {other:?}"),
        };
        assert!(!disabled.effective.providers[0].enabled);
        send_request(
            &mut sink,
            &Request::Status {
                provider: None,
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Status(statuses) => {
                assert_eq!(statuses[0].schedule, PollSchedule::Disabled);
            }
            other => panic!("expected Status, got {other:?}"),
        }
        send_request(
            &mut sink,
            &Request::PollNow {
                provider: "stub".into(),
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Err(ErrorKind::BadRequest, message) => {
                assert!(message.contains("disabled"), "{message}");
            }
            other => panic!("expected a rejection, got {other:?}"),
        }

        // The whole hot-reload contract: someone edits the file badly, the
        // daemon wakes the long-poll to say so, and what is running does not
        // change.
        let running = disabled.effective.clone();
        let mut since = PollId::zero();
        std::fs::write(&config, "poll_interval_secs = -1\n").unwrap();
        let rejected = await_config(&mut sink, &mut source, &mut since, disabled.generation).await;
        assert!(rejected.error.is_some(), "a bad file must be reported");
        assert_eq!(
            rejected.effective, running,
            "a rejected file must not change what is running"
        );

        // And a good edit from outside takes effect.
        std::fs::write(&config, "poll_interval_secs = 45\n").unwrap();
        let reloaded = await_config(&mut sink, &mut source, &mut since, rejected.generation).await;
        assert_eq!(reloaded.error, None);
        assert_eq!(reloaded.effective.poll_interval_secs, Some(45));
        // Re-enabled, because the new file drops the disable.
        assert!(reloaded.effective.providers[0].enabled);

        send_request(&mut sink, &Request::Shutdown).await;
        assert!(matches!(recv_response(&mut source).await, Response::Ack));
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("server stopped")
            .expect("join");

        std::fs::remove_file(&socket).ok();
        std::fs::remove_dir_all(config.parent().unwrap()).ok();
    });
}

#[test]
fn version_mismatch_is_rejected_with_0x01_and_the_daemon_version() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let socket = test_socket_path();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let adapters: Vec<Rc<dyn ProviderAdapter>> = vec![];
        let _server =
            tokio::task::spawn_local(teiryod::run(listener, storage, adapters, test_config("")));

        // A future client sends a commit after its hello; a v8 client sends
        // the six bytes alone. Both are rejected the same way, in the layout
        // a v8 client reads, without the daemon waiting for a commit.
        for (version, commit) in [(999u16, Some(CLIENT_COMMIT)), (8, None)] {
            let mut stream = UnixStream::connect(&socket).await.unwrap();
            let mut hello = Vec::with_capacity(6);
            hello.extend_from_slice(&PROTOCOL_MAGIC);
            hello.extend_from_slice(&version.to_le_bytes());
            if let Some(commit) = commit {
                hello.extend_from_slice(&teiryo_core::protocol::handshake::encode_commit(commit));
            }
            stream.write_all(&hello).await.unwrap();
            let mut reply = [0u8; 3];
            stream.read_exact(&mut reply).await.unwrap();
            assert_eq!(reply[0], 0x01, "v{version}");
            // Since v8 the reject names the daemon's own version.
            assert_eq!(
                u16::from_le_bytes([reply[1], reply[2]]),
                PROTOCOL_VERSION,
                "v{version}"
            );
            // Daemon closes the connection after rejecting, sending nothing
            // more. Where it left the commit unread, Linux reports that close
            // as a reset rather than an end of stream; the reply above was
            // already delivered either way.
            let mut rest = Vec::new();
            match stream.read_to_end(&mut rest).await {
                Ok(n) => assert_eq!(n, 0, "v{version}"),
                Err(e) => assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset,
                    "v{version}: {e}"
                ),
            }
            assert!(rest.is_empty(), "v{version}: {rest:?}");
        }

        std::fs::remove_file(&socket).ok();
    });
}

/// An adapter whose window restarts *silently* on its second poll: usage
/// collapses from 40% to nothing while `reset_at` stays exactly where it was.
/// This is the shape `reset_at` arithmetic cannot see.
struct SilentAdapter {
    polls: std::sync::atomic::AtomicU32,
    /// Fixed so both polls publish the same instant, which is the point.
    reset_at: chrono::DateTime<chrono::Utc>,
}

#[async_trait]
impl Authenticator for SilentAdapter {
    async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
        Ok(vec![stub_account()])
    }
    async fn credential_for(&self, _account: &Account) -> Result<Credential, AuthError> {
        Ok(Credential::ApiKey(SecretString::from("stub-key")))
    }
}

#[async_trait]
impl Prober for SilentAdapter {
    async fn probe(
        &self,
        _account: &Account,
        _cred: &Credential,
    ) -> Result<RawResponse, ProbeError> {
        Ok(RawResponse {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
            fetched_at: chrono::Utc::now(),
        })
    }
}

impl QuotaParser for SilentAdapter {
    fn parse(&self, _raw: &RawResponse) -> Result<Vec<QuotaWindow>, ParseError> {
        let nth = self
            .polls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut window = stub_window();
        window.used = if nth == 0 { 40.0 } else { 0.0 };
        window.reset_at = Some(self.reset_at);
        Ok(vec![window])
    }
}

impl WindowPresenter for SilentAdapter {
    fn render_hint(&self, _window: &QuotaWindow) -> RenderHint {
        RenderHint {
            style: BarStyle::Percent,
            warn_threshold: 0.8,
            critical_threshold: 0.95,
            note: None,
        }
    }
}

impl ProviderAdapter for SilentAdapter {
    fn id(&self) -> String {
        "stub".into()
    }
}

/// A restart the provider never announced reaches the client as the bracket it
/// was observed in — the one route by which a dashboard can learn about a
/// reset older than the handful of hours of series it fetches.
#[test]
fn a_silent_restart_reaches_the_client_as_an_observed_start() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let socket = test_socket_path();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let reset_at = chrono::Utc::now() + chrono::Duration::hours(2);
        let adapters: Vec<Rc<dyn ProviderAdapter>> = vec![Rc::new(SilentAdapter {
            polls: std::sync::atomic::AtomicU32::new(0),
            reset_at,
        })];
        let config = test_config("poll_interval_secs = 3600\n");
        let server =
            tokio::task::spawn_local(teiryod::run(listener, storage, adapters, config.clone()));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        client_handshake(&mut stream, CLIENT_COMMIT)
            .await
            .expect("handshake");
        let (mut sink, mut source) = framed(stream).split();

        send_request(
            &mut sink,
            &Request::AwaitUpdate {
                since: PollId::zero(),
                config_gen: u64::MAX,
                timeout_ms: 5_000,
            },
        )
        .await;
        let first = match recv_response(&mut source).await {
            Response::Update(event) => event,
            other => panic!("expected startup Update, got {other:?}"),
        };

        // Spaced off the startup poll for the ULID reason noted above.
        tokio::time::sleep(Duration::from_millis(5)).await;
        send_request(
            &mut sink,
            &Request::PollNow {
                provider: "stub".into(),
                account: None,
            },
        )
        .await;
        assert!(matches!(
            recv_response(&mut source).await,
            Response::PollAccepted { .. }
        ));
        send_request(
            &mut sink,
            &Request::AwaitUpdate {
                since: first.id,
                config_gen: u64::MAX,
                timeout_ms: 5_000,
            },
        )
        .await;
        let second = match recv_response(&mut source).await {
            Response::Update(event) => event,
            other => panic!("expected manual Update, got {other:?}"),
        };

        send_request(
            &mut sink,
            &Request::Status {
                provider: None,
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Status(statuses) => {
                let view = &statuses[0].windows[0];
                let start = view.observed_start.expect("a restart was observed");
                // Bracketed by the two polls that straddled it, and estimated
                // between them — never at either end.
                assert_eq!(start.not_before, first.ts);
                assert_eq!(start.not_after, second.ts);
                assert!(start.estimate() > first.ts && start.estimate() < second.ts);
                assert_eq!(start.uncertainty(), second.ts - first.ts);
                // `reset_at` never moved, so nothing else could have said it.
                assert_eq!(view.window.reset_at, Some(reset_at));
            }
            other => panic!("expected Status, got {other:?}"),
        }

        send_request(&mut sink, &Request::Shutdown).await;
        assert!(matches!(recv_response(&mut source).await, Response::Ack));
        let _ = server.await;
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_file(&config);
    });
}

/// An adapter whose window rolls over *early* on its second poll: the first
/// reading's reset is two hours out, and the next one replaces it anyway.
struct RollingAdapter {
    /// Atomic rather than a `Cell`: the adapter traits are `Sync`.
    polls: std::sync::atomic::AtomicU32,
}

#[async_trait]
impl Authenticator for RollingAdapter {
    async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
        Ok(vec![stub_account()])
    }
    async fn credential_for(&self, _account: &Account) -> Result<Credential, AuthError> {
        Ok(Credential::ApiKey(SecretString::from("stub-key")))
    }
}

#[async_trait]
impl Prober for RollingAdapter {
    async fn probe(
        &self,
        _account: &Account,
        _cred: &Credential,
    ) -> Result<RawResponse, ProbeError> {
        Ok(RawResponse {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
            fetched_at: chrono::Utc::now(),
        })
    }
}

impl QuotaParser for RollingAdapter {
    fn parse(&self, _raw: &RawResponse) -> Result<Vec<QuotaWindow>, ParseError> {
        let nth = self
            .polls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let now = chrono::Utc::now();
        let mut window = stub_window();
        if nth == 0 {
            window.used = 88.0;
            window.reset_at = Some(now + chrono::Duration::hours(2));
        } else {
            window.used = 1.0;
            window.reset_at = Some(now + chrono::Duration::hours(7));
        }
        Ok(vec![window])
    }
}

impl WindowPresenter for RollingAdapter {
    fn render_hint(&self, _window: &QuotaWindow) -> RenderHint {
        RenderHint {
            style: BarStyle::Percent,
            warn_threshold: 0.8,
            critical_threshold: 0.95,
            note: None,
        }
    }
}

impl ProviderAdapter for RollingAdapter {
    fn id(&self) -> String {
        "stub".into()
    }
}

/// A window that resets before the provider said it would is recorded, and
/// reaches the client on the same history page as the series it annotates.
#[test]
fn an_early_rollover_reaches_the_client_with_its_history() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let socket = test_socket_path();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let adapters: Vec<Rc<dyn ProviderAdapter>> = vec![Rc::new(RollingAdapter {
            polls: std::sync::atomic::AtomicU32::new(0),
        })];
        let config = test_config("poll_interval_secs = 3600\n");
        let server =
            tokio::task::spawn_local(teiryod::run(listener, storage, adapters, config.clone()));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        client_handshake(&mut stream, CLIENT_COMMIT)
            .await
            .expect("handshake");
        let (mut sink, mut source) = framed(stream).split();

        // Poll 1 — the startup poll, which has nothing to compare against.
        send_request(
            &mut sink,
            &Request::AwaitUpdate {
                since: PollId::zero(),
                config_gen: u64::MAX,
                timeout_ms: 5_000,
            },
        )
        .await;
        let first = match recv_response(&mut source).await {
            Response::Update(event) => event,
            other => panic!("expected startup Update, got {other:?}"),
        };

        // Poll 2 — the reset moves while the old one was still two hours out.
        //
        // Spaced off the startup poll for the ULID reason noted above.
        tokio::time::sleep(Duration::from_millis(5)).await;
        send_request(
            &mut sink,
            &Request::PollNow {
                provider: "stub".into(),
                account: None,
            },
        )
        .await;
        assert!(matches!(
            recv_response(&mut source).await,
            Response::PollAccepted { .. }
        ));
        send_request(
            &mut sink,
            &Request::AwaitUpdate {
                since: first.id,
                config_gen: u64::MAX,
                timeout_ms: 5_000,
            },
        )
        .await;
        let second = match recv_response(&mut source).await {
            Response::Update(event) => event,
            other => panic!("expected manual Update, got {other:?}"),
        };

        send_request(
            &mut sink,
            &Request::History {
                account: stub_account().id,
                window: Some(WindowId::from("session")),
                since: chrono::Utc::now() - chrono::Duration::hours(1),
                until: None,
                max_points: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::History(page) => {
                assert!(page.snapshots.len() >= 2, "both readings are stored");
                assert_eq!(page.rollovers.len(), 1, "one boundary, on one page");
                let rollover = &page.rollovers[0];
                assert_eq!(rollover.kind, teiryo_core::RolloverKind::Early);
                assert!(rollover.kind.is_surprise() && rollover.kind.is_boundary());
                assert_eq!(rollover.window, WindowId::from("session"));
                assert_eq!(rollover.account, stub_account().id);
                // Attributed to the poll that revealed it, with both readings.
                assert_eq!(rollover.poll, second.id);
                assert_eq!(rollover.prev_used, 88.0);
                assert_eq!(rollover.new_used, 1.0);
                assert!(rollover.new_reset_at > rollover.prev_reset_at);
                // Bracketed by the two polls that straddled it, not stamped
                // with the instant we happened to notice. Compared in whole
                // milliseconds: that is the resolution the column stores.
                assert_eq!(
                    rollover.prev_observed_at.map(|t| t.timestamp_millis()),
                    Some(first.ts.timestamp_millis()),
                );
            }
            other => panic!("expected History, got {other:?}"),
        }

        // But the live row carries no observed start: this reset moved
        // `reset_at`, so `reset_at - span` is the provider's own statement of
        // where the new window began, and it is both correct and more precise
        // than the bracket. Anchoring on it would only add error.
        send_request(
            &mut sink,
            &Request::Status {
                provider: None,
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Status(statuses) => {
                assert_eq!(statuses[0].windows[0].observed_start, None);
            }
            other => panic!("expected Status, got {other:?}"),
        }

        // A window the rollover does not belong to must not inherit it.
        send_request(
            &mut sink,
            &Request::History {
                account: stub_account().id,
                window: Some(WindowId::from("nope")),
                since: chrono::Utc::now() - chrono::Duration::hours(1),
                until: None,
                max_points: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::History(page) => assert!(page.rollovers.is_empty()),
            other => panic!("expected History, got {other:?}"),
        }

        send_request(&mut sink, &Request::Shutdown).await;
        let _ = recv_response(&mut source).await;
        let _ = server.await;
        std::fs::remove_file(&socket).ok();
        std::fs::remove_dir_all(config.parent().unwrap()).ok();
    });
}

/// The cadence of a polling schedule; `None` for any other state.
fn polling_secs(schedule: &PollSchedule) -> Option<u32> {
    match schedule {
        PollSchedule::Polling { interval_secs, .. } => Some(*interval_secs),
        _ => None,
    }
}

/// An adapter whose local credential cannot be resolved — the shape of a
/// Claude Code access token that expired while nobody was using it. The probe
/// counts its calls so the test can assert it was never reached.
struct StaleCredentialAdapter {
    probes: std::sync::atomic::AtomicU32,
}

#[async_trait]
impl Authenticator for StaleCredentialAdapter {
    async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
        Ok(vec![stub_account()])
    }
    async fn credential_for(&self, _account: &Account) -> Result<Credential, AuthError> {
        Err(AuthError::Expired("token is past its expiry".into()))
    }
}

#[async_trait]
impl Prober for StaleCredentialAdapter {
    async fn probe(
        &self,
        _account: &Account,
        _cred: &Credential,
    ) -> Result<RawResponse, ProbeError> {
        self.probes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(RawResponse {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
            fetched_at: chrono::Utc::now(),
        })
    }
}

impl QuotaParser for StaleCredentialAdapter {
    fn parse(&self, _raw: &RawResponse) -> Result<Vec<QuotaWindow>, ParseError> {
        Ok(vec![stub_window()])
    }
}

impl WindowPresenter for StaleCredentialAdapter {
    fn render_hint(&self, _window: &QuotaWindow) -> RenderHint {
        RenderHint {
            style: BarStyle::Percent,
            warn_threshold: 0.8,
            critical_threshold: 0.95,
            note: None,
        }
    }
}

impl ProviderAdapter for StaleCredentialAdapter {
    fn id(&self) -> String {
        "stub".into()
    }
}

/// A credential that cannot resolve pauses the account instead of polling it.
///
/// The whole daemon path rather than the scheduler's arithmetic alone: the
/// failure reaches the client as an `AuthError` still carrying the adapter's
/// own remedy, and the schedule published beside it is `Paused` with that
/// same reason. That is what this pins — the account once advertised a live
/// cadence and kept polling on it for as long as the token stayed expired, and
/// later reported a bare `0` a client could not tell from a disabled provider.
///
/// The probe counter is a standing guard, not a regression test: resolving the
/// credential has always gated the probe, and no rearrangement of this path may
/// quietly put a request on the wire ahead of it.
#[test]
fn an_unusable_credential_is_reported_as_a_pause_with_its_reason() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let socket = test_socket_path();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let adapter = Rc::new(StaleCredentialAdapter {
            probes: std::sync::atomic::AtomicU32::new(0),
        });
        let adapters: Vec<Rc<dyn ProviderAdapter>> = vec![adapter.clone()];
        // The floor `MIN_POLL_INTERVAL_SECS` allows, so the cadence this
        // account would otherwise advertise is as far from `0` as the config
        // permits.
        let config = test_config("poll_interval_secs = 10\n");
        let server =
            tokio::task::spawn_local(teiryod::run(listener, storage, adapters, config.clone()));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        client_handshake(&mut stream, CLIENT_COMMIT)
            .await
            .expect("handshake");
        let (mut sink, mut source) = framed(stream).split();

        send_request(
            &mut sink,
            &Request::AwaitUpdate {
                since: PollId::zero(),
                config_gen: u64::MAX,
                timeout_ms: 5_000,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Update(event) => match event.outcome {
                PollOutcome::AuthError(msg) => assert!(
                    msg.contains("past its expiry"),
                    "the adapter's own remedy was lost: {msg}"
                ),
                other => panic!("expected AuthError, got {other:?}"),
            },
            other => panic!("expected startup Update, got {other:?}"),
        }

        // Enough for the task to settle past its startup poll and publish
        // what it decided. Not enough for a second poll either way — the
        // cadence floor is 10 s — so this pins the published cadence, not the
        // absence of polling, which the unit tests own.
        tokio::time::sleep(Duration::from_millis(150)).await;

        send_request(
            &mut sink,
            &Request::Status {
                provider: None,
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Status(statuses) => {
                let status = &statuses[0];
                let PollSchedule::Paused {
                    reason,
                    next_recheck_at,
                } = &status.schedule
                else {
                    panic!("a paused account did not say so: {:?}", status.schedule);
                };
                assert!(
                    reason.contains("past its expiry"),
                    "the pause lost the adapter's remedy: {reason}"
                );
                assert!(next_recheck_at.is_some(), "no re-check scheduled");
                assert!(
                    matches!(
                        status.last_poll.as_ref().map(|e| &e.outcome),
                        Some(PollOutcome::AuthError(_))
                    ),
                    "the failure did not reach the client"
                );
                assert!(status.last_success.is_none(), "nothing ever succeeded here");
            }
            other => panic!("expected Status, got {other:?}"),
        }

        assert_eq!(
            adapter.probes.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "an unusable credential still cost the provider a request"
        );

        send_request(&mut sink, &Request::Shutdown).await;
        let _ = recv_response(&mut source).await;
        let _ = server.await;
        std::fs::remove_file(&socket).ok();
        std::fs::remove_dir_all(config.parent().unwrap()).ok();
    });
}

/// An adapter with no local login: discovery fails, as Claude's did on macOS
/// before it read the Keychain.
struct NoLoginAdapter;

#[async_trait]
impl Authenticator for NoLoginAdapter {
    async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
        Err(AuthError::NotLoggedIn(
            "no login found; log in first".into(),
        ))
    }
    async fn credential_for(&self, _account: &Account) -> Result<Credential, AuthError> {
        unreachable!("an account that was never discovered is never polled")
    }
}

#[async_trait]
impl Prober for NoLoginAdapter {
    async fn probe(
        &self,
        _account: &Account,
        _cred: &Credential,
    ) -> Result<RawResponse, ProbeError> {
        unreachable!("an account that was never discovered is never probed")
    }
}

impl QuotaParser for NoLoginAdapter {
    fn parse(&self, _raw: &RawResponse) -> Result<Vec<QuotaWindow>, ParseError> {
        unreachable!("nothing is ever probed")
    }
}

impl WindowPresenter for NoLoginAdapter {
    fn render_hint(&self, _window: &QuotaWindow) -> RenderHint {
        RenderHint {
            style: BarStyle::Percent,
            warn_threshold: 0.8,
            critical_threshold: 0.95,
            note: None,
        }
    }
}

impl ProviderAdapter for NoLoginAdapter {
    fn id(&self) -> String {
        "nologin".into()
    }
}

/// A provider whose discovery failed has no accounts, so `Status` cannot say
/// anything about it; `Providers` still lists it, with the adapter's own
/// reason, beside the providers that did come up.
#[test]
fn a_failed_discovery_is_reported_on_providers() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let socket = test_socket_path();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let adapters: Vec<Rc<dyn ProviderAdapter>> =
            vec![Rc::new(NoLoginAdapter), Rc::new(StubAdapter)];
        let config = test_config("poll_interval_secs = 3600\n");
        let server =
            tokio::task::spawn_local(teiryod::run(listener, storage, adapters, config.clone()));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        client_handshake(&mut stream, CLIENT_COMMIT)
            .await
            .expect("handshake");
        let (mut sink, mut source) = framed(stream).split();

        send_request(
            &mut sink,
            &Request::Status {
                provider: None,
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Status(statuses) => {
                assert_eq!(statuses.len(), 1);
                assert_eq!(statuses[0].account.provider, "stub");
            }
            other => panic!("expected Status, got {other:?}"),
        }

        send_request(&mut sink, &Request::Providers).await;
        match recv_response(&mut source).await {
            Response::Providers(health) => {
                assert_eq!(health.len(), 2, "{health:?}");
                let failed = health.iter().find(|p| p.provider == "nologin").unwrap();
                assert!(failed.accounts.is_empty());
                let error = failed.discovery_error.as_deref().expect("a reason");
                assert!(error.contains("log in first"), "{error}");
                let ok = health.iter().find(|p| p.provider == "stub").unwrap();
                assert_eq!(ok.discovery_error, None);
                assert_eq!(ok.accounts.len(), 1);
            }
            other => panic!("expected Providers, got {other:?}"),
        }

        send_request(&mut sink, &Request::Shutdown).await;
        assert!(matches!(recv_response(&mut source).await, Response::Ack));
        let _ = server.await;
        std::fs::remove_file(&socket).ok();
        std::fs::remove_dir_all(config.parent().unwrap()).ok();
    });
}

/// An adapter whose user logs in after the daemon started: discovery fails
/// until `logins_after` attempts have been made, then finds the stub account.
/// Everything past discovery behaves like [`StubAdapter`].
struct LateLoginAdapter {
    discoveries: std::sync::atomic::AtomicU32,
    logins_after: u32,
}

#[async_trait]
impl Authenticator for LateLoginAdapter {
    async fn discover_accounts(&self) -> Result<Vec<Account>, AuthError> {
        let attempt = self
            .discoveries
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if attempt < self.logins_after {
            Err(AuthError::NotLoggedIn("no login yet; log in first".into()))
        } else {
            Ok(vec![stub_account()])
        }
    }
    async fn credential_for(&self, account: &Account) -> Result<Credential, AuthError> {
        StubAdapter.credential_for(account).await
    }
}

#[async_trait]
impl Prober for LateLoginAdapter {
    async fn probe(&self, account: &Account, cred: &Credential) -> Result<RawResponse, ProbeError> {
        StubAdapter.probe(account, cred).await
    }
}

impl QuotaParser for LateLoginAdapter {
    fn parse(&self, raw: &RawResponse) -> Result<Vec<QuotaWindow>, ParseError> {
        StubAdapter.parse(raw)
    }
}

impl WindowPresenter for LateLoginAdapter {
    fn render_hint(&self, window: &QuotaWindow) -> RenderHint {
        StubAdapter.render_hint(window)
    }
}

impl ProviderAdapter for LateLoginAdapter {
    fn id(&self) -> String {
        StubAdapter.id()
    }
}

/// Logging in after the daemon started produces a polled account without a
/// restart: a provider with no accounts re-runs discovery on the credential
/// re-check's cadence, and once it finds the account, starts it exactly as
/// startup would have — a startup poll, a cadence, and no stale error.
///
/// Takes about one re-check interval (10 s, the config floor) of real time.
#[test]
fn a_login_after_startup_is_discovered_and_polled() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, async {
        let socket = test_socket_path();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let storage = Storage::open_in_memory().unwrap();
        let adapter = Rc::new(LateLoginAdapter {
            discoveries: std::sync::atomic::AtomicU32::new(0),
            logins_after: 1,
        });
        let adapters: Vec<Rc<dyn ProviderAdapter>> = vec![adapter.clone()];
        let config = test_config("poll_interval_secs = 10\n");
        let server =
            tokio::task::spawn_local(teiryod::run(listener, storage, adapters, config.clone()));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        client_handshake(&mut stream, CLIENT_COMMIT)
            .await
            .expect("handshake");
        let (mut sink, mut source) = framed(stream).split();

        // Before the login: no account, and the reason is on the wire.
        send_request(&mut sink, &Request::Providers).await;
        match recv_response(&mut source).await {
            Response::Providers(health) => {
                assert_eq!(health.len(), 1, "{health:?}");
                assert!(health[0].accounts.is_empty());
                let error = health[0].discovery_error.as_deref().expect("a reason");
                assert!(error.contains("log in first"), "{error}");
            }
            other => panic!("expected Providers, got {other:?}"),
        }

        // The re-discovery finds the account and its poll task's first poll
        // arrives. The bound covers the jittered 10 s re-check with room.
        send_request(
            &mut sink,
            &Request::AwaitUpdate {
                since: PollId::zero(),
                config_gen: u64::MAX,
                timeout_ms: 20_000,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Update(event) => {
                assert_eq!(event.account, stub_account().id);
                assert_eq!(event.trigger, PollTrigger::Startup);
                assert!(matches!(event.outcome, PollOutcome::Success { .. }));
            }
            other => panic!("expected the late account's first poll, got {other:?}"),
        }

        send_request(
            &mut sink,
            &Request::Status {
                provider: None,
                account: None,
            },
        )
        .await;
        match recv_response(&mut source).await {
            Response::Status(statuses) => {
                assert_eq!(statuses.len(), 1);
                assert_eq!(statuses[0].account, stub_account());
                assert_eq!(statuses[0].windows.len(), 1);
                assert_eq!(polling_secs(&statuses[0].schedule), Some(10));
            }
            other => panic!("expected Status, got {other:?}"),
        }

        send_request(&mut sink, &Request::Providers).await;
        match recv_response(&mut source).await {
            Response::Providers(health) => {
                assert_eq!(health.len(), 1, "{health:?}");
                assert_eq!(
                    health[0].discovery_error, None,
                    "a stale reason outlived the login"
                );
                assert_eq!(health[0].accounts.len(), 1);
            }
            other => panic!("expected Providers, got {other:?}"),
        }

        // Found on the second discovery. More follow, but not within the time
        // this takes, and finding the same account again starts nothing.
        assert_eq!(
            adapter
                .discoveries
                .load(std::sync::atomic::Ordering::Relaxed),
            2
        );

        send_request(&mut sink, &Request::Shutdown).await;
        assert!(matches!(recv_response(&mut source).await, Response::Ack));
        let _ = server.await;
        std::fs::remove_file(&socket).ok();
        std::fs::remove_dir_all(config.parent().unwrap()).ok();
    });
}
