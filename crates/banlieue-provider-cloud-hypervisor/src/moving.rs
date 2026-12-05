// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! A guest's move between two hosts of a zone, host side (ADR-0127 Stage 1).
//!
//! `banlieue-controller` drives a move through each machine's spec (`moveOut` on the source,
//! `moveIn` on the destination) and reads each host's progress from its status. This module is
//! what one host does about it:
//!
//! - [`out_step`] and [`in_step`] decide, from the spec, the last report and whether a run is
//!   alive, what the reconciler does this pass. They are pure.
//! - [`send_guest`] and [`receive_guest`] are the runs: background tasks that hold the per-move
//!   key, the link and the files for as long as the move streams.
//! - [`Listener`] is the host's one listener for moves (`[move] listen`), handing each accepted
//!   link to the move its SNI names, and only once that move's pinned handshake succeeded.
//! - [`Moves`] keeps the runs, by machine UID.
//!
//! The source's run: generate the key and publish its certificate; wait for the destination's
//! certificate and endpoint; pause, fsync and reflink the disk to a precopy clone, resume (the
//! guest is paused only for the clone); connect; send the clone; report `Precopied`; wait for
//! `cutover`; pause, fsync, send the delta (Decision 7), relay the VMM's `send-migration` over
//! the link; stop the VMM; report `Sent`. Any failure before the VMM state is sent resumes the
//! guest and reports `Failed` (Decision 12).
//!
//! The destination's run (after the reconciler laid out the host side and started an empty
//! VMM): generate the key, publish certificate and endpoint (`Listening`); wait for the source's
//! certificate; accept its link; receive the precopy and the delta into the empty disk; relay the
//! stream into the VMM's `receive-migration`; report `Received`, the guest paused until
//! `commit` (Decision 5).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use banlieue_api::infrastructure::{
    ChMoveIn, ChMoveInPhase, ChMoveInStatus, ChMoveOut, ChMoveOutPhase, ChMoveOutStatus,
};
use rustls::pki_types::ServerName;
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::{oneshot, watch};
use tokio_rustls::{LazyConfigAcceptor, TlsConnector};
use tracing::{info, warn};

use crate::move_link::{MoveKey, PEER_NAME, client_config, server_config};
use crate::move_stream::{
    End, TapMac, receive, receive_hello, receive_taps, send_delta, send_hello, send_precopy,
    send_taps,
};

/// How long a cutover may take, from the pause to the VMM state sent or received. The guest is
/// paused throughout, so a link that hangs must not hold it paused for ever; past this the
/// source resumes it and the move fails.
pub const CUTOVER_LIMIT: Duration = Duration::from_secs(30 * 60);
/// How long one TLS handshake on the listener may take.
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(10);
/// The source's first pause between attempts to connect, doubling to [`CONNECT_RETRY_MAX`].
const CONNECT_RETRY_FIRST: Duration = Duration::from_millis(250);
/// The longest pause between the source's attempts to connect.
const CONNECT_RETRY_MAX: Duration = Duration::from_secs(2);
/// How often the destination looks for the VMM's migration socket.
const SOCKET_POLL: Duration = Duration::from_millis(50);

/// A failure, for a person: it ends up in the move's status `message`. Never carries key
/// material.
type Result<T> = std::result::Result<T, String>;

fn because(what: &str) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

// ---------------------------------------------------------------------------- the steps

/// What the source's reconciler does this pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutStep {
    /// Start a run.
    Start,
    /// A run is alive: hand it the spec, publish its report.
    Drive,
    /// The guest was sent and its VMM stopped: keep it stopped, converge nothing.
    HoldSent,
    /// Aborted after `Sent`: report `Resumed`, and converge boots the guest from its disk
    /// (Decision 12; its memory went to the destination).
    ColdBoot,
    /// The move is over here (`Resumed` or `Failed`): the guest runs here as usual.
    Converge,
    /// Reported mid-move with no run: the provider restarted. Fail; resume a paused guest.
    Lost,
    /// Aborted before a run started: report `Resumed`; nothing was touched.
    AbortUnstarted,
}

/// The source's step for `spec`, the last `reported` status and whether a run is alive.
#[must_use]
pub fn out_step(spec: &ChMoveOut, reported: Option<&ChMoveOutStatus>, running: bool) -> OutStep {
    let reported = reported.filter(|r| r.move_id == spec.move_id);
    match reported.map(|r| r.phase) {
        Some(ChMoveOutPhase::Sent) if spec.abort => OutStep::ColdBoot,
        Some(ChMoveOutPhase::Sent) => OutStep::HoldSent,
        Some(ChMoveOutPhase::Resumed | ChMoveOutPhase::Failed) => OutStep::Converge,
        _ if running => OutStep::Drive,
        Some(_) => OutStep::Lost,
        None if spec.abort => OutStep::AbortUnstarted,
        None => OutStep::Start,
    }
}

/// What the destination's reconciler does this pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InStep {
    /// Lay out the host side and start an empty VMM; once it answers, start a run.
    Prepare,
    /// A run is alive: hand it the spec, publish its report.
    Drive,
    /// Received and paused: wait for `commit` (Decision 5).
    HoldReceived,
    /// Committed: resume the guest, report `Running`.
    Commit,
    /// The guest runs here: converge as usual.
    Converge,
    /// Failed here: hold, the controller aborts and deletes this machine.
    HoldFailed,
    /// Reported listening with no run: the provider restarted. Fail.
    Lost,
}

/// The destination's step for `spec`, the last `reported` status and whether a run is alive.
#[must_use]
pub fn in_step(spec: &ChMoveIn, reported: Option<&ChMoveInStatus>, running: bool) -> InStep {
    let reported = reported.filter(|r| r.move_id == spec.move_id);
    match reported.map(|r| r.phase) {
        Some(ChMoveInPhase::Running) => InStep::Converge,
        Some(ChMoveInPhase::Received) if spec.commit => InStep::Commit,
        Some(ChMoveInPhase::Received) => InStep::HoldReceived,
        Some(ChMoveInPhase::Failed) => InStep::HoldFailed,
        _ if running => InStep::Drive,
        Some(ChMoveInPhase::Listening) => InStep::Lost,
        Some(ChMoveInPhase::Preparing) | None => InStep::Prepare,
    }
}

/// A source run's report as published under `spec`: a run that failed while the controller
/// was aborting the move resumed its guest (every failure before `Sent` does), and the
/// destination's teardown may have broken the stream first. With `abort` set, that is
/// `Resumed`, with the error kept as the message; anything else is left as it is.
#[must_use]
pub fn settle_out(spec: &ChMoveOut, mut report: ChMoveOutStatus) -> ChMoveOutStatus {
    if spec.abort && report.phase == ChMoveOutPhase::Failed {
        report.phase = ChMoveOutPhase::Resumed;
    }
    report
}

/// The first report of a source run.
#[must_use]
pub fn initial_out(move_id: &str) -> ChMoveOutStatus {
    ChMoveOutStatus {
        move_id: move_id.to_string(),
        phase: ChMoveOutPhase::Preparing,
        certificate: None,
        bytes_total: None,
        bytes_sent: None,
        message: None,
    }
}

/// The first report of a destination run.
#[must_use]
pub fn initial_in(move_id: &str) -> ChMoveInStatus {
    ChMoveInStatus {
        move_id: move_id.to_string(),
        phase: ChMoveInPhase::Preparing,
        certificate: None,
        endpoint: None,
        message: None,
    }
}

// ----------------------------------------------------------------------- the VMM and files

/// What a run asks of the guest's VMM. The provider's implementation is
/// [`crate::host::HostOps`] bound to one machine's plan.
#[async_trait]
pub trait MoveVmm: Send + Sync {
    /// `vm.pause`.
    async fn pause(&self) -> Result<()>;
    /// `vm.resume`.
    async fn resume(&self) -> Result<()>;
    /// `vm.send-migration` to `url`; returns once the state is sent.
    async fn send_migration(&self, url: &str) -> Result<()>;
    /// `vm.receive-migration` from `url`; returns once the state is restored.
    async fn receive_migration(&self, url: &str) -> Result<()>;
    /// Whether the VMM's migration socket at `path` is there and open to the provider.
    async fn socket_ready(&self, path: &Path) -> Result<bool>;
    /// Stop the VMM: after a send its process stays up with no VM.
    async fn stop(&self) -> Result<()>;
    /// The source: each tap of the running VM and its host-side MAC, as the VMM's config holds
    /// them. They travel in the migrated config, and the destination's VMM restores them.
    async fn tap_macs(&self) -> Result<Vec<TapMac>>;
    /// The destination: give one of this guest's own taps `mac` before the VMM receives, which
    /// runs without the privilege to set it and is refused otherwise.
    async fn set_tap_mac(&self, tap: &str, mac: [u8; 6]) -> Result<()>;
}

/// The files a run touches, all in the guest's own directories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestFiles {
    /// The guest's OS disk.
    pub disk: PathBuf,
    /// The source's precopy clone, beside the disk.
    pub clone: PathBuf,
    /// The VMM's migration socket, in the guest's run directory (the only place its sandbox
    /// may reach).
    pub socket: PathBuf,
}

impl GuestFiles {
    /// The files of `plan`'s guest.
    #[must_use]
    pub fn of(plan: &crate::plan::MachinePlan) -> Self {
        Self {
            disk: plan.os_disk.clone(),
            clone: plan.machine_dir.join("os.raw.move"),
            socket: plan.run_dir.join("move.sock"),
        }
    }
}

// ------------------------------------------------------------------------------ the link

type ServerTls = tokio_rustls::server::TlsStream<TcpStream>;
type ClientTls = tokio_rustls::client::TlsStream<TcpStream>;

/// The SNI a source sends for `move_id`: how the destination's one listener knows which move a
/// connection is for, before any certificate is checked.
fn sni(move_id: &str) -> String {
    format!("{move_id}.{PEER_NAME}")
}

/// Connect to the destination at `endpoint` for `move_id`, as `own`, accepting only `peer_pem`.
///
/// # Errors
/// The connection or the handshake failed, or took longer than `wait`.
pub async fn connect(
    endpoint: SocketAddr,
    move_id: &str,
    own: &MoveKey,
    peer_pem: &str,
    wait: Duration,
) -> Result<ClientTls> {
    let config = Arc::new(client_config(own, peer_pem).map_err(|e| e.to_string())?);
    let name = ServerName::try_from(sni(move_id)).map_err(|e| format!("move id: {e}"))?;
    // The controller writes both peers in one step, so this side may connect before the
    // destination's run expects it; the listener then refuses the connection. Try again until
    // the wait is up: a destination that never expects this source still fails the move.
    let deadline = tokio::time::Instant::now() + wait;
    let mut pause = CONNECT_RETRY_FIRST;
    loop {
        let attempt = async {
            let tcp = TcpStream::connect(endpoint)
                .await
                .map_err(because("connecting to the destination"))?;
            TlsConnector::from(config.clone())
                .connect(name.clone(), tcp)
                .await
                .map_err(because("the handshake with the destination"))
        };
        let last = match tokio::time::timeout_at(deadline, attempt).await {
            Ok(Ok(link)) => return Ok(link),
            Ok(Err(why)) => why,
            Err(_) => format!("no link to the destination within {}s", wait.as_secs()),
        };
        if tokio::time::Instant::now() + pause >= deadline {
            return Err(format!(
                "no link to the destination within {}s: {last}",
                wait.as_secs()
            ));
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(CONNECT_RETRY_MAX);
    }
}

/// The moves a [`Listener`] waits for: the pinned config each must handshake with, and where to
/// hand its link.
type Expected =
    Arc<Mutex<HashMap<String, (Arc<rustls::ServerConfig>, oneshot::Sender<ServerTls>)>>>;

/// The host's one listener for moves (ADR-0127 Decision 10). Bound when a move is expected and
/// closed again once none is: a host between moves has no port open for them.
#[derive(Default)]
pub struct Listener {
    expected: Expected,
    bound: Arc<tokio::sync::Mutex<Option<SocketAddr>>>,
    /// Woken when an expectation ends, so the accept loop can close an idle listener. Each
    /// bound listener gets a fresh one: a wake-up stored before it was bound is not its own.
    ended: Mutex<Arc<tokio::sync::Notify>>,
}

impl Listener {
    /// Listen on `addr` unless already listening; the address listened on.
    ///
    /// # Errors
    /// The address cannot be bound.
    pub async fn bind(&self, addr: SocketAddr) -> Result<SocketAddr> {
        let mut bound = self.bound.lock().await;
        self.bind_locked(&mut bound, addr).await
    }

    async fn bind_locked(
        &self,
        bound: &mut Option<SocketAddr>,
        addr: SocketAddr,
    ) -> Result<SocketAddr> {
        if let Some(a) = *bound {
            return Ok(a);
        }
        let l = TcpListener::bind(addr)
            .await
            .map_err(because("binding the move listener"))?;
        let local = l.local_addr().map_err(because("the move listener"))?;
        info!(listen = %local, "move listener up");
        let ended = Arc::new(tokio::sync::Notify::new());
        *self.ended.lock().unwrap_or_else(PoisonError::into_inner) = ended.clone();
        let (expected, bound_slot) = (self.expected.clone(), self.bound.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    accepted = l.accept() => match accepted {
                        Ok((tcp, peer)) => {
                            tokio::spawn(hand_over(tcp, peer, expected.clone(), ended.clone()));
                        }
                        Err(e) => {
                            warn!(error = %e, "move listener accept failed");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    },
                    () = ended.notified() => {
                        // Checked under the lock `expect` takes, so no expectation is added
                        // between the check and the close.
                        let mut slot = bound_slot.lock().await;
                        if expected.lock().unwrap_or_else(PoisonError::into_inner).is_empty() {
                            *slot = None;
                            info!(listen = %local, "move listener closed: no move expected");
                            return;
                        }
                    }
                }
            }
        });
        *bound = Some(local);
        Ok(local)
    }

    /// Expect a link for `move_id` that completes a handshake with `config`, listening on
    /// `addr` if not already; the returned receiver gets the link. Replaces an earlier
    /// expectation for the same move.
    ///
    /// # Errors
    /// The address cannot be bound.
    pub async fn expect(
        &self,
        addr: SocketAddr,
        move_id: &str,
        config: rustls::ServerConfig,
    ) -> Result<oneshot::Receiver<ServerTls>> {
        let mut bound = self.bound.lock().await;
        self.bind_locked(&mut bound, addr).await?;
        let (tx, rx) = oneshot::channel();
        self.expected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(move_id.to_string(), (Arc::new(config), tx));
        Ok(rx)
    }

    /// Stop expecting `move_id`.
    pub fn forget(&self, move_id: &str) {
        self.expected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(move_id);
        self.ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .notify_one();
    }

    /// The address listened on, if any.
    pub async fn listening(&self) -> Option<SocketAddr> {
        *self.bound.lock().await
    }
}

/// Route one accepted connection: by SNI to the move it names, handed over only once that
/// move's pinned handshake succeeded. A failed handshake leaves the expectation in place, so a
/// stranger who knows a move id cannot take the source's place.
async fn hand_over(
    tcp: TcpStream,
    peer: SocketAddr,
    expected: Expected,
    ended: Arc<tokio::sync::Notify>,
) {
    let routed = async {
        let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp)
            .await
            .map_err(because("reading the client hello"))?;
        let id = start
            .client_hello()
            .server_name()
            .and_then(|n| n.strip_suffix(&format!(".{PEER_NAME}")))
            .map(str::to_string)
            .ok_or_else(|| "no move named".to_string())?;
        let config = expected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .map(|(c, _)| c.clone())
            .ok_or_else(|| "no such move expected".to_string())?;
        let tls = start
            .into_stream(config)
            .await
            .map_err(because("the handshake"))?;
        Ok::<_, String>((id, tls))
    };
    match tokio::time::timeout(HANDSHAKE_LIMIT, routed).await {
        Ok(Ok((id, tls))) => {
            let taken = expected
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&id);
            if let Some((_, tx)) = taken {
                info!(%peer, move_id = %id, "move link accepted");
                let _ = tx.send(tls);
            }
            ended.notify_one();
        }
        Ok(Err(why)) => warn!(%peer, %why, "move connection refused"),
        Err(_) => warn!(%peer, "move connection refused: handshake too slow"),
    }
}

// ------------------------------------------------------------------------------ the runs

/// Wait until `spec` satisfies `f`, returning it. Fails when the reconciler dropped the run.
async fn spec_where<T: Clone>(spec: &mut watch::Receiver<T>, f: impl Fn(&T) -> bool) -> Result<T> {
    spec.wait_for(|s| f(s))
        .await
        .map(|s| s.clone())
        .map_err(|_| "the move was dropped".to_string())
}

/// Run `f` on a blocking thread.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("a blocking task failed: {e}"))?
}

fn fsync(path: &Path) -> Result<std::fs::File> {
    let f = std::fs::File::open(path).map_err(because("opening the disk"))?;
    f.sync_all().map_err(because("flushing the disk"))?;
    Ok(f)
}

/// The source's run (see the module docs). Ends with a report of `Sent`, `Resumed` or `Failed`.
pub async fn send_guest(
    vmm: Arc<dyn MoveVmm>,
    files: GuestFiles,
    mut spec: watch::Receiver<ChMoveOut>,
    report: watch::Sender<ChMoveOutStatus>,
    wait: Duration,
) {
    let move_id = spec.borrow().move_id.clone();
    let outcome = send(vmm.as_ref(), &files, &mut spec, &report, wait).await;
    let _ = std::fs::remove_file(&files.clone);
    let _ = std::fs::remove_file(&files.socket);
    match &outcome {
        Ok(phase) => info!(%move_id, ?phase, "move out ended"),
        Err(why) => warn!(%move_id, %why, "move out failed"),
    }
    report.send_modify(|r| match outcome {
        Ok(phase) => r.phase = phase,
        Err(why) => {
            r.phase = ChMoveOutPhase::Failed;
            r.message = Some(why);
        }
    });
}

async fn send(
    vmm: &dyn MoveVmm,
    files: &GuestFiles,
    spec: &mut watch::Receiver<ChMoveOut>,
    report: &watch::Sender<ChMoveOutStatus>,
    wait: Duration,
) -> Result<ChMoveOutPhase> {
    let move_id = spec.borrow().move_id.clone();
    let key = MoveKey::generate(&format!("source.{move_id}")).map_err(|e| e.to_string())?;
    report.send_modify(|r| r.certificate = Some(key.certificate_pem().to_string()));

    let s = spec_where(spec, |s| {
        s.abort || s.peer.as_ref().is_some_and(|p| p.endpoint.is_some())
    })
    .await?;
    let Some(peer) = s.peer.filter(|_| !s.abort) else {
        return Ok(ChMoveOutPhase::Resumed);
    };
    let endpoint: SocketAddr = peer
        .endpoint
        .as_deref()
        .unwrap_or_default()
        .parse()
        .map_err(|e| format!("the destination endpoint is not an address and port: {e}"))?;

    // The precopy clone: the guest is paused only for the flush and the reflink.
    report.send_modify(|r| r.phase = ChMoveOutPhase::Copying);
    let _ = blocking({
        let disk = files.disk.clone();
        move || fsync(&disk).map(drop)
    })
    .await;
    vmm.pause().await?;
    let cloned = blocking({
        let (disk, clone) = (files.disk.clone(), files.clone.clone());
        move || {
            fsync(&disk)?;
            let _ = std::fs::remove_file(&clone);
            let (_, kind) = crate::sys::clone_file(&disk, &clone)
                .map_err(because("cloning the disk for the precopy"))?;
            // A host whose storage cannot reflink never advertises `move` (`provider::can_move`),
            // so no move is admitted to or from it; a copy here is only slower.
            if kind != crate::sys::CloneKind::Reflink {
                warn!("the precopy clone was a full copy, not a reflink");
            }
            Ok(())
        }
    })
    .await;
    vmm.resume().await?;
    cloned?;

    let mut link = connect(endpoint, &move_id, &key, &peer.certificate, wait).await?;
    let size = std::fs::metadata(&files.disk)
        .map_err(because("the disk"))?
        .len();
    send_hello(&mut link, &move_id, size)
        .await
        .map_err(|e| e.to_string())?;
    // The VM's taps and their host-side MACs, fixed since it booted: the destination sets them
    // before its VMM restores the network devices.
    let taps = vmm.tap_macs().await?;
    send_taps(&mut link, &taps)
        .await
        .map_err(|e| e.to_string())?;
    let clone = std::fs::File::open(&files.clone).map_err(because("opening the clone"))?;
    let precopy = async {
        send_precopy(&mut link, &clone)
            .await
            .map_err(|e| e.to_string())
    };
    let sent = tokio::select! {
        r = precopy => r?,
        _ = spec_where(spec, |s| s.abort) => return Ok(ChMoveOutPhase::Resumed),
    };
    drop(clone);
    let _ = std::fs::remove_file(&files.clone);
    report.send_modify(|r| {
        r.phase = ChMoveOutPhase::Precopied;
        r.bytes_sent = Some(sent);
    });

    let s = spec_where(spec, |s| s.cutover || s.abort).await?;
    if s.abort {
        return Ok(ChMoveOutPhase::Resumed);
    }

    // The cutover. From the pause on, every failure resumes the guest here.
    vmm.pause().await?;
    match tokio::time::timeout(CUTOVER_LIMIT, cutover(vmm, files, &mut link, size)).await {
        Ok(Ok(delta)) => {
            report.send_modify(|r| r.bytes_sent = Some(sent + delta));
        }
        failed => {
            let why = match failed {
                Ok(Err(why)) => why,
                _ => format!("the cutover took longer than {}s", CUTOVER_LIMIT.as_secs()),
            };
            if let Err(e) = vmm.resume().await {
                warn!(%move_id, error = %e, "resuming the guest after a failed cutover");
            }
            return Err(why);
        }
    }
    // The state is at the destination: this VMM holds no VM but stays up until stopped.
    vmm.stop().await?;
    Ok(ChMoveOutPhase::Sent)
}

/// Send the delta, then relay the VMM's state over the link. Returns the delta's bytes.
async fn cutover(
    vmm: &dyn MoveVmm,
    files: &GuestFiles,
    link: &mut ClientTls,
    size: u64,
) -> Result<u64> {
    let (disk, ops) = blocking({
        let disk = files.disk.clone();
        move || {
            let f = fsync(&disk)?;
            let extents = crate::sys::extents(&f).map_err(because("reading the disk's extents"))?;
            let ops = crate::delta::delta(&extents, size);
            Ok((f, ops))
        }
    })
    .await?;
    let sent = send_delta(link, &disk, &ops)
        .await
        .map_err(|e| e.to_string())?;

    // The VMM connects to a socket the provider listens on, in the guest's run directory. The
    // directory admits only the guest and the provider's group, so the socket may be open to
    // all within it.
    let _ = std::fs::remove_file(&files.socket);
    let socket = UnixListener::bind(&files.socket).map_err(because("the migration socket"))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&files.socket, std::fs::Permissions::from_mode(0o666))
            .map_err(because("the migration socket"))?;
    }
    let url = format!("unix:{}", files.socket.display());
    let relay = async {
        let (mut vmm_side, _) = socket
            .accept()
            .await
            .map_err(because("the VMM's migration connection"))?;
        tokio::io::copy_bidirectional(&mut vmm_side, link)
            .await
            .map_err(because("relaying the VM state"))
    };
    let (sent_state, relayed) = tokio::join!(vmm.send_migration(&url), relay);
    sent_state?;
    relayed?;
    Ok(sent)
}

/// The destination's run (see the module docs). Ends with a report of `Received` or `Failed`.
pub async fn receive_guest(
    vmm: Arc<dyn MoveVmm>,
    files: GuestFiles,
    mut spec: watch::Receiver<ChMoveIn>,
    report: watch::Sender<ChMoveInStatus>,
    listener: Arc<Listener>,
    endpoint: SocketAddr,
    wait: Duration,
) {
    let move_id = spec.borrow().move_id.clone();
    let outcome = receive_into(
        vmm.as_ref(),
        &files,
        &mut spec,
        &report,
        &listener,
        endpoint,
        wait,
    )
    .await;
    listener.forget(&move_id);
    let _ = std::fs::remove_file(&files.socket);
    match &outcome {
        Ok(()) => info!(%move_id, "move in received; paused until commit"),
        Err(why) => warn!(%move_id, %why, "move in failed"),
    }
    report.send_modify(|r| match outcome {
        Ok(()) => r.phase = ChMoveInPhase::Received,
        Err(why) => {
            r.phase = ChMoveInPhase::Failed;
            r.message = Some(why);
        }
    });
}

async fn receive_into(
    vmm: &dyn MoveVmm,
    files: &GuestFiles,
    spec: &mut watch::Receiver<ChMoveIn>,
    report: &watch::Sender<ChMoveInStatus>,
    listener: &Listener,
    endpoint: SocketAddr,
    wait: Duration,
) -> Result<()> {
    let move_id = spec.borrow().move_id.clone();
    let key = MoveKey::generate(&format!("destination.{move_id}")).map_err(|e| e.to_string())?;
    report.send_modify(|r| {
        r.phase = ChMoveInPhase::Listening;
        r.certificate = Some(key.certificate_pem().to_string());
        r.endpoint = Some(endpoint.to_string());
    });
    let s = spec_where(spec, |s| s.peer.is_some()).await?;
    let peer = s.peer.ok_or_else(|| "no source certificate".to_string())?;
    let config = server_config(&key, &peer.certificate).map_err(|e| e.to_string())?;
    let link = listener.expect(endpoint, &move_id, config).await?;
    let mut link = tokio::time::timeout(wait, link)
        .await
        .map_err(|_| format!("the source did not connect within {}s", wait.as_secs()))?
        .map_err(|_| "the listener stopped".to_string())?;

    let size = receive_hello(&mut link, &move_id)
        .await
        .map_err(|e| e.to_string())?;
    // Before anything else: the VMM restores each tap's host-side MAC and cannot set it.
    for (tap, mac) in receive_taps(&mut link).await.map_err(|e| e.to_string())? {
        vmm.set_tap_mac(&tap, mac).await?;
    }
    let disk = std::fs::OpenOptions::new()
        .write(true)
        .open(&files.disk)
        .map_err(because("opening the disk"))?;
    if receive(&mut link, &disk, size)
        .await
        .map_err(|e| e.to_string())?
        != End::Precopy
    {
        return Err("the source sent a delta before its precopy".into());
    }
    if receive(&mut link, &disk, size)
        .await
        .map_err(|e| e.to_string())?
        != End::Delta
    {
        return Err("the source sent a second precopy".into());
    }
    drop(disk);

    let _ = std::fs::remove_file(&files.socket);
    let url = format!("unix:{}", files.socket.display());
    let relay = async {
        let deadline = tokio::time::Instant::now() + wait;
        while !vmm.socket_ready(&files.socket).await? {
            if tokio::time::Instant::now() > deadline {
                return Err("the VMM did not open its migration socket".to_string());
            }
            tokio::time::sleep(SOCKET_POLL).await;
        }
        let mut vmm_side = UnixStream::connect(&files.socket)
            .await
            .map_err(because("connecting to the VMM's migration socket"))?;
        tokio::io::copy_bidirectional(&mut vmm_side, &mut link)
            .await
            .map_err(because("relaying the VM state"))
    };
    let both = async { tokio::join!(vmm.receive_migration(&url), relay) };
    let (received, relayed) = tokio::time::timeout(CUTOVER_LIMIT, both)
        .await
        .map_err(|_| format!("the cutover took longer than {}s", CUTOVER_LIMIT.as_secs()))?;
    received?;
    relayed?;
    Ok(())
}

// --------------------------------------------------------------------------- the registry

/// A source run.
pub struct OutRun {
    spec: watch::Sender<ChMoveOut>,
    report: watch::Receiver<ChMoveOutStatus>,
    task: tokio::task::AbortHandle,
}

/// A destination run.
pub struct InRun {
    spec: watch::Sender<ChMoveIn>,
    report: watch::Receiver<ChMoveInStatus>,
    task: tokio::task::AbortHandle,
}

/// The host's runs, by machine UID, and its listener.
#[derive(Default)]
pub struct Moves {
    out: Mutex<HashMap<String, OutRun>>,
    inn: Mutex<HashMap<String, InRun>>,
    /// The host's one listener for moves.
    pub listener: Arc<Listener>,
}

impl Moves {
    /// Whether machine `uid` has a source run.
    pub fn has_out(&self, uid: &str) -> bool {
        self.out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(uid)
    }

    /// Whether machine `uid` has a destination run.
    pub fn has_in(&self, uid: &str) -> bool {
        self.inn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(uid)
    }

    /// Start machine `uid`'s source run for `spec`.
    pub fn start_out(
        &self,
        uid: &str,
        spec: ChMoveOut,
        vmm: Arc<dyn MoveVmm>,
        files: GuestFiles,
        wait: Duration,
    ) {
        let (spec_tx, spec_rx) = watch::channel(spec.clone());
        let (report_tx, report_rx) = watch::channel(initial_out(&spec.move_id));
        let task = tokio::spawn(send_guest(vmm, files, spec_rx, report_tx, wait)).abort_handle();
        self.out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                uid.to_string(),
                OutRun {
                    spec: spec_tx,
                    report: report_rx,
                    task,
                },
            );
    }

    /// Start machine `uid`'s destination run for `spec`.
    pub fn start_in(
        &self,
        uid: &str,
        spec: ChMoveIn,
        vmm: Arc<dyn MoveVmm>,
        files: GuestFiles,
        endpoint: SocketAddr,
        wait: Duration,
    ) {
        let (spec_tx, spec_rx) = watch::channel(spec.clone());
        let (report_tx, report_rx) = watch::channel(initial_in(&spec.move_id));
        let task = tokio::spawn(receive_guest(
            vmm,
            files,
            spec_rx,
            report_tx,
            self.listener.clone(),
            endpoint,
            wait,
        ))
        .abort_handle();
        self.inn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                uid.to_string(),
                InRun {
                    spec: spec_tx,
                    report: report_rx,
                    task,
                },
            );
    }

    /// Hand machine `uid`'s source run the current spec; its report. A run whose report is
    /// final is dropped here: the caller publishes that report, and later passes go by status.
    pub fn drive_out(&self, uid: &str, spec: &ChMoveOut) -> Option<ChMoveOutStatus> {
        let mut runs = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        let run = runs.get(uid)?;
        run.spec.send_if_modified(|s| {
            let changed = s != spec;
            *s = spec.clone();
            changed
        });
        let r = run.report.borrow().clone();
        if matches!(
            r.phase,
            ChMoveOutPhase::Sent | ChMoveOutPhase::Resumed | ChMoveOutPhase::Failed
        ) {
            runs.remove(uid);
        }
        Some(r)
    }

    /// As [`Self::drive_out`], for machine `uid`'s destination run.
    pub fn drive_in(&self, uid: &str, spec: &ChMoveIn) -> Option<ChMoveInStatus> {
        let mut runs = self.inn.lock().unwrap_or_else(PoisonError::into_inner);
        let run = runs.get(uid)?;
        run.spec.send_if_modified(|s| {
            let changed = s != spec;
            *s = spec.clone();
            changed
        });
        let r = run.report.borrow().clone();
        if matches!(r.phase, ChMoveInPhase::Received | ChMoveInPhase::Failed) {
            runs.remove(uid);
        }
        Some(r)
    }

    /// Stop and drop machine `uid`'s runs: the machine is going away.
    pub fn forget(&self, uid: &str) {
        if let Some(r) = self
            .out
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(uid)
        {
            r.task.abort();
        }
        if let Some(r) = self
            .inn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(uid)
        {
            r.task.abort();
        }
    }
}

#[cfg(test)]
#[path = "moving_tests.rs"]
mod moving_tests;
