//! Bounded Unix-socket client transport for the single-owner state loop.

use crate::approvals::{DEFAULT_PENDING, MAX_PENDING};
use crate::peer::PeerContext;
use crate::protocol::{self, AgentRequest, SessionBinding, MAX_FRAME_LEN};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::time::{timeout, Duration};

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub clients: usize,
    pub pending: usize,
    wait: Duration,
}

impl Limits {
    pub fn from_env() -> Self {
        Self::read(|key| std::env::var(key).ok())
    }

    fn read(get: impl Fn(&str) -> Option<String>) -> Self {
        let bounded = |key, min, max, fallback| {
            get(key)
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&n| n >= min)
                .unwrap_or(fallback)
                .min(max)
        };
        let clients = bounded("QSBW_MAX_CLIENTS", 1, 64, 8);
        Self {
            clients,
            pending: bounded("QSBW_MAX_PENDING", 1, MAX_PENDING, DEFAULT_PENDING).min(clients),
            wait: Duration::from_secs(bounded("QSBW_BURST_WAIT_SEC", 0, 30, 2) as u64),
        }
    }
}
/// Socket I/O timeouts; machine-speed, independent of human answers.
pub const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a client waits for the state loop. Must exceed
/// `approvals::REQUEST_LIFETIME_MS`, or clients would give up first.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(150);
const ACCEPT_ERROR_DELAY: Duration = Duration::from_millis(100);
/// Session binds per connection (OpenSSH's agent limit; one per hop is
/// normal).
pub const MAX_SESSION_BINDS: usize = 16;

pub struct ClientEvent {
    pub peer: PeerContext,
    /// Set once bound for forwarding, or once a bind is refused (it may have
    /// said forwarding), and never cleared, so the remote end cannot send a
    /// "not forwarded" bind to undo it.
    pub forwarded: bool,
    /// The connection's session binds so far, oldest first: which server a
    /// login on each bound session goes to.
    pub binds: Vec<SessionBinding>,
    pub request: AgentRequest,
    pub reply: oneshot::Sender<Vec<u8>>,
}

pub async fn run(listener: UnixListener, events: mpsc::Sender<ClientEvent>, limits: Limits) {
    let permits = Arc::new(Semaphore::new(limits.clients));
    let signing = Arc::new(Semaphore::new(limits.pending));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(_) => {
                // accept(2) errors need not mean the listener is dead: keep
                // serving and pace repeated failures.
                tokio::time::sleep(ACCEPT_ERROR_DELAY).await;
                continue;
            }
        };
        // Leave subsequent connections in the socket backlog, not in new tasks.
        let Ok(Ok(permit)) = timeout(limits.wait, permits.clone().acquire_owned()).await else {
            continue;
        };
        let events = events.clone();
        let signing = signing.clone();
        tokio::spawn(async move {
            let _permit = permit;
            serve_client(stream, events, signing, limits.wait).await;
        });
    }
}

async fn serve_client(
    mut stream: UnixStream,
    events: mpsc::Sender<ClientEvent>,
    signing: Arc<Semaphore>,
    wait: Duration,
) {
    let Ok(credentials) = stream.peer_cred() else {
        return;
    };
    let Some(pid) = credentials.pid() else { return };
    let Ok(pid) = u32::try_from(pid) else { return };
    let Ok(peer) = PeerContext::capture(credentials.uid(), pid) else {
        return;
    };

    let mut forwarded = false;
    let mut binds = Vec::<SessionBinding>::new();
    loop {
        let Some(frame) = read_frame(&mut stream).await else {
            return;
        };
        let Some(request) = protocol::decode_request(&frame) else {
            // Fail closed: a bind that does not parse may have been the one
            // saying this connection relays a remote host, so treat it as
            // forwarded. Leaving the flag alone let a server with an oversized
            // host key have its relayed logins answered by a local grant.
            if protocol::may_be_session_bind(&frame) {
                forwarded = true;
            }
            if write_response(&mut stream, protocol::failure_response())
                .await
                .is_err()
            {
                return;
            }
            continue;
        };
        // Connection state; the state loop only sees its effect.
        if let AgentRequest::SessionBind {
            forwarding,
            binding,
        } = request
        {
            let response = if binds.len() < MAX_SESSION_BINDS {
                binds.push(binding);
                forwarded |= forwarding;
                protocol::success_response()
            } else {
                // A bind that cannot be recorded is refused like an
                // unparseable one, and for the same reason marks the
                // connection forwarded whatever its flag said: later logins
                // on its session could not be matched to their server.
                forwarded = true;
                protocol::failure_response()
            };
            if write_response(&mut stream, response).await.is_err() {
                return;
            }
            continue;
        }
        // Reserve capacity through the reply. Listings and binds need no
        // approval slot. Recheck the executable *after* waiting.
        let _slot = if matches!(request, AgentRequest::Sign { .. }) {
            let mut probe = [0_u8; 1];
            tokio::select! {
                biased;
                _ = stream.read(&mut probe) => return,
                result = timeout(wait, signing.acquire()) => match result {
                    Ok(Ok(slot)) => Some(slot),
                    _ => {
                        if write_response(&mut stream, protocol::failure_response()).await.is_err() {
                            return;
                        }
                        continue;
                    }
                },
            }
        } else {
            None
        };
        // The peer was captured once, at accept. A client may have exec'd
        // another program since, so a signature is never attributed (or
        // grant-scoped) to the original executable: re-read it, and drop the
        // connection if it changed or cannot be read.
        if matches!(request, AgentRequest::Sign { .. })
            && !peer.is_unchanged(PeerContext::capture(peer.uid, peer.pid))
        {
            return;
        }
        let (reply, response) = oneshot::channel();
        if events
            .try_send(ClientEvent {
                peer: peer.clone(),
                forwarded,
                binds: binds.clone(),
                request,
                reply,
            })
            .is_err()
        {
            if write_response(&mut stream, protocol::failure_response())
                .await
                .is_err()
            {
                return;
            }
            continue;
        }
        // Watch the socket while pending, so a client that left is noticed
        // before the deadline; returning drops the reply channel, which
        // withdraws the request. Anything arriving (EOF or a pipelined frame)
        // ends the connection.
        let mut probe = [0_u8; 1];
        let bytes = tokio::select! {
            result = timeout(RESPONSE_TIMEOUT, response) => match result {
                Ok(Ok(bytes)) => bytes,
                _ => protocol::failure_response(),
            },
            _ = stream.read(&mut probe) => return,
        };
        if write_response(&mut stream, bytes).await.is_err() {
            return;
        }
    }
}

async fn read_frame(stream: &mut UnixStream) -> Option<Vec<u8>> {
    let mut header = [0_u8; 4];
    timeout(CLIENT_IO_TIMEOUT, stream.read_exact(&mut header))
        .await
        .ok()?
        .ok()?;
    let length = usize::try_from(u32::from_be_bytes(header)).ok()?;
    if length == 0 || length > MAX_FRAME_LEN {
        return None;
    }
    let mut frame = Vec::with_capacity(length + 4);
    frame.extend_from_slice(&header);
    frame.resize(length + 4, 0);
    timeout(CLIENT_IO_TIMEOUT, stream.read_exact(&mut frame[4..]))
        .await
        .ok()?
        .ok()?;
    Some(frame)
}

async fn write_response(stream: &mut UnixStream, response: Vec<u8>) -> std::io::Result<()> {
    timeout(CLIENT_IO_TIMEOUT, stream.write_all(&response))
        .await
        .map_err(|_| std::io::ErrorKind::TimedOut)??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_bounded_even_without_panel_validation() {
        let defaults = Limits::read(|_| Some("invalid".into()));
        assert_eq!(
            (defaults.clients, defaults.pending, defaults.wait.as_secs()),
            (8, 4, 2)
        );
        let high = Limits::read(|_| Some("999".into()));
        assert_eq!(
            (high.clients, high.pending, high.wait.as_secs()),
            (64, 32, 30)
        );
        let low = Limits::read(|_| Some("0".into()));
        assert_eq!((low.clients, low.pending, low.wait.as_secs()), (8, 4, 0));
        let single = Limits::read(|key| (key == "QSBW_MAX_CLIENTS").then(|| "1".into()));
        assert_eq!(single.pending, 1);
    }
}
