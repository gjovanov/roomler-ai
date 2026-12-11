//! Roomler patch (#4945): the cells of a local candidate's reader,
//! `AgentInternal::recv_loop`.
//!
//! On Windows an unconnected UDP socket reports an ICMP port-unreachable that
//! an EARLIER datagram drew as WSAECONNRESET (10054) on its NEXT receive, and a
//! datagram larger than the buffer as WSAEMSGSIZE (10040). Upstream's reader
//! ended on the first receive error of any kind, and nothing logged it: the
//! candidate stayed advertised and paired, still sending, with nothing reading
//! it again.
//!
//! The cells on every platform drive the reader with a stand-in conn that
//! returns what each cell names. The Windows cell draws the port-unreachable
//! from a real socket on loopback.
//!
//! What a reader says at WARN goes through `reader_warns`, which in this build
//! also keeps each line in [`SAID`]; each cell reads the lines that name its
//! own candidate. The cells install no logger: the suite runs in one process,
//! and `test_udp_mux` installs the process's one global logger.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex as StdMutex;

use tokio::time::timeout;

use super::*;
use crate::candidate::candidate_host::CandidateHostConfig;
use crate::candidate::candidate_relay::CandidateRelayConfig;
use crate::candidate::candidate_server_reflexive::CandidateServerReflexiveConfig;

type Cand = Arc<dyn Candidate + Send + Sync>;

/// What the stand-in's next receive returns.
enum Next {
    Fail(util::Error),
    Data(Vec<u8>, SocketAddr),
    /// The close of a candidate as `CandidateBase::close` makes it: the closed
    /// channel's sender goes first, and then the conn fails the receive.
    CloseThenFail(broadcast::Sender<()>, util::Error),
    /// The same error on every receive from here on, each after a yield.
    FailForever(io::ErrorKind),
}

/// A conn that returns its script, one step a receive, and then waits forever.
struct StandIn {
    local: SocketAddr,
    script: StdMutex<VecDeque<Next>>,
    receives: AtomicUsize,
}

impl StandIn {
    fn new(local: SocketAddr, script: Vec<Next>) -> Arc<Self> {
        Arc::new(Self {
            local,
            script: StdMutex::new(script.into()),
            receives: AtomicUsize::new(0),
        })
    }

    fn receives(&self) -> usize {
        self.receives.load(Ordering::SeqCst)
    }

    /// The steps no receive has taken yet.
    fn left(&self) -> usize {
        self.script.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl util::Conn for StandIn {
    async fn connect(&self, _addr: SocketAddr) -> std::result::Result<(), util::Error> {
        Ok(())
    }

    async fn recv(&self, _buf: &mut [u8]) -> std::result::Result<usize, util::Error> {
        Err(io::Error::from(io::ErrorKind::Unsupported).into())
    }

    async fn recv_from(
        &self,
        buf: &mut [u8],
    ) -> std::result::Result<(usize, SocketAddr), util::Error> {
        self.receives.fetch_add(1, Ordering::SeqCst);
        let next = {
            let mut script = self.script.lock().unwrap();
            match script.front() {
                Some(Next::FailForever(kind)) => Some(Next::FailForever(*kind)),
                _ => script.pop_front(),
            }
        };
        match next {
            Some(Next::Fail(err)) => Err(err),
            Some(Next::Data(data, from)) => {
                buf[..data.len()].copy_from_slice(&data);
                Ok((data.len(), from))
            }
            Some(Next::CloseThenFail(closed_tx, err)) => {
                drop(closed_tx);
                Err(err)
            }
            Some(Next::FailForever(kind)) => {
                tokio::task::yield_now().await;
                Err(io::Error::from(kind).into())
            }
            None => std::future::pending().await,
        }
    }

    async fn send(&self, buf: &[u8]) -> std::result::Result<usize, util::Error> {
        Ok(buf.len())
    }

    async fn send_to(
        &self,
        buf: &[u8],
        _target: SocketAddr,
    ) -> std::result::Result<usize, util::Error> {
        Ok(buf.len())
    }

    fn local_addr(&self) -> std::result::Result<SocketAddr, util::Error> {
        Ok(self.local)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        None
    }

    async fn close(&self) -> std::result::Result<(), util::Error> {
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// Every line a reader said at WARN in this process, every cell's together.
static SAID: StdMutex<Vec<String>> = StdMutex::new(Vec::new());

/// `reader_warns` keeps each line it logs here, in the test build.
pub(super) fn heard(line: String) {
    SAID.lock().unwrap().push(line);
}

/// The warnings that name `at`, a candidate's `address:port`.
fn warnings_naming(at: &str) -> Vec<String> {
    SAID.lock()
        .unwrap()
        .iter()
        .filter(|line| line.contains(at))
        .cloned()
        .collect()
}

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

async fn agent() -> Agent {
    Agent::new(AgentConfig {
        // No socket on the multicast port: a test binds loopback only (#4500).
        multicast_dns_mode: MulticastDnsMode::Disabled,
        ..AgentConfig::default()
    })
    .await
    .unwrap()
}

fn candidate(typ: CandidateType, port: u16, conn: Arc<dyn util::Conn + Send + Sync>) -> Cand {
    let base_config = CandidateBaseConfig {
        network: "udp".to_owned(),
        address: "127.0.0.1".to_owned(),
        port,
        component: COMPONENT_RTP,
        conn: Some(conn),
        ..CandidateBaseConfig::default()
    };
    let made = match typ {
        CandidateType::Host => CandidateHostConfig {
            base_config,
            ..CandidateHostConfig::default()
        }
        .new_candidate_host(),
        CandidateType::ServerReflexive => CandidateServerReflexiveConfig {
            base_config,
            rel_addr: "0.0.0.0".to_owned(),
            rel_port: port,
        }
        .new_candidate_server_reflexive(),
        CandidateType::Relay => CandidateRelayConfig {
            base_config,
            rel_addr: "0.0.0.0".to_owned(),
            rel_port: port,
            relay_client: None,
        }
        .new_candidate_relay(),
        other => panic!("no cell makes a {other} candidate"),
    };
    Arc::new(made.unwrap())
}

/// A remote host candidate at `at`, so a datagram from there reaches the
/// agent's conn.
fn remote(at: SocketAddr) -> Cand {
    Arc::new(
        CandidateHostConfig {
            base_config: CandidateBaseConfig {
                network: "udp".to_owned(),
                address: at.ip().to_string(),
                port: at.port(),
                component: COMPONENT_RTP,
                ..CandidateBaseConfig::default()
            },
            ..CandidateHostConfig::default()
        }
        .new_candidate_host()
        .unwrap(),
    )
}

/// A candidate's reader, run as `start_candidate` runs it, with a closed
/// channel the cell holds.
struct Reader {
    closed_tx: Option<broadcast::Sender<()>>,
    task: tokio::task::JoinHandle<Result<()>>,
}

fn read(agent: &Agent, cand: &Cand, conn: Arc<StandIn>, closed: ClosedCh) -> Reader {
    let ai = Arc::clone(&agent.internal);
    let cand = Arc::clone(cand);
    let addr = cand.addr();
    let ClosedCh { tx, rx } = closed;
    let task = tokio::spawn(async move { ai.recv_loop(cand, rx, None, conn, addr).await });
    Reader {
        closed_tx: tx,
        task,
    }
}

struct ClosedCh {
    tx: Option<broadcast::Sender<()>>,
    rx: broadcast::Receiver<()>,
}

/// A closed channel whose sender the cell keeps.
fn closed_ch() -> ClosedCh {
    let (tx, rx) = broadcast::channel(1);
    ClosedCh { tx: Some(tx), rx }
}

/// The errors that report an earlier datagram, not the socket.
fn about_an_earlier_datagram() -> Vec<(&'static str, util::Error)> {
    vec![
        // Windows' WSAECONNRESET: an earlier datagram's ICMP port-unreachable.
        (
            "ConnectionReset",
            io::Error::from(io::ErrorKind::ConnectionReset).into(),
        ),
        (
            "ConnectionRefused",
            io::Error::from(io::ErrorKind::ConnectionRefused).into(),
        ),
        // Windows' WSAEMSGSIZE: a datagram larger than the buffer.
        ("10040", io::Error::from_raw_os_error(10040).into()),
    ]
}

/// The property (#4945): a host or server-reflexive reader reads on past an
/// error about an earlier datagram, says so once per candidate, and the
/// datagram after the error reaches the agent. A close then ends the reader
/// without a warning, also when the close itself fails the receive.
#[tokio::test]
async fn a_host_or_srflx_reader_reads_on_past_an_error_about_an_earlier_datagram() {
    let mut port = 47100;
    for typ in [CandidateType::Host, CandidateType::ServerReflexive] {
        for (named, _) in about_an_earlier_datagram() {
            port += 1;
            let at = format!("127.0.0.1:{port}");
            let agent = agent().await;
            let from = loopback(port + 1000);
            agent.internal.add_remote_candidate(&remote(from)).await;

            let mut closed = closed_ch();
            let closer = closed.tx.take().unwrap();
            let error = || {
                about_an_earlier_datagram()
                    .into_iter()
                    .find(|(n, _)| *n == named)
                    .unwrap()
                    .1
            };
            let conn = StandIn::new(
                loopback(port),
                vec![
                    Next::Fail(error()),
                    Next::Fail(error()),
                    Next::Data(b"after the error".to_vec(), from),
                    Next::Fail(error()),
                    Next::CloseThenFail(
                        closer,
                        io::Error::from(io::ErrorKind::ConnectionAborted).into(),
                    ),
                ],
            );
            let cand = candidate(typ, port, conn.clone());
            let reader = read(&agent, &cand, conn.clone(), closed);

            let mut buf = [0u8; 64];
            let n = timeout(
                Duration::from_secs(3),
                agent.internal.agent_conn.buffer.read(&mut buf, None),
            )
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{typ} reader, {named}: the datagram after the error never reached the agent"
                )
            })
            .unwrap();
            assert_eq!(&buf[..n], b"after the error", "{typ} reader, {named}");

            let end = timeout(Duration::from_secs(3), reader.task)
                .await
                .unwrap_or_else(|_| panic!("{typ} reader, {named}: the close did not end it"))
                .unwrap();
            assert_eq!(end, Err(Error::ErrClosed), "{typ} reader, {named}");
            assert_eq!(
                conn.receives(),
                5,
                "{typ} reader, {named}: every step was read"
            );

            let lines = warnings_naming(&at);
            assert_eq!(
                lines.len(),
                1,
                "{typ} reader, {named}: one line for three errors, none for the close: {lines:?}"
            );
            assert!(
                lines[0].contains(&typ.to_string()),
                "{typ} reader, {named}: {lines:?}"
            );
            agent.close().await.unwrap();
        }
    }
}

/// A relay candidate's conn is the TURN client's, not an OS socket of its
/// own: an error there reports the session, and a closed session reports one
/// on every receive. Its reader ends on the first, says so once, and reads
/// nothing after it.
#[tokio::test]
async fn a_relay_reader_ends_on_a_reset_with_one_warning() {
    let mut port = 47200;
    for (named, kind) in [
        ("ConnectionReset", io::ErrorKind::ConnectionReset),
        // turn's RelayConn reports its own closed session so.
        ("ConnectionAborted", io::ErrorKind::ConnectionAborted),
    ] {
        port += 1;
        let at = format!("127.0.0.1:{port}");
        let agent = agent().await;
        let from = loopback(port + 1000);
        agent.internal.add_remote_candidate(&remote(from)).await;
        let conn = StandIn::new(
            loopback(port),
            vec![
                Next::Fail(io::Error::from(kind).into()),
                Next::Data(b"after the error".to_vec(), from),
            ],
        );
        let cand = candidate(CandidateType::Relay, port, conn.clone());
        let reader = read(&agent, &cand, conn.clone(), closed_ch());

        let end = timeout(Duration::from_secs(3), reader.task)
            .await
            .unwrap_or_else(|_| panic!("relay reader, {named}: it read on past the error"))
            .unwrap();
        assert!(
            matches!(end, Err(Error::Other(_))),
            "relay reader, {named}: {end:?}"
        );
        assert_eq!(
            conn.left(),
            1,
            "relay reader, {named}: nothing read after the error"
        );
        drop(reader.closed_tx);

        let lines = warnings_naming(&at);
        assert_eq!(lines.len(), 1, "relay reader, {named}: one line: {lines:?}");
        assert!(
            lines[0].contains("relay"),
            "relay reader, {named}: {lines:?}"
        );
        let said = io::Error::from(kind).to_string();
        assert!(
            lines[0].contains(&said),
            "relay reader, {named}: the line names the error ({said}): {lines:?}"
        );
        agent.close().await.unwrap();
    }
}

/// Any other error is about the socket, or the conn, and no rule says it
/// passes: the reader ends there, with one warning naming the candidate's
/// type and the error, and reads nothing after it.
#[tokio::test]
async fn an_error_of_another_kind_ends_the_reader_with_one_warning() {
    let mut port = 47300;
    for (named, error) in [
        (
            "NotConnected",
            util::Error::from(io::Error::from(io::ErrorKind::NotConnected)),
        ),
        (
            "InvalidInput",
            util::Error::from(io::Error::from(io::ErrorKind::InvalidInput)),
        ),
        (
            "Other",
            util::Error::from(io::Error::other("the socket is gone")),
        ),
        // Not an OS error at all: a UDP mux's conn reports its closed buffer so.
        ("ErrBufferClosed", util::Error::ErrBufferClosed),
    ] {
        port += 1;
        let at = format!("127.0.0.1:{port}");
        let said = error.to_string();
        let agent = agent().await;
        let from = loopback(port + 1000);
        agent.internal.add_remote_candidate(&remote(from)).await;
        let conn = StandIn::new(
            loopback(port),
            vec![
                Next::Fail(error),
                Next::Data(b"after the error".to_vec(), from),
            ],
        );
        let cand = candidate(CandidateType::Host, port, conn.clone());
        let reader = read(&agent, &cand, conn.clone(), closed_ch());

        let end = timeout(Duration::from_secs(3), reader.task)
            .await
            .unwrap_or_else(|_| panic!("host reader, {named}: it read on past the error"))
            .unwrap();
        assert!(
            matches!(end, Err(Error::Other(_))),
            "host reader, {named}: {end:?}"
        );
        assert_eq!(
            conn.left(),
            1,
            "host reader, {named}: nothing read after the error"
        );
        drop(reader.closed_tx);

        let lines = warnings_naming(&at);
        assert_eq!(lines.len(), 1, "host reader, {named}: one line: {lines:?}");
        assert!(lines[0].contains("host"), "host reader, {named}: {lines:?}");
        assert!(
            lines[0].contains(&said),
            "host reader, {named}: the line names the error ({said}): {lines:?}"
        );
        agent.close().await.unwrap();
    }
}

/// No busy loop. An error that repeats at once, with no datagram between, is
/// read past at once only up to a burst; past it the reader waits 10 ms before
/// each read, so it neither spins a core nor ends.
#[tokio::test]
async fn an_error_that_repeats_at_once_does_not_spin_the_reader() {
    let port = 47401;
    let at = format!("127.0.0.1:{port}");
    let agent = agent().await;
    let conn = StandIn::new(
        loopback(port),
        vec![Next::FailForever(io::ErrorKind::ConnectionReset)],
    );
    let cand = candidate(CandidateType::Host, port, conn.clone());
    let reader = read(&agent, &cand, conn.clone(), closed_ch());

    tokio::time::sleep(Duration::from_millis(300)).await;
    let receives = conn.receives();
    assert!(
        !reader.task.is_finished(),
        "an error about an earlier datagram never ends a host reader (after {receives} receives)"
    );
    // 64 at once, then one a 10 ms wait: at most 94 in 300 ms, and fewer where
    // the timer is coarser. Spun, it is hundreds of thousands.
    assert!(
        (65..=120).contains(&receives),
        "the burst at once, then one read a wait: {receives} receives in 300 ms"
    );
    let lines = warnings_naming(&at);
    assert_eq!(
        lines.len(),
        2,
        "one line at the first error, one when the waits begin: {lines:?}"
    );

    drop(reader.closed_tx);
    let end = timeout(Duration::from_secs(3), reader.task)
        .await
        .expect("a close ends a waiting reader")
        .unwrap();
    assert_eq!(end, Err(Error::ErrClosed));
    assert_eq!(warnings_naming(&at).len(), 2, "the close says nothing");
    agent.close().await.unwrap();
}

#[cfg(windows)]
mod windows {
    use stun::agent::TransactionId;
    use stun::attributes::ATTR_USERNAME;
    use stun::fingerprint::FINGERPRINT;
    use stun::integrity::MessageIntegrity;
    use stun::message::{Message, BINDING_REQUEST, BINDING_SUCCESS};
    use stun::textattrs::Username;

    use super::*;
    use crate::control::AttrControlling;
    use crate::priority::PriorityAttr;

    /// The field case (#4945), on loopback. The candidate's own socket sends
    /// to ports nothing listens on, as the agent's checks did to ports a home
    /// router answered with port-unreachable. Windows reports each ICMP on
    /// the socket's NEXT receive as WSAECONNRESET (10054). The binding request
    /// that comes after must still be answered. Linux and macOS never report
    /// the ICMP on an unconnected socket, so the cell is Windows's. Model:
    /// `crates/tunnel-core/src/overlay/udp_recv.rs`,
    /// `a_receive_reads_on_past_port_unreachables`.
    #[tokio::test]
    async fn a_host_candidate_that_drew_a_port_unreachable_still_answers_a_binding_request() {
        let agent = agent().await;
        let sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let at = sock.local_addr().unwrap();
        let cand = candidate(CandidateType::Host, at.port(), sock.clone());
        agent.internal.add_candidate(&cand).await.unwrap();
        agent
            .internal
            .start_connectivity_checks(
                false,
                "browserufrag".to_owned(),
                "browserpasswordbrowserpassword".to_owned(),
            )
            .await
            .unwrap();

        for _ in 0..3 {
            let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let closed = gone.local_addr().unwrap();
            drop(gone);
            sock.send_to(b"to nobody", closed).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;

        let (ufrag, pwd) = agent.get_local_user_credentials().await;
        let browser = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut request = Message::new();
        request
            .build(&[
                Box::new(BINDING_REQUEST),
                Box::new(TransactionId::new()),
                Box::new(Username::new(
                    ATTR_USERNAME,
                    format!("{ufrag}:browserufrag"),
                )),
                Box::new(AttrControlling(1)),
                Box::new(PriorityAttr(cand.priority())),
                Box::new(MessageIntegrity::new_short_term_integrity(pwd)),
                Box::new(FINGERPRINT),
            ])
            .unwrap();
        browser.send_to(&request.raw, at).await.unwrap();

        let answered = timeout(Duration::from_secs(3), async {
            let mut buf = vec![0u8; 1500];
            loop {
                let (n, _) = browser.recv_from(&mut buf).await.unwrap();
                let mut m = Message::new();
                m.raw = buf[..n].to_vec();
                if m.decode().is_ok()
                    && m.typ == BINDING_SUCCESS
                    && m.transaction_id == request.transaction_id
                {
                    return;
                }
            }
        })
        .await;
        assert!(
            answered.is_ok(),
            "a port-unreachable must not end the host candidate's reader: the binding request went unanswered"
        );

        let lines = warnings_naming(&at.to_string());
        assert_eq!(lines.len(), 1, "one line, at the first error: {lines:?}");
        assert!(
            lines[0].contains("10054"),
            "the line names Windows' error: {lines:?}"
        );
        agent.close().await.unwrap();
    }
}
