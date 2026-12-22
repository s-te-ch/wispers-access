//! waserver's serving setup and loop.

use crate::config::ShareConfig;
use crate::ipc;
use crate::iroh_transport;
use crate::protocol;
use crate::storage::{self, TransportKind};
use crate::wispers_connect_transport;
use anyhow::Result;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{RwLock, broadcast};
use tracing::{info, warn};
use wispers_access_wire as wire;

pub async fn serve(share: &str) -> Result<()> {
    // Locate and read the share's configuration.
    let dir = storage::ShareDir::new(share)?;
    let cfg = dir.load_config()?;
    let state = dir.open_state()?;
    warn_about_config(&cfg);

    // Instantiate the host node for the share's transport.
    let transport = state.transport()?;
    let host_node: Arc<dyn HostNode> = match transport {
        TransportKind::WispersConnect => {
            match wispers_connect_transport::bind(share, state.clone()).await? {
                Some(node) => Arc::new(node),
                // We got a shutdown signal during bind(). Exit normally.
                None => return Ok(()),
            }
        }
        TransportKind::Iroh => Arc::new(iroh_transport::bind(share, state.clone()).await?),
    };

    // Start the local IPC interface.
    let handle = ServingHandle::new(dir, cfg, state, transport, host_node.clone());
    let ipc_server = match ipc::Server::bind(share).await {
        Ok(ipc_server) => ipc_server,
        Err(e) => {
            // Let the transport go down properly rather than drop it.
            let _ = host_node.shutdown().await;
            return Err(e);
        }
    };
    let mut ipc_task = tokio::spawn(ipc_server.run(handle.clone()));

    // Run the serving loop.
    let reason = host_node.run(handle).await?;
    if reason == ExitReason::Stopped {
        // `waserver stop` ended the loop. Give some time to answer the request.
        let _ = tokio::time::timeout(IPC_REPLY_GRACE, &mut ipc_task).await;
    }
    Ok(())
}

/// The host node of a share, as a trait to be implemented by the individual
/// transports.
pub trait HostNode: Send + Sync {
    /// Serves until the transport stops or a signal arrives.
    fn run(&self, handle: ServingHandle) -> BoxFuture<'_, Result<ExitReason>>;

    /// Mints an invite for a new guest.
    fn invite<'a>(
        &'a self,
        node_name: &'a str,
        user_id: &'a str,
    ) -> BoxFuture<'a, Result<wire::Invite>>;

    /// Marks a guest revoked. Called by `ServingHandle::revoke_guest`, which
    /// then closes the guest's live connections.
    fn revoke_guest(&self, number: i64) -> BoxFuture<'_, Result<()>>;

    /// Stops serving. Called by `ServingHandle::shutdown`, which already tells
    /// every live connection to close beforehand.
    fn shutdown(&self) -> BoxFuture<'_, Result<()>>;
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Why a HostNode's `run` loop returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    /// A shutdown signal. Nobody is waiting for a reply.
    Signal,
    /// Stopped from inside (`waserver stop`) or the session ended.
    Stopped,
}

/// How long to wait for the IPC server to answer a `stop` command.
const IPC_REPLY_GRACE: Duration = Duration::from_secs(5);

/// How long `close_connections` waits for the closed connections to go away.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
const CLOSE_POLL: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub struct ServingHandle {
    inner: Arc<Inner>,
}

struct Inner {
    host_node: Arc<dyn HostNode>,
    db: storage::StateDb,
    transport: TransportKind,
    started_at: chrono::DateTime<chrono::Utc>,
    reachable_since: RwLock<Option<chrono::DateTime<chrono::Utc>>>,

    /// Live connections from guest nodes, keyed by a per-connection ID.
    connections: RwLock<HashMap<u64, GuestNodeConnection>>,
    next_connection_id: AtomicU64,

    /// Config location.
    dir: storage::ShareDir,
    /// The config as last loaded. Swapped whole on `reload`.
    config: RwLock<Arc<ShareConfig>>,
    /// Notifies connected guests of config updates.
    events: broadcast::Sender<u64>,
}

/// Outcome of `reload`-ing the config.
pub struct ReloadOutcome {
    pub changed: bool,
    pub config: Arc<ShareConfig>,
}

struct GuestNodeConnection {
    number: i32,
    user_id: String,
    connected_since: chrono::DateTime<chrono::Utc>,
    /// Closes the connection with a contract code, on transports that can.
    closer: Option<Closer>,
}

/// Callback type for closing a live connection.
pub type Closer = Box<dyn Fn(wire::CloseCode) + Send + Sync>;

/// One guest's live connection state, for status reporting. Multiple QUIC
/// connections from the same guest are aggregated into one entry.
pub struct ConnectedGuest {
    /// The node number (Wispers Connect) or guest number (iroh).
    pub number: i32,
    pub user_id: String,
    pub connected_since: chrono::DateTime<chrono::Utc>,
}

impl ServingHandle {
    pub(crate) fn new(
        dir: storage::ShareDir,
        config: ShareConfig,
        db: storage::StateDb,
        transport: TransportKind,
        host_node: Arc<dyn HostNode>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                host_node,
                db,
                transport,
                reachable_since: RwLock::new(None),
                connections: RwLock::new(HashMap::new()),
                next_connection_id: AtomicU64::new(0),
                started_at: chrono::Utc::now(),
                dir,
                config: RwLock::new(Arc::new(config)),
                events: broadcast::channel(16).0,
            }),
        }
    }

    /// The config as currently served.
    pub async fn config(&self) -> Arc<ShareConfig> {
        self.inner.config.read().await.clone()
    }

    /// Context necessary for handling a stream.
    pub async fn stream_context(&self) -> protocol::StreamContext {
        protocol::StreamContext {
            config: self.config().await,
            transport: self.inner.transport,
            events: self.inner.events.clone(),
            db: self.inner.db.clone(),
        }
    }

    /// Re-reads `share.toml`, but only replaces the running config if the
    /// file passes validation.
    pub async fn reload(&self) -> Result<ReloadOutcome> {
        let fresh = Arc::new(self.inner.dir.load_config()?);
        warn_about_config(&fresh);
        // Hold the write lock only for the swap; new streams read this lock.
        let changed = {
            let mut current = self.inner.config.write().await;
            let changed = fresh.config_hash() != current.config_hash();
            if changed {
                *current = fresh.clone();
            }
            changed
        };
        if changed {
            info!(
                apps = ?fresh.apps.iter().map(|s| &s.id).collect::<Vec<_>>(),
                "config reloaded"
            );
            let _ = self.inner.events.send(fresh.config_hash());
        }
        Ok(ReloadOutcome {
            changed,
            config: fresh,
        })
    }

    /// Whether guests can reach this host node.
    pub async fn reachable(&self) -> bool {
        self.inner.reachable_since.read().await.is_some()
    }

    pub async fn reachable_since(&self) -> Option<chrono::DateTime<chrono::Utc>> {
        *self.inner.reachable_since.read().await
    }

    pub async fn set_reachable(&self) {
        *self.inner.reachable_since.write().await = Some(chrono::Utc::now());
    }

    pub fn started_at(&self) -> chrono::DateTime<chrono::Utc> {
        self.inner.started_at
    }

    /// The guests with a live P2P connection right now, one entry per node
    /// (earliest `connected_since` when a guest holds several connections).
    pub async fn connected_guests(&self) -> Vec<ConnectedGuest> {
        let connections = self.inner.connections.read().await;
        let mut by_number: HashMap<i32, ConnectedGuest> = HashMap::new();
        for p in connections.values() {
            by_number
                .entry(p.number)
                .and_modify(|s| {
                    s.connected_since = s.connected_since.min(p.connected_since);
                })
                .or_insert(ConnectedGuest {
                    number: p.number,
                    user_id: p.user_id.clone(),
                    connected_since: p.connected_since,
                });
        }
        let mut guests: Vec<ConnectedGuest> = by_number.into_values().collect();
        guests.sort_by_key(|g| g.number);
        guests
    }

    /// Tracks a live connection for `status` and, with a closer, for
    /// `revoke` and shutdown.
    pub async fn register_connection(
        &self,
        number: i32,
        user_id: String,
        closer: Option<Closer>,
    ) -> u64 {
        let id = self
            .inner
            .next_connection_id
            .fetch_add(1, Ordering::Relaxed);
        self.inner.connections.write().await.insert(
            id,
            GuestNodeConnection {
                number,
                user_id,
                connected_since: chrono::Utc::now(),
                closer,
            },
        );
        id
    }

    pub async fn unregister_connection(&self, id: u64) {
        self.inner.connections.write().await.remove(&id);
    }

    /// Mints an invite for a new guest.
    pub async fn invite(&self, node_name: &str, user_id: &str) -> Result<wire::Invite> {
        self.inner.host_node.invite(node_name, user_id).await
    }

    /// Marks the guest revoked and closes its live connections with the
    /// `revoked` code, so it learns at once.
    pub async fn revoke_guest(&self, number: i64) -> Result<()> {
        self.inner.host_node.revoke_guest(number).await?;
        self.close_connections(|c| i64::from(c.number) == number, wire::CloseCode::Revoked)
            .await;
        Ok(())
    }

    /// Tells every live connection to close, waits for those closes to go
    /// out, then stops the transport.
    pub async fn shutdown(&self) -> Result<()> {
        self.close_connections(|_| true, wire::CloseCode::Closing)
            .await;
        self.inner.host_node.shutdown().await
    }

    /// Asks the connections' own tasks to close with `code`, and waits until
    /// they have unregistered, or `CLOSE_GRACE` has passed, so the close
    /// frames are on the wire before the caller tears the transport down.
    async fn close_connections(
        &self,
        which: impl Fn(&GuestNodeConnection) -> bool,
        code: wire::CloseCode,
    ) {
        let mut asked = 0;
        for c in self.inner.connections.read().await.values() {
            if which(c)
                && let Some(close) = &c.closer
            {
                close(code);
                asked += 1;
            }
        }
        if asked == 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + CLOSE_GRACE;
        loop {
            let pending = self
                .inner
                .connections
                .read()
                .await
                .values()
                .filter(|c| which(c) && c.closer.is_some())
                .count();
            if pending == 0 || tokio::time::Instant::now() >= deadline {
                if pending > 0 {
                    warn!(pending, "gave up waiting for connections to close");
                }
                return;
            }
            tokio::time::sleep(CLOSE_POLL).await;
        }
    }
}

//-- Shared plumbing -----------------------------------------------------------

/// Logs what is odd about a loaded `share.toml` without being wrong.
fn warn_about_config(cfg: &ShareConfig) {
    if cfg.apps.is_empty() {
        warn!("no apps configured, guests will get 503 until `waserver reload`");
    }
    if cfg.legacy_transport.is_some() {
        warn!("share.toml has a [transport] section. This is obsolete and can be deleted");
    }
}

/// Produces a future that resolves if the process receives a shutdown signal
/// (`SIGTERM` or `SIGINT`). If the handlers can't be installed, produces a
/// future that never resolves.
pub(crate) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "failed to install SIGTERM handler");
                return std::future::pending::<()>().await;
            }
        };
        let mut int = match signal(SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "failed to install SIGINT handler");
                return std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            _ = term.recv() => info!("received SIGTERM"),
            _ = int.recv() => info!("received SIGINT"),
        }
    }
    #[cfg(windows)]
    {
        if let Err(e) = tokio::signal::ctrl_c().await {
            warn!(error = %e, "failed to listen for Ctrl-C");
            std::future::pending::<()>().await
        }
    }
}
