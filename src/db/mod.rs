//! Asynchronous PostgreSQL access.
//!
//! The UI never touches the database directly. It sends [`DbCommand`]s to a
//! worker task running on the Tokio runtime and polls [`DbEvent`]s back, so a
//! slow query can never freeze a frame.
//!
//! Introspection and migration scripts run one at a time, in order, on the
//! worker's main session. Dashboard queries ([`DbCommand::RunQuery`]) run
//! concurrently on a small pool of extra sessions with the same credentials,
//! so a long report never blocks introspection, and each run can be
//! cancelled on its own.
//!
//! Servers often close idle sessions (`idle_session_timeout`, poolers, admin
//! scripts). With auto-reconnect on (the default), losing the main session
//! is reported as [`DbEvent::SessionClosed`] rather than a disconnect, and
//! the session is reopened when the next command needs it. Nothing is ever
//! replayed except read-only work that is safe to repeat.

pub mod fk_graph;
pub mod introspect;
pub mod remap;

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_postgres::error::ErrorPosition;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::{CancelToken, Client, NoTls, Socket};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::model::{TableMetadata, TableSummary};
use crate::query::{QueryOutput, QueryRequest, executor};

/// Oldest server version whose catalogs the introspection queries support.
pub const MIN_SERVER_VERSION: i32 = 140000;

/// Serialized with libpq's spelling (`disable`, `prefer`, `require`,
/// `verify-full`); the variant names are accepted too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    /// Plain TCP.
    #[serde(alias = "Disable")]
    Disable,
    /// Try TLS, fall back to plain TCP. Certificate not verified (libpq semantics).
    #[default]
    #[serde(alias = "Prefer", alias = "allow")]
    Prefer,
    /// TLS required. Certificate not verified (libpq semantics).
    #[serde(alias = "Require", alias = "verify-ca")]
    Require,
    /// TLS required, certificate chain and host name verified against the
    /// Mozilla root store bundled via `webpki-roots`.
    #[serde(alias = "VerifyFull")]
    VerifyFull,
}

impl SslMode {
    pub const ALL: [SslMode; 4] = [Self::Disable, Self::Prefer, Self::Require, Self::VerifyFull];

    pub fn label(self) -> &'static str {
        match self {
            Self::Disable => "Disable",
            Self::Prefer => "Prefer",
            Self::Require => "Require",
            Self::VerifyFull => "Verify Full",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Disable => "No encryption.",
            Self::Prefer => {
                "Use TLS if the server supports it; the certificate is not verified (like libpq sslmode=prefer)."
            }
            Self::Require => {
                "Always use TLS; the certificate is not verified (like libpq sslmode=require)."
            }
            Self::VerifyFull => {
                "Always use TLS and verify the certificate chain and host name against public CAs (webpki-roots)."
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionParams {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    /// Never persisted to disk.
    #[serde(skip)]
    pub password: String,
    pub ssl_mode: SslMode,
}

impl Default for ConnectionParams {
    fn default() -> Self {
        Self {
            host: "localhost".into(),
            port: 5432,
            database: "postgres".into(),
            user: "postgres".into(),
            password: String::new(),
            ssl_mode: SslMode::Prefer,
        }
    }
}

impl fmt::Debug for ConnectionParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionParams")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .field("ssl_mode", &self.ssl_mode)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub version: String,
    pub version_num: i32,
    pub user: String,
    pub database: String,
    pub tls: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    /// Runs the script; it ends in `ROLLBACK`.
    DryRun,
    /// Runs the script for real; it ends in `COMMIT`.
    Migration,
}

#[derive(Debug)]
pub enum DbCommand {
    Connect(ConnectionParams),
    Disconnect,
    ListTables,
    LoadTable {
        schema: String,
        name: String,
    },
    RunScript {
        kind: ScriptKind,
        sql: String,
    },
    /// Run a dashboard query on a pooled session (concurrently).
    RunQuery(Box<QueryRequest>),
    /// Run a cascade-delete operation on a pooled session (concurrently).
    Purge(Box<fk_graph::PurgeRequest>),
    /// Run a key-remap operation on a pooled session (concurrently).
    Remap(Box<remap::RemapRequest>),
}

#[derive(Debug)]
pub enum DbEvent {
    Connected(ServerInfo),
    ConnectFailed(String),
    /// `Some(reason)` when the connection was lost rather than closed by the user.
    Disconnected(Option<String>),
    /// The server closed the main session (for example `idle_session_timeout`).
    /// Auto-reconnect is on, so the connection still counts as open: the
    /// session is reopened when the next command needs it.
    SessionClosed(String),
    /// Reopening the closed main session has started.
    Reconnecting,
    /// The main session was reopened with the same settings.
    Reconnected(ServerInfo),
    Tables(Result<Vec<TableSummary>, String>),
    TableLoaded(Result<Box<TableMetadata>, String>),
    ScriptFinished {
        kind: ScriptKind,
        result: Result<Duration, String>,
    },
    QueryFinished {
        tab: u64,
        request: u64,
        result: Result<Box<QueryOutput>, String>,
    },
    PurgeFinished {
        tab: u64,
        request: u64,
        result: Result<Box<fk_graph::PurgeResponse>, String>,
    },
    RemapFinished {
        tab: u64,
        request: u64,
        result: Result<Box<remap::RemapResponse>, String>,
    },
}

/// Error from the database layer, rendered with all the detail PostgreSQL
/// provides (SQLSTATE, DETAIL, HINT, CONTEXT, failing line).
#[derive(Debug)]
pub enum DbError {
    Pg(tokio_postgres::Error),
    Message(String),
}

impl From<tokio_postgres::Error> for DbError {
    fn from(e: tokio_postgres::Error) -> Self {
        Self::Pg(e)
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pg(e) => f.write_str(&format_pg_error(e, None)),
            Self::Message(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for DbError {}

/// Render a driver error. With `sql`, a server-reported error position is
/// translated into a line number plus the offending line.
pub fn format_pg_error(e: &tokio_postgres::Error, sql: Option<&str>) -> String {
    let Some(db) = e.as_db_error() else {
        // Connection / protocol errors: include the full source chain.
        let mut msg = e.to_string();
        let mut source = std::error::Error::source(e);
        while let Some(s) = source {
            let text = s.to_string();
            if !msg.contains(&text) {
                msg.push_str(": ");
                msg.push_str(&text);
            }
            source = s.source();
        }
        return msg;
    };

    let mut out = format!(
        "{}: {} (SQLSTATE {})",
        db.severity(),
        db.message(),
        db.code().code()
    );
    if let Some(d) = db.detail() {
        out.push_str(&format!("\nDETAIL: {d}"));
    }
    if let Some(h) = db.hint() {
        out.push_str(&format!("\nHINT: {h}"));
    }
    if let Some(w) = db.where_() {
        out.push_str(&format!("\nCONTEXT: {w}"));
    }
    for (label, value) in [
        ("schema", db.schema()),
        ("table", db.table()),
        ("column", db.column()),
        ("constraint", db.constraint()),
    ] {
        if let Some(v) = value {
            out.push_str(&format!("\n{label}: {v}"));
        }
    }
    if let (Some(ErrorPosition::Original(pos)), Some(sql)) = (db.position(), sql)
        && let Some((line_no, line)) = line_at_char_position(sql, *pos as usize)
    {
        out.push_str(&format!("\nat script line {line_no}: {}", line.trim()));
    }
    out
}

/// 1-based character position -> (1-based line number, line text).
fn line_at_char_position(text: &str, position: usize) -> Option<(usize, &str)> {
    let byte = text.char_indices().nth(position.checked_sub(1)?)?.0;
    let line_no = text[..byte].matches('\n').count() + 1;
    let start = text[..byte].rfind('\n').map_or(0, |i| i + 1);
    let end = text[byte..].find('\n').map_or(text.len(), |i| byte + i);
    Some((line_no, &text[start..end]))
}

// ---- TLS -----------------------------------------------------------------------

/// Accepts any server certificate but still checks the handshake signatures,
/// which is what libpq does for `sslmode=prefer|require`: the connection is
/// encrypted, but not authenticated.
#[derive(Debug)]
struct AcceptAnyServerCert(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_connector(mode: SslMode) -> Result<MakeRustlsConnect, String> {
    // Explicit provider: never depends on which rustls backend features other
    // crates in the tree happen to enable. `ring` is chosen over aws-lc-rs
    // because it builds without CMake/NASM, which keeps static musl and
    // static-CRT MSVC builds simple. rustls deprecates it only because it
    // lacks post-quantum key exchange, which PostgreSQL clients don't need.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    let config = if mode == SslMode::VerifyFull {
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        builder.with_root_certificates(roots).with_no_client_auth()
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert(provider)))
            .with_no_client_auth()
    };
    Ok(MakeRustlsConnect::new(config))
}

/// Cancels the query currently running on the worker's connection.
#[derive(Clone)]
enum Canceller {
    Plain(CancelToken),
    Tls(CancelToken, MakeRustlsConnect),
}

impl Canceller {
    async fn cancel(self) -> Result<(), tokio_postgres::Error> {
        match self {
            Self::Plain(token) => token.cancel_query(NoTls).await,
            Self::Tls(token, tls) => token.cancel_query(tls).await,
        }
    }
}

// ---- worker ----------------------------------------------------------------------

type Notify = Arc<dyn Fn() + Send + Sync>;

/// UI-side handle to the database worker.
#[derive(Clone)]
pub struct DbHandle {
    commands: mpsc::UnboundedSender<DbCommand>,
    canceller: Arc<Mutex<Option<Canceller>>>,
    pool: Arc<QueryPool>,
    auto_reconnect: Arc<AtomicBool>,
    runtime: Handle,
}

impl DbHandle {
    pub fn send(&self, command: DbCommand) {
        // Only fails if the worker is gone (runtime shutting down).
        let _ = self.commands.send(command);
    }

    /// Ask the server to cancel the running statement (like Ctrl+C in psql).
    pub fn cancel_running_query(&self) {
        let canceller = self.canceller.lock().ok().and_then(|c| c.clone());
        if let Some(c) = canceller {
            self.runtime.spawn(async move {
                let _ = c.cancel().await;
            });
        }
    }

    /// Reopen the main session on next use when the server closes it (on by
    /// default). Off: a closed session is reported as a disconnect.
    pub fn set_auto_reconnect(&self, on: bool) {
        self.auto_reconnect.store(on, Ordering::SeqCst);
    }

    /// Cancel one dashboard query run (by its request id), if still running.
    pub fn cancel_query(&self, request: u64) {
        let canceller = self
            .pool
            .running
            .lock()
            .ok()
            .and_then(|r| r.get(&request).cloned());
        if let Some(c) = canceller {
            self.runtime.spawn(async move {
                let _ = c.cancel().await;
            });
        }
    }
}

// ---- dashboard session pool ---------------------------------------------------------

/// Work done on a pooled session.
#[derive(Clone, Copy)]
enum Work<'a> {
    Query(&'a QueryRequest),
    Purge(&'a fk_graph::PurgeRequest),
    Remap(&'a remap::RemapRequest),
}

enum Output {
    Query(QueryOutput),
    Purge(fk_graph::PurgeResponse),
    Remap(remap::RemapResponse),
}

/// Idle sessions kept for reuse.
const MAX_IDLE_SESSIONS: usize = 4;

/// Extra sessions for dashboard queries, opened on demand with the main
/// connection's parameters. A new connect/disconnect bumps `generation`, so
/// sessions belonging to an old connection are never reused.
#[derive(Default)]
struct QueryPool {
    state: Mutex<PoolState>,
    /// Cancellers of runs in progress, by request id.
    running: Mutex<HashMap<u64, Canceller>>,
}

#[derive(Default)]
struct PoolState {
    generation: u64,
    params: Option<ConnectionParams>,
    idle: Vec<(Client, Canceller)>,
}

impl QueryPool {
    /// Forget all sessions (and cancel running queries); `params` are used
    /// for new sessions from now on (`None` = disconnected).
    fn reset(&self, params: Option<ConnectionParams>, runtime: &Handle) {
        if let Ok(mut s) = self.state.lock() {
            s.generation += 1;
            s.params = params;
            s.idle.clear();
        }
        let running: Vec<Canceller> = self
            .running
            .lock()
            .map(|mut r| r.drain().map(|(_, c)| c).collect())
            .unwrap_or_default();
        for c in running {
            runtime.spawn(async move {
                let _ = c.cancel().await;
            });
        }
    }

    async fn run(&self, request: &QueryRequest) -> Result<QueryOutput, String> {
        match self.with_session(Work::Query(request)).await? {
            Output::Query(out) => Ok(out),
            _ => Err("internal error: unexpected result".into()),
        }
    }

    async fn purge(
        &self,
        request: &fk_graph::PurgeRequest,
    ) -> Result<fk_graph::PurgeResponse, String> {
        match self.with_session(Work::Purge(request)).await? {
            Output::Purge(out) => Ok(out),
            _ => Err("internal error: unexpected result".into()),
        }
    }

    async fn remap(&self, request: &remap::RemapRequest) -> Result<remap::RemapResponse, String> {
        match self.with_session(Work::Remap(request)).await? {
            Output::Remap(out) => Ok(out),
            _ => Err("internal error: unexpected result".into()),
        }
    }

    /// Run `work` on a pooled session registered for cancellation under
    /// its request id. Work that changes nothing is retried once on a
    /// fresh session when a reused one turns out to be closed.
    async fn with_session(&self, work: Work<'_>) -> Result<Output, String> {
        let (request, repeatable) = match work {
            Work::Query(r) => (r.request, r.read_only),
            Work::Purge(r) => (r.request, r.op.is_repeatable()),
            Work::Remap(r) => (r.request, r.op.is_repeatable()),
        };
        let (generation, params, idle) = {
            let mut s = self.state.lock().map_err(|_| "session pool unavailable")?;
            let idle = s.idle.pop();
            (s.generation, s.params.clone(), idle)
        };
        let params = params.ok_or("not connected")?;
        let (mut client, mut canceller, mut reused) = match idle {
            Some((c, k)) if !c.is_closed() => (c, k, true),
            _ => {
                let (c, k, _) = open_session(&params, |_| {}).await?;
                (c, k, false)
            }
        };
        let (result, still_wanted) = loop {
            if let Ok(mut r) = self.running.lock() {
                r.insert(request, canceller.clone());
            }
            let result = match work {
                Work::Query(r) => executor::execute(&mut client, r).await.map(Output::Query),
                Work::Purge(r) => fk_graph::run(&mut client, &r.op).await.map(Output::Purge),
                Work::Remap(r) => remap::run(&mut client, &r.op).await.map(Output::Remap),
            };
            let still_wanted = self
                .running
                .lock()
                .map(|mut r| r.remove(&request).is_some())
                .unwrap_or(false);
            // A pooled session the server closed while it sat idle (e.g.
            // idle_session_timeout) can look alive until it is used. Retry
            // once on a fresh session, but only work that cannot have
            // changed anything, so running it again is harmless.
            if result.is_err() && reused && still_wanted && repeatable && client.is_closed() {
                let (c, k, _) = open_session(&params, |_| {}).await?;
                (client, canceller, reused) = (c, k, false);
                continue;
            }
            break (result, still_wanted);
        };

        // Reset anything the work changed (SET, temp tables, ...) before reuse.
        if still_wanted
            && !client.is_closed()
            && client.batch_execute("DISCARD ALL").await.is_ok()
            && let Ok(mut s) = self.state.lock()
            && s.generation == generation
            && s.idle.len() < MAX_IDLE_SESSIONS
        {
            s.idle.push((client, canceller));
        }
        result
    }
}

/// Start the worker. `notify` is called after every event so the UI can
/// repaint (pass `egui::Context::request_repaint`).
pub fn spawn_worker(
    runtime: &Handle,
    notify: impl Fn() + Send + Sync + 'static,
) -> (DbHandle, mpsc::UnboundedReceiver<DbEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (evt_tx, evt_rx) = mpsc::unbounded_channel();
    let canceller = Arc::new(Mutex::new(None));
    let pool = Arc::new(QueryPool::default());
    let auto_reconnect = Arc::new(AtomicBool::new(true));
    let worker = Worker {
        client: None,
        params: None,
        events: evt_tx,
        notify: Arc::new(notify),
        canceller: canceller.clone(),
        generation: Arc::new(AtomicU64::new(0)),
        auto_reconnect: auto_reconnect.clone(),
        pool: pool.clone(),
        runtime: runtime.clone(),
    };
    runtime.spawn(worker.run(cmd_rx));
    (
        DbHandle {
            commands: cmd_tx,
            canceller,
            pool,
            auto_reconnect,
            runtime: runtime.clone(),
        },
        evt_rx,
    )
}

/// Delays before each attempt to reopen a closed main session.
const REOPEN_DELAYS: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_secs(1),
    Duration::from_secs(3),
];

struct Worker {
    client: Option<Client>,
    /// Settings of the current connection (kept to reopen the session).
    params: Option<ConnectionParams>,
    events: mpsc::UnboundedSender<DbEvent>,
    notify: Notify,
    canceller: Arc<Mutex<Option<Canceller>>>,
    /// Incremented whenever the main session is replaced or dropped, so a
    /// stale connection task can't report the loss of an old session.
    generation: Arc<AtomicU64>,
    auto_reconnect: Arc<AtomicBool>,
    pool: Arc<QueryPool>,
    runtime: Handle,
}

impl Worker {
    fn emit(&self, event: DbEvent) {
        let _ = self.events.send(event);
        (self.notify)();
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<DbCommand>) {
        while let Some(command) = commands.recv().await {
            match command {
                DbCommand::Connect(params) => self.connect(params).await,
                DbCommand::Disconnect => {
                    self.drop_client();
                    self.emit(DbEvent::Disconnected(None));
                }
                // Introspection is read-only, so it is retried once if the
                // session turns out to have been closed under it.
                DbCommand::ListTables => {
                    let mut retried = false;
                    let result = loop {
                        let result = match self.session().await {
                            Ok(c) => introspect::list_tables(c).await.map_err(|e| e.to_string()),
                            Err(e) => break Err(e),
                        };
                        if result.is_err() && !retried && self.can_reopen() {
                            retried = true;
                            continue;
                        }
                        break result;
                    };
                    self.emit(DbEvent::Tables(result));
                }
                DbCommand::LoadTable { schema, name } => {
                    let mut retried = false;
                    let result = loop {
                        let result = match self.session().await {
                            Ok(c) => introspect::load_table(c, &schema, &name)
                                .await
                                .map(Box::new)
                                .map_err(|e| e.to_string()),
                            Err(e) => break Err(e),
                        };
                        if result.is_err() && !retried && self.can_reopen() {
                            retried = true;
                            continue;
                        }
                        break result;
                    };
                    self.emit(DbEvent::TableLoaded(result));
                }
                // Scripts are never repeated: if the session dies mid-run the
                // error is reported and the next command reopens it.
                DbCommand::RunScript { kind, sql } => {
                    let result = match self.session().await {
                        Ok(c) => run_script(c, &sql).await,
                        Err(e) => Err(e),
                    };
                    self.emit(DbEvent::ScriptFinished { kind, result });
                }
                DbCommand::RunQuery(request) => {
                    let pool = self.pool.clone();
                    let events = self.events.clone();
                    let notify = self.notify.clone();
                    tokio::spawn(async move {
                        let result = pool.run(&request).await.map(Box::new);
                        let _ = events.send(DbEvent::QueryFinished {
                            tab: request.tab,
                            request: request.request,
                            result,
                        });
                        notify();
                    });
                }
                DbCommand::Purge(request) => {
                    let pool = self.pool.clone();
                    let events = self.events.clone();
                    let notify = self.notify.clone();
                    tokio::spawn(async move {
                        let result = pool.purge(&request).await.map(Box::new);
                        let _ = events.send(DbEvent::PurgeFinished {
                            tab: request.tab,
                            request: request.request,
                            result,
                        });
                        notify();
                    });
                }
                DbCommand::Remap(request) => {
                    let pool = self.pool.clone();
                    let events = self.events.clone();
                    let notify = self.notify.clone();
                    tokio::spawn(async move {
                        let result = pool.remap(&request).await.map(Box::new);
                        let _ = events.send(DbEvent::RemapFinished {
                            tab: request.tab,
                            request: request.request,
                            result,
                        });
                        notify();
                    });
                }
            }
        }
        self.drop_client();
    }

    fn drop_client(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.client = None;
        self.params = None;
        self.pool.reset(None, &self.runtime);
        self.set_canceller(None);
    }

    fn set_canceller(&self, canceller: Option<Canceller>) {
        if let Ok(mut c) = self.canceller.lock() {
            *c = canceller;
        }
    }

    /// The main session, reopened first if the server closed it and
    /// auto-reconnect is on. Otherwise a closed session is a disconnect.
    async fn session(&mut self) -> Result<&mut Client, String> {
        let closed = match &self.client {
            None => return Err("not connected".into()),
            Some(c) => c.is_closed(),
        };
        if closed {
            if !self.auto_reconnect.load(Ordering::SeqCst) {
                self.drop_client();
                let msg = "the connection to the server was lost".to_owned();
                self.emit(DbEvent::Disconnected(Some(msg.clone())));
                return Err(msg);
            }
            self.emit(DbEvent::Reconnecting);
            match self.reopen().await {
                Ok(info) => self.emit(DbEvent::Reconnected(info)),
                Err(e) => {
                    self.drop_client();
                    let msg = format!("the session was closed and reconnecting failed: {e}");
                    self.emit(DbEvent::Disconnected(Some(msg.clone())));
                    return Err(msg);
                }
            }
        }
        self.client.as_mut().ok_or_else(|| "not connected".into())
    }

    /// Whether a failed command can be retried on a reopened session.
    fn can_reopen(&self) -> bool {
        self.auto_reconnect.load(Ordering::SeqCst)
            && self.client.as_ref().is_some_and(Client::is_closed)
    }

    /// Open a new main session with the current settings, retrying a few
    /// times (a restarting server or a network blip). The dashboard pool is
    /// left alone: its sessions are independent.
    async fn reopen(&mut self) -> Result<ServerInfo, String> {
        let params = self.params.clone().ok_or("not connected")?;
        let mut last_error = String::new();
        for delay in REOPEN_DELAYS {
            tokio::time::sleep(delay).await;
            self.generation.fetch_add(1, Ordering::SeqCst);
            match open_session(&params, self.loss_reporter()).await {
                Ok((client, canceller, tls)) => match server_info(&client, tls).await {
                    Ok(info) => {
                        self.client = Some(client);
                        self.set_canceller(Some(canceller));
                        return Ok(info);
                    }
                    Err(e) => last_error = e,
                },
                Err(e) => last_error = e,
            }
        }
        Err(last_error)
    }

    /// Callback for the connection task of the current session: reports its
    /// loss, unless the session has been replaced since.
    fn loss_reporter(&self) -> impl FnOnce(String) + Send + 'static {
        let generation = self.generation.clone();
        let mine = generation.load(Ordering::SeqCst);
        let auto_reconnect = self.auto_reconnect.clone();
        let events = self.events.clone();
        let notify = self.notify.clone();
        move |message: String| {
            if generation.load(Ordering::SeqCst) == mine {
                let event = if auto_reconnect.load(Ordering::SeqCst) {
                    DbEvent::SessionClosed(message)
                } else {
                    DbEvent::Disconnected(Some(message))
                };
                let _ = events.send(event);
                notify();
            }
        }
    }

    async fn connect(&mut self, params: ConnectionParams) {
        self.drop_client();
        match open_session(&params, self.loss_reporter()).await {
            Ok((client, canceller, tls)) => match server_info(&client, tls).await {
                Ok(info) if info.version_num < MIN_SERVER_VERSION => {
                    self.emit(DbEvent::ConnectFailed(format!(
                        "PostgreSQL {} is not supported (14 or newer is required)",
                        info.version
                    )));
                }
                Ok(info) => {
                    self.client = Some(client);
                    self.pool.reset(Some(params.clone()), &self.runtime);
                    self.params = Some(params);
                    self.set_canceller(Some(canceller));
                    self.emit(DbEvent::Connected(info));
                }
                Err(e) => self.emit(DbEvent::ConnectFailed(e)),
            },
            Err(e) => self.emit(DbEvent::ConnectFailed(e)),
        }
    }
}

/// Open a session. The connection task runs on its own; `on_lost` is called
/// with the error if it ends abnormally.
async fn open_session(
    p: &ConnectionParams,
    on_lost: impl FnOnce(String) + Send + 'static,
) -> Result<(Client, Canceller, bool), String> {
    let mut config = tokio_postgres::Config::new();
    config
        .host(&p.host)
        .port(p.port)
        .dbname(&p.database)
        .user(&p.user)
        .application_name("pg-workbench")
        .connect_timeout(Duration::from_secs(15))
        .keepalives(true);
    if !p.password.is_empty() {
        config.password(&p.password);
    }

    let err = |e: tokio_postgres::Error| format_pg_error(&e, None);
    match p.ssl_mode {
        SslMode::Disable => {
            config.ssl_mode(tokio_postgres::config::SslMode::Disable);
            let (client, connection) = config.connect(NoTls).await.map_err(err)?;
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    on_lost(format_pg_error(&e, None));
                }
            });
            let canceller = Canceller::Plain(client.cancel_token());
            Ok((client, canceller, false))
        }
        mode => {
            config.ssl_mode(if mode == SslMode::Prefer {
                tokio_postgres::config::SslMode::Prefer
            } else {
                tokio_postgres::config::SslMode::Require
            });
            let tls = tls_connector(mode)?;
            let (client, connection) = config.connect(tls.clone()).await.map_err(err)?;
            tokio::spawn(async move {
                if let Err(e) = connection.await {
                    on_lost(format_pg_error(&e, None));
                }
            });
            let canceller = Canceller::Tls(client.cancel_token(), tls);
            Ok((client, canceller, mode != SslMode::Prefer))
        }
    }
}

async fn server_info(client: &Client, tls: bool) -> Result<ServerInfo, String> {
    let row = client
        .query_one(
            "SELECT current_user::text, current_database()::text, \
             current_setting('server_version'), current_setting('server_version_num')::int4, \
             COALESCE((SELECT ssl FROM pg_catalog.pg_stat_ssl WHERE pid = pg_backend_pid()), false)",
            &[],
        )
        .await
        .map_err(|e| format_pg_error(&e, None))?;
    Ok(ServerInfo {
        user: row.get(0),
        database: row.get(1),
        version: row.get(2),
        version_num: row.get(3),
        tls: row.get::<_, bool>(4) || tls,
    })
}

/// Execute a multi-statement script with the simple query protocol. On error
/// the open transaction (if any) is rolled back explicitly so the session is
/// usable again.
async fn run_script(client: &Client, sql: &str) -> Result<Duration, String> {
    let started = Instant::now();
    match client.batch_execute(sql).await {
        Ok(()) => Ok(started.elapsed()),
        Err(e) => {
            let msg = format_pg_error(&e, Some(sql));
            let _ = client.batch_execute("ROLLBACK").await;
            Err(msg)
        }
    }
}

// Compile-time check that the TLS connector type satisfies the driver bounds.
#[allow(dead_code)]
fn assert_tls_bounds()
where
    MakeRustlsConnect: MakeTlsConnect<Socket> + Clone + Send + Sync,
    <MakeRustlsConnect as MakeTlsConnect<Socket>>::TlsConnect: TlsConnect<Socket> + Send,
{
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_position_maps_to_line() {
        let sql = "BEGIN;\nSELECT 1;\nSELEC oops;\nCOMMIT;";
        let pos = sql.find("SELEC oops").unwrap() + 1;
        assert_eq!(line_at_char_position(sql, pos), Some((3, "SELEC oops;")));
        assert_eq!(line_at_char_position(sql, 1), Some((1, "BEGIN;")));
        assert_eq!(line_at_char_position(sql, 0), None);
        assert_eq!(line_at_char_position(sql, 10_000), None);
    }

    #[test]
    fn password_is_not_debug_printed() {
        let p = ConnectionParams {
            password: "hunter2".into(),
            ..Default::default()
        };
        assert!(!format!("{p:?}").contains("hunter2"));
    }

    #[test]
    fn tls_configs_build() {
        for mode in [SslMode::Prefer, SslMode::Require, SslMode::VerifyFull] {
            assert!(tls_connector(mode).is_ok());
        }
    }
}
