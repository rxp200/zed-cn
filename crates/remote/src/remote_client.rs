#[cfg(any(test, feature = "test-support"))]
use crate::transport::mock::ConnectGuard;
use crate::{
    SshConnectionOptions,
    command::RemoteCommand,
    protocol::MessageId,
    proxy::ProxyLaunchError,
    transport::{
        docker::{DockerConnectionOptions, DockerExecConnection},
        ssh::SshRemoteConnection,
        wsl::{WslConnectionOptions, WslRemoteConnection},
    },
};
use anyhow::{Context as _, Result, anyhow};
use askpass::EncryptedPassword;
use async_trait::async_trait;
use collections::HashMap;
use futures::{
    Future, FutureExt as _, StreamExt as _,
    channel::{
        mpsc::{self, Sender, UnboundedReceiver, UnboundedSender},
        oneshot,
    },
    future::{BoxFuture, Shared, WeakShared},
    select, select_biased,
    stream::BoxStream,
};
use gpui::{
    App, AppContext as _, AsyncApp, BackgroundExecutor, BorrowAppContext, Context, Entity,
    EventEmitter, FutureExt, Global, Task, TaskExt, WeakEntity,
};
use parking_lot::Mutex;

use release_channel::ReleaseChannel;
use rpc::{
    AnyProtoClient, ErrorExt, ProtoClient, ProtoMessageHandlerSet, RpcError,
    proto::{self, Envelope, EnvelopedMessage, PeerId, RequestMessage, build_typed_envelope},
};
use semver::Version;
use settings::{RegisterSetting, Settings};
use std::{
    collections::VecDeque,
    fmt,
    ops::ControlFlow,
    path::PathBuf,
    sync::{
        Arc, LazyLock, Weak,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};
use util::{
    ResultExt,
    paths::{PathStyle, RemotePathBuf},
};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RemoteOs {
    Linux,
    MacOs,
    Windows,
}

impl RemoteOs {
    pub fn as_str(&self) -> &'static str {
        match self {
            RemoteOs::Linux => "linux",
            RemoteOs::MacOs => "macos",
            RemoteOs::Windows => "windows",
        }
    }

    pub fn is_windows(&self) -> bool {
        matches!(self, RemoteOs::Windows)
    }

    /// A human-readable OS name for telemetry. Matches `client::telemetry::os_name`
    /// ignoring the compositor (as we run headless on remotes).
    pub fn display_name(&self) -> &'static str {
        match self {
            RemoteOs::Linux => "Linux",
            RemoteOs::MacOs => "macOS",
            RemoteOs::Windows => "Windows",
        }
    }
}

impl std::fmt::Display for RemoteOs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RemoteArch {
    X86_64,
    Aarch64,
}

impl RemoteArch {
    pub fn as_str(&self) -> &'static str {
        match self {
            RemoteArch::X86_64 => "x86_64",
            RemoteArch::Aarch64 => "aarch64",
        }
    }
}

impl std::fmt::Display for RemoteArch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Copy, Clone, Debug)]
pub struct RemotePlatform {
    pub os: RemoteOs,
    pub arch: RemoteArch,
}

#[derive(Clone, Debug)]
pub struct CommandTemplate {
    pub program: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
}

/// Whether a command should be run with TTY allocation for interactive use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interactive {
    /// Allocate a pseudo-TTY for interactive terminal use.
    Yes,
    /// Do not allocate a TTY - for commands that communicate via piped stdio.
    No,
}

pub trait RemoteClientDelegate: Send + Sync {
    fn ask_password(
        &self,
        prompt: String,
        tx: oneshot::Sender<EncryptedPassword>,
        cancellation: oneshot::Receiver<()>,
        cx: &mut AsyncApp,
    );
    fn get_download_url(
        &self,
        platform: RemotePlatform,
        release_channel: ReleaseChannel,
        version: Option<Version>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Option<String>>>;
    fn download_server_binary_locally(
        &self,
        platform: RemotePlatform,
        release_channel: ReleaseChannel,
        version: Option<Version>,
        cx: &mut AsyncApp,
    ) -> Task<Result<PathBuf>>;
    fn download_custom_server_binary(
        &self,
        _platform: RemotePlatform,
        _tag: String,
        _cx: &mut AsyncApp,
    ) -> Task<Result<PathBuf>> {
        Task::ready(Err(anyhow::anyhow!(i18n::t!("d92bebe44d248a11"))))
    }
    fn set_status(&self, status: Option<&str>, cx: &mut AsyncApp);
    fn append_connection_log(&self, _line: &str, _cx: &mut AsyncApp) {}
    fn set_transfer_progress(&self, _progress: Option<f32>, _cx: &mut AsyncApp) {}
    fn should_create_managed_ssh_key(&self) -> bool {
        false
    }
}

pub const TEMPORARY_FILES_CAPABILITY: &str = "temporary_files_v1";
pub const SYSTEM_STATS_CAPABILITY: &str = "system_stats_v1";
pub const DOCUMENT_CHUNKS_CAPABILITY: &str = "document_chunks_v1";
pub const MODEL_CHUNKS_CAPABILITY: &str = "model_chunks_v1";
pub const EPUB_ENTRIES_CAPABILITY: &str = "epub_entries_v1";
pub const OFFICE_ENTRIES_CAPABILITY: &str = "office_entries_v1";
pub const CAD_DOCUMENTS_CAPABILITY: &str = "cad_documents_v1";
pub const UPLOAD_CHUNKS_CAPABILITY: &str = "upload_chunks_v1";
pub const DOWNLOAD_CHUNKS_CAPABILITY: &str = "download_chunks_v1";
pub const GIT_OPERATION_CANCELLATION_CAPABILITY: &str = "git_operation_cancellation_v1";
/// The server can list the commits that pushing a branch would send, so the
/// client can show a push preview before running `git push`.
pub const GIT_OUTGOING_COMMITS_CAPABILITY: &str = "git_outgoing_commits_v1";
pub const PERSISTENT_TERMINALS_CAPABILITY: &str = "persistent_terminals_v1";
pub const PERSISTENT_TERMINAL_STREAMING_CAPABILITY: &str = "persistent_terminal_streaming_v1";
/// The server can keep promoted terminals alive independently of a client
/// connection and let other clients of the same account attach them.
pub const HOSTED_TERMINALS_CAPABILITY: &str = "hosted_terminals_v2";
/// The server can create a directory at an arbitrary path outside of any
/// worktree, so the remote project picker can turn a typed new name into a
/// usable project root.
pub const CREATE_REMOTE_DIRECTORY_CAPABILITY: &str = "create_remote_directory_v1";
/// The server can recursively list a worktree directory straight from the
/// filesystem, including directories that the worktree scanner leaves
/// unloaded, so a download is not limited to indexed entries.
pub const LIST_WORKTREE_FILES_CAPABILITY: &str = "list_worktree_files_v1";
pub const DOWNLOAD_BUNDLE_CAPABILITY: &str = "download_bundle_v1";

const MAX_MISSED_HEARTBEATS: usize = 5;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);
// Replaying queued responses can take much longer than an idle heartbeat.
const RECONNECT_SYNC_TIMEOUT: Duration = Duration::from_secs(60);
const INITIAL_CONNECTION_TIMEOUT: Duration =
    Duration::from_secs(if cfg!(debug_assertions) { 5 } else { 60 });
const RECONNECT_HANDSHAKE_TIMEOUT: Duration =
    Duration::from_secs(if cfg!(debug_assertions) { 5 } else { 15 });

/// Keep retrying long enough for temporary network outages to recover instead of
/// exhausting all attempts while the network is still unavailable.
pub const MAX_RECONNECT_ATTEMPTS: usize = 30;
const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

fn reconnect_delay(attempt: usize) -> Duration {
    if attempt <= 1 {
        return Duration::ZERO;
    }

    let exponent = attempt.saturating_sub(2).min(5) as u32;
    INITIAL_RECONNECT_DELAY
        .saturating_mul(1_u32 << exponent)
        .min(MAX_RECONNECT_DELAY)
}

/// A transport that stays usable at least this long counts as a recovered
/// connection. Anything shorter is flapping: the server can accept a transport
/// and drop it again seconds later (for example while another client keeps
/// taking the same session over), and treating that as success would restart
/// the attempt count at 1 and retry forever at the minimum delay.
const STABLE_CONNECTION_DURATION: Duration = Duration::from_secs(60);

/// Every reconnect spawns another ssh process, so a connection that keeps
/// coming back and dying has to be abandoned well before the full retry budget
/// of a plain network outage is spent. Eight short-lived reconnects is enough
/// to prove the session cannot be held, and keeps the retries (and the console
/// windows they may open on Windows) to a couple of minutes.
const MAX_FLAPPING_RECONNECT_ATTEMPTS: usize = 8;

/// Attempt accounting for the current outage, independent of any single
/// transport's lifetime.
struct ReconnectAttempts {
    attempts: usize,
    flapping: usize,
    connected_at: Option<Instant>,
}

impl ReconnectAttempts {
    fn new() -> Self {
        Self {
            attempts: 0,
            flapping: 0,
            connected_at: None,
        }
    }

    /// Records that a transport became ready. The attempt count is only reset
    /// once the connection proves stable, so a reconnect that immediately dies
    /// is treated as a continuation of the same outage.
    fn connected(&mut self, now: Instant) {
        self.connected_at = Some(now);
    }

    fn next(&mut self, now: Instant) -> usize {
        if let Some(at) = self.connected_at.take() {
            if now.saturating_duration_since(at) >= STABLE_CONNECTION_DURATION {
                self.attempts = 0;
                self.flapping = 0;
            } else {
                self.flapping = self.flapping.saturating_add(1);
            }
        }
        self.attempts = self.attempts.saturating_add(1);
        self.attempts
    }

    /// Number of reconnects in this outage that succeeded and then died before
    /// `STABLE_CONNECTION_DURATION` elapsed.
    fn flapping_reconnects(&self) -> usize {
        self.flapping
    }

    /// Returns why automatic reconnection has to stop, if it does.
    fn exhaustion(&self) -> Option<ReconnectExhaustion> {
        if self.flapping > MAX_FLAPPING_RECONNECT_ATTEMPTS {
            Some(ReconnectExhaustion::Flapping)
        } else if self.attempts > MAX_RECONNECT_ATTEMPTS {
            Some(ReconnectExhaustion::Attempts)
        } else {
            None
        }
    }

    /// Used when the user asks for a manual reconnect: that is a new outage by
    /// definition, not a continuation of the automatic retry sequence.
    fn reset(&mut self) {
        *self = Self::new();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReconnectExhaustion {
    /// The retry budget ran out.
    Attempts,
    /// Transports kept being accepted and then lost again.
    Flapping,
}

enum State {
    Connecting,
    Connected {
        remote_connection: Arc<dyn RemoteConnection>,
        delegate: Arc<dyn RemoteClientDelegate>,

        multiplex_task: Task<Result<()>>,
        heartbeat_task: Task<Result<()>>,
    },
    HeartbeatMissed {
        missed_heartbeats: usize,

        remote_connection: Arc<dyn RemoteConnection>,
        delegate: Arc<dyn RemoteClientDelegate>,

        multiplex_task: Task<Result<()>>,
        heartbeat_task: Task<Result<()>>,
    },
    Reconnecting,
    ReconnectFailed {
        remote_connection: Arc<dyn RemoteConnection>,
        delegate: Arc<dyn RemoteClientDelegate>,

        error: anyhow::Error,
        attempts: usize,
    },
    ReconnectExhausted,
    ServerNotRunning,
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connecting => write!(f, "connecting"),
            Self::Connected { .. } => write!(f, "connected"),
            Self::Reconnecting => write!(f, "reconnecting"),
            Self::ReconnectFailed { .. } => write!(f, "reconnect failed"),
            Self::ReconnectExhausted => write!(f, "reconnect exhausted"),
            Self::HeartbeatMissed { .. } => write!(f, "heartbeat missed"),
            Self::ServerNotRunning { .. } => write!(f, "server not running"),
        }
    }
}

impl State {
    fn remote_connection(&self) -> Option<Arc<dyn RemoteConnection>> {
        match self {
            Self::Connected {
                remote_connection, ..
            } => Some(remote_connection.clone()),
            Self::HeartbeatMissed {
                remote_connection, ..
            } => Some(remote_connection.clone()),
            Self::ReconnectFailed {
                remote_connection, ..
            } => Some(remote_connection.clone()),
            _ => None,
        }
    }

    fn can_reconnect(&self) -> bool {
        match self {
            Self::Connected { .. }
            | Self::HeartbeatMissed { .. }
            | Self::ReconnectFailed { .. } => true,
            State::Connecting
            | State::Reconnecting
            | State::ReconnectExhausted
            | State::ServerNotRunning => false,
        }
    }

    fn is_reconnect_failed(&self) -> bool {
        matches!(self, Self::ReconnectFailed { .. })
    }

    fn is_reconnect_exhausted(&self) -> bool {
        matches!(self, Self::ReconnectExhausted { .. })
    }

    fn is_server_not_running(&self) -> bool {
        matches!(self, Self::ServerNotRunning)
    }

    fn is_reconnecting(&self) -> bool {
        matches!(self, Self::Reconnecting { .. })
    }

    fn heartbeat_recovered(self) -> Self {
        match self {
            Self::HeartbeatMissed {
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
                ..
            } => Self::Connected {
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
            },
            _ => self,
        }
    }

    fn heartbeat_missed(self) -> Self {
        match self {
            Self::Connected {
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
            } => Self::HeartbeatMissed {
                missed_heartbeats: 1,
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
            },
            Self::HeartbeatMissed {
                missed_heartbeats,
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
            } => Self::HeartbeatMissed {
                missed_heartbeats: missed_heartbeats + 1,
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
            },
            _ => self,
        }
    }
}

/// The state of the ssh connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected,
    HeartbeatMissed,
    Reconnecting,
    Disconnected,
}

impl ConnectionState {
    pub fn can_reconnect_manually(self) -> bool {
        matches!(self, Self::HeartbeatMissed | Self::Reconnecting)
    }
}

impl From<&State> for ConnectionState {
    fn from(value: &State) -> Self {
        match value {
            State::Connecting => Self::Connecting,
            State::Connected { .. } => Self::Connected,
            State::Reconnecting | State::ReconnectFailed { .. } => Self::Reconnecting,
            State::HeartbeatMissed { .. } => Self::HeartbeatMissed,
            State::ReconnectExhausted => Self::Disconnected,
            State::ServerNotRunning => Self::Disconnected,
        }
    }
}

pub struct RemoteClient {
    client: Arc<ChannelClient>,
    unique_identifier: String,
    connection_options: RemoteConnectionOptions,
    path_style: PathStyle,
    platform: RemotePlatform,
    os_version: Option<String>,
    state: Option<State>,
    reconnect_cancellation: Option<oneshot::Sender<()>>,
    reconnect_status: Option<String>,
    manual_reconnect: bool,
    connection_generation: u64,
    reconnect_attempts: ReconnectAttempts,
}

#[derive(Debug)]
pub enum RemoteClientEvent {
    Disconnected { server_not_running: bool },
    Reconnected,
}

impl EventEmitter<RemoteClientEvent> for RemoteClient {}

/// Identifies the socket on the remote server so that reconnects
/// can re-join the same project.
pub enum ConnectionIdentifier {
    Setup(u64),
    Workspace(i64),
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl ConnectionIdentifier {
    pub fn setup() -> Self {
        Self::Setup(NEXT_ID.fetch_add(1, SeqCst))
    }

    // This string gets used as a socket name on the remote server, and so must
    // be relatively short.
    // The total length of:
    //   /home/{username}/.local/share/zed/server_state/{name}/stdout.sock
    // Must be less than about 100 characters
    //   https://unix.stackexchange.com/questions/367008/why-is-socket-path-length-limited-to-a-hundred-chars
    // So our strings should be at most 20 characters or so.
    //
    // The name is namespaced to the installation that created it: launching a
    // proxy replaces the server that already holds the same identifier, and the
    // ids below are numbered per machine, so without a machine scope two
    // machines connecting to the same remote account would silently kill each
    // other's sessions.
    fn to_string(&self, cx: &App) -> String {
        let identifier_prefix = match ReleaseChannel::global(cx) {
            ReleaseChannel::Stable => "".to_string(),
            release_channel => format!("{}-", release_channel.dev_name()),
        };
        let machine_scope = machine_scope(cx);
        match self {
            Self::Setup(setup_id) => {
                format!("{identifier_prefix}{machine_scope}-setup-{setup_id}")
            }
            Self::Workspace(workspace_id) => {
                format!("{identifier_prefix}{machine_scope}-ws-{workspace_id}")
            }
        }
    }
}

/// How many characters of the installation id namespace remote server session
/// names.
///
/// Eight base 36 digits carry 41 bits, which separates installations by a wide
/// margin while leaving room for the release-channel and Zed CN prefixes within
/// the socket path limit documented on [`ConnectionIdentifier::to_string`].
const MACHINE_SCOPE_LENGTH: usize = 8;

/// Derived from the installation id, and used until that id has been loaded, so
/// that session names are never shared across machines.
static EPHEMERAL_MACHINE_SCOPE: LazyLock<String> =
    LazyLock::new(|| encode_machine_scope(uuid::Uuid::new_v4().as_u128()));

/// Encodes the high bits of an installation id in base 36.
///
/// Base 36 packs more entropy per character than hex, which matters because the
/// result becomes part of a socket path with a hard length limit.
fn encode_machine_scope(installation_id: u128) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut encoded = String::with_capacity(MACHINE_SCOPE_LENGTH);
    let mut remaining = installation_id;
    for _ in 0..MACHINE_SCOPE_LENGTH {
        encoded.push(DIGITS[(remaining % 36) as usize] as char);
        remaining /= 36;
    }
    encoded.chars().rev().collect()
}

/// Namespaces remote server session names to a single installation.
///
/// See [`ConnectionIdentifier::to_string`] for why session names must not be
/// shared between machines.
#[derive(Clone, Default)]
pub struct MachineIdentity(Option<Arc<str>>);

impl Global for MachineIdentity {}

impl MachineIdentity {
    /// Namespaces session names to the installation identified by
    /// `installation_id`, which is ignored when it is not a UUID.
    pub fn new(installation_id: impl AsRef<str>) -> Self {
        let scope = uuid::Uuid::parse_str(installation_id.as_ref())
            .ok()
            .map(|id| encode_machine_scope(id.as_u128()));
        Self(scope.map(|scope| Arc::from(scope.as_str())))
    }
}

/// The namespace remote server session names are scoped to on this
/// installation.
fn machine_scope(cx: &App) -> String {
    cx.try_global::<MachineIdentity>()
        .and_then(|identity| identity.0.clone())
        .map(|scope| scope.to_string())
        .unwrap_or_else(|| EPHEMERAL_MACHINE_SCOPE.clone())
}

#[derive(Clone, Debug, RegisterSetting)]
struct RemoteServerDownloadSettings {
    china_server_adaptation: bool,
    ssh_connections: Vec<settings::SshConnection>,
}

impl Settings for RemoteServerDownloadSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            china_server_adaptation: content.remote.china_server_adaptation.unwrap(),
            ssh_connections: content.remote.ssh_connections.clone().unwrap_or_default(),
        }
    }
}

fn apply_remote_server_download_settings(
    mut connection_options: RemoteConnectionOptions,
    china_server_adaptation: bool,
) -> RemoteConnectionOptions {
    if china_server_adaptation
        && let RemoteConnectionOptions::Ssh(options) = &mut connection_options
    {
        options.upload_binary_over_ssh = true;
    }
    connection_options
}

fn connection_options_with_settings(
    mut connection_options: RemoteConnectionOptions,
    cx: &App,
) -> RemoteConnectionOptions {
    let download_settings = RemoteServerDownloadSettings::try_get(cx);
    let china_server_adaptation = download_settings
        .as_ref()
        .is_some_and(|settings| settings.china_server_adaptation);
    // Restored connections must carry the host's saved transfer preference even
    // though every Zed CN install downloads locally before uploading.
    if let RemoteConnectionOptions::Ssh(options) = &mut connection_options
        && let Some(saved) = download_settings.as_ref().and_then(|settings| {
            settings.ssh_connections.iter().find(|connection| {
                connection.host == options.host.to_string()
                    && connection.username == options.username
                    && connection.port == options.port
            })
        })
    {
        options.upload_binary_over_ssh = saved.upload_binary_over_ssh.unwrap_or(true);
    }
    apply_remote_server_download_settings(connection_options, china_server_adaptation)
}

pub async fn connect(
    connection_options: RemoteConnectionOptions,
    delegate: Arc<dyn RemoteClientDelegate>,
    cx: &mut AsyncApp,
) -> Result<Arc<dyn RemoteConnection>> {
    let connection_options =
        cx.update(|cx| connection_options_with_settings(connection_options, cx));
    cx.update(|cx| {
        cx.update_default_global(|pool: &mut ConnectionPool, cx| {
            pool.connect(connection_options.clone(), None, delegate.clone(), cx)
        })
    })
    .await
    .map_err(|e| e.cloned())
}

/// Returns `true` if the global [`ConnectionPool`] already has a live
/// connection for the given options. Callers can use this to decide
/// whether to show interactive UI (e.g., a password modal) before
/// connecting.
pub fn has_active_connection(opts: &RemoteConnectionOptions, cx: &App) -> bool {
    let opts = connection_options_with_settings(opts.clone(), cx);
    cx.try_global::<ConnectionPool>().is_some_and(|pool| {
        matches!(
            pool.connections.get(&opts),
            Some(ConnectionPoolEntry::Connected(remote))
                if remote.upgrade().is_some_and(|r| !r.has_been_killed())
        )
    })
}

impl RemoteClient {
    pub fn new(
        unique_identifier: ConnectionIdentifier,
        remote_connection: Arc<dyn RemoteConnection>,
        cancellation: oneshot::Receiver<()>,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut App,
    ) -> Task<Result<Option<Entity<Self>>>> {
        let unique_identifier = unique_identifier.to_string(cx);
        cx.spawn(async move |cx| {
            let success = Box::pin(async move {
                let (outgoing_tx, outgoing_rx) = mpsc::unbounded::<Envelope>();
                let (incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
                let (connection_activity_tx, mut connection_activity_rx) =
                    mpsc::channel::<()>(1);

                let client = cx.update(|cx| {
                    ChannelClient::new(
                        incoming_rx,
                        outgoing_tx,
                        cx,
                        "client",
                        remote_connection.has_wsl_interop(),
                    )
                });

                let path_style = remote_connection.path_style();
                let platform = remote_connection.remote_platform();
                let os_version = remote_connection.remote_os_version();
                let connection_options = remote_connection.connection_options();
                let connection_type = connection_options.connection_type();
                let this = cx.new(|_| Self {
                    client: client.clone(),
                    unique_identifier: unique_identifier.clone(),
                    connection_options,
                    path_style,
                    platform,
                    os_version: os_version.clone(),
                    state: Some(State::Connecting),
                    reconnect_cancellation: None,
                    reconnect_status: None,
                    manual_reconnect: false,
                    connection_generation: 0,
                    reconnect_attempts: ReconnectAttempts::new(),
                });

                let session_invalidated = client.session_invalidated.wait();
                let weak_client = this.downgrade();
                cx.spawn(async move |cx| {
                    if let Some(reason) = session_invalidated.await {
                        weak_client
                            .update(cx, |this, cx| {
                                log::error!(
                                    "remote project session {} invalidated: {reason}",
                                    this.unique_identifier
                                );
                                this.set_state(State::ReconnectExhausted, cx);
                            })
                            .log_err();
                    }
                })
                .detach();

                let mut io_task = remote_connection.start_proxy(
                    unique_identifier.clone(),
                    false,
                    incoming_tx,
                    outgoing_rx,
                    client.outgoing_progress.clone(),
                    connection_activity_tx,
                    delegate.clone(),
                    cx,
                );

                delegate.set_status(Some(i18n::t!("ba858e2851c960eb")), cx);
                let mut ready = client
                    .wait_for_remote_started()
                    .with_timeout(INITIAL_CONNECTION_TIMEOUT, cx.background_executor())
                    .await;
                if ready.is_err()
                    && remote_connection.restart_unresponsive_server_on_initial_connect()
                {
                    log::warn!(
                        "Zed CN remote server did not respond during initial connection; restarting it once"
                    );
                    delegate.set_status(
                        Some(i18n::t!("a70e847feae3dd0d")),
                        cx,
                    );
                    drop(io_task);

                    let (retry_outgoing_tx, retry_outgoing_rx) = mpsc::unbounded::<Envelope>();
                    let (retry_incoming_tx, retry_incoming_rx) = mpsc::unbounded::<Envelope>();
                    let (retry_connection_activity_tx, retry_connection_activity_rx) =
                        mpsc::channel::<()>(1);
                    let connection_ready_rx =
                        client.reconnect(retry_incoming_rx, retry_outgoing_tx, cx);
                    connection_activity_rx = retry_connection_activity_rx;
                    io_task = remote_connection.start_proxy(
                        unique_identifier,
                        false,
                        retry_incoming_tx,
                        retry_outgoing_rx,
                        client.outgoing_progress.clone(),
                        retry_connection_activity_tx,
                        delegate.clone(),
                        cx,
                    );
                    delegate.set_status(Some(i18n::t!("fcbad6915676d4f5")), cx);
                    connection_ready_rx
                        .with_timeout(INITIAL_CONNECTION_TIMEOUT, cx.background_executor())
                        .await
                        .log_err();
                    ready = client
                        .wait_for_remote_started()
                        .with_timeout(INITIAL_CONNECTION_TIMEOUT, cx.background_executor())
                        .await;
                }
                match ready {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let mut error = "remote client exited before becoming ready".to_owned();
                        if let Some(status) = io_task.now_or_never() {
                            match status {
                                Ok(exit_code) => {
                                    error.push_str(&format!(", exit_code={exit_code:?}"))
                                }
                                Err(e) => error.push_str(&format!(", error={e:?}")),
                            }
                        }
                        let error = anyhow::anyhow!("{error}");
                        log::error!("failed to establish connection: {}", error);
                        return Err(error);
                    }
                    Err(_) => {
                        let mut error = String::new();
                        if let Some(status) = io_task.now_or_never() {
                            error.push_str("Client exited with ");
                            match status {
                                Ok(exit_code) => {
                                    error.push_str(&format!("exit_code {exit_code:?}"))
                                }
                                Err(e) => error.push_str(&format!("error {e:?}")),
                            }
                        } else {
                            error.push_str("client did not become ready within the timeout");
                        }
                        let error = anyhow::anyhow!("{error}");
                        log::error!("failed to establish connection: {error}");
                        return Err(error);
                    }
                }
                let multiplex_task = Self::monitor(this.downgrade(), io_task, cx);
                if let Err(error) = client.ping(HEARTBEAT_TIMEOUT).await {
                    log::error!("failed to establish connection: {}", error);
                    return Err(error);
                }

                let heartbeat_task = Self::heartbeat(this.downgrade(), connection_activity_rx, cx);

                delegate.set_status(Some(i18n::t!("2d521e949d4a0301")), cx);
                this.update(cx, |this, _| {
                    this.state = Some(State::Connected {
                        remote_connection,
                        delegate,
                        multiplex_task,
                        heartbeat_task,
                    });
                    this.reconnect_attempts.connected(Instant::now());
                });

                // Use the same `remote_*` property schema as the forwarded
                // remote events (see `client::telemetry::report_remote_event`)
                // so all remote-origin telemetry can be queried uniformly.
                telemetry::event!(
                    "Remote Connection Established",
                    remote = true,
                    remote_connection_type = connection_type,
                    remote_os_name = platform.os.display_name(),
                    remote_os_version = os_version,
                    remote_architecture = platform.arch.as_str(),
                );

                Ok(Some(this))
            });

            select! {
                _ = cancellation.fuse() => {
                    Ok(None)
                }
                result = success.fuse() =>  result
            }
        })
    }

    pub fn proto_client_from_channels(
        incoming_rx: mpsc::UnboundedReceiver<Envelope>,
        outgoing_tx: mpsc::UnboundedSender<Envelope>,
        cx: &App,
        name: &'static str,
        has_wsl_interop: bool,
    ) -> AnyProtoClient {
        ChannelClient::new(incoming_rx, outgoing_tx, cx, name, has_wsl_interop).into()
    }

    pub fn shutdown_processes<T: RequestMessage>(
        &mut self,
        shutdown_request: Option<T>,
        executor: BackgroundExecutor,
    ) -> Option<impl Future<Output = ()> + use<T>> {
        let state = self.state.take()?;
        log::info!("shutting down remote processes");

        let State::Connected {
            multiplex_task,
            heartbeat_task,
            remote_connection,
            delegate,
        } = state
        else {
            return None;
        };

        let client = self.client.clone();

        Some(async move {
            if let Some(shutdown_request) = shutdown_request {
                client.send(shutdown_request).log_err();
                // We wait 50ms instead of waiting for a response, because
                // waiting for a response would require us to wait on the main thread
                // which we want to avoid in an `on_app_quit` callback.
                executor.timer(Duration::from_millis(50)).await;
            }

            // Drop `multiplex_task` because it owns our remote_connection_proxy_process, which is a
            // child of master_process.
            drop(multiplex_task);
            // Now drop the rest of state, which kills master process.
            drop(heartbeat_task);
            drop(remote_connection);
            drop(delegate);
        })
    }

    fn reconnect(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let can_reconnect = self
            .state
            .as_ref()
            .map(|state| state.can_reconnect())
            .unwrap_or(false);
        if !can_reconnect {
            let state = if let Some(state) = self.state.as_ref() {
                state.to_string()
            } else {
                "no state set".to_string()
            };
            log::info!(
                "aborting reconnect, because not in state that allows reconnecting: {state}"
            );
            anyhow::bail!(
                "aborting reconnect, because not in state that allows reconnecting: {state}"
            );
        }

        if self.connection_state() == ConnectionState::Connected {
            self.manual_reconnect = false;
        }
        let state = self.state.take().unwrap();
        let (remote_connection, delegate) = match state {
            State::Connected {
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
            }
            | State::HeartbeatMissed {
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
                ..
            } => {
                drop(multiplex_task);
                drop(heartbeat_task);
                (remote_connection, delegate)
            }
            State::ReconnectFailed {
                remote_connection,
                delegate,
                ..
            } => (remote_connection, delegate),
            State::Connecting
            | State::Reconnecting
            | State::ReconnectExhausted
            | State::ServerNotRunning => unreachable!(),
        };

        let attempts = self.reconnect_attempts.next(Instant::now());
        if let Some(exhaustion) = self.reconnect_attempts.exhaustion() {
            match exhaustion {
                ReconnectExhaustion::Flapping => {
                    log::error!(
                        "Remote transports kept dying within {STABLE_CONNECTION_DURATION:?} of reconnecting; \
                         giving up after {} short-lived reconnects",
                        self.reconnect_attempts.flapping_reconnects()
                    );
                }
                ReconnectExhaustion::Attempts => {
                    log::error!(
                        "Failed to reconnect after {} attempts, giving up",
                        MAX_RECONNECT_ATTEMPTS
                    );
                }
            }
            self.set_state(State::ReconnectExhausted, cx);
            return Ok(());
        }

        self.set_state(State::Reconnecting, cx);

        let retry_delay = reconnect_delay(attempts);
        self.set_reconnect_status(
            if retry_delay.is_zero() {
                i18n::t!(
                    "3b8e3b46b9bba533",
                    attempts = attempts,
                    MAX_RECONNECT_ATTEMPTS = MAX_RECONNECT_ATTEMPTS
                )
            } else {
                i18n::t_mix!("d7f8aa509a49ca82"; retry_delay.as_secs(); attempts = attempts, MAX_RECONNECT_ATTEMPTS = MAX_RECONNECT_ATTEMPTS)
            },
            cx,
        );
        if retry_delay.is_zero() {
            log::info!(
                "Trying to reconnect to remote server... Attempt {}",
                attempts
            );
        } else {
            log::info!(
                "Retrying remote server connection in {:?}... Attempt {} of {}",
                retry_delay,
                attempts,
                MAX_RECONNECT_ATTEMPTS
            );
        }

        self.connection_generation = self.connection_generation.wrapping_add(1);
        let unique_identifier = self.unique_identifier.clone();
        let client = self.client.clone();
        let (reconnect_cancellation_tx, reconnect_cancellation_rx) = oneshot::channel();
        self.reconnect_cancellation = Some(reconnect_cancellation_tx);
        let attempt_connection = Arc::new(Mutex::new(remote_connection.clone()));
        let cancelled_connection = attempt_connection.clone();
        let cancelled_delegate = delegate.clone();
        let reconnect_task = cx.spawn(async move |this, cx| {
            let reconnect_attempt = async {
                if !retry_delay.is_zero() {
                    delegate.set_status(
                        Some(&i18n::t_args!(
                            "276b861c8b0e203c",
                            attempts,
                            MAX_RECONNECT_ATTEMPTS,
                            retry_delay.as_secs()
                        )),
                        cx,
                    );
                    cx.background_executor().timer(retry_delay).await;
                }

                this.update(cx, |this, cx| {
                    this.set_reconnect_status(
                        i18n::t!(
                            "dc76dd64a973e5a6",
                            attempts = attempts,
                            MAX_RECONNECT_ATTEMPTS = MAX_RECONNECT_ATTEMPTS
                        ),
                        cx,
                    );
                })
                .log_err();
                delegate.set_status(
                    Some(&i18n::t_args!(
                        "a5800901e1e64f76",
                        attempts,
                        MAX_RECONNECT_ATTEMPTS
                    )),
                    cx,
                );

                macro_rules! failed {
                    ($error:expr, $attempts:expr, $remote_connection:expr, $delegate:expr) => {
                        delegate.set_status(Some(&format!("{error:#}", error = $error)), cx);
                        return State::ReconnectFailed {
                            error: anyhow!($error),
                            attempts: $attempts,
                            remote_connection: $remote_connection,
                            delegate: $delegate,
                        };
                    };
                }

                if let Err(error) = remote_connection
                    .kill()
                    .await
                    .context("Failed to kill remote_connection process")
                {
                    failed!(error, attempts, remote_connection, delegate);
                };

                let connection_options = remote_connection.connection_options();

                let (outgoing_tx, outgoing_rx) = mpsc::unbounded::<Envelope>();
                let (incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
                let (connection_activity_tx, connection_activity_rx) = mpsc::channel::<()>(1);

                let (remote_connection, io_task) = match async {
                    let remote_connection = cx
                        .update_global(|pool: &mut ConnectionPool, cx| {
                            pool.connect(connection_options, Some(remote_connection.remote_platform().os), delegate.clone(), cx)
                        })
                        .await
                        .map_err(|error| error.cloned())?;

                    let io_task = remote_connection.start_proxy(
                        unique_identifier,
                        // Buffered requests reference the existing server's worktree and buffer IDs.
                        // A new server requires a new project, not a transport-only resync.
                        true,
                        incoming_tx,
                        outgoing_rx,
                        client.outgoing_progress.clone(),
                        connection_activity_tx,
                        delegate.clone(),
                        cx,
                    );
                    anyhow::Ok((remote_connection, io_task))
                }
                .await
                {
                    Ok((remote_connection, io_task)) => (remote_connection, io_task),
                    Err(error) => {
                        failed!(error, attempts, remote_connection, delegate);
                    }
                };

                *attempt_connection.lock() = remote_connection.clone();
                this.update(cx, |this, cx| {
                    this.set_reconnect_status(
                        i18n::t!(
                            "cd5a2f1ce1799ed0",
                            attempts = attempts,
                            MAX_RECONNECT_ATTEMPTS = MAX_RECONNECT_ATTEMPTS
                        ),
                        cx,
                    );
                })
                .log_err();
                let (transport_closed_tx, transport_closed_rx) =
                    oneshot::channel::<Option<i32>>();
                let io_task = cx.spawn(async move |_| {
                    let result = io_task.await;
                    let exit_code = result.as_ref().ok().copied();
                    if transport_closed_tx.send(exit_code).is_err() {
                        log::debug!("remote transport completed after session synchronization");
                    }
                    result
                });
                let multiplex_task = Self::monitor(this.clone(), io_task, cx);
                let connection_ready_rx = client.reconnect(incoming_rx, outgoing_tx, cx);
                // Queue the buffered-message flush before waiting for the handshake,
                // so the server cannot discard messages missed while disconnected.
                let resync = client.resync(RECONNECT_SYNC_TIMEOUT);
                let synchronization_started = std::time::Instant::now();
                log::info!("remote reconnect attempt {attempts}: waiting for session synchronization");
                let synchronization_result = async {
                    connection_ready_rx
                        .with_timeout(RECONNECT_HANDSHAKE_TIMEOUT, cx.background_executor())
                        .await
                        .context("Timed out waiting for remote connection")?
                        .context("Remote connection closed before becoming ready")?;
                    synchronize_live_transport(resync, transport_closed_rx).await
                }
                .await;
                if let Err(error) = synchronization_result {
                    // A proxy that exits with the server-not-running code proves the
                    // session is gone; retrying only races a retryable sync failure
                    // against the terminal server-not-running state.
                    if error
                        .downcast_ref::<ProxyLaunchError>()
                        .is_some_and(|error| matches!(error, ProxyLaunchError::ServerNotRunning))
                    {
                        log::warn!(
                            "remote reconnect attempt {attempts}: remote server is not running; ending session"
                        );
                        return State::ServerNotRunning;
                    }
                    log::warn!("remote reconnect attempt {attempts}: session synchronization failed after {:?}: {error:#}", synchronization_started.elapsed());
                    failed!(error, attempts, remote_connection, delegate);
                }
                log::info!("remote reconnect attempt {attempts}: session synchronized after {:?}", synchronization_started.elapsed());
                if client.session_is_invalid.load(SeqCst) {
                    return State::ReconnectExhausted;
                }

                delegate.set_status(Some(i18n::t!("6fc121581f98cbeb")), cx);
                State::Connected {
                    remote_connection,
                    delegate,
                    multiplex_task,
                    heartbeat_task: Self::heartbeat(this.clone(), connection_activity_rx, cx),
                }
            };
            futures::pin_mut!(reconnect_attempt);
            futures::pin_mut!(reconnect_cancellation_rx);
            select! {
                new_state = reconnect_attempt.fuse() => new_state,
                _ = reconnect_cancellation_rx.fuse() => {
                    let remote_connection = cancelled_connection.lock().clone();
                    if let Err(error) = remote_connection.kill().await {
                        log::warn!("failed to stop cancelled reconnect transport: {error:#}");
                    }
                    State::ReconnectFailed {
                        remote_connection,
                        delegate: cancelled_delegate,
                        error: anyhow!("manual reconnect requested"),
                        attempts: 0,
                    }
                },
            }
        });

        cx.spawn(async move |this, cx| {
            let new_state = reconnect_task.await;
            this.update(cx, |this, cx| {
                this.reconnect_cancellation.take();
                let reconnected = this.state_is(State::is_reconnecting)
                    && matches!(&new_state, State::Connected { .. });
                if reconnected {
                    this.reconnect_attempts.connected(Instant::now());
                }
                this.try_set_state(cx, |old_state| {
                    if old_state.is_reconnecting() {
                        match &new_state {
                            State::Connecting
                            | State::Reconnecting
                            | State::HeartbeatMissed { .. }
                            | State::ServerNotRunning => {}
                            State::Connected { .. } => {
                                log::info!("Successfully reconnected");
                            }
                            State::ReconnectFailed {
                                error, attempts, ..
                            } => {
                                log::error!(
                                    "Reconnect attempt {} failed: {:?}. Starting new attempt...",
                                    attempts,
                                    error
                                );
                            }
                            State::ReconnectExhausted => {
                                log::error!("Reconnect attempt failed and all attempts exhausted");
                            }
                        }
                        Some(new_state)
                    } else {
                        None
                    }
                });

                if reconnected {
                    cx.emit(RemoteClientEvent::Reconnected);
                }

                if this.state_is(State::is_reconnect_failed) {
                    this.reconnect(cx)
                } else if this.state_is(State::is_reconnect_exhausted) {
                    Ok(())
                } else {
                    log::debug!("State has transition from Reconnecting into new state while attempting reconnect.");
                    Ok(())
                }
            })
        })
        .detach_and_log_err(cx);

        Ok(())
    }

    fn heartbeat(
        this: WeakEntity<Self>,
        mut connection_activity_rx: mpsc::Receiver<()>,
        cx: &mut AsyncApp,
    ) -> Task<Result<()>> {
        let Ok(client) = this.read_with(cx, |this, _| this.client.clone()) else {
            return Task::ready(Err(anyhow!("remote_connectionRemoteClient lost")));
        };

        cx.spawn(async move |cx| {
            let mut missed_heartbeats = 0;

            let keepalive_timer = cx.background_executor().timer(HEARTBEAT_INTERVAL).fuse();
            futures::pin_mut!(keepalive_timer);

            loop {
                select_biased! {
                    result = connection_activity_rx.next().fuse() => {
                        if result.is_none() {
                            log::warn!("remote heartbeat: connection activity channel has been dropped. stopping.");
                            return Ok(());
                        }

                        if missed_heartbeats != 0 {
                            missed_heartbeats = 0;
                            let result = this.update(cx, |this, cx| {
                                this.handle_heartbeat_result(missed_heartbeats, cx)
                            })?;
                            if result.is_break() {
                                return Ok(());
                            }
                        }
                        continue;
                    }
                    _ = keepalive_timer => {
                        log::debug!("Sending heartbeat to server...");

                        let result = select_biased! {
                            ping_result = client.ping(HEARTBEAT_TIMEOUT).fuse() => {
                                ping_result
                            }
                            activity = connection_activity_rx.next().fuse() => {
                                if activity.is_none() {
                                    anyhow::bail!("remote connection activity channel closed during heartbeat");
                                }
                                Ok(())
                            }
                        };

                        if result.is_err() {
                            missed_heartbeats += 1;
                            log::warn!(
                                "No heartbeat from server after {:?}. Missed heartbeat {} out of {}.",
                                HEARTBEAT_TIMEOUT,
                                missed_heartbeats,
                                MAX_MISSED_HEARTBEATS
                            );
                        } else if missed_heartbeats != 0 {
                            missed_heartbeats = 0;
                        } else {
                            keepalive_timer.set(cx.background_executor().timer(HEARTBEAT_INTERVAL).fuse());
                            continue;
                        }

                        let result = this.update(cx, |this, cx| {
                            this.handle_heartbeat_result(missed_heartbeats, cx)
                        })?;
                        if result.is_break() {
                            return Ok(());
                        }
                    }
                }

                keepalive_timer.set(cx.background_executor().timer(HEARTBEAT_INTERVAL).fuse());
            }
        })
    }

    fn handle_heartbeat_result(
        &mut self,
        missed_heartbeats: usize,
        cx: &mut Context<Self>,
    ) -> ControlFlow<()> {
        if missed_heartbeats > 0 && self.connection_state() == ConnectionState::Connected {
            self.manual_reconnect = false;
        }
        let state = self.state.take().unwrap();
        let next_state = if missed_heartbeats > 0 {
            state.heartbeat_missed()
        } else {
            state.heartbeat_recovered()
        };

        self.set_state(next_state, cx);

        if missed_heartbeats >= MAX_MISSED_HEARTBEATS {
            log::error!(
                "Missed last {} heartbeats. Reconnecting...",
                missed_heartbeats
            );

            self.reconnect(cx)
                .context("failed to start reconnect process after missing heartbeats")
                .log_err();
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    fn monitor(
        this: WeakEntity<Self>,
        io_task: Task<Result<i32>>,
        cx: &AsyncApp,
    ) -> Task<Result<()>> {
        let generation = match this.read_with(cx, |this, _| this.connection_generation) {
            Ok(generation) => generation,
            Err(error) => return Task::ready(Err(error)),
        };
        cx.spawn(async move |cx| {
            let result = io_task.await;
            if !this.read_with(cx, |this, _| this.connection_generation == generation)? {
                log::debug!("ignoring obsolete remote transport completion");
                return Ok(());
            }

            match result {
                Ok(exit_code) => {
                    if let Some(error) = ProxyLaunchError::from_exit_code(exit_code) {
                        match error {
                            ProxyLaunchError::ServerNotRunning => {
                                log::error!("failed to reconnect because server is not running");
                                this.update(cx, |this, cx| {
                                    this.set_state(State::ServerNotRunning, cx);
                                })?;
                            }
                        }
                    } else {
                        log::error!(
                            "proxy process terminated unexpectedly: {exit_code} (transport generation {generation})"
                        );
                        this.update(cx, |this, cx| {
                            if !this.state_is(State::is_reconnecting) {
                                this.reconnect(cx).log_err();
                            }
                        })?;
                    }
                }
                Err(error) => {
                    log::warn!(
                        "remote io task died with error: {:?}. reconnecting...",
                        error
                    );
                    this.update(cx, |this, cx| {
                        if !this.state_is(State::is_reconnecting) {
                            this.reconnect(cx).log_err();
                        }
                    })?;
                }
            }

            Ok(())
        })
    }

    fn state_is(&self, check: impl FnOnce(&State) -> bool) -> bool {
        self.state.as_ref().is_some_and(check)
    }

    fn try_set_state(&mut self, cx: &mut Context<Self>, map: impl FnOnce(&State) -> Option<State>) {
        let new_state = self.state.as_ref().and_then(map);
        if let Some(new_state) = new_state {
            self.state.replace(new_state);
            cx.notify();
        }
    }

    fn set_state(&mut self, state: State, cx: &mut Context<Self>) {
        log::info!("setting state to '{state}'");

        let is_reconnect_exhausted = state.is_reconnect_exhausted();
        let is_server_not_running = state.is_server_not_running();
        self.state.replace(state);

        if is_reconnect_exhausted || is_server_not_running {
            self.client.response_channels.lock().clear();
            self.client.stream_response_channels.lock().clear();
            self.client.outgoing_progress.lock().clear();
            if self.client.session_is_invalid.load(SeqCst) {
                self.client.buffer.lock().clear();
            }
            cx.emit(RemoteClientEvent::Disconnected {
                server_not_running: is_server_not_running,
            });
        }
        cx.notify();
    }

    pub fn shell(&self) -> Option<String> {
        Some(self.remote_connection()?.shell())
    }

    pub fn default_system_shell(&self) -> Option<String> {
        Some(self.remote_connection()?.default_system_shell())
    }

    pub fn shares_network_interface(&self) -> bool {
        self.remote_connection()
            .map_or(false, |connection| connection.shares_network_interface())
    }

    pub fn has_wsl_interop(&self) -> bool {
        self.remote_connection()
            .map_or(false, |connection| connection.has_wsl_interop())
    }

    pub fn build_command(
        &self,
        program: Option<String>,
        args: &[String],
        env: &HashMap<String, String>,
        working_dir: Option<String>,
        port_forward: Option<(u16, String, u16)>,
        interactive: Interactive,
    ) -> Result<CommandTemplate> {
        let Some(connection) = self.remote_connection() else {
            return Err(anyhow!("no remote connection"));
        };
        connection.build_command(program, args, env, working_dir, port_forward, interactive)
    }

    pub fn build_stdio_command(
        &self,
        command: RemoteCommand,
    ) -> Result<(CommandTemplate, Vec<u8>)> {
        let Some(connection) = self.remote_connection() else {
            return Err(anyhow!("no remote connection"));
        };
        connection.build_stdio_command(command)
    }

    pub fn build_forward_ports_command(
        &self,
        forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate> {
        let Some(connection) = self.remote_connection() else {
            return Err(anyhow!("no remote connection"));
        };
        connection.build_forward_ports_command(forwards)
    }

    pub fn build_reverse_forward_ports_command(
        &self,
        forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate> {
        let Some(connection) = self.remote_connection() else {
            return Err(anyhow!("no remote connection"));
        };
        connection.build_reverse_forward_ports_command(forwards)
    }

    pub fn upload_directory(
        &self,
        src_path: PathBuf,
        dest_path: RemotePathBuf,
        cx: &App,
    ) -> Task<Result<()>> {
        let Some(connection) = self.remote_connection() else {
            return Task::ready(Err(anyhow!("no remote connection")));
        };
        connection.upload_directory(src_path, dest_path, cx)
    }

    pub fn proto_client(&self) -> AnyProtoClient {
        self.client.clone().into()
    }

    pub fn supports_temporary_files(&self) -> bool {
        self.client.supports_temporary_files.load(SeqCst)
    }

    pub fn supports_system_stats(&self) -> bool {
        self.client.supports_system_stats.load(SeqCst)
    }

    pub fn supports_epub_entries(&self) -> bool {
        self.client.supports_epub_entries.load(SeqCst)
    }

    pub fn supports_office_entries(&self) -> bool {
        self.client.supports_office_entries.load(SeqCst)
    }

    pub fn supports_model_chunks(&self) -> bool {
        self.client.supports_model_chunks.load(SeqCst)
    }

    pub fn supports_document_chunks(&self) -> bool {
        self.client.supports_document_chunks.load(SeqCst)
    }

    pub fn supports_cad_documents(&self) -> bool {
        self.client.supports_cad_documents.load(SeqCst)
    }

    pub fn supports_upload_chunks(&self) -> bool {
        self.client.supports_upload_chunks.load(SeqCst)
    }

    pub fn supports_download_chunks(&self) -> bool {
        self.client.supports_download_chunks.load(SeqCst)
    }

    pub fn supports_git_operation_cancellation(&self) -> bool {
        self.client.supports_git_operation_cancellation.load(SeqCst)
    }

    pub fn supports_git_outgoing_commits(&self) -> bool {
        self.client.supports_git_outgoing_commits.load(SeqCst)
    }

    pub fn supports_persistent_terminals(&self) -> bool {
        self.client.supports_persistent_terminals.load(SeqCst)
    }

    pub fn supports_persistent_terminal_streaming(&self) -> bool {
        self.client
            .supports_persistent_terminal_streaming
            .load(SeqCst)
    }

    pub fn supports_hosted_terminals(&self) -> bool {
        self.client.supports_hosted_terminals.load(SeqCst)
    }

    pub fn supports_create_remote_directory(&self) -> bool {
        self.client.supports_create_remote_directory.load(SeqCst)
    }

    pub fn supports_list_worktree_files(&self) -> bool {
        self.client.supports_list_worktree_files.load(SeqCst)
    }

    pub fn supports_download_bundle(&self) -> bool {
        self.client.supports_download_bundle.load(SeqCst)
    }

    pub fn host_terminal(
        &self,
        server_instance_id: String,
        terminal_id: String,
        name: String,
    ) -> impl Future<Output = Result<proto::HostTerminalResponse>> + use<> {
        let client = self.proto_client();
        async move {
            client
                .request(proto::HostTerminal {
                    server_instance_id,
                    terminal_id,
                    name,
                    attachment_id: String::new(),
                })
                .await
        }
    }

    pub fn list_hosted_terminals(
        &self,
        canonical_root: String,
    ) -> impl Future<Output = Result<proto::ListHostedTerminalsResponse>> + use<> {
        let client = self.proto_client();
        async move {
            client
                .request(proto::ListHostedTerminals { canonical_root })
                .await
        }
    }

    pub fn attach_hosted_terminal(
        &self,
        canonical_root: String,
        session_id: String,
    ) -> impl Future<Output = Result<proto::AttachHostedTerminalResponse>> + use<> {
        let client = self.proto_client();
        async move {
            client
                .request(proto::AttachHostedTerminal {
                    canonical_root,
                    session_id,
                })
                .await
        }
    }

    pub fn unhost_terminal(&self, terminal_id: String) -> impl Future<Output = Result<()>> + use<> {
        let supported = self.supports_hosted_terminals();
        let client = self.proto_client();
        async move {
            anyhow::ensure!(
                supported,
                "remote server does not support cancelling terminal hosting; update the server"
            );
            client
                .request(proto::UnhostTerminal {
                    terminal_id,
                    attachment_id: String::new(),
                })
                .await?;
            Ok(())
        }
    }

    pub fn take_hosted_terminal_control(
        &self,
        session_id: String,
        terminal_id: String,
    ) -> impl Future<Output = Result<proto::TakeHostedTerminalControlResponse>> + use<> {
        let client = self.proto_client();
        async move {
            client
                .request(proto::TakeHostedTerminalControl {
                    session_id,
                    terminal_id,
                    attachment_id: String::new(),
                })
                .await
        }
    }

    pub fn detach_hosted_terminal(
        &self,
        session_id: String,
    ) -> impl Future<Output = Result<()>> + use<> {
        let client = self.proto_client();
        async move {
            client
                .request(proto::DetachHostedTerminal {
                    session_id,
                    attachment_id: String::new(),
                })
                .await
                .map(|_: proto::Ack| ())
        }
    }

    pub fn rename_hosted_terminal(
        &self,
        session_id: String,
        name: String,
    ) -> impl Future<Output = Result<()>> + use<> {
        let client = self.proto_client();
        async move {
            client
                .request(proto::RenameHostedTerminal {
                    session_id,
                    name,
                    attachment_id: String::new(),
                })
                .await
                .map(|_: proto::Ack| ())
        }
    }

    pub fn terminate_hosted_terminal(
        &self,
        session_id: String,
    ) -> impl Future<Output = Result<()>> + use<> {
        let client = self.proto_client();
        async move {
            client
                .request(proto::TerminateHostedTerminal {
                    session_id,
                    attachment_id: String::new(),
                })
                .await
                .map(|_: proto::Ack| ())
        }
    }

    pub fn delete_hosted_terminal(
        &self,
        session_id: String,
    ) -> impl Future<Output = Result<()>> + use<> {
        let client = self.proto_client();
        async move {
            client
                .request(proto::DeleteHostedTerminal {
                    session_id,
                    attachment_id: String::new(),
                })
                .await
                .map(|_: proto::Ack| ())
        }
    }

    pub fn system_stats(
        &self,
    ) -> impl Future<Output = Result<proto::GetSystemStatsResponse>> + use<> {
        self.proto_client().request(proto::GetSystemStats {})
    }

    pub fn connection_options(&self) -> RemoteConnectionOptions {
        self.connection_options.clone()
    }

    pub fn connection(&self) -> Option<Arc<dyn RemoteConnection>> {
        if let State::Connected {
            remote_connection, ..
        } = self.state.as_ref()?
        {
            Some(remote_connection.clone())
        } else {
            None
        }
    }

    pub fn connection_state(&self) -> ConnectionState {
        self.state
            .as_ref()
            .map(ConnectionState::from)
            .unwrap_or(ConnectionState::Disconnected)
    }

    pub fn reconnect_status(&self) -> Option<&str> {
        self.reconnect_status.as_deref()
    }

    pub fn was_manual_reconnect(&self) -> bool {
        self.manual_reconnect
    }

    fn set_reconnect_status(&mut self, status: String, cx: &mut Context<Self>) {
        self.reconnect_status = Some(status);
        cx.notify();
    }

    pub fn reconnect_now(&mut self, cx: &mut Context<Self>) -> Result<()> {
        match self.connection_state() {
            ConnectionState::HeartbeatMissed => {
                self.manual_reconnect = true;
                self.reconnect_attempts.reset();
                self.reconnect(cx)
            }
            ConnectionState::Reconnecting => {
                let cancellation = self
                    .reconnect_cancellation
                    .take()
                    .context("no active reconnect attempt to restart")?;
                cancellation
                    .send(())
                    .map_err(|_| anyhow!("active reconnect attempt already completed"))?;
                self.manual_reconnect = true;
                self.reconnect_attempts.reset();
                self.set_reconnect_status(i18n::t!("91c3abeadad40be2").into(), cx);
                Ok(())
            }
            state => anyhow::bail!("cannot reconnect manually while connection is {state:?}"),
        }
    }

    pub fn is_disconnected(&self) -> bool {
        self.connection_state() == ConnectionState::Disconnected
    }

    pub fn path_style(&self) -> PathStyle {
        self.path_style
    }

    /// The platform (OS and architecture) of the remote host, detected during
    /// connection setup.
    pub fn remote_platform(&self) -> RemotePlatform {
        self.platform
    }

    /// The OS version of the remote host (e.g. `"ubuntu 24.04"`), detected
    /// during connection setup. `None` if it could not be determined.
    pub fn remote_os_version(&self) -> Option<String> {
        self.os_version.clone()
    }

    /// A stable identifier for the kind of remote connection (e.g. `"ssh"`,
    /// `"wsl"`, `"docker"`, `"podman"`).
    pub fn connection_type(&self) -> &'static str {
        self.connection_options.connection_type()
    }

    /// Forcibly disconnects from the remote server by killing the underlying connection.
    /// This will trigger the reconnection logic if reconnection attempts remain.
    /// Useful for testing reconnection behavior in real environments.
    pub fn force_disconnect(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let Some(connection) = self.remote_connection() else {
            return Task::ready(Err(anyhow!("no active remote connection to disconnect")));
        };

        log::info!("force_disconnect: killing remote connection");

        cx.spawn(async move |_, _| {
            connection.kill().await?;
            Ok(())
        })
    }

    /// Simulates a timeout by pausing heartbeat responses.
    /// This will cause heartbeat failures and eventually trigger reconnection
    /// after MAX_MISSED_HEARTBEATS are missed.
    /// Useful for testing timeout behavior in real environments.
    pub fn force_heartbeat_timeout(&mut self, attempts: usize, cx: &mut Context<Self>) {
        log::info!("force_heartbeat_timeout: triggering heartbeat failure state");

        if let Some(State::Connected {
            remote_connection,
            delegate,
            multiplex_task,
            heartbeat_task,
        }) = self.state.take()
        {
            self.set_state(
                if attempts == 0 {
                    State::HeartbeatMissed {
                        missed_heartbeats: MAX_MISSED_HEARTBEATS,
                        remote_connection,
                        delegate,
                        multiplex_task,
                        heartbeat_task,
                    }
                } else {
                    State::ReconnectFailed {
                        remote_connection,
                        delegate,
                        error: anyhow!("forced heartbeat timeout"),
                        attempts,
                    }
                },
                cx,
            );

            self.reconnect(cx)
                .context("failed to start reconnect after forced timeout")
                .log_err();
        } else {
            log::warn!("force_heartbeat_timeout: not in Connected state, ignoring");
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn force_server_not_running(&mut self, cx: &mut Context<Self>) {
        self.set_state(State::ServerNotRunning, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn simulate_disconnect(&self, client_cx: &mut App) -> Task<()> {
        let opts = self.connection_options();
        client_cx.spawn(async move |cx| {
            let connection = cx.update_global(|c: &mut ConnectionPool, _| {
                if let Some(ConnectionPoolEntry::Connected(c)) = c.connections.get(&opts) {
                    if let Some(connection) = c.upgrade() {
                        connection
                    } else {
                        panic!("connection was dropped")
                    }
                } else {
                    panic!("missing test connection")
                }
            });

            connection.simulate_disconnect(cx);
        })
    }

    /// Creates a mock connection pair for testing.
    ///
    /// This is the recommended way to create mock remote connections for tests.
    /// It returns the `MockConnectionOptions` (which can be passed to create a
    /// `HeadlessProject`), an `AnyProtoClient` for the server side and a
    /// `ConnectGuard` for the client side which blocks the connection from
    /// being established until dropped.
    ///
    /// # Example
    /// ```ignore
    /// let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
    /// // Set up HeadlessProject with server_session...
    /// drop(connect_guard);
    /// let client = RemoteClient::fake_client(opts, cx).await;
    /// ```
    #[cfg(any(test, feature = "test-support"))]
    pub fn fake_server(
        client_cx: &mut gpui::TestAppContext,
        server_cx: &mut gpui::TestAppContext,
    ) -> (RemoteConnectionOptions, AnyProtoClient, ConnectGuard) {
        use crate::transport::mock::MockConnection;
        let (opts, server_client, connect_guard) = MockConnection::new(client_cx, server_cx);
        (opts.into(), server_client, connect_guard)
    }

    /// Registers a new mock server for existing connection options.
    ///
    /// Use this to simulate reconnection: after forcing a disconnect, register
    /// a new server so the next `connect()` call succeeds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fake_server_with_opts(
        opts: &RemoteConnectionOptions,
        client_cx: &mut gpui::TestAppContext,
        server_cx: &mut gpui::TestAppContext,
    ) -> (AnyProtoClient, ConnectGuard) {
        use crate::transport::mock::MockConnection;
        let mock_opts = match opts {
            RemoteConnectionOptions::Mock(mock_opts) => mock_opts.clone(),
            _ => panic!("fake_server_with_opts requires Mock connection options"),
        };
        MockConnection::new_with_opts(mock_opts, client_cx, server_cx)
    }

    /// Creates a `RemoteClient` connected to a mock server.
    ///
    /// Call `fake_server` first to get the connection options, set up the
    /// `HeadlessProject` with the server session, then call this method
    /// to create the client.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn connect_mock(
        opts: RemoteConnectionOptions,
        client_cx: &mut gpui::TestAppContext,
    ) -> Entity<Self> {
        assert!(matches!(opts, RemoteConnectionOptions::Mock(..)));
        use crate::transport::mock::MockDelegate;
        let (_tx, rx) = oneshot::channel();
        let mut cx = client_cx.to_async();
        let connection = connect(opts, Arc::new(MockDelegate), &mut cx)
            .await
            .unwrap();
        client_cx
            .update(|cx| {
                Self::new(
                    ConnectionIdentifier::setup(),
                    connection,
                    rx,
                    Arc::new(MockDelegate),
                    cx,
                )
            })
            .await
            .unwrap()
            .unwrap()
    }

    /// Builds a connected entity without a proxy, monitor or heartbeat for client UI tests.
    #[cfg(feature = "test-support")]
    pub async fn test_connected_ssh(client_cx: &mut gpui::TestAppContext) -> Entity<Self> {
        let mut server_cx = client_cx.new_app();
        let (options, _, guard) = Self::fake_server(client_cx, &mut server_cx);
        drop(guard);
        let connection = connect(
            options,
            Arc::new(crate::transport::mock::MockDelegate),
            &mut client_cx.to_async(),
        )
        .await
        .unwrap();
        client_cx.new(|cx| {
            let (outgoing_tx, _) = mpsc::unbounded();
            let (_, incoming_rx) = mpsc::unbounded();
            Self {
                client: ChannelClient::new(incoming_rx, outgoing_tx, cx, "forwarding-test", false),
                unique_identifier: "forwarding-test".into(),
                connection_options: RemoteConnectionOptions::Ssh(Default::default()),
                path_style: connection.path_style(),
                platform: connection.remote_platform(),
                os_version: None,
                state: Some(State::Connected {
                    remote_connection: connection,
                    delegate: Arc::new(crate::transport::mock::MockDelegate),
                    multiplex_task: Task::ready(Ok(())),
                    heartbeat_task: Task::ready(Ok(())),
                }),
                reconnect_cancellation: None,
                reconnect_status: None,
                manual_reconnect: false,
                connection_generation: 0,
                reconnect_attempts: ReconnectAttempts::new(),
            }
        })
    }

    /// Controlled connection changes for UI observers, not a production reconnect simulation.
    #[cfg(feature = "test-support")]
    pub fn set_connection_for_test(
        &mut self,
        connection: Option<Arc<dyn RemoteConnection>>,
        cx: &mut Context<Self>,
    ) {
        self.state = Some(match connection {
            Some(remote_connection) => State::Connected {
                remote_connection,
                delegate: Arc::new(crate::transport::mock::MockDelegate),
                multiplex_task: Task::ready(Ok(())),
                heartbeat_task: Task::ready(Ok(())),
            },
            None => State::Reconnecting,
        });
        cx.notify();
    }

    pub fn remote_connection(&self) -> Option<Arc<dyn RemoteConnection>> {
        self.state
            .as_ref()
            .and_then(|state| state.remote_connection())
    }
}

enum ConnectionPoolEntry {
    Connecting(WeakShared<Task<Result<Arc<dyn RemoteConnection>, Arc<anyhow::Error>>>>),
    Connected(Weak<dyn RemoteConnection>),
}

#[derive(Default)]
struct ConnectionPool {
    connections: HashMap<RemoteConnectionOptions, ConnectionPoolEntry>,
}

impl Global for ConnectionPool {}

impl ConnectionPool {
    fn connect(
        &mut self,
        opts: RemoteConnectionOptions,
        known_os: Option<RemoteOs>,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut App,
    ) -> Shared<Task<Result<Arc<dyn RemoteConnection>, Arc<anyhow::Error>>>> {
        let connection = self.connections.get(&opts);
        match connection {
            Some(ConnectionPoolEntry::Connecting(task)) => {
                if let Some(task) = task.upgrade() {
                    log::debug!("Connecting task is still alive");
                    cx.spawn(async move |cx| {
                        delegate.set_status(Some(i18n::t!("e16c88a58ccad899")), cx)
                    })
                    .detach();
                    return task;
                }
                log::debug!("Connecting task is dead, removing it and restarting a connection");
                self.connections.remove(&opts);
            }
            Some(ConnectionPoolEntry::Connected(remote)) => {
                if let Some(remote) = remote.upgrade()
                    && !remote.has_been_killed()
                {
                    log::debug!("Connection is still alive");
                    return Task::ready(Ok(remote)).shared();
                }
                log::debug!("Connection is dead, removing it and restarting a connection");
                self.connections.remove(&opts);
            }
            None => {
                log::debug!("No existing connection found, starting a new one");
            }
        }

        let task = cx
            .spawn({
                let opts = opts.clone();
                let delegate = delegate.clone();
                async move |cx| {
                    let connection = match opts.clone() {
                        RemoteConnectionOptions::Ssh(opts) => {
                            SshRemoteConnection::new(opts, known_os, delegate, cx)
                                .await
                                .map(|connection| Arc::new(connection) as Arc<dyn RemoteConnection>)
                        }
                        RemoteConnectionOptions::Wsl(opts) => {
                            WslRemoteConnection::new(opts, delegate, cx)
                                .await
                                .map(|connection| Arc::new(connection) as Arc<dyn RemoteConnection>)
                        }
                        RemoteConnectionOptions::Docker(opts) => {
                            DockerExecConnection::new(opts, delegate, cx)
                                .await
                                .map(|connection| Arc::new(connection) as Arc<dyn RemoteConnection>)
                        }
                        #[cfg(any(test, feature = "test-support"))]
                        RemoteConnectionOptions::Mock(opts) => match cx.update(|cx| {
                            cx.default_global::<crate::transport::mock::MockConnectionRegistry>()
                                .take(&opts)
                        }) {
                            Some(connection) => Ok(connection.await as Arc<dyn RemoteConnection>),
                            None => Err(anyhow!(
                                "Mock connection not found. Call MockConnection::new() first."
                            )),
                        },
                    };

                    cx.update_global(|pool: &mut Self, _| {
                        debug_assert!(matches!(
                            pool.connections.get(&opts),
                            Some(ConnectionPoolEntry::Connecting(_))
                        ));
                        match connection {
                            Ok(connection) => {
                                pool.connections.insert(
                                    opts.clone(),
                                    ConnectionPoolEntry::Connected(Arc::downgrade(&connection)),
                                );
                                Ok(connection)
                            }
                            Err(error) => {
                                pool.connections.remove(&opts);
                                Err(Arc::new(error))
                            }
                        }
                    })
                }
            })
            .shared();
        if let Some(task) = task.downgrade() {
            self.connections
                .insert(opts.clone(), ConnectionPoolEntry::Connecting(task));
        }
        task
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum RemoteConnectionOptions {
    Ssh(SshConnectionOptions),
    Wsl(WslConnectionOptions),
    Docker(DockerConnectionOptions),
    #[cfg(any(test, feature = "test-support"))]
    Mock(crate::transport::mock::MockConnectionOptions),
}

impl RemoteConnectionOptions {
    pub fn display_name(&self) -> String {
        match self {
            RemoteConnectionOptions::Ssh(opts) => opts
                .nickname
                .clone()
                .unwrap_or_else(|| opts.host.to_string()),
            RemoteConnectionOptions::Wsl(opts) => opts.distro_name.clone(),
            RemoteConnectionOptions::Docker(opts) => {
                if opts.use_podman {
                    format!("[podman] {}", opts.name)
                } else {
                    opts.name.clone()
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            RemoteConnectionOptions::Mock(opts) => format!("mock-{}", opts.id),
        }
    }

    /// A stable identifier for the kind of remote connection, suitable for
    /// telemetry (e.g. `"ssh"`, `"wsl"`, `"docker"`, `"podman"`).
    pub fn connection_type(&self) -> &'static str {
        match self {
            RemoteConnectionOptions::Ssh(_) => "ssh",
            RemoteConnectionOptions::Wsl(_) => "wsl",
            RemoteConnectionOptions::Docker(opts) => {
                if opts.use_podman {
                    "podman"
                } else {
                    "docker"
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            RemoteConnectionOptions::Mock(_) => "mock",
        }
    }

    pub fn host(&self) -> String {
        match self {
            RemoteConnectionOptions::Ssh(opts) => opts.host.to_string(),
            RemoteConnectionOptions::Wsl(opts) => opts.distro_name.clone(),
            RemoteConnectionOptions::Docker(opts) => opts.name.clone(),
            #[cfg(any(test, feature = "test-support"))]
            RemoteConnectionOptions::Mock(opts) => format!("mock-{}", opts.id),
        }
    }
}

impl From<SshConnectionOptions> for RemoteConnectionOptions {
    fn from(opts: SshConnectionOptions) -> Self {
        RemoteConnectionOptions::Ssh(opts)
    }
}

impl From<WslConnectionOptions> for RemoteConnectionOptions {
    fn from(opts: WslConnectionOptions) -> Self {
        RemoteConnectionOptions::Wsl(opts)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl From<crate::transport::mock::MockConnectionOptions> for RemoteConnectionOptions {
    fn from(opts: crate::transport::mock::MockConnectionOptions) -> Self {
        RemoteConnectionOptions::Mock(opts)
    }
}

#[cfg(target_os = "windows")]
/// Open a wsl path (\\wsl.localhost\<distro>\path)
#[derive(Debug, Clone, PartialEq, Eq, gpui::Action)]
#[action(namespace = workspace, no_json, no_register)]
pub struct OpenWslPath {
    pub distro: WslConnectionOptions,
    pub paths: Vec<PathBuf>,
}

#[async_trait(?Send)]
pub trait RemoteConnection: Send + Sync {
    fn start_proxy(
        &self,
        unique_identifier: String,
        reconnect: bool,
        incoming_tx: UnboundedSender<Envelope>,
        outgoing_rx: UnboundedReceiver<Envelope>,
        outgoing_progress: crate::protocol::OutgoingProgress,
        connection_activity_tx: Sender<()>,
        delegate: Arc<dyn RemoteClientDelegate>,
        cx: &mut AsyncApp,
    ) -> Task<Result<i32>>;
    fn restart_unresponsive_server_on_initial_connect(&self) -> bool {
        false
    }
    fn upload_directory(
        &self,
        src_path: PathBuf,
        dest_path: RemotePathBuf,
        cx: &App,
    ) -> Task<Result<()>>;
    async fn kill(&self) -> Result<()>;
    fn has_been_killed(&self) -> bool;
    fn shares_network_interface(&self) -> bool {
        false
    }
    fn build_command(
        &self,
        program: Option<String>,
        args: &[String],
        env: &HashMap<String, String>,
        working_dir: Option<String>,
        port_forward: Option<(u16, String, u16)>,
        interactive: Interactive,
    ) -> Result<CommandTemplate>;
    fn build_stdio_command(&self, _command: RemoteCommand) -> Result<(CommandTemplate, Vec<u8>)> {
        Err(anyhow!(
            "stdio commands are not supported by this remote connection"
        ))
    }
    fn build_forward_ports_command(
        &self,
        forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate>;
    fn build_reverse_forward_ports_command(
        &self,
        forwards: Vec<(u16, String, u16)>,
    ) -> Result<CommandTemplate>;
    fn connection_options(&self) -> RemoteConnectionOptions;
    fn path_style(&self) -> PathStyle;
    /// The remote platform (OS and architecture), detected during connection setup.
    fn remote_platform(&self) -> RemotePlatform;
    /// The remote host's OS version (e.g. `"ubuntu 24.04"` or `"15.6.1"`),
    /// detected during connection setup. `None` if it could not be determined.
    fn remote_os_version(&self) -> Option<String>;
    fn shell(&self) -> String;
    fn default_system_shell(&self) -> String;
    fn has_wsl_interop(&self) -> bool;

    /// Returns the remote home directory, if known.
    fn home_dir(&self) -> Option<String>;

    #[cfg(any(test, feature = "test-support"))]
    fn simulate_disconnect(&self, _: &AsyncApp) {}
}

type ResponseChannels =
    Arc<Mutex<HashMap<MessageId, oneshot::Sender<(Envelope, oneshot::Sender<()>)>>>>;
type StreamResponseChannels =
    Arc<Mutex<HashMap<MessageId, UnboundedSender<(Result<Envelope>, oneshot::Sender<()>)>>>>;

struct Signal<T: 'static> {
    tx: Mutex<Option<oneshot::Sender<T>>>,
    rx: Shared<Task<Option<T>>>,
}

impl<T: Send + Clone + 'static> Signal<T> {
    pub fn new(cx: &App) -> Self {
        let (tx, rx) = oneshot::channel();

        let task = cx
            .background_executor()
            .spawn(async move { rx.await.ok() })
            .shared();

        Self {
            tx: Mutex::new(Some(tx)),
            rx: task,
        }
    }

    fn set(&self, value: T) {
        if let Some(tx) = self.tx.lock().take() {
            let _ = tx.send(value);
        }
    }

    fn wait(&self) -> Shared<Task<Option<T>>> {
        self.rx.clone()
    }
}

// Older official servers expose missing worktrees only as unstructured errors.
// Buffer and entry errors can be transient, so do not invalidate on those.
fn is_missing_remote_worktree(request_type: &str, message: &str) -> bool {
    matches!(request_type, "OpenBufferByPath" | "CreateProjectEntry")
        && matches!(message, "no such worktree" | "worktree not found")
}

pub(crate) struct ChannelClient {
    outgoing_progress: crate::protocol::OutgoingProgress,
    next_message_id: AtomicU32,
    outgoing_tx: Mutex<mpsc::UnboundedSender<Envelope>>,
    buffer: Mutex<VecDeque<Envelope>>,
    response_channels: ResponseChannels,
    stream_response_channels: StreamResponseChannels,
    message_handlers: Mutex<ProtoMessageHandlerSet>,
    max_received: AtomicU32,
    name: &'static str,
    task: Mutex<Task<Result<()>>>,
    remote_started: Signal<()>,
    supports_temporary_files: AtomicBool,
    supports_system_stats: AtomicBool,
    supports_document_chunks: AtomicBool,
    supports_model_chunks: AtomicBool,
    supports_cad_documents: AtomicBool,
    supports_epub_entries: AtomicBool,
    supports_office_entries: AtomicBool,
    supports_upload_chunks: AtomicBool,
    supports_download_chunks: AtomicBool,
    supports_git_operation_cancellation: AtomicBool,
    supports_git_outgoing_commits: AtomicBool,
    supports_persistent_terminals: AtomicBool,
    supports_persistent_terminal_streaming: AtomicBool,
    supports_hosted_terminals: AtomicBool,
    supports_create_remote_directory: AtomicBool,
    supports_list_worktree_files: AtomicBool,
    supports_download_bundle: AtomicBool,
    session_invalidated: Arc<Signal<String>>,
    session_is_invalid: Arc<AtomicBool>,
    has_wsl_interop: bool,
    executor: BackgroundExecutor,
}

impl ChannelClient {
    pub(crate) fn new(
        incoming_rx: mpsc::UnboundedReceiver<Envelope>,
        outgoing_tx: mpsc::UnboundedSender<Envelope>,
        cx: &App,
        name: &'static str,
        has_wsl_interop: bool,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            outgoing_tx: Mutex::new(outgoing_tx),
            next_message_id: AtomicU32::new(0),
            max_received: AtomicU32::new(0),
            response_channels: ResponseChannels::default(),
            stream_response_channels: StreamResponseChannels::default(),
            message_handlers: Default::default(),
            buffer: Mutex::new(VecDeque::new()),
            name,
            executor: cx.background_executor().clone(),
            outgoing_progress: Default::default(),
            task: Mutex::new(Self::start_handling_messages(
                this.clone(),
                incoming_rx,
                &cx.to_async(),
            )),
            remote_started: Signal::new(cx),
            supports_temporary_files: AtomicBool::new(false),
            supports_system_stats: AtomicBool::new(false),
            supports_document_chunks: AtomicBool::new(false),
            supports_model_chunks: AtomicBool::new(false),
            supports_cad_documents: AtomicBool::new(false),
            supports_epub_entries: AtomicBool::new(false),
            supports_office_entries: AtomicBool::new(false),
            supports_upload_chunks: AtomicBool::new(false),
            supports_download_chunks: AtomicBool::new(false),
            supports_git_operation_cancellation: AtomicBool::new(false),
            supports_git_outgoing_commits: AtomicBool::new(false),
            supports_persistent_terminals: AtomicBool::new(false),
            supports_persistent_terminal_streaming: AtomicBool::new(false),
            supports_hosted_terminals: AtomicBool::new(false),
            supports_create_remote_directory: AtomicBool::new(false),
            supports_list_worktree_files: AtomicBool::new(false),
            supports_download_bundle: AtomicBool::new(false),
            session_invalidated: Arc::new(Signal::new(cx)),
            session_is_invalid: Arc::new(AtomicBool::new(false)),
            has_wsl_interop,
        })
    }

    fn wait_for_remote_started(&self) -> Shared<Task<Option<()>>> {
        self.remote_started.wait()
    }

    fn send_handshake(&self) -> Result<u32> {
        let handshake_id = self.next_message_id.fetch_add(1, SeqCst);
        let envelope = proto::RemoteStarted {
            capabilities: vec![
                TEMPORARY_FILES_CAPABILITY.to_string(),
                SYSTEM_STATS_CAPABILITY.to_string(),
                DOCUMENT_CHUNKS_CAPABILITY.to_string(),
                MODEL_CHUNKS_CAPABILITY.to_string(),
                CAD_DOCUMENTS_CAPABILITY.to_string(),
                EPUB_ENTRIES_CAPABILITY.to_string(),
                OFFICE_ENTRIES_CAPABILITY.to_string(),
                UPLOAD_CHUNKS_CAPABILITY.to_string(),
                DOWNLOAD_CHUNKS_CAPABILITY.to_string(),
                GIT_OPERATION_CANCELLATION_CAPABILITY.to_string(),
                GIT_OUTGOING_COMMITS_CAPABILITY.to_string(),
                PERSISTENT_TERMINALS_CAPABILITY.to_string(),
                PERSISTENT_TERMINAL_STREAMING_CAPABILITY.to_string(),
                HOSTED_TERMINALS_CAPABILITY.to_string(),
                CREATE_REMOTE_DIRECTORY_CAPABILITY.to_string(),
                LIST_WORKTREE_FILES_CAPABILITY.to_string(),
                DOWNLOAD_BUNDLE_CAPABILITY.to_string(),
            ],
        }
        .into_envelope(handshake_id, None, None);
        self.outgoing_tx.lock().unbounded_send(envelope)?;
        Ok(handshake_id)
    }

    fn start_handling_messages(
        this: Weak<Self>,
        incoming_rx: mpsc::UnboundedReceiver<Envelope>,
        cx: &AsyncApp,
    ) -> Task<Result<()>> {
        cx.spawn(async move |cx| {
            let handshake_id = if let Some(this) = this.upgrade() {
                this.send_handshake()?
            } else {
                return anyhow::Ok(());
            };

            Self::read_messages(this, incoming_rx, handshake_id, cx).await
        })
    }

    async fn read_messages(
        this: Weak<Self>,
        mut incoming_rx: mpsc::UnboundedReceiver<Envelope>,
        handshake_id: u32,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        while let Some(incoming) = incoming_rx.next().await {
            let Some(this) = this.upgrade() else {
                return anyhow::Ok(());
            };
            if incoming.responding_to == Some(handshake_id)
                && matches!(incoming.payload, Some(proto::envelope::Payload::Ack(_)))
            {
                // Handshake replies do not acknowledge buffered messages that still need replay.
                continue;
            }
            Self::handle_message(this, incoming, cx).await;
        }
        anyhow::Ok(())
    }

    async fn handle_message(this: Arc<Self>, incoming: Envelope, cx: &mut AsyncApp) {
        let peer_id = PeerId { owner_id: 0, id: 0 };
        if let Some(ack_id) = incoming.ack_id {
            let mut buffer = this.buffer.lock();
            while buffer.front().is_some_and(|msg| msg.id <= ack_id) {
                buffer.pop_front();
            }
        }
        if let Some(proto::envelope::Payload::FlushBufferedMessages(_)) = &incoming.payload {
            log::debug!(
                "{}:remote message received. name:FlushBufferedMessages",
                this.name
            );
            {
                let buffer = this.buffer.lock();
                for envelope in buffer.iter() {
                    this.outgoing_tx
                        .lock()
                        .unbounded_send(envelope.clone())
                        .ok();
                }
            }
            let mut envelope = proto::Ack {}.into_envelope(0, Some(incoming.id), None);
            envelope.id = this.next_message_id.fetch_add(1, SeqCst);
            this.outgoing_tx.lock().unbounded_send(envelope).ok();
            return;
        }

        if let Some(proto::envelope::Payload::RemoteStarted(started)) = &incoming.payload {
            let supports =
                |capability: &str| started.capabilities.iter().any(|value| value == capability);
            this.supports_temporary_files
                .store(supports(TEMPORARY_FILES_CAPABILITY), SeqCst);
            this.supports_system_stats
                .store(supports(SYSTEM_STATS_CAPABILITY), SeqCst);
            this.supports_epub_entries
                .store(supports(EPUB_ENTRIES_CAPABILITY), SeqCst);
            this.supports_office_entries
                .store(supports(OFFICE_ENTRIES_CAPABILITY), SeqCst);
            this.supports_upload_chunks
                .store(supports(UPLOAD_CHUNKS_CAPABILITY), SeqCst);
            this.supports_download_chunks
                .store(supports(DOWNLOAD_CHUNKS_CAPABILITY), SeqCst);
            this.supports_git_operation_cancellation
                .store(supports(GIT_OPERATION_CANCELLATION_CAPABILITY), SeqCst);
            this.supports_git_outgoing_commits
                .store(supports(GIT_OUTGOING_COMMITS_CAPABILITY), SeqCst);
            this.supports_model_chunks
                .store(supports(MODEL_CHUNKS_CAPABILITY), SeqCst);
            this.supports_document_chunks
                .store(supports(DOCUMENT_CHUNKS_CAPABILITY), SeqCst);
            this.supports_cad_documents
                .store(supports(CAD_DOCUMENTS_CAPABILITY), SeqCst);
            this.supports_persistent_terminals
                .store(supports(PERSISTENT_TERMINALS_CAPABILITY), SeqCst);
            this.supports_persistent_terminal_streaming
                .store(supports(PERSISTENT_TERMINAL_STREAMING_CAPABILITY), SeqCst);
            this.supports_hosted_terminals
                .store(supports(HOSTED_TERMINALS_CAPABILITY), SeqCst);
            this.supports_create_remote_directory
                .store(supports(CREATE_REMOTE_DIRECTORY_CAPABILITY), SeqCst);
            this.supports_list_worktree_files
                .store(supports(LIST_WORKTREE_FILES_CAPABILITY), SeqCst);
            this.supports_download_bundle
                .store(supports(DOWNLOAD_BUNDLE_CAPABILITY), SeqCst);
            this.remote_started.set(());
            let mut envelope = proto::Ack {}.into_envelope(0, Some(incoming.id), None);
            envelope.id = this.next_message_id.fetch_add(1, SeqCst);
            this.outgoing_tx.lock().unbounded_send(envelope).ok();
            return;
        }

        this.max_received.store(incoming.id, SeqCst);

        if let Some(request_id) = incoming.responding_to {
            let request_id = MessageId(request_id);
            // An incoming response with no payload is malformed; drop
            // it. The request future and any stream consumers will
            // remain pending until either a real response arrives or
            // the connection is torn down.
            if incoming.payload.is_none() {
                return;
            }
            let sender = this.response_channels.lock().remove(&request_id);
            if let Some(sender) = sender {
                let (tx, rx) = oneshot::channel();
                sender.send((incoming, tx)).ok();
                rx.await.ok();
            } else {
                let terminal_stream_response = matches!(
                    &incoming.payload,
                    Some(proto::envelope::Payload::Error(_))
                        | Some(proto::envelope::Payload::EndStream(_))
                );
                let sender = if terminal_stream_response {
                    this.stream_response_channels.lock().remove(&request_id)
                } else {
                    this.stream_response_channels
                        .lock()
                        .get(&request_id)
                        .cloned()
                };
                if let Some(sender) = sender {
                    let (tx, rx) = oneshot::channel();
                    if sender.unbounded_send((Ok(incoming), tx)).is_err() {
                        this.stream_response_channels.lock().remove(&request_id);
                        return;
                    }
                    rx.await.ok();
                }
            }
        } else if let Some(envelope) = build_typed_envelope(peer_id, Instant::now(), incoming) {
            let type_name = envelope.payload_type_name();
            let message_id = envelope.message_id();
            if let Some(future) = ProtoMessageHandlerSet::handle_message(
                &this.message_handlers,
                envelope,
                this.clone().into(),
                cx.clone(),
            ) {
                log::debug!("{}:remote message received. name:{type_name}", this.name);
                cx.foreground_executor()
                    .spawn(async move {
                        match future.await {
                            Ok(_) => {
                                log::debug!(
                                    "{}:remote message handled. name:{type_name}",
                                    this.name
                                );
                            }
                            Err(error) => {
                                log::error!(
                                    "{}:error handling message. type:{}, error:{:#}",
                                    this.name,
                                    type_name,
                                    format!("{error:#}").lines().fold(
                                        String::new(),
                                        |mut message, line| {
                                            if !message.is_empty() {
                                                message.push(' ');
                                            }
                                            message.push_str(line);
                                            message
                                        }
                                    )
                                );
                            }
                        }
                    })
                    .detach()
            } else {
                log::error!("{}:unhandled remote message name:{type_name}", this.name);
                if let Err(e) = AnyProtoClient::from(this.clone()).send_response(
                    message_id,
                    anyhow::anyhow!("no handler registered for {type_name}").to_proto(),
                ) {
                    log::error!(
                        "{}:error sending error response for {type_name}:{e:#}",
                        this.name
                    );
                }
            }
        }
    }

    pub(crate) fn reconnect(
        self: &Arc<Self>,
        mut incoming_rx: UnboundedReceiver<Envelope>,
        outgoing_tx: UnboundedSender<Envelope>,
        cx: &AsyncApp,
    ) -> oneshot::Receiver<()> {
        *self.outgoing_tx.lock() = outgoing_tx;
        let handshake_id = self.send_handshake();
        let (connection_ready_tx, connection_ready_rx) = oneshot::channel();

        *self.task.lock() = cx.spawn({
            let this = Arc::downgrade(self);
            async move |cx| {
                let handshake_id = handshake_id?;

                loop {
                    let Some(incoming) = incoming_rx.next().await else {
                        return anyhow::Ok(());
                    };
                    let Some(this) = this.upgrade() else {
                        return anyhow::Ok(());
                    };
                    if incoming.responding_to == Some(handshake_id)
                        && matches!(incoming.payload, Some(proto::envelope::Payload::Ack(_)))
                    {
                        connection_ready_tx.send(()).ok();
                        break;
                    }
                    Self::handle_message(this, incoming, cx).await;
                }

                Self::read_messages(this, incoming_rx, handshake_id, cx).await
            }
        });

        connection_ready_rx
    }

    fn request<T: RequestMessage>(
        &self,
        payload: T,
    ) -> impl 'static + Future<Output = Result<T::Response>> {
        self.request_internal(payload, true)
    }

    fn request_internal<T: RequestMessage>(
        &self,
        payload: T,
        use_buffer: bool,
    ) -> impl 'static + Future<Output = Result<T::Response>> {
        log::debug!("remote request start. name:{}", T::NAME);
        let response = self.request_dynamic(
            payload.into_envelope(0, None, None),
            T::NAME,
            use_buffer,
            None,
        );
        async move {
            let response = response.await?;
            log::debug!("remote request finish. name:{}", T::NAME);
            T::Response::from_envelope(response).context("received a response of the wrong type")
        }
    }

    fn resync(&self, timeout: Duration) -> impl Future<Output = Result<()>> {
        // Queue the flush before waiting for the handshake, or its ack_id could
        // cause the server to discard messages we missed while disconnected.
        let response = self.request_internal(proto::FlushBufferedMessages {}, false);

        async move {
            anyhow::ensure!(
                !self.session_is_invalid.load(SeqCst),
                i18n::t!("b171b71ed5e8a65a")
            );
            response
                .with_timeout(timeout, &self.executor)
                .await
                .context("Timed out resyncing remote client")??;

            for envelope in self.buffer.lock().iter() {
                self.outgoing_tx
                    .lock()
                    .unbounded_send(envelope.clone())
                    .ok();
            }

            Ok(())
        }
    }

    async fn ping(&self, timeout: Duration) -> Result<()> {
        smol::future::or(
            async {
                self.request(proto::Ping {}).await?;
                Ok(())
            },
            async {
                self.executor.timer(timeout).await;
                anyhow::bail!("Timed out pinging remote client")
            },
        )
        .await
    }

    fn send<T: EnvelopedMessage>(&self, payload: T) -> Result<()> {
        log::debug!("remote send name:{}", T::NAME);
        self.send_dynamic(payload.into_envelope(0, None, None))
    }

    fn request_dynamic(
        &self,
        mut envelope: proto::Envelope,
        type_name: &'static str,
        use_buffer: bool,
        progress: Option<rpc::RequestProgress>,
    ) -> impl 'static + Future<Output = Result<proto::Envelope>> {
        envelope.id = self.next_message_id.fetch_add(1, SeqCst);
        let (tx, rx) = oneshot::channel();
        let mut response_channels_lock = self.response_channels.lock();
        response_channels_lock.insert(MessageId(envelope.id), tx);
        drop(response_channels_lock);

        let session_is_invalid = self.session_is_invalid.clone();
        let invalidation_signal = self.session_invalidated.clone();
        let outgoing_progress = self.outgoing_progress.clone();
        let message_id = envelope.id;
        if let Some(progress) = progress {
            outgoing_progress.lock().insert(message_id, progress);
        }
        let response_channels = self.response_channels.clone();
        let cleanup_progress = util::defer(move || {
            outgoing_progress.lock().remove(&message_id);
            response_channels.lock().remove(&MessageId(message_id));
        });
        let result = if use_buffer {
            self.send_buffered(envelope)
        } else {
            self.send_unbuffered(envelope)
        };
        if result.is_err() {
            self.response_channels.lock().remove(&MessageId(message_id));
        }
        async move {
            let _cleanup_progress = cleanup_progress;
            if let Err(error) = &result {
                log::error!("failed to send message: {error}");
                anyhow::bail!("failed to send message: {error}");
            }

            let response = rx.await.context("connection lost")?.0;
            if let Some(proto::envelope::Payload::Error(error)) = &response.payload {
                if is_missing_remote_worktree(type_name, &error.message) {
                    session_is_invalid.store(true, SeqCst);
                    invalidation_signal.set(format!("{type_name}: {}", error.message));
                }
                return Err(RpcError::from_proto(error, type_name));
            }
            Ok(response)
        }
    }

    fn request_stream_dynamic(
        &self,
        mut envelope: proto::Envelope,
        type_name: &'static str,
    ) -> impl 'static + Future<Output = Result<BoxStream<'static, Result<proto::Envelope>>>> {
        envelope.id = self.next_message_id.fetch_add(1, SeqCst);
        let message_id = MessageId(envelope.id);
        let (tx, rx) = mpsc::unbounded();
        let stream_response_channels = self.stream_response_channels.clone();
        stream_response_channels.lock().insert(message_id, tx);

        let result = self.send_buffered(envelope);
        if result.is_err() {
            stream_response_channels.lock().remove(&message_id);
        }
        async move {
            if let Err(error) = &result {
                log::error!("failed to send message: {error}");
                anyhow::bail!("failed to send message: {error}");
            }

            let cleanup_stream_response_channel = util::defer({
                let stream_response_channels = stream_response_channels.clone();
                move || {
                    stream_response_channels.lock().remove(&message_id);
                }
            });

            Ok(rx
                .filter_map(move |(response, _barrier)| {
                    // Keep the cleanup guard alive until the returned stream is dropped.
                    let _keep_cleanup_guard_alive = &cleanup_stream_response_channel;
                    futures::future::ready(match response {
                        Ok(response) => {
                            if let Some(proto::envelope::Payload::Error(error)) = &response.payload
                            {
                                Some(Err(RpcError::from_proto(error, type_name)))
                            } else if let Some(proto::envelope::Payload::EndStream(_)) =
                                &response.payload
                            {
                                None
                            } else {
                                Some(Ok(response))
                            }
                        }
                        Err(error) => Some(Err(error)),
                    })
                })
                .boxed())
        }
    }

    pub fn send_dynamic(&self, mut envelope: proto::Envelope) -> Result<()> {
        envelope.id = self.next_message_id.fetch_add(1, SeqCst);
        self.send_buffered(envelope)
    }

    fn send_buffered(&self, mut envelope: proto::Envelope) -> Result<()> {
        anyhow::ensure!(
            !self.session_is_invalid.load(SeqCst),
            i18n::t!("b171b71ed5e8a65a")
        );
        envelope.ack_id = Some(self.max_received.load(SeqCst));
        self.buffer.lock().push_back(envelope.clone());
        // ignore errors on send (happen while we're reconnecting)
        // assume that the global "disconnected" overlay is sufficient.
        self.outgoing_tx.lock().unbounded_send(envelope).ok();
        Ok(())
    }

    fn send_unbuffered(&self, mut envelope: proto::Envelope) -> Result<()> {
        anyhow::ensure!(
            !self.session_is_invalid.load(SeqCst),
            i18n::t!("b171b71ed5e8a65a")
        );
        envelope.ack_id = Some(self.max_received.load(SeqCst));
        self.outgoing_tx.lock().unbounded_send(envelope).ok();
        Ok(())
    }
}

impl ProtoClient for ChannelClient {
    fn request_with_progress(
        &self,
        envelope: Envelope,
        request_type: &'static str,
        progress: rpc::RequestProgress,
    ) -> BoxFuture<'static, Result<Envelope>> {
        self.request_dynamic(envelope, request_type, true, Some(progress))
            .boxed()
    }

    fn request(
        &self,
        envelope: proto::Envelope,
        request_type: &'static str,
    ) -> BoxFuture<'static, Result<proto::Envelope>> {
        self.request_dynamic(envelope, request_type, true, None)
            .boxed()
    }

    fn request_stream(
        &self,
        envelope: proto::Envelope,
        request_type: &'static str,
    ) -> BoxFuture<'static, Result<BoxStream<'static, Result<proto::Envelope>>>> {
        self.request_stream_dynamic(envelope, request_type).boxed()
    }

    fn send(&self, envelope: proto::Envelope, _message_type: &'static str) -> Result<()> {
        self.send_dynamic(envelope)
    }

    fn send_response(&self, envelope: Envelope, _message_type: &'static str) -> anyhow::Result<()> {
        self.send_dynamic(envelope)
    }

    fn message_handler_set(&self) -> &Mutex<ProtoMessageHandlerSet> {
        &self.message_handlers
    }

    fn is_via_collab(&self) -> bool {
        false
    }

    fn has_wsl_interop(&self) -> bool {
        self.has_wsl_interop
    }
}

async fn synchronize_live_transport(
    synchronization: impl Future<Output = Result<()>>,
    transport_closed: oneshot::Receiver<Option<i32>>,
) -> Result<()> {
    let synchronization = synchronization.fuse();
    futures::pin_mut!(synchronization);
    select_biased! {
        exit_code = transport_closed.fuse() => match exit_code {
            Ok(Some(exit_code)) => match ProxyLaunchError::from_exit_code(exit_code) {
                Some(error) => Err(anyhow::Error::new(error)),
                None => anyhow::bail!(
                    "remote proxy exited before session synchronization completed"
                ),
            },
            _ => anyhow::bail!("remote proxy exited before session synchronization completed"),
        },
        result = synchronization => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::mock::{MockConnection, MockConnectionRegistry, MockDelegate};
    use gpui::TestAppContext;
    use rpc::{ErrorCodeExt, proto::ErrorCode};

    #[test]
    fn test_ssh_display_name_prefers_nickname() {
        let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "1.2.3.4".into(),
            nickname: Some("My Cool Project".to_string()),
            ..Default::default()
        });

        assert_eq!(options.display_name(), "My Cool Project");
    }

    #[test]
    fn test_ssh_display_name_falls_back_to_host() {
        let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "1.2.3.4".into(),
            ..Default::default()
        });

        assert_eq!(options.display_name(), "1.2.3.4");
    }

    #[test]
    fn test_connection_type() {
        assert_eq!(
            RemoteConnectionOptions::Ssh(SshConnectionOptions::default()).connection_type(),
            "ssh"
        );
        assert_eq!(
            RemoteConnectionOptions::Wsl(WslConnectionOptions {
                distro_name: "Ubuntu".to_string(),
                user: None,
            })
            .connection_type(),
            "wsl"
        );
        assert_eq!(
            RemoteConnectionOptions::Docker(DockerConnectionOptions {
                use_podman: false,
                ..Default::default()
            })
            .connection_type(),
            "docker"
        );
        assert_eq!(
            RemoteConnectionOptions::Docker(DockerConnectionOptions {
                use_podman: true,
                ..Default::default()
            })
            .connection_type(),
            "podman"
        );
    }

    #[gpui::test]
    async fn test_resync_timeout_starts_after_the_handshake(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let (options, _, connect_guard) = MockConnection::new(cx, server_cx);
        drop(connect_guard);
        let connection = cx
            .update(|cx| {
                cx.default_global::<MockConnectionRegistry>()
                    .take(&options)
                    .unwrap()
            })
            .await;

        let (proxy_tx, mut proxy_rx) = mpsc::unbounded();
        *connection.proxy_tx.lock() = Some(proxy_tx);
        let connection: Arc<dyn RemoteConnection> = connection;

        let (_cancellation_tx, cancellation_rx) = oneshot::channel();
        let initial_connection = cx.update(|cx| {
            release_channel::init_test(Version::new(0, 0, 0), ReleaseChannel::Dev, cx);
            cx.default_global::<ConnectionPool>().connections.insert(
                connection.connection_options(),
                ConnectionPoolEntry::Connected(Arc::downgrade(&connection)),
            );
            RemoteClient::new(
                ConnectionIdentifier::setup(),
                connection,
                cancellation_rx,
                Arc::new(MockDelegate),
                cx,
            )
        });

        let (incoming_tx, mut outgoing_rx) = proxy_rx.next().await.unwrap();
        let initial_handshake = outgoing_rx.next().await.unwrap();
        assert!(matches!(
            initial_handshake.payload,
            Some(proto::envelope::Payload::RemoteStarted(_))
        ));
        incoming_tx
            .unbounded_send(
                proto::RemoteStarted {
                    capabilities: Vec::new(),
                }
                .into_envelope(0, None, None),
            )
            .unwrap();
        outgoing_rx.next().await.unwrap();

        let ping = outgoing_rx.next().await.unwrap();
        let last_response_id = 2;
        let mut ping_response = proto::Ack {}.into_envelope(last_response_id, Some(ping.id), None);
        ping_response.ack_id = Some(ping.id);
        incoming_tx.unbounded_send(ping_response).unwrap();
        let remote = initial_connection.await.unwrap().unwrap();

        remote.update(cx, |remote, _| {
            remote.client.send(proto::Test { id: 1 }).unwrap();
            remote.client.send(proto::Test { id: 2 }).unwrap();
        });
        let unacknowledged_messages = [
            outgoing_rx.next().await.unwrap(),
            outgoing_rx.next().await.unwrap(),
        ];

        remote.update(cx, |remote, cx| remote.reconnect(cx).unwrap());
        let (incoming_tx, mut outgoing_rx) = proxy_rx.next().await.unwrap();
        let reconnect_handshake = outgoing_rx.next().await.unwrap();
        assert!(matches!(
            reconnect_handshake.payload,
            Some(proto::envelope::Payload::RemoteStarted(_))
        ));
        assert_ne!(reconnect_handshake.id, initial_handshake.id);

        let flush_request = outgoing_rx.next().await.unwrap();
        assert!(matches!(
            flush_request.payload,
            Some(proto::envelope::Payload::FlushBufferedMessages(_))
        ));
        assert_eq!(flush_request.ack_id, Some(last_response_id));

        incoming_tx
            .unbounded_send(proto::Ack {}.into_envelope(98, Some(ping.id), None))
            .unwrap();

        let server_greeting_id = 99;
        incoming_tx
            .unbounded_send(
                proto::RemoteStarted {
                    capabilities: Vec::new(),
                }
                .into_envelope(server_greeting_id, None, None),
            )
            .unwrap();
        let greeting_ack = outgoing_rx.next().await.unwrap();
        assert_eq!(greeting_ack.responding_to, Some(server_greeting_id));
        assert!(matches!(
            greeting_ack.payload,
            Some(proto::envelope::Payload::Ack(_))
        ));
        assert!(outgoing_rx.next().now_or_never().is_none());

        cx.background_executor
            .timer(RECONNECT_HANDSHAKE_TIMEOUT - Duration::from_secs(1))
            .await;

        incoming_tx
            .unbounded_send(proto::Ack {}.into_envelope(100, Some(reconnect_handshake.id), None))
            .unwrap();

        cx.background_executor
            .timer(RECONNECT_SYNC_TIMEOUT / 2)
            .await;
        assert_eq!(
            remote.read_with(cx, |remote, _| remote.connection_state()),
            ConnectionState::Reconnecting
        );

        remote.update(cx, |remote, _| {
            remote.client.send(proto::Test { id: 3 }).unwrap();
        });
        let message_during_resync = outgoing_rx.next().await.unwrap();
        assert_eq!(message_during_resync.ack_id, Some(98));

        incoming_tx
            .unbounded_send(proto::Ack {}.into_envelope(101, Some(flush_request.id), None))
            .unwrap();

        cx.condition(&remote, |remote, _| {
            remote.connection_state() == ConnectionState::Connected
        })
        .await;

        for expected in unacknowledged_messages {
            assert_eq!(outgoing_rx.next().await.unwrap(), expected);
        }
        assert_eq!(outgoing_rx.next().await.unwrap(), message_during_resync);
        assert!(outgoing_rx.next().now_or_never().is_none());
    }

    #[gpui::test]
    async fn test_channel_client_request_stream_terminates_on_error(cx: &mut TestAppContext) {
        let (incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded::<Envelope>();

        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));

        // The client sends RemoteStarted on startup; drain the outgoing channel
        // so it doesn't block.
        let _drain_outgoing = cx
            .executor()
            .spawn(async move { while outgoing_rx.next().await.is_some() {} });

        let mut stream = client
            .request_stream_dynamic(proto::Test { id: 0 }.into_envelope(0, None, None), "Test")
            .await
            .unwrap();

        let request_id = 0;

        incoming_tx
            .unbounded_send(proto::Test { id: 1 }.into_envelope(100, Some(request_id), None))
            .unwrap();

        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(
            proto::Test::from_envelope(first).unwrap(),
            proto::Test { id: 1 }
        );

        // Send an Error without a trailing EndStream. The Error alone should
        // terminate the stream.
        incoming_tx
            .unbounded_send(
                ErrorCode::Internal
                    .message("boom".to_string())
                    .to_proto()
                    .into_envelope(101, Some(request_id), None),
            )
            .unwrap();

        let second = stream.next().await.unwrap();
        let error = second.unwrap_err();
        assert!(
            format!("{error}").contains("boom"),
            "expected error to surface server message, got: {error}"
        );

        assert!(stream.next().await.is_none());
        assert_eq!(client.stream_response_channels.lock().len(), 0);
    }

    #[gpui::test]
    async fn test_channel_client_dropping_stream_request_before_response_cleans_up_channel(
        cx: &mut TestAppContext,
    ) {
        let (_incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded::<Envelope>();

        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));

        let _drain_outgoing = cx
            .executor()
            .spawn(async move { while outgoing_rx.next().await.is_some() {} });

        let stream = client
            .request_stream_dynamic(proto::Test { id: 0 }.into_envelope(0, None, None), "Test")
            .await
            .unwrap();

        assert_eq!(client.stream_response_channels.lock().len(), 1);

        drop(stream);
        cx.run_until_parked();

        assert_eq!(
            client.stream_response_channels.lock().len(),
            0,
            "dropping a stream before any responses arrive should remove response channel bookkeeping"
        );
    }

    #[gpui::test]
    async fn test_channel_client_dropping_stream_request_before_completion(
        cx: &mut TestAppContext,
    ) {
        let (incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded::<Envelope>();

        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));

        let _drain_outgoing = cx
            .executor()
            .spawn(async move { while outgoing_rx.next().await.is_some() {} });

        let mut stream = client
            .request_stream_dynamic(proto::Test { id: 0 }.into_envelope(0, None, None), "Test")
            .await
            .unwrap();

        let request_id = 0;

        incoming_tx
            .unbounded_send(proto::Test { id: 1 }.into_envelope(100, Some(request_id), None))
            .unwrap();
        let _ = stream.next().await.unwrap().unwrap();

        assert_eq!(client.stream_response_channels.lock().len(), 1);

        drop(stream);

        // Inject an orphaned non-terminal response. The read loop should detect
        // that the consumer has been dropped and clean up its bookkeeping (no
        // EndStream sent here on purpose, otherwise the cleanup would happen
        // via the terminal-response path and mask the bug under test).
        incoming_tx
            .unbounded_send(proto::Test { id: 2 }.into_envelope(101, Some(request_id), None))
            .unwrap();

        cx.run_until_parked();

        assert_eq!(
            client.stream_response_channels.lock().len(),
            0,
            "stream channel should be removed once the consumer has dropped the stream"
        );
    }

    #[test]
    fn test_ssh_host_ignores_nickname() {
        let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "1.2.3.4".into(),
            nickname: Some("My Cool Project".to_string()),
            ..Default::default()
        });

        assert_eq!(options.host(), "1.2.3.4");
    }
}

/// Regression tests for the Zed CN remote customizations.
#[cfg(test)]
mod customized_tests {
    use super::*;
    use gpui::TestAppContext;
    use rpc::{ErrorCodeExt, TypedEnvelope, proto::ErrorCode};

    #[gpui::test]
    async fn proxy_exit_ends_session_sync_immediately(cx: &mut TestAppContext) {
        let (closed_tx, closed_rx) = oneshot::channel();
        let task = cx.executor().spawn(synchronize_live_transport(
            futures::future::pending(),
            closed_rx,
        ));
        cx.run_until_parked();
        closed_tx
            .send(Some(1))
            .expect("signal proxy exit with an unrelated code");
        assert!(
            task.await
                .expect_err("exit must interrupt sync")
                .to_string()
                .contains("proxy exited")
        );
    }

    #[gpui::test]
    async fn server_not_running_proxy_exit_ends_session_sync_with_launch_error(
        cx: &mut TestAppContext,
    ) {
        let (closed_tx, closed_rx) = oneshot::channel();
        let task = cx.executor().spawn(synchronize_live_transport(
            futures::future::pending(),
            closed_rx,
        ));
        cx.run_until_parked();
        closed_tx
            .send(Some(ProxyLaunchError::ServerNotRunning.to_exit_code()))
            .expect("signal server-not-running proxy exit");
        let error = task
            .await
            .expect_err("server-not-running must end session synchronization");
        assert!(matches!(
            error.downcast_ref::<ProxyLaunchError>(),
            Some(ProxyLaunchError::ServerNotRunning)
        ));
    }

    #[gpui::test]
    async fn completed_session_sync_does_not_wait_for_proxy_exit(_cx: &mut TestAppContext) {
        let (_closed_tx, closed_rx) = oneshot::channel();
        synchronize_live_transport(async { Ok(()) }, closed_rx)
            .await
            .expect("sync succeeds with live transport");
    }

    #[gpui::test]
    async fn successful_heartbeats_keep_their_interval(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.update(|cx| release_channel::init(Version::new(0, 0, 0), cx));
        let (options, server, guard) = RemoteClient::fake_server(cx, server_cx);
        let handler = server_cx.new(|_| ());
        let pings = Arc::new(AtomicU32::new(0));
        server.add_request_handler(handler.downgrade(), {
            let pings = pings.clone();
            move |_, _: TypedEnvelope<proto::Ping>, _| {
                pings.fetch_add(1, SeqCst);
                async { Ok(proto::Ack {}) }
            }
        });
        drop(guard);
        let client = RemoteClient::connect_mock(options, cx).await;
        // Exclude transport activity so only successful ping responses rearm the timer.
        let (_activity_tx, activity_rx) = mpsc::channel(1);
        let heartbeat =
            RemoteClient::heartbeat(client.downgrade(), activity_rx, &mut cx.to_async());
        client.update(cx, |client, _| match client.state.as_mut() {
            Some(State::Connected { heartbeat_task, .. }) => *heartbeat_task = heartbeat,
            _ => panic!("expected connected state"),
        });
        cx.run_until_parked();
        let initial = pings.load(SeqCst);
        for expected in 1..=3 {
            cx.executor().advance_clock(HEARTBEAT_INTERVAL);
            cx.run_until_parked();
            assert_eq!(pings.load(SeqCst), initial + expected);
        }
    }

    #[gpui::test]
    async fn server_output_cannot_starve_client_heartbeats(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.update(|cx| release_channel::init(Version::new(0, 0, 0), cx));
        let (options, server, guard) = RemoteClient::fake_server(cx, server_cx);
        let handler = server_cx.new(|_| ());
        let pings = Arc::new(AtomicU32::new(0));
        server.add_request_handler(handler.downgrade(), {
            let pings = pings.clone();
            move |_, _: TypedEnvelope<proto::Ping>, _| {
                pings.fetch_add(1, SeqCst);
                async { Ok(proto::Ack {}) }
            }
        });
        drop(guard);
        let client = RemoteClient::connect_mock(options, cx).await;
        let (mut activity_tx, activity_rx) = mpsc::channel(1);
        let heartbeat =
            RemoteClient::heartbeat(client.downgrade(), activity_rx, &mut cx.to_async());
        client.update(cx, |client, _| match client.state.as_mut() {
            Some(State::Connected { heartbeat_task, .. }) => *heartbeat_task = heartbeat,
            _ => panic!("expected connected state"),
        });
        cx.run_until_parked();
        let initial = pings.load(SeqCst);
        for _ in 0..15 {
            cx.executor().advance_clock(Duration::from_secs(1));
            activity_tx.try_send(()).expect("send server activity");
            cx.run_until_parked();
        }
        assert!(
            pings.load(SeqCst) >= initial + 2,
            "server output must not postpone client heartbeats"
        );
    }

    #[gpui::test]
    async fn obsolete_proxy_exit_cannot_disconnect_new_attempt(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.update(|cx| release_channel::init(Version::new(0, 0, 0), cx));
        let (options, server, guard) = RemoteClient::fake_server(cx, server_cx);
        let handler = server_cx.new(|_| ());
        server.add_request_handler(
            handler.downgrade(),
            |_, _: TypedEnvelope<proto::Ping>, _| async { Ok(proto::Ack {}) },
        );
        drop(guard);
        let client = RemoteClient::connect_mock(options, cx).await;
        let (exit_tx, exit_rx) = oneshot::channel();
        let io_task = cx
            .executor()
            .spawn(async move { exit_rx.await.context("exit signal") });
        let monitor = RemoteClient::monitor(client.downgrade(), io_task, &cx.to_async());
        client.update(cx, |client, _| client.connection_generation += 1);
        exit_tx
            .send(ProxyLaunchError::ServerNotRunning.to_exit_code())
            .expect("exit signal");
        monitor.await.expect("obsolete monitor finishes");
        assert_eq!(
            client.read_with(cx, |client, _| client.connection_state()),
            ConnectionState::Connected
        );
    }

    #[gpui::test]
    async fn missing_server_during_reconnect_disconnects_old_session(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.update(|cx| release_channel::init(Version::new(0, 0, 0), cx));
        let (options, server, guard) = RemoteClient::fake_server(cx, server_cx);
        let handler = server_cx.new(|_| ());
        server.add_request_handler(
            handler.downgrade(),
            |_, _: TypedEnvelope<proto::Ping>, _| async { Ok(proto::Ack {}) },
        );
        drop(guard);
        let client = RemoteClient::connect_mock(options, cx).await;
        let events = Arc::new(Mutex::new(Vec::new()));
        let _subscription = cx.update(|cx| {
            let events = events.clone();
            cx.subscribe(&client, move |_, event, _| {
                events.lock().push(matches!(
                    event,
                    RemoteClientEvent::Disconnected {
                        server_not_running: true
                    }
                ));
            })
        });
        client.update(cx, |client, cx| client.set_state(State::Reconnecting, cx));
        let channel = client.read_with(cx, |client, _| client.client.clone());
        let pending_request = channel.request(proto::Ping {});
        let monitor = RemoteClient::monitor(
            client.downgrade(),
            Task::ready(Ok(ProxyLaunchError::ServerNotRunning.to_exit_code())),
            &cx.to_async(),
        );
        monitor.await.expect("proxy exit should be handled");
        assert!(pending_request.await.is_err());
        cx.run_until_parked();
        client.update(cx, |client, cx| {
            assert!(client.is_disconnected());
            assert!(client.reconnect_now(cx).is_err());
            assert!(client.client.response_channels.lock().is_empty());
        });
        assert_eq!(*events.lock(), vec![true]);
    }

    #[gpui::test]
    async fn missing_worktree_disconnects_live_client(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.update(|cx| release_channel::init(Version::new(0, 0, 0), cx));
        let (options, server, guard) = RemoteClient::fake_server(cx, server_cx);
        let handler = server_cx.new(|_| ());
        server.add_request_handler(
            handler.downgrade(),
            |_, _: TypedEnvelope<proto::Ping>, _| async { Ok(proto::Ack {}) },
        );
        server.add_request_handler(
            handler.downgrade(),
            |_, _: TypedEnvelope<proto::CreateProjectEntry>, _| async {
                anyhow::bail!("worktree not found")
            },
        );
        drop(guard);
        let client = RemoteClient::connect_mock(options, cx).await;
        let disconnected = Arc::new(AtomicBool::new(false));
        let _subscription = cx.update(|cx| {
            let disconnected = disconnected.clone();
            cx.subscribe(&client, move |_, event, _| {
                if matches!(event, RemoteClientEvent::Disconnected { .. }) {
                    disconnected.store(true, SeqCst);
                }
            })
        });
        let channel = client.read_with(cx, |client, _| client.client.clone());
        assert!(
            channel
                .request(proto::CreateProjectEntry::default())
                .await
                .is_err()
        );
        cx.run_until_parked();
        assert!(disconnected.load(SeqCst));
        client.update(cx, |client, cx| {
            assert!(client.is_disconnected());
            assert!(client.reconnect_now(cx).is_err());
        });
        assert!(channel.buffer.lock().is_empty());
        assert!(channel.response_channels.lock().is_empty());
    }

    #[gpui::test]
    async fn manual_reconnect_retains_existing_session(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        cx.update(|cx| release_channel::init(Version::new(0, 0, 0), cx));
        let (options, server, guard) = RemoteClient::fake_server(cx, server_cx);
        let handler = server_cx.new(|_| ());
        server.add_request_handler(
            handler.downgrade(),
            |_, _: TypedEnvelope<proto::Ping>, _| async { Ok(proto::Ack {}) },
        );
        drop(guard);
        let client = RemoteClient::connect_mock(options, cx).await;
        let reconnected = Arc::new(Mutex::new(false));
        let _subscription = cx.update(|cx| {
            let reconnected = reconnected.clone();
            cx.subscribe(&client, move |_, event, _| {
                assert!(matches!(event, RemoteClientEvent::Reconnected));
                *reconnected.lock() = true;
            })
        });
        client.update(cx, |client, cx| {
            let Some(State::Connected {
                remote_connection,
                delegate,
                multiplex_task,
                heartbeat_task,
            }) = client.state.take()
            else {
                panic!("expected a connected client");
            };
            client.set_state(
                State::HeartbeatMissed {
                    missed_heartbeats: 1,
                    remote_connection,
                    delegate,
                    multiplex_task,
                    heartbeat_task,
                },
                cx,
            );
            client
                .reconnect_now(cx)
                .expect("manual reconnect should start");
        });
        cx.run_until_parked();
        assert!(*reconnected.lock());
        client.read_with(cx, |client, _| {
            assert_eq!(client.connection_state(), ConnectionState::Connected);
            assert!(client.was_manual_reconnect());
        });
    }

    #[test]
    fn manual_reconnect_is_available_only_for_warning_states() {
        assert!(ConnectionState::HeartbeatMissed.can_reconnect_manually());
        assert!(ConnectionState::Reconnecting.can_reconnect_manually());
        assert!(!ConnectionState::Connecting.can_reconnect_manually());
        assert!(!ConnectionState::Connected.can_reconnect_manually());
        assert!(!ConnectionState::Disconnected.can_reconnect_manually());
    }

    #[test]
    fn reconnect_uses_capped_exponential_backoff() {
        assert_eq!(reconnect_delay(1), Duration::ZERO);
        assert_eq!(reconnect_delay(2), Duration::from_secs(1));
        assert_eq!(reconnect_delay(3), Duration::from_secs(2));
        assert_eq!(reconnect_delay(4), Duration::from_secs(4));
        assert_eq!(reconnect_delay(6), Duration::from_secs(16));
        assert_eq!(reconnect_delay(7), Duration::from_secs(30));
        assert_eq!(
            reconnect_delay(MAX_RECONNECT_ATTEMPTS),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn flapping_reconnects_keep_escalating_instead_of_restarting_at_attempt_one() {
        let start = Instant::now();
        let mut attempts = ReconnectAttempts::new();

        // First transport is accepted and dropped nine seconds later.
        attempts.connected(start);
        assert_eq!(attempts.next(start + Duration::from_secs(9)), 1);

        // The next attempt reconnects successfully, but only for seventeen
        // seconds. That is still the same outage, so the attempt counter has to
        // keep growing instead of restarting at the minimum delay.
        attempts.connected(start + Duration::from_secs(30));
        assert_eq!(attempts.next(start + Duration::from_secs(47)), 2);
    }

    #[test]
    fn a_storm_of_short_lived_reconnects_is_abandoned_quickly() {
        let start = Instant::now();
        let mut attempts = ReconnectAttempts::new();
        let mut now = start;

        let mut cycles = 0;
        while attempts.exhaustion().is_none() {
            cycles += 1;
            assert!(cycles <= MAX_RECONNECT_ATTEMPTS, "storm must be abandoned");

            attempts.connected(now);
            now += Duration::from_secs(9);
            assert_eq!(
                attempts.next(now),
                cycles,
                "every short-lived reconnect is another attempt"
            );
            now += Duration::from_secs(1);
        }

        assert_eq!(attempts.exhaustion(), Some(ReconnectExhaustion::Flapping));
        assert_eq!(
            attempts.flapping_reconnects(),
            MAX_FLAPPING_RECONNECT_ATTEMPTS + 1,
            "the storm is cut off shortly after the flapping threshold"
        );
        assert!(
            attempts.flapping_reconnects() < MAX_RECONNECT_ATTEMPTS,
            "flapping must not drain the full outage budget"
        );
    }

    #[test]
    fn an_outage_without_any_transport_still_uses_the_full_attempt_budget() {
        let start = Instant::now();
        let mut attempts = ReconnectAttempts::new();

        for attempt in 1..=MAX_RECONNECT_ATTEMPTS {
            assert_eq!(
                attempts.next(start + Duration::from_secs(attempt as u64)),
                attempt
            );
            assert_eq!(
                attempts.exhaustion(),
                None,
                "a failing network keeps retrying up to the attempt limit"
            );
        }

        assert_eq!(
            attempts.next(start + Duration::from_secs(100)),
            MAX_RECONNECT_ATTEMPTS + 1
        );
        assert_eq!(attempts.exhaustion(), Some(ReconnectExhaustion::Attempts));
        assert_eq!(attempts.flapping_reconnects(), 0);
    }

    #[test]
    fn a_stable_connection_starts_the_next_outage_at_attempt_one() {
        let start = Instant::now();
        let mut attempts = ReconnectAttempts::new();
        attempts.connected(start);
        assert_eq!(attempts.next(start + Duration::from_secs(9)), 1);
        assert_eq!(attempts.next(start + Duration::from_secs(20)), 2);

        attempts.connected(start + Duration::from_secs(30));
        assert_eq!(
            attempts.next(start + Duration::from_secs(30) + STABLE_CONNECTION_DURATION),
            1,
            "a transport that survived the stability window begins a new outage"
        );
        assert_eq!(attempts.flapping_reconnects(), 0);
        assert_eq!(attempts.exhaustion(), None);
    }

    #[test]
    fn manual_reconnect_restarts_the_backoff_sequence() {
        let start = Instant::now();
        let mut attempts = ReconnectAttempts::new();
        attempts.connected(start);
        for _ in 0..4 {
            attempts.next(start + Duration::from_secs(9));
        }
        assert_eq!(attempts.next(start + Duration::from_secs(10)), 5);

        attempts.reset();
        attempts.connected(start + Duration::from_secs(11));
        assert_eq!(
            attempts.next(start + Duration::from_secs(20)),
            1,
            "manual reconnects are a new outage, not a continuation of the retries"
        );
    }

    #[gpui::test]
    fn saved_connection_settings_still_apply_without_a_server_source(cx: &mut App) {
        settings::init(cx);
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"china_server_adaptation":false,"ssh_connections":[{"host":"example.com","upload_binary_over_ssh":true}]}"#,
                    cx,
                )
                .expect("settings");
        });

        let effective = connection_options_with_settings(
            RemoteConnectionOptions::Ssh(SshConnectionOptions {
                host: "example.com".into(),
                ..Default::default()
            }),
            cx,
        );
        let RemoteConnectionOptions::Ssh(effective) = effective else {
            panic!("SSH");
        };
        assert!(effective.upload_binary_over_ssh);
    }

    #[gpui::test]
    fn legacy_saved_remote_server_source_is_ignored(cx: &mut App) {
        settings::init(cx);
        // Settings written by older Zed CN builds still contain the removed
        // source selector; loading them must not fail.
        cx.update_global::<settings::SettingsStore, _>(|store, cx| {
            store
                .set_user_settings(
                    r#"{"china_server_adaptation":false,"ssh_connections":[{"host":"example.com","remote_server_source":"official"}]}"#,
                    cx,
                )
                .expect("legacy settings still load");
        });

        let effective = connection_options_with_settings(
            RemoteConnectionOptions::Ssh(SshConnectionOptions {
                host: "example.com".into(),
                ..Default::default()
            }),
            cx,
        );
        let RemoteConnectionOptions::Ssh(effective) = effective else {
            panic!("SSH");
        };
        assert!(effective.upload_binary_over_ssh);
    }

    #[gpui::test]
    fn machine_identity_scopes_remote_server_session_names(cx: &mut App) {
        release_channel::init(Version::new(0, 0, 0), cx);
        // Without a seeded installation the scope is still stable within the
        // process, so a session name is never shared between machines.
        let fallback = ConnectionIdentifier::Workspace(7).to_string(cx);
        assert_eq!(fallback, ConnectionIdentifier::Workspace(7).to_string(cx));
        assert!(fallback.ends_with("-ws-7"), "{fallback}");

        let scope = MachineIdentity::new("01234567-89ab-cdef-0123-456789abcdef").0;
        let scope = scope.expect("a UUID installation id scopes session names");
        assert_eq!(scope.len(), MACHINE_SCOPE_LENGTH);
        cx.set_global(MachineIdentity(Some(scope.clone())));

        let this_machine = ConnectionIdentifier::Workspace(7).to_string(cx);
        assert_eq!(
            this_machine,
            ConnectionIdentifier::Workspace(7).to_string(cx)
        );
        assert!(
            this_machine.contains(&format!("{scope}-")),
            "{this_machine}"
        );
        assert!(this_machine.ends_with("-ws-7"), "{this_machine}");
        assert_ne!(this_machine, fallback);

        // The same workspace id on another machine must name another session.
        cx.set_global(MachineIdentity::new("fedcba98-7654-3210-fedc-ba9876543210"));
        let other_machine = ConnectionIdentifier::Workspace(7).to_string(cx);
        assert_ne!(this_machine, other_machine);
        assert!(
            !other_machine.contains(&format!("{scope}-")),
            "{other_machine}"
        );

        // Setup sessions are scoped the same way.
        let setup = ConnectionIdentifier::Setup(1).to_string(cx);
        assert!(setup.ends_with("-setup-1"), "{setup}");
        assert_ne!(setup, other_machine);

        // An installation id that is not a UUID must not produce an unscoped
        // name.
        cx.set_global(MachineIdentity::new("not-a-uuid"));
        assert_eq!(ConnectionIdentifier::Workspace(7).to_string(cx), fallback);
    }

    #[gpui::test]
    fn remote_server_session_names_fit_the_socket_path_limit(cx: &mut App) {
        release_channel::init(Version::new(0, 0, 0), cx);
        cx.set_global(MachineIdentity::new("01234567-89ab-cdef-0123-456789abcdef"));
        let name = ConnectionIdentifier::Workspace(999_999).to_string(cx);
        // Rebuild the worst case: the longest release channel prefix, the Zed CN
        // source prefix, and a very long username.
        let (_, unscoped_name) = name.split_at(name.find('-').unwrap() + 1);
        let longest_name = format!("nightly-cn-{unscoped_name}");
        let path = format!(
            "/home/{}/.local/share/zed/server_state/{longest_name}/stdout.sock",
            "a-twenty-char-user"
        );
        assert!(
            path.len() < 100,
            "socket path {path} is {} characters",
            path.len()
        );
    }

    #[test]
    fn legacy_ssh_options_without_a_server_source_still_decode() {
        let options = SshConnectionOptions {
            host: "example.com".into(),
            ..Default::default()
        };
        let mut legacy = serde_json::to_value(&options).expect("serialize");
        legacy
            .as_object_mut()
            .expect("object")
            .insert("remote_server_source".into(), "official".into());
        let decoded: SshConnectionOptions =
            serde_json::from_value(legacy).expect("legacy options still decode");
        assert_eq!(decoded.host.to_string(), "example.com");
    }

    #[test]
    fn china_server_adaptation_forces_local_remote_server_download_for_ssh() {
        let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            upload_binary_over_ssh: false,
            ..Default::default()
        });

        let RemoteConnectionOptions::Ssh(options) =
            apply_remote_server_download_settings(options, true)
        else {
            panic!("SSH options should remain SSH options");
        };

        assert!(options.upload_binary_over_ssh);
    }

    #[test]
    fn disabled_china_server_adaptation_preserves_per_connection_setting() {
        for upload_binary_over_ssh in [false, true] {
            let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
                upload_binary_over_ssh,
                ..Default::default()
            });

            let RemoteConnectionOptions::Ssh(options) =
                apply_remote_server_download_settings(options, false)
            else {
                panic!("SSH options should remain SSH options");
            };

            assert_eq!(options.upload_binary_over_ssh, upload_binary_over_ssh);
        }
    }

    #[test]
    fn china_server_adaptation_does_not_change_non_ssh_connections() {
        let options = RemoteConnectionOptions::Wsl(WslConnectionOptions {
            distro_name: "Ubuntu".to_string(),
            user: None,
        });

        assert_eq!(
            apply_remote_server_download_settings(options.clone(), true),
            options
        );
    }

    #[test]
    fn test_ssh_display_name_prefers_nickname() {
        let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "1.2.3.4".into(),
            nickname: Some("My Cool Project".to_string()),
            ..Default::default()
        });

        assert_eq!(options.display_name(), "My Cool Project");
    }

    #[test]
    fn test_ssh_display_name_falls_back_to_host() {
        let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "1.2.3.4".into(),
            ..Default::default()
        });

        assert_eq!(options.display_name(), "1.2.3.4");
    }

    #[test]
    fn test_connection_type() {
        assert_eq!(
            RemoteConnectionOptions::Ssh(SshConnectionOptions::default()).connection_type(),
            "ssh"
        );
        assert_eq!(
            RemoteConnectionOptions::Wsl(WslConnectionOptions {
                distro_name: "Ubuntu".to_string(),
                user: None,
            })
            .connection_type(),
            "wsl"
        );
        assert_eq!(
            RemoteConnectionOptions::Docker(DockerConnectionOptions {
                use_podman: false,
                ..Default::default()
            })
            .connection_type(),
            "docker"
        );
        assert_eq!(
            RemoteConnectionOptions::Docker(DockerConnectionOptions {
                use_podman: true,
                ..Default::default()
            })
            .connection_type(),
            "podman"
        );
    }

    #[gpui::test]
    async fn test_transfer_progress_registration_is_cleaned_up(cx: &mut TestAppContext) {
        let (_incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, _outgoing_rx) = mpsc::unbounded::<Envelope>();
        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));
        let request = client.request_dynamic(
            proto::Ping {}.into_envelope(0, None, None),
            "Ping",
            true,
            Some(Arc::new(|_, _| {})),
        );
        assert_eq!(client.outgoing_progress.lock().len(), 1);
        drop(request);
        assert!(client.outgoing_progress.lock().is_empty());
    }

    #[gpui::test]
    async fn cancelled_requests_release_response_channels(cx: &mut TestAppContext) {
        let (_incoming_tx, incoming_rx) = mpsc::unbounded();
        let (outgoing_tx, _outgoing_rx) = mpsc::unbounded();
        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test", false));
        let request = client.request(proto::Ping {});
        assert_eq!(client.response_channels.lock().len(), 1);
        drop(request);
        assert!(client.response_channels.lock().is_empty());
        assert!(client.ping(HEARTBEAT_TIMEOUT).await.is_err());
        assert!(client.response_channels.lock().is_empty());
        // Cancellation must not discard operations whose execution is uncertain.
        assert!(!client.buffer.lock().is_empty());
    }

    #[gpui::test]
    async fn reconnect_sync_accepts_slow_legacy_ack(cx: &mut TestAppContext) {
        let (incoming_tx, incoming_rx) = mpsc::unbounded();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded::<Envelope>();
        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test", false));
        let executor = cx.background_executor.clone();
        let responder = cx.executor().spawn(async move {
            while let Some(message) = outgoing_rx.next().await {
                if matches!(
                    message.payload,
                    Some(proto::envelope::Payload::FlushBufferedMessages(_))
                ) {
                    executor.timer(HEARTBEAT_TIMEOUT * 2).await;
                    incoming_tx
                        .unbounded_send(proto::Ack {}.into_envelope(100, Some(message.id), None))
                        .expect("deliver legacy ack");
                    break;
                }
            }
        });
        client
            .resync(RECONNECT_SYNC_TIMEOUT)
            .await
            .expect("slow session sync should succeed");
        responder.await;
        assert!(client.response_channels.lock().is_empty());
    }

    #[gpui::test]
    async fn in_flight_buffered_request_resolves_after_reconnect(cx: &mut TestAppContext) {
        let (_incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded::<Envelope>();
        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));

        let startup = outgoing_rx.next().await.expect("startup envelope");
        assert!(matches!(
            startup.payload,
            Some(proto::envelope::Payload::RemoteStarted(_))
        ));

        let request = client.request(proto::Ping {});
        futures::pin_mut!(request);

        let sent = outgoing_rx.next().await.expect("request envelope");
        assert!(matches!(
            sent.payload,
            Some(proto::envelope::Payload::Ping(_))
        ));
        let request_id = sent.id;

        let (new_incoming_tx, new_incoming_rx) = mpsc::unbounded::<Envelope>();
        let (new_outgoing_tx, mut new_outgoing_rx) = mpsc::unbounded::<Envelope>();
        // The test acks the flush directly; keep the readiness receiver alive
        // for the duration of the simulated reconnect.
        let _connection_ready = client.reconnect(new_incoming_rx, new_outgoing_tx, &cx.to_async());

        let resync = cx.background_executor.spawn({
            let client = client.clone();
            async move { client.resync(RECONNECT_SYNC_TIMEOUT).await }
        });

        let replayed_request_id = loop {
            let message = new_outgoing_rx.next().await.expect("replayed envelope");
            match message.payload {
                Some(proto::envelope::Payload::FlushBufferedMessages(_)) => {
                    new_incoming_tx
                        .unbounded_send(proto::Ack {}.into_envelope(1, Some(message.id), None))
                        .unwrap();
                }
                Some(proto::envelope::Payload::Ping(_)) => break message.id,
                _ => {}
            }
        };
        assert_eq!(replayed_request_id, request_id);
        new_incoming_tx
            .unbounded_send(proto::Ack {}.into_envelope(2, Some(request_id), None))
            .unwrap();

        resync.await.expect("resync");
        request.await.expect("request resolves after reconnect");
    }

    #[gpui::test]
    async fn reconnect_sync_timeout_releases_request(cx: &mut TestAppContext) {
        let (_incoming_tx, incoming_rx) = mpsc::unbounded();
        let (outgoing_tx, _outgoing_rx) = mpsc::unbounded();
        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test", false));
        assert!(client.resync(RECONNECT_SYNC_TIMEOUT).await.is_err());
        assert!(client.response_channels.lock().is_empty());
        assert!(client.buffer.lock().is_empty());
    }

    #[gpui::test]
    async fn document_capability_requires_server_advertisement(cx: &mut TestAppContext) {
        let (incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, _outgoing_rx) = mpsc::unbounded::<Envelope>();
        let client = cx
            .update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "document-test", false));
        assert!(!client.supports_document_chunks.load(SeqCst));
        assert!(!client.supports_epub_entries.load(SeqCst));
        assert!(!client.supports_office_entries.load(SeqCst));
        assert!(!client.supports_model_chunks.load(SeqCst));
        assert!(!client.supports_cad_documents.load(SeqCst));
        assert!(!client.supports_upload_chunks.load(SeqCst));
        assert!(!client.supports_download_chunks.load(SeqCst));
        assert!(!client.supports_git_operation_cancellation.load(SeqCst));
        assert!(!client.supports_create_remote_directory.load(SeqCst));
        assert!(!client.supports_list_worktree_files.load(SeqCst));
        assert!(!client.supports_download_bundle.load(SeqCst));
        assert!(!client.supports_git_outgoing_commits.load(SeqCst));
        for (capabilities, expected) in [
            (Vec::new(), false),
            (vec![DOCUMENT_CHUNKS_CAPABILITY.to_owned()], true),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_document_chunks.load(SeqCst), expected);
            assert!(!client.supports_model_chunks.load(SeqCst));
            assert!(!client.supports_epub_entries.load(SeqCst));
        }
        for (capabilities, expected) in [
            (vec![EPUB_ENTRIES_CAPABILITY.to_owned()], true),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver EPUB capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_epub_entries.load(SeqCst), expected);
        }
        for (capabilities, expected) in [
            (vec![OFFICE_ENTRIES_CAPABILITY.to_owned()], true),
            (vec![EPUB_ENTRIES_CAPABILITY.to_owned()], false),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver office capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_office_entries.load(SeqCst), expected);
        }
        for (capabilities, expected) in [
            (vec![MODEL_CHUNKS_CAPABILITY.to_owned()], true),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver model capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_model_chunks.load(SeqCst), expected);
        }
        for (capabilities, expected) in [
            (vec![CAD_DOCUMENTS_CAPABILITY.to_owned()], true),
            (vec![DOCUMENT_CHUNKS_CAPABILITY.to_owned()], false),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver CAD capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_cad_documents.load(SeqCst), expected);
        }
        for (capabilities, expected) in [
            (vec![UPLOAD_CHUNKS_CAPABILITY.to_owned()], true),
            (
                vec![
                    UPLOAD_CHUNKS_CAPABILITY.to_owned(),
                    EPUB_ENTRIES_CAPABILITY.to_owned(),
                ],
                true,
            ),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver upload capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_upload_chunks.load(SeqCst), expected);
        }
        for (capabilities, expected) in [
            (vec![DOWNLOAD_CHUNKS_CAPABILITY.to_owned()], true),
            (
                vec![
                    DOWNLOAD_CHUNKS_CAPABILITY.to_owned(),
                    UPLOAD_CHUNKS_CAPABILITY.to_owned(),
                ],
                true,
            ),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver download capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_download_chunks.load(SeqCst), expected);
        }
        for (capabilities, expected) in [
            (vec![GIT_OPERATION_CANCELLATION_CAPABILITY.to_owned()], true),
            (
                vec![
                    GIT_OPERATION_CANCELLATION_CAPABILITY.to_owned(),
                    DOWNLOAD_CHUNKS_CAPABILITY.to_owned(),
                ],
                true,
            ),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver git operation cancellation capabilities");
            cx.run_until_parked();
            assert_eq!(
                client.supports_git_operation_cancellation.load(SeqCst),
                expected
            );
        }
        for (capabilities, expected) in [
            (vec![CREATE_REMOTE_DIRECTORY_CAPABILITY.to_owned()], true),
            (
                vec![
                    CREATE_REMOTE_DIRECTORY_CAPABILITY.to_owned(),
                    TEMPORARY_FILES_CAPABILITY.to_owned(),
                ],
                true,
            ),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver create remote directory capabilities");
            cx.run_until_parked();
            assert_eq!(
                client.supports_create_remote_directory.load(SeqCst),
                expected
            );
        }
        for (capabilities, expected) in [
            (vec![LIST_WORKTREE_FILES_CAPABILITY.to_owned()], true),
            (
                vec![
                    LIST_WORKTREE_FILES_CAPABILITY.to_owned(),
                    DOWNLOAD_CHUNKS_CAPABILITY.to_owned(),
                    DOWNLOAD_BUNDLE_CAPABILITY.to_owned(),
                ],
                true,
            ),
            (Vec::new(), false),
        ] {
            let bundle = capabilities
                .iter()
                .any(|name| name == DOWNLOAD_BUNDLE_CAPABILITY);
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver worktree file listing capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_list_worktree_files.load(SeqCst), expected);
            assert_eq!(client.supports_download_bundle.load(SeqCst), bundle);
        }
        for (capabilities, expected) in [
            (vec![GIT_OUTGOING_COMMITS_CAPABILITY.to_owned()], true),
            (
                vec![
                    GIT_OUTGOING_COMMITS_CAPABILITY.to_owned(),
                    LIST_WORKTREE_FILES_CAPABILITY.to_owned(),
                ],
                true,
            ),
            (Vec::new(), false),
        ] {
            incoming_tx
                .unbounded_send(proto::RemoteStarted { capabilities }.into_envelope(0, None, None))
                .expect("deliver git outgoing commits capabilities");
            cx.run_until_parked();
            assert_eq!(client.supports_git_outgoing_commits.load(SeqCst), expected);
        }
    }

    #[test]
    fn missing_worktree_errors_are_scoped_to_project_requests() {
        assert!(is_missing_remote_worktree(
            "OpenBufferByPath",
            "no such worktree"
        ));
        assert!(is_missing_remote_worktree(
            "CreateProjectEntry",
            "worktree not found"
        ));
        assert!(!is_missing_remote_worktree(
            "CreateProjectEntry",
            "permission denied"
        ));
        assert!(!is_missing_remote_worktree("LspQuery", "no such worktree"));
        assert!(!is_missing_remote_worktree(
            "OpenBufferByPath",
            "unknown buffer id 1"
        ));
    }

    #[gpui::test]
    async fn test_missing_worktree_invalidates_session(cx: &mut TestAppContext) {
        let (incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, _outgoing_rx) = mpsc::unbounded::<Envelope>();
        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));
        let request = client.request_dynamic(
            proto::Ping {}.into_envelope(0, None, None),
            "OpenBufferByPath",
            true,
            None,
        );
        incoming_tx
            .unbounded_send(
                ErrorCode::Internal
                    .message("no such worktree".to_string())
                    .to_proto()
                    .into_envelope(100, Some(0), None),
            )
            .unwrap();
        assert!(request.await.is_err());
        assert!(client.session_is_invalid.load(SeqCst));
        assert!(client.session_invalidated.wait().await.is_some());
        assert!(client.resync(HEARTBEAT_TIMEOUT).await.is_err());
        assert!(client.request(proto::Ping {}).await.is_err());
        assert!(client.response_channels.lock().is_empty());
    }

    #[gpui::test]
    async fn test_channel_client_request_stream_terminates_on_error(cx: &mut TestAppContext) {
        let (incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded::<Envelope>();

        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));

        // The client sends RemoteStarted on startup; drain the outgoing channel
        // so it doesn't block.
        let _drain_outgoing = cx
            .executor()
            .spawn(async move { while outgoing_rx.next().await.is_some() {} });

        let mut stream = client
            .request_stream_dynamic(proto::Test { id: 0 }.into_envelope(0, None, None), "Test")
            .await
            .unwrap();

        let request_id = 0;

        incoming_tx
            .unbounded_send(proto::Test { id: 1 }.into_envelope(100, Some(request_id), None))
            .unwrap();

        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(
            proto::Test::from_envelope(first).unwrap(),
            proto::Test { id: 1 }
        );

        // Send an Error without a trailing EndStream. The Error alone should
        // terminate the stream.
        incoming_tx
            .unbounded_send(
                ErrorCode::Internal
                    .message("boom".to_string())
                    .to_proto()
                    .into_envelope(101, Some(request_id), None),
            )
            .unwrap();

        let second = stream.next().await.unwrap();
        let error = second.unwrap_err();
        assert!(
            format!("{error}").contains("boom"),
            "expected error to surface server message, got: {error}"
        );

        assert!(stream.next().await.is_none());
        assert_eq!(client.stream_response_channels.lock().len(), 0);
    }

    #[gpui::test]
    async fn test_channel_client_dropping_stream_request_before_response_cleans_up_channel(
        cx: &mut TestAppContext,
    ) {
        let (_incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded::<Envelope>();

        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));

        let _drain_outgoing = cx
            .executor()
            .spawn(async move { while outgoing_rx.next().await.is_some() {} });

        let stream = client
            .request_stream_dynamic(proto::Test { id: 0 }.into_envelope(0, None, None), "Test")
            .await
            .unwrap();

        assert_eq!(client.stream_response_channels.lock().len(), 1);

        drop(stream);
        cx.run_until_parked();

        assert_eq!(
            client.stream_response_channels.lock().len(),
            0,
            "dropping a stream before any responses arrive should remove response channel bookkeeping"
        );
    }

    #[gpui::test]
    async fn test_channel_client_dropping_stream_request_before_completion(
        cx: &mut TestAppContext,
    ) {
        let (incoming_tx, incoming_rx) = mpsc::unbounded::<Envelope>();
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded::<Envelope>();

        let client =
            cx.update(|cx| ChannelClient::new(incoming_rx, outgoing_tx, cx, "test-client", false));

        let _drain_outgoing = cx
            .executor()
            .spawn(async move { while outgoing_rx.next().await.is_some() {} });

        let mut stream = client
            .request_stream_dynamic(proto::Test { id: 0 }.into_envelope(0, None, None), "Test")
            .await
            .unwrap();

        let request_id = 0;

        incoming_tx
            .unbounded_send(proto::Test { id: 1 }.into_envelope(100, Some(request_id), None))
            .unwrap();
        let _ = stream.next().await.unwrap().unwrap();

        assert_eq!(client.stream_response_channels.lock().len(), 1);

        drop(stream);

        // Inject an orphaned non-terminal response. The read loop should detect
        // that the consumer has been dropped and clean up its bookkeeping (no
        // EndStream sent here on purpose, otherwise the cleanup would happen
        // via the terminal-response path and mask the bug under test).
        incoming_tx
            .unbounded_send(proto::Test { id: 2 }.into_envelope(101, Some(request_id), None))
            .unwrap();

        cx.run_until_parked();

        assert_eq!(
            client.stream_response_channels.lock().len(),
            0,
            "stream channel should be removed once the consumer has dropped the stream"
        );
    }

    #[test]
    fn test_ssh_host_ignores_nickname() {
        let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "1.2.3.4".into(),
            nickname: Some("My Cool Project".to_string()),
            ..Default::default()
        });

        assert_eq!(options.host(), "1.2.3.4");
    }
}
