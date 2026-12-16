use anyhow::{Context as _, Result, anyhow};
use client::ProjectId;
use collections::HashMap;
use collections::HashSet;
use gpui::TasksIncluded;
use language::File;
use lsp::LanguageServerId;

use extension::ExtensionHostProxy;
use extension_host::headless_host::HeadlessExtensionStore;
use fs::Fs;
use futures::{channel::oneshot, stream::StreamExt as _};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, PromptLevel, Task, TaskExt};
use http_client::HttpClient;
use language::{Buffer, BufferEvent, LanguageRegistry, proto::serialize_operation};
use node_runtime::NodeRuntime;
use project::{
    AgentRegistryStore, LspStore, LspStoreEvent, ManifestTree, PrettierStore, ProjectEnvironment,
    ProjectPath, ToolchainStore, WorktreeId,
    agent_server_store::AgentServerStore,
    buffer_store::{BufferStore, BufferStoreEvent},
    context_server_store::ContextServerStore,
    debugger::{breakpoint_store::BreakpointStore, dap_store::DapStore},
    git_store::GitStore,
    image_store::ImageId,
    lsp_store::log_store::{
        self, GlobalLogStore, LanguageServerKind, LanguageServerLogKey, LogKind,
    },
    project_settings::SettingsObserver,
    search::SearchQuery,
    task_store::TaskStore,
    trusted_worktrees::{PathTrust, RemoteHostLocation, TrustedWorktrees},
    worktree_store::{WorktreeIdCounter, WorktreeStore},
};
use rpc::{
    AnyProtoClient, TypedEnvelope,
    proto::{self, REMOTE_SERVER_PEER_ID, REMOTE_SERVER_PROJECT_ID},
};
use smol::{fs as async_fs, process::Child};

use futures::{SinkExt, Stream, channel::mpsc};

use settings::{Settings as _, SettingsLocation, initial_server_settings_content};
use std::{
    mem,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use sysinfo::{Disks, Networks, ProcessRefreshKind, RefreshKind, System, UpdateKind};
use system_specs::hardware::HardwareSampler;
use terminal::terminal_settings::TerminalSettings;
use util::{ResultExt, paths::PathStyle, rel_path::RelPath};
use worktree::Worktree;

use crate::hosted_terminals::{HOSTED_INSTANCE_ID, HostedTerminals};
use crate::persistent_terminal::{OutputPull, PersistentTerminalManager};

struct SystemStatsSampler {
    system: System,
    disks: Disks,
    networks: Networks,
    hardware: HardwareSampler,
    last_sample: Instant,
}

impl SystemStatsSampler {
    fn new() -> Self {
        let mut system = System::new();
        system.refresh_cpu_all();
        system.refresh_memory();
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        Self {
            system,
            disks: Disks::new_with_refreshed_list(),
            networks: Networks::new_with_refreshed_list(),
            hardware: HardwareSampler::new(),
            last_sample: Instant::now(),
        }
    }

    fn sample(&mut self) -> proto::GetSystemStatsResponse {
        let elapsed = self.last_sample.elapsed().as_secs_f64().max(0.001);
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        self.system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing(),
        );
        self.disks.refresh(true);
        self.networks.refresh(true);
        self.last_sample = Instant::now();

        let disk_total_bytes: u64 = self.disks.iter().map(|disk| disk.total_space()).sum();
        let disk_available_bytes: u64 = self.disks.iter().map(|disk| disk.available_space()).sum();
        let received: u64 = self.networks.values().map(|data| data.received()).sum();
        let transmitted: u64 = self.networks.values().map(|data| data.transmitted()).sum();
        let load = System::load_average();
        let local_ip_addresses =
            ranked_local_ip_addresses(self.networks.iter().flat_map(|(name, data)| {
                data.ip_networks()
                    .iter()
                    .map(move |network| (name.as_str(), network.addr))
            }));
        let hardware = self.hardware.sample();

        proto::GetSystemStatsResponse {
            hostname: System::host_name().unwrap_or_else(|| i18n::t!("26c953ee7077ba21").into()),
            os_name: System::long_os_version()
                .or_else(System::name)
                .unwrap_or_else(|| i18n::t!("8ba4d93bac24e511").into()),
            kernel_version: System::kernel_version().unwrap_or_default(),
            uptime_seconds: System::uptime(),
            cpu_usage_percent: self.system.global_cpu_usage(),
            cpu_core_usage_percent: self
                .system
                .cpus()
                .iter()
                .map(|cpu| cpu.cpu_usage())
                .collect(),
            memory_used_bytes: self.system.used_memory(),
            memory_total_bytes: self.system.total_memory(),
            swap_used_bytes: self.system.used_swap(),
            swap_total_bytes: self.system.total_swap(),
            disk_used_bytes: disk_total_bytes.saturating_sub(disk_available_bytes),
            disk_total_bytes,
            network_received_bytes_per_second: (received as f64 / elapsed) as u64,
            network_transmitted_bytes_per_second: (transmitted as f64 / elapsed) as u64,
            process_count: self.system.processes().len().try_into().unwrap_or(u32::MAX),
            load_average_one: load.one,
            load_average_five: load.five,
            load_average_fifteen: load.fifteen,
            local_ip_addresses: local_ip_addresses
                .into_iter()
                .map(|address| address.to_string())
                .collect(),
            temperatures: hardware
                .temperatures
                .into_iter()
                .map(|reading| proto::SystemTemperature {
                    label: reading.label,
                    source: reading.source.wire_name().to_string(),
                    celsius: reading.celsius,
                })
                .collect(),
            gpus: hardware
                .gpus
                .into_iter()
                .map(|gpu| proto::SystemGpuReading {
                    name: gpu.name,
                    vendor: gpu.vendor,
                    driver_version: gpu.driver_version,
                    memory_total_bytes: gpu.memory_total_bytes,
                    memory_used_bytes: gpu.memory_used_bytes,
                    utilization_percent: gpu.utilization_percent,
                    temperature_celsius: gpu.temperature_celsius,
                })
                .collect(),
            sampled_at_unix_seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs().try_into().unwrap_or(i64::MAX))
                .unwrap_or_default(),
        }
    }
}

fn is_local_address(address: std::net::IpAddr) -> bool {
    match address {
        std::net::IpAddr::V4(address) => {
            !address.is_loopback()
                && !address.is_link_local()
                && !address.is_unspecified()
                && !address.is_broadcast()
        }
        std::net::IpAddr::V6(address) => {
            !address.is_loopback()
                && !address.is_unspecified()
                && address.to_ipv4_mapped().is_none()
                && (address.segments()[0] & 0xffc0) != 0xfe80
        }
    }
}

fn is_virtual_interface(name: &str) -> bool {
    const VIRTUAL_INTERFACE_PREFIXES: &[&str] = &[
        "docker",
        "veth",
        "br-",
        "virbr",
        "vmnet",
        "vboxnet",
        "vethernet",
        "hyper-v",
        "tun",
        "tap",
        "wg",
        "zt",
        "tailscale",
        "utun",
        "awdl",
        "llw",
        "bridge",
        "dummy",
    ];
    let name = name.to_ascii_lowercase();
    VIRTUAL_INTERFACE_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Orders local addresses by how likely they are to be the one a user wants to
/// connect to: a private IPv4 on a physical interface first, then a public
/// IPv4, and virtual/bridge or IPv6 addresses last. Kept in sync with the
/// activity indicator's local sampler; the client shows only the first entry.
fn ranked_local_ip_addresses<'a>(
    interfaces: impl IntoIterator<Item = (&'a str, std::net::IpAddr)>,
) -> Vec<std::net::IpAddr> {
    let mut addresses: Vec<(u8, u8, std::net::IpAddr)> = interfaces
        .into_iter()
        .filter(|(_, address)| is_local_address(*address))
        .map(|(name, address)| {
            let interface_rank = u8::from(is_virtual_interface(name));
            let family_rank = match address {
                std::net::IpAddr::V4(address) => u8::from(!address.is_private()),
                std::net::IpAddr::V6(_) => 2,
            };
            (interface_rank, family_rank, address)
        })
        .collect();
    addresses.sort_by_key(|(interface_rank, family_rank, address)| {
        (*interface_rank, *family_rank, *address)
    });
    addresses.dedup_by_key(|(_, _, address)| *address);
    addresses
        .into_iter()
        .map(|(_, _, address)| address)
        .collect()
}

pub struct HeadlessProject {
    pub fs: Arc<dyn Fs>,
    pub session: AnyProtoClient,
    pub worktree_store: Entity<WorktreeStore>,
    pub buffer_store: Entity<BufferStore>,
    pub lsp_store: Entity<LspStore>,
    pub task_store: Entity<TaskStore>,
    pub dap_store: Entity<DapStore>,
    pub breakpoint_store: Entity<BreakpointStore>,
    pub agent_server_store: Entity<AgentServerStore>,
    pub context_server_store: Entity<ContextServerStore>,
    pub settings_observer: Entity<SettingsObserver>,
    pub next_entry_id: Arc<AtomicUsize>,
    pub languages: Arc<LanguageRegistry>,
    pub extensions: Entity<HeadlessExtensionStore>,
    pub git_store: Entity<GitStore>,
    pub environment: Entity<ProjectEnvironment>,
    pub profiling_collector: gpui::ProfilingCollector,
    // Used mostly to keep alive the toolchain store for RPC handlers.
    // Local variant is used within LSP store, but that's a separate entity.
    pub _toolchain_store: Entity<ToolchainStore>,
    pub kernels: HashMap<String, Child>,
    persistent_terminals: Arc<PersistentTerminalManager>,
    hosted_terminals: Arc<HostedTerminals>,
    epub_read_limiter: Arc<async_lock::Semaphore>,
    search_buffer_batches: async_channel::Sender<SearchBufferBatch>,
    _search_buffer_sender: Task<()>,
}

pub struct HeadlessAppState {
    pub session: AnyProtoClient,
    pub fs: Arc<dyn Fs>,
    pub http_client: Arc<dyn HttpClient>,
    pub node_runtime: NodeRuntime,
    pub languages: Arc<LanguageRegistry>,
    pub extension_host_proxy: Arc<ExtensionHostProxy>,
    pub startup_time: Instant,
}

async fn cleanup_temporary_files(directory: &Path) {
    const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

    let Ok(mut entries) = async_fs::read_dir(directory).await else {
        return;
    };
    while let Some(entry) = futures::StreamExt::next(&mut entries).await {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(metadata) = entry.metadata().await else {
            continue;
        };
        let is_expired = metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= RETENTION);
        if !is_expired {
            continue;
        }

        if let Err(error) = async_fs::remove_file(entry.path()).await {
            log::warn!("failed to remove expired temporary clipboard file: {error:#}");
        }
    }
}

const MAX_SEARCH_CANDIDATES_PER_BATCH: usize = 64;
const MAX_UNACKNOWLEDGED_SEARCH_BYTES: usize = 1024 * 1024;

struct SearchBufferBatch {
    buffers: Vec<Entity<Buffer>>,
    handle: u64,
    peer_id: proto::PeerId,
    project_id: u64,
    completion: oneshot::Sender<Result<()>>,
}

impl HeadlessProject {
    pub fn init(cx: &mut App) {
        settings::init(cx);
        log_store::init(true, cx);
    }

    pub fn new(
        HeadlessAppState {
            session,
            fs,
            http_client,
            node_runtime,
            languages,
            extension_host_proxy: proxy,
            startup_time,
        }: HeadlessAppState,
        init_worktree_trust: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        debug_adapter_extension::init(proxy.clone(), cx);
        languages::init(languages.clone(), fs.clone(), node_runtime.clone(), cx);

        let worktree_store = cx.new(|cx| {
            let mut store = WorktreeStore::local(true, fs.clone(), WorktreeIdCounter::get(cx));
            store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            store
        });

        if init_worktree_trust {
            project::trusted_worktrees::track_worktree_trust(
                worktree_store.clone(),
                None::<RemoteHostLocation>,
                Some((session.clone(), ProjectId(REMOTE_SERVER_PROJECT_ID))),
                None,
                cx,
            );
        }

        let environment =
            cx.new(|cx| ProjectEnvironment::new(None, worktree_store.downgrade(), None, true, cx));
        let manifest_tree = ManifestTree::new(worktree_store.clone(), cx);
        let toolchain_store = cx.new(|cx| {
            ToolchainStore::local(
                languages.clone(),
                worktree_store.clone(),
                environment.clone(),
                manifest_tree.clone(),
                cx,
            )
        });

        let buffer_store = cx.new(|cx| {
            let mut buffer_store = BufferStore::local(worktree_store.clone(), cx);
            buffer_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            buffer_store
        });

        let breakpoint_store = cx.new(|_| {
            let mut breakpoint_store =
                BreakpointStore::local(worktree_store.clone(), buffer_store.clone());
            breakpoint_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone());

            breakpoint_store
        });

        let dap_store = cx.new(|cx| {
            let mut dap_store = DapStore::new_local(
                http_client.clone(),
                node_runtime.clone(),
                fs.clone(),
                environment.clone(),
                toolchain_store.read(cx).as_language_toolchain_store(),
                worktree_store.clone(),
                breakpoint_store.clone(),
                true,
                cx,
            );
            dap_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            dap_store
        });

        let git_store = cx.new(|cx| {
            let mut store = GitStore::local(
                &worktree_store,
                buffer_store.clone(),
                environment.clone(),
                fs.clone(),
                cx,
            );
            store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            store
        });

        let prettier_store = cx.new(|cx| {
            PrettierStore::new(
                node_runtime.clone(),
                fs.clone(),
                languages.clone(),
                worktree_store.clone(),
                cx,
            )
        });

        let task_store = cx.new(|cx| {
            let mut task_store = TaskStore::local(
                buffer_store.downgrade(),
                worktree_store.clone(),
                toolchain_store.read(cx).as_language_toolchain_store(),
                environment.clone(),
                git_store.clone(),
                cx,
            );
            task_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            task_store
        });
        let settings_observer = cx.new(|cx| {
            let mut observer = SettingsObserver::new_local(
                fs.clone(),
                worktree_store.clone(),
                task_store.clone(),
                true,
                cx,
            );
            observer.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            observer
        });

        let lsp_store = cx.new(|cx| {
            let mut lsp_store = LspStore::new_local(
                buffer_store.clone(),
                worktree_store.clone(),
                prettier_store.clone(),
                toolchain_store
                    .read(cx)
                    .as_local_store()
                    .expect("Toolchain store to be local")
                    .clone(),
                environment.clone(),
                manifest_tree,
                languages.clone(),
                http_client.clone(),
                fs.clone(),
                cx,
            );
            lsp_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            lsp_store
        });

        AgentRegistryStore::init_global(cx, fs.clone(), http_client.clone());

        let agent_server_store = cx.new(|cx| {
            let mut agent_server_store = AgentServerStore::local(
                node_runtime.clone(),
                fs.clone(),
                environment.clone(),
                http_client.clone(),
                cx,
            );
            agent_server_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            agent_server_store
        });

        let context_server_store = cx.new(|cx| {
            let mut context_server_store =
                ContextServerStore::local(worktree_store.clone(), None, true, cx);
            context_server_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone());
            context_server_store
        });

        cx.subscribe(&lsp_store, Self::on_lsp_store_event).detach();
        language_extension::init(
            language_extension::LspAccess::ViaLspStore(lsp_store.downgrade()),
            proxy.clone(),
            languages.clone(),
        );

        cx.subscribe(&buffer_store, |_this, _buffer_store, event, cx| {
            if let BufferStoreEvent::BufferAdded(buffer) = event {
                cx.subscribe(buffer, Self::on_buffer_event).detach();
            }
        })
        .detach();

        let extensions = HeadlessExtensionStore::new(
            fs.clone(),
            http_client.clone(),
            paths::remote_extensions_dir().to_path_buf(),
            proxy,
            node_runtime,
            cx,
        );

        // local_machine -> ssh handlers
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &worktree_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &buffer_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &cx.entity());
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &lsp_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &task_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &toolchain_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &dap_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &breakpoint_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &settings_observer);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &git_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &agent_server_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &context_server_store);

        session.add_request_handler(cx.weak_entity(), Self::handle_list_remote_directory);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_path_metadata);
        session.add_request_handler(cx.weak_entity(), Self::handle_shutdown_remote_server);
        session.add_request_handler(cx.weak_entity(), Self::handle_ping);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_processes);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_remote_profiling_data);
        session.add_request_handler(cx.weak_entity(), Self::handle_create_temporary_file);
        session.add_request_handler(cx.weak_entity(), Self::handle_create_remote_directory);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_system_stats);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_document_chunk);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_download_chunk);
        session.add_request_handler(cx.weak_entity(), Self::handle_list_worktree_files);
        session.add_request_handler(cx.weak_entity(), Self::handle_download_bundle);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_epub_entry);
        session.add_request_handler(cx.weak_entity(), Self::handle_create_persistent_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_persistent_terminal_input);
        session.add_request_handler(cx.weak_entity(), Self::handle_resize_persistent_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_persistent_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_close_persistent_terminal);
        session.add_stream_request_handler(
            cx.weak_entity(),
            Self::handle_subscribe_persistent_terminal,
        );
        session.add_request_handler(
            cx.weak_entity(),
            Self::handle_persistent_terminal_output_credit,
        );
        session.add_request_handler(cx.weak_entity(), Self::handle_host_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_list_hosted_terminals);
        session.add_request_handler(cx.weak_entity(), Self::handle_attach_hosted_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_detach_hosted_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_unhost_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_take_hosted_terminal_control);
        session.add_request_handler(cx.weak_entity(), Self::handle_rename_hosted_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_terminate_hosted_terminal);
        session.add_request_handler(cx.weak_entity(), Self::handle_delete_hosted_terminal);

        session.add_entity_request_handler(Self::handle_add_worktree);
        session.add_request_handler(cx.weak_entity(), Self::handle_remove_worktree);

        session.add_entity_request_handler(Self::handle_open_buffer_by_path);
        session.add_entity_request_handler(Self::handle_open_new_buffer);
        session.add_entity_request_handler(Self::handle_find_search_candidates);
        session.add_entity_request_handler(Self::handle_open_server_settings);
        session.add_entity_request_handler(Self::handle_get_directory_environment);
        session.add_entity_request_handler(Self::handle_get_terminal_shell);
        session.add_entity_message_handler(Self::handle_toggle_lsp_logs);
        session.add_entity_request_handler(Self::handle_open_image_by_path);
        session.add_entity_request_handler(Self::handle_trust_worktrees);
        session.add_entity_request_handler(Self::handle_restrict_worktrees);
        session.add_entity_request_handler(Self::handle_download_file_by_path);

        session.add_entity_message_handler(Self::handle_find_search_candidates_cancel);
        session.add_entity_request_handler(BufferStore::handle_update_buffer);
        session.add_entity_message_handler(BufferStore::handle_close_buffer);

        session.add_request_handler(
            extensions.downgrade(),
            HeadlessExtensionStore::handle_sync_extensions,
        );
        session.add_request_handler(
            extensions.downgrade(),
            HeadlessExtensionStore::handle_install_extension,
        );

        session.add_request_handler(cx.weak_entity(), Self::handle_spawn_kernel);
        session.add_request_handler(cx.weak_entity(), Self::handle_kill_kernel);

        BufferStore::init(&session);
        WorktreeStore::init(&session);
        SettingsObserver::init(&session);
        LspStore::init(&session);
        TaskStore::init(Some(&session));
        ToolchainStore::init(&session);
        DapStore::init(&session, cx);
        // todo(debugger): Re init breakpoint store when we set it up for collab
        BreakpointStore::init(&session);
        GitStore::init(&session);
        AgentServerStore::init_headless(&session);
        ContextServerStore::init_headless(&session);

        let (search_buffer_batches, batches) = async_channel::bounded::<SearchBufferBatch>(1);
        let search_buffer_sender = cx.spawn({
            let buffer_store = buffer_store.clone();
            let client = session.clone();
            async move |_, cx| {
                while let Ok(batch) = batches.recv().await {
                    let result = async {
                        let mut buffer_ids = Vec::new();
                        let mut unacknowledged_bytes = 0;
                        for buffer in &batch.buffers {
                            if batch.completion.is_canceled() {
                                break;
                            }
                            let (buffer_id, transferred_bytes, transfer) =
                                buffer_store.update(cx, |store, cx| {
                                    let buffer_id = buffer.read(cx).remote_id();
                                    let transferred_bytes = if store.is_shared(buffer_id, cx) {
                                        0
                                    } else {
                                        buffer.read(cx).len()
                                    };
                                    let transfer = store.create_buffer_for_peer(
                                        buffer,
                                        REMOTE_SERVER_PEER_ID,
                                        cx,
                                    );
                                    (buffer_id, transferred_bytes, transfer)
                                });
                            transfer.await?;
                            buffer_ids.push(buffer_id.to_proto());
                            unacknowledged_bytes += transferred_bytes;
                            if unacknowledged_bytes >= MAX_UNACKNOWLEDGED_SEARCH_BYTES {
                                Self::send_search_candidates(
                                    &client,
                                    &batch,
                                    mem::take(&mut buffer_ids),
                                )
                                .await?;
                                unacknowledged_bytes = 0;
                            }
                        }
                        if !buffer_ids.is_empty() {
                            Self::send_search_candidates(&client, &batch, buffer_ids).await?;
                        }
                        anyhow::Ok(())
                    }
                    .await;

                    batch.completion.send(result).ok();
                }
            }
        });

        HeadlessProject {
            next_entry_id: Default::default(),
            session,
            settings_observer,
            fs,
            worktree_store,
            buffer_store,
            lsp_store,
            task_store,
            dap_store,
            breakpoint_store,
            agent_server_store,
            context_server_store,
            languages,
            extensions,
            git_store,
            environment,
            profiling_collector: gpui::ProfilingCollector::new(startup_time),
            _toolchain_store: toolchain_store,
            kernels: Default::default(),
            persistent_terminals: Arc::new(PersistentTerminalManager::new()),
            hosted_terminals: Arc::new(HostedTerminals::new(
                paths::remote_server_state_dir().join("hosted-terminals"),
            )),
            epub_read_limiter: Arc::new(async_lock::Semaphore::new(2)),
            search_buffer_batches,
            _search_buffer_sender: search_buffer_sender,
        }
    }

    fn on_buffer_event(
        &mut self,
        buffer: Entity<Buffer>,
        event: &BufferEvent,
        cx: &mut Context<Self>,
    ) {
        if let BufferEvent::Operation {
            operation,
            is_local: true,
        } = event
        {
            cx.background_spawn(self.session.request(proto::UpdateBuffer {
                project_id: REMOTE_SERVER_PROJECT_ID,
                buffer_id: buffer.read(cx).remote_id().to_proto(),
                operations: vec![serialize_operation(operation)],
            }))
            .detach()
        }
    }

    fn on_lsp_store_event(
        &mut self,
        lsp_store: Entity<LspStore>,
        event: &LspStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            LspStoreEvent::LanguageServerAdded(id, name, worktree_id) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    log_store.update(cx, |log_store, cx| {
                        log_store.add_language_server(
                            LanguageServerKind::LocalSsh {
                                lsp_store: self.lsp_store.downgrade(),
                            },
                            *id,
                            Some(name.clone()),
                            *worktree_id,
                            lsp_store.read(cx).language_server_for_id(*id),
                            cx,
                        );
                    });
                }
            }
            LspStoreEvent::SupplementaryLanguageServerAdded(id, name) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    log_store.update(cx, |log_store, cx| {
                        log_store.add_language_server(
                            LanguageServerKind::LocalSsh {
                                lsp_store: self.lsp_store.downgrade(),
                            },
                            *id,
                            Some(name.clone()),
                            None,
                            lsp_store.read(cx).language_server_for_id(*id),
                            cx,
                        );
                    });
                }
            }
            LspStoreEvent::LanguageServerRemoved(id)
            | LspStoreEvent::SupplementaryLanguageServerRemoved(id) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    let server_key = LanguageServerLogKey::new(
                        LanguageServerKind::LocalSsh {
                            lsp_store: self.lsp_store.downgrade(),
                        },
                        *id,
                    );
                    log_store.update(cx, |log_store, cx| {
                        log_store.remove_language_server(&server_key, cx);
                    });
                }
                self.session
                    .send(proto::UpdateLanguageServer {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        server_name: None,
                        language_server_id: id.to_proto(),
                        variant: Some(proto::update_language_server::Variant::Removed(
                            proto::ServerRemoved {},
                        )),
                    })
                    .log_err();
            }
            LspStoreEvent::LanguageServerUpdate {
                message: proto::update_language_server::Variant::MetadataUpdated(_),
                ..
            } => {}
            LspStoreEvent::LanguageServerUpdate {
                language_server_id,
                name,
                message,
            } => {
                self.session
                    .send(proto::UpdateLanguageServer {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        server_name: name.as_ref().map(|name| name.to_string()),
                        language_server_id: language_server_id.to_proto(),
                        variant: Some(message.clone()),
                    })
                    .log_err();
            }
            LspStoreEvent::Notification(message) => {
                self.session
                    .send(proto::Toast {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        notification_id: "lsp".to_string(),
                        message: message.clone(),
                    })
                    .log_err();
            }
            LspStoreEvent::LanguageServerShowDocument(show_document_request) => {
                let request = self
                    .session
                    .request(proto::LanguageServerShowDocumentRequest {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        uri: show_document_request.uri.as_str().to_owned(),
                        external: show_document_request.external,
                        take_focus: show_document_request.take_focus,
                        selection_start: show_document_request.selection.map(|selection| {
                            proto::PointUtf16 {
                                row: selection.start.line,
                                column: selection.start.character,
                            }
                        }),
                        selection_end: show_document_request.selection.map(|selection| {
                            proto::PointUtf16 {
                                row: selection.end.line,
                                column: selection.end.character,
                            }
                        }),
                    });
                let show_document_request = show_document_request.clone();
                cx.background_spawn(async move {
                    show_document_request.respond(request.await.is_ok());
                })
                .detach();
            }
            LspStoreEvent::LanguageServerPrompt(prompt) => {
                let request = self.session.request(proto::LanguageServerPromptRequest {
                    project_id: REMOTE_SERVER_PROJECT_ID,
                    actions: prompt
                        .actions
                        .iter()
                        .map(|action| action.title.to_string())
                        .collect(),
                    level: Some(prompt_to_proto(prompt)),
                    lsp_name: prompt.lsp_name.clone(),
                    message: prompt.message.clone(),
                });
                let prompt = prompt.clone();
                cx.background_spawn(async move {
                    let response = request.await?;
                    if let Some(action_response) = response.action_response {
                        prompt.respond(action_response as usize).await;
                    }
                    anyhow::Ok(())
                })
                .detach();
            }
            _ => {}
        }
    }

    pub async fn handle_add_worktree(
        this: Entity<Self>,
        message: TypedEnvelope<proto::AddWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::AddWorktreeResponse> {
        use client::ErrorCodeExt;
        let fs = this.read_with(&cx, |this, _| this.fs.clone());
        let path = requested_worktree_path(&message.payload.path)?;

        let canonicalized = match fs.canonicalize(&path).await {
            Ok(path) => path,
            Err(e) => {
                let parent = path
                    .parent()
                    .ok_or(e)
                    .with_context(|| format!("{path:?} does not exist"))?;
                let parent = fs.canonicalize(parent).await.map_err(|_| {
                    anyhow!(
                        proto::ErrorCode::DevServerProjectPathDoesNotExist
                            .with_tag("path", path.to_string_lossy().as_ref())
                    )
                })?;
                if let Some(file_name) = path.file_name() {
                    parent.join(file_name)
                } else {
                    parent
                }
            }
        };
        let next_worktree_id = this
            .update(&mut cx, |this, cx| {
                this.worktree_store
                    .update(cx, |worktree_store, _| worktree_store.next_worktree_id())
            })
            .await?;
        let worktree = this
            .read_with(&cx.clone(), |this, _| {
                Worktree::local(
                    Arc::from(canonicalized.as_path()),
                    message.payload.visible,
                    this.fs.clone(),
                    this.next_entry_id.clone(),
                    true,
                    next_worktree_id,
                    &mut cx,
                )
            })
            .await?;

        // Terminal workspaces ask for a shallow scan so that opening a large
        // root (e.g. the user's home directory) does not index it eagerly.
        // Older clients omit the field and keep the default depth.
        if let Some(depth) = message.payload.file_scan_depth {
            this.update(&mut cx, |_, cx| {
                worktree.update(cx, |worktree, cx| {
                    worktree.set_scan_depth_override(Some(depth), cx);
                });
            });
        }

        let response = this.read_with(&cx, |_, cx| {
            let worktree = worktree.read(cx);
            proto::AddWorktreeResponse {
                worktree_id: worktree.id().to_proto(),
                canonicalized_path: canonicalized.to_string_lossy().into_owned(),
                root_repo_common_dir: worktree
                    .root_repo_common_dir()
                    .map(|p| p.to_string_lossy().into_owned()),
                root_repo_is_linked_worktree: worktree.root_repo_is_linked_worktree(),
            }
        });

        // We spawn this asynchronously, so that we can send the response back
        // *before* `worktree_store.add()` can send out UpdateProject requests
        // to the client about the new worktree.
        //
        // That lets the client manage the reference/handles of the newly-added
        // worktree, before getting interrupted by an UpdateProject request.
        //
        // This fixes the problem of the client sending the AddWorktree request,
        // headless project sending out a project update, client receiving it
        // and immediately dropping the reference of the new client, causing it
        // to be dropped on the headless project, and the client only then
        // receiving a response to AddWorktree.
        cx.spawn(async move |cx| {
            this.update(cx, |this, cx| {
                this.worktree_store.update(cx, |worktree_store, cx| {
                    worktree_store.add(&worktree, cx);
                });
            });
        })
        .detach();

        Ok(response)
    }

    pub async fn handle_remove_worktree(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RemoveWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let worktree_id = WorktreeId::from_proto(envelope.payload.worktree_id);
        this.update(&mut cx, |this, cx| {
            this.worktree_store.update(cx, |worktree_store, cx| {
                worktree_store.remove_worktree(worktree_id, cx);
            });
        });
        Ok(proto::Ack {})
    }

    pub async fn handle_open_buffer_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::OpenBufferByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path = RelPath::from_unix_str(&message.payload.path)?.into();
        let (buffer_store, buffer) = this.update(&mut cx, |this, cx| {
            let buffer_store = this.buffer_store.clone();
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.open_buffer(ProjectPath { worktree_id, path }, cx)
            });
            (buffer_store, buffer)
        });

        let buffer = buffer.await?;
        let buffer_id = buffer.read_with(&cx, |b, _| b.remote_id());
        buffer_store.update(&mut cx, |buffer_store, cx| {
            buffer_store
                .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                .detach_and_log_err(cx);
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    pub async fn handle_open_image_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::OpenImageByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenImageResponse> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path = RelPath::from_unix_str(&message.payload.path)?;
        let project_id = message.payload.project_id;
        use proto::create_image_for_peer::Variant;

        let (worktree_store, session) = this.read_with(&cx, |this, _| {
            (this.worktree_store.clone(), this.session.clone())
        });

        let worktree = worktree_store
            .read_with(&cx, |store, cx| store.worktree_for_id(worktree_id, cx))
            .context("worktree not found")?;

        let load_task = worktree.update(&mut cx, |worktree, cx| {
            worktree.load_binary_file(path.as_ref(), cx)
        });
        log::debug!(
            "[open-debug] remote open_image_by_path {:?}",
            path.as_unix_str()
        );

        let loaded_file = load_task.await?;
        let content = loaded_file.content;
        let file = loaded_file.file;
        log::debug!(
            "[open-debug] remote image read {:?} ({} bytes)",
            path.as_unix_str(),
            content.len()
        );

        let proto_file = worktree.read_with(&cx, |_worktree, cx| file.to_proto(cx));
        let image_id =
            ImageId::from(NonZeroU64::new(NEXT_ID.fetch_add(1, Ordering::Relaxed)).unwrap());

        let format = image::guess_format(&content)
            .map(|f| format!("{:?}", f).to_lowercase())
            .unwrap_or_else(|_| "unknown".to_string());

        let state = proto::ImageState {
            id: image_id.to_proto(),
            file: Some(proto_file),
            content_size: content.len() as u64,
            format,
        };

        session.send(proto::CreateImageForPeer {
            project_id,
            peer_id: Some(REMOTE_SERVER_PEER_ID),
            variant: Some(Variant::State(state)),
        })?;

        const CHUNK_SIZE: usize = 1024 * 1024; // 1MB chunks
        for chunk in content.chunks(CHUNK_SIZE) {
            session.send(proto::CreateImageForPeer {
                project_id,
                peer_id: Some(REMOTE_SERVER_PEER_ID),
                variant: Some(Variant::Chunk(proto::ImageChunk {
                    image_id: image_id.to_proto(),
                    data: chunk.to_vec(),
                })),
            })?;
        }

        Ok(proto::OpenImageResponse {
            image_id: image_id.to_proto(),
        })
    }

    pub async fn handle_trust_worktrees(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::TrustWorktrees>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let trusted_worktrees = cx
            .update(|cx| TrustedWorktrees::try_get_global(cx))
            .context("missing trusted worktrees")?;
        let worktree_store = this.read_with(&cx, |project, _| project.worktree_store.clone());
        trusted_worktrees.update(&mut cx, |trusted_worktrees, cx| {
            trusted_worktrees.trust(
                &worktree_store,
                envelope
                    .payload
                    .trusted_paths
                    .into_iter()
                    .filter_map(PathTrust::from_proto)
                    .collect(),
                cx,
            );
        });
        Ok(proto::Ack {})
    }

    pub async fn handle_restrict_worktrees(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RestrictWorktrees>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let trusted_worktrees = cx
            .update(|cx| TrustedWorktrees::try_get_global(cx))
            .context("missing trusted worktrees")?;
        let worktree_store = this.read_with(&cx, |project, _| project.worktree_store.downgrade());
        trusted_worktrees.update(&mut cx, |trusted_worktrees, cx| {
            let restricted_paths = envelope
                .payload
                .worktree_ids
                .into_iter()
                .map(WorktreeId::from_proto)
                .map(PathTrust::Worktree)
                .collect::<HashSet<_>>();
            trusted_worktrees.restrict(worktree_store, restricted_paths, cx);
        });
        Ok(proto::Ack {})
    }

    async fn handle_read_epub_entry(
        this: Entity<Self>,
        message: TypedEnvelope<proto::ReadEpubEntry>,
        cx: AsyncApp,
    ) -> Result<proto::ReadEpubEntryResponse> {
        let request = message.payload;
        let path = RelPath::from_unix_str(&request.path)?;
        let limiter = this.read_with(&cx, |this, _| this.epub_read_limiter.clone());
        let _permit = limiter.acquire_arc().await;
        let (abs_path, fs) = this.read_with(&cx, |this, cx| {
            let worktree = this
                .worktree_store
                .read(cx)
                .worktree_for_id(WorktreeId::from_proto(request.worktree_id), cx)
                .context("worktree not found")?;
            anyhow::Ok((worktree.read(cx).absolutize(&path), this.fs.clone()))
        })?;
        // EPUB chapters and office document entries travel over the same
        // message because both address a range of one ZIP entry. Servers that
        // predate office support only accept EPUB paths and never advertise
        // the office capability, so the extension decides which limits apply.
        let is_office = abs_path.extension().is_some_and(|extension| {
            ["docx", "docm", "dotx", "dotm"]
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        });
        let executor = cx.background_executor().clone();
        if is_office {
            project::epub::read_office_entry_chunk(fs, abs_path, request, executor).await
        } else {
            project::epub::read_entry_chunk(fs, abs_path, request, executor).await
        }
    }

    async fn handle_read_document_chunk(
        this: Entity<Self>,
        message: TypedEnvelope<proto::ReadDocumentChunk>,
        cx: AsyncApp,
    ) -> Result<proto::ReadDocumentChunkResponse> {
        use std::io::{Read as _, Seek as _};
        let request = message.payload;
        let path = RelPath::from_unix_str(&request.path)?;
        log::debug!(
            "[open-debug] remote read_document_chunk {:?} offset={}",
            path.as_unix_str(),
            request.offset
        );
        let limit = path
            .extension()
            .and_then(project::document_file_size_limit)
            .context("unsupported document format")?;
        let (worktree, fs) = this.read_with(&cx, |this, cx| {
            let worktree = this
                .worktree_store
                .read(cx)
                .worktree_for_id(WorktreeId::from_proto(request.worktree_id), cx);
            (worktree, this.fs.clone())
        });
        let worktree = worktree.context("worktree not found")?;
        let abs_path = worktree.read_with(&cx, |worktree, _| worktree.absolutize(&path));
        let metadata = fs
            .metadata(&abs_path)
            .await?
            .context("document not found")?;
        anyhow::ensure!(
            !metadata.is_dir && !metadata.is_fifo,
            "not a regular document file"
        );
        anyhow::ensure!(
            metadata.len <= limit && request.offset <= metadata.len,
            "document is too large or offset is invalid"
        );
        let mtime: proto::Timestamp = metadata.mtime.into();
        if request.offset > 0 {
            anyhow::ensure!(
                request.expected_size == metadata.len && request.expected_mtime == Some(mtime),
                "document changed while loading"
            );
        }
        let mut handle = fs.open_sync(&abs_path).await?;
        let length =
            (metadata.len - request.offset).min(project::DOCUMENT_CHUNK_SIZE as u64) as usize;
        let content = cx
            .background_spawn(async move {
                handle.seek(std::io::SeekFrom::Start(request.offset))?;
                let mut content = vec![0; length];
                handle.read_exact(&mut content)?;
                anyhow::Ok(content)
            })
            .await?;
        let after = fs
            .metadata(&abs_path)
            .await?
            .context("document removed while loading")?;
        anyhow::ensure!(
            after.len == metadata.len && after.mtime == metadata.mtime,
            "document changed while loading"
        );
        let file = worktree.read_with(&cx, |worktree, _| {
            let entry = worktree.entry_for_path(&path);
            proto::File {
                worktree_id: request.worktree_id,
                entry_id: entry.map(|entry| entry.id.to_proto()),
                path: request.path.clone(),
                mtime: Some(mtime),
                is_deleted: false,
                is_historic: false,
                is_private: entry.is_some_and(|entry| entry.is_private),
            }
        });
        log::debug!(
            "[open-debug] remote document chunk {:?} offset={} returned {} of {} bytes",
            path.as_unix_str(),
            request.offset,
            content.len(),
            metadata.len
        );
        Ok(proto::ReadDocumentChunkResponse {
            file: Some(file),
            content,
            total_size: metadata.len,
        })
    }

    /// Serves one bounded chunk of a downloadable file.
    ///
    /// The client pulls chunks in order and only asks for the next one after
    /// writing the previous response, so a download never queues a whole file
    /// ahead of terminal output on the shared connection. The file size and
    /// modification time are re-checked around every read so a file that
    /// changes mid-download fails instead of producing a mixed snapshot.
    pub async fn handle_read_download_chunk(
        this: Entity<Self>,
        message: TypedEnvelope<proto::DownloadFileChunk>,
        cx: AsyncApp,
    ) -> Result<proto::DownloadFileChunkResponse> {
        use std::io::{Read as _, Seek as _};
        let request = message.payload;
        let path = RelPath::from_unix_str(&request.path)?;
        let (worktree, fs) = this.read_with(&cx, |this, cx| {
            let worktree = this
                .worktree_store
                .read(cx)
                .worktree_for_id(WorktreeId::from_proto(request.worktree_id), cx);
            (worktree, this.fs.clone())
        });
        let worktree = worktree.context("worktree not found")?;
        let abs_path = worktree.read_with(&cx, |worktree, _| worktree.absolutize(&path));
        let metadata = fs.metadata(&abs_path).await?.context("file not found")?;
        anyhow::ensure!(!metadata.is_dir && !metadata.is_fifo, "not a regular file");
        anyhow::ensure!(
            metadata.len <= project::file_download::MAX_DOWNLOAD_FILE_BYTES,
            "file is too large to download"
        );
        anyhow::ensure!(request.offset <= metadata.len, "offset is invalid");
        let mtime: proto::Timestamp = metadata.mtime.into();
        if request.offset > 0 {
            anyhow::ensure!(
                request.expected_size == metadata.len && request.expected_mtime == Some(mtime),
                "file changed while downloading"
            );
        }
        let max_chunk = if request.max_bytes == 0 {
            project::file_download::MAX_DOWNLOAD_CHUNK_BYTES
        } else {
            (request.max_bytes as usize).min(project::file_download::MAX_DOWNLOAD_CHUNK_BYTES)
        };
        let length = (metadata.len - request.offset).min(max_chunk as u64) as usize;
        let mut handle = fs.open_sync(&abs_path).await?;
        let content = cx
            .background_spawn(async move {
                handle.seek(std::io::SeekFrom::Start(request.offset))?;
                let mut content = vec![0; length];
                handle.read_exact(&mut content)?;
                anyhow::Ok(content)
            })
            .await?;
        let after = fs
            .metadata(&abs_path)
            .await?
            .context("file removed while downloading")?;
        anyhow::ensure!(
            after.len == metadata.len && after.mtime == metadata.mtime,
            "file changed while downloading"
        );
        let file = worktree.read_with(&cx, |worktree, _| {
            let entry = worktree.entry_for_path(&path);
            proto::File {
                worktree_id: request.worktree_id,
                entry_id: entry.map(|entry| entry.id.to_proto()),
                path: request.path.clone(),
                mtime: Some(mtime),
                is_deleted: false,
                is_historic: false,
                is_private: entry.is_some_and(|entry| entry.is_private),
            }
        });
        Ok(proto::DownloadFileChunkResponse {
            file: Some(file),
            content,
            total_size: metadata.len,
        })
    }

    /// Pages through a worktree directory straight from the filesystem, so the
    /// client can download files that the worktree snapshot never loaded.
    pub async fn handle_list_worktree_files(
        this: Entity<Self>,
        message: TypedEnvelope<proto::ListWorktreeFiles>,
        cx: AsyncApp,
    ) -> Result<proto::ListWorktreeFilesResponse> {
        let request = message.payload;
        let root: Arc<RelPath> = Arc::from(RelPath::from_unix_str(&request.path)?);
        let cursor = if request.cursor.is_empty() {
            None
        } else {
            let cursor = RelPath::from_unix_str(&request.cursor)?;
            anyhow::ensure!(
                cursor.starts_with(&root),
                "cursor is outside the requested directory"
            );
            Some(cursor)
        };

        let (worktree, fs) = this.read_with(&cx, |this, cx| {
            (
                this.worktree_store
                    .read(cx)
                    .worktree_for_id(WorktreeId::from_proto(request.worktree_id), cx),
                this.fs.clone(),
            )
        });
        let worktree = worktree.context("worktree not found")?;
        let (root_abs, settings) = worktree
            .read_with(&cx, |worktree, _| {
                worktree
                    .as_local()
                    .map(|worktree| (worktree.absolutize(&root), worktree.settings()))
            })
            .context("worktree is not local")?;

        let max_files = match request.max_files {
            0 => crate::file_listing::DEFAULT_PAGE_FILES,
            max_files => max_files as usize,
        };
        let mut walker =
            crate::file_listing::WorktreeFileWalker::new(fs, settings, &root_abs, root).await?;
        let page = walker.next_page(cursor, max_files).await?;
        let next_cursor = if page.complete {
            String::new()
        } else {
            page.paths
                .last()
                .map(|path| path.as_unix_str().to_owned())
                .unwrap_or_default()
        };

        Ok(proto::ListWorktreeFilesResponse {
            paths: page
                .paths
                .iter()
                .map(|path| path.as_unix_str().to_owned())
                .collect(),
            next_cursor,
            sizes: page.sizes,
        })
    }

    async fn handle_download_bundle(
        this: Entity<Self>,
        message: TypedEnvelope<proto::DownloadBundle>,
        cx: AsyncApp,
    ) -> Result<proto::DownloadBundleResponse> {
        let request = message.payload;
        let (worktree, fs) = this.read_with(&cx, |this, cx| {
            (
                this.worktree_store
                    .read(cx)
                    .worktree_for_id(WorktreeId::from_proto(request.worktree_id), cx),
                this.fs.clone(),
            )
        });
        let (root, settings) = worktree
            .context("worktree not found")?
            .read_with(&cx, |worktree, _| {
                worktree
                    .as_local()
                    .map(|local| (worktree.abs_path(), local.settings()))
            })
            .context("worktree is not local")?;
        cx.background_spawn(async move {
            crate::file_listing::pack_download(fs, settings, &root, request).await
        })
        .await
    }

    pub async fn handle_download_file_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::DownloadFileByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::DownloadFileResponse> {
        log::debug!(
            "handle_download_file_by_path: received request: {:?}",
            message.payload
        );

        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path = RelPath::from_unix_str(&message.payload.path)?;
        let project_id = message.payload.project_id;
        let file_id = message.payload.file_id;
        log::debug!(
            "handle_download_file_by_path: worktree_id={:?}, path={:?}, file_id={}",
            worktree_id,
            path,
            file_id
        );
        use proto::create_file_for_peer::Variant;

        let (worktree_store, session): (Entity<WorktreeStore>, AnyProtoClient) = this
            .read_with(&cx, |this, _| {
                (this.worktree_store.clone(), this.session.clone())
            });

        let worktree = worktree_store
            .read_with(&cx, |store, cx| store.worktree_for_id(worktree_id, cx))
            .context("worktree not found")?;

        let download_task = worktree.update(&mut cx, |worktree: &mut Worktree, cx| {
            worktree.load_binary_file(path.as_ref(), cx)
        });

        let downloaded_file = download_task.await?;
        let content = downloaded_file.content;
        let file = downloaded_file.file;
        log::debug!(
            "handle_download_file_by_path: file loaded, content_size={}",
            content.len()
        );

        let proto_file = worktree.read_with(&cx, |_worktree: &Worktree, cx| file.to_proto(cx));
        log::debug!(
            "handle_download_file_by_path: using client-provided file_id={}",
            file_id
        );

        let state = proto::FileState {
            id: file_id,
            file: Some(proto_file),
            content_size: content.len() as u64,
        };

        log::debug!("handle_download_file_by_path: sending State message");
        session.send(proto::CreateFileForPeer {
            project_id,
            peer_id: Some(REMOTE_SERVER_PEER_ID),
            variant: Some(Variant::State(state)),
        })?;

        const CHUNK_SIZE: usize = 1024 * 1024; // 1MB chunks
        let num_chunks = content.len().div_ceil(CHUNK_SIZE);
        log::debug!(
            "handle_download_file_by_path: sending {} chunks",
            num_chunks
        );
        for (i, chunk) in content.chunks(CHUNK_SIZE).enumerate() {
            log::trace!(
                "handle_download_file_by_path: sending chunk {}/{}, size={}",
                i + 1,
                num_chunks,
                chunk.len()
            );
            session.send(proto::CreateFileForPeer {
                project_id,
                peer_id: Some(REMOTE_SERVER_PEER_ID),
                variant: Some(Variant::Chunk(proto::FileChunk {
                    file_id,
                    data: chunk.to_vec(),
                })),
            })?;
        }

        log::debug!(
            "handle_download_file_by_path: returning file_id={}",
            file_id
        );
        Ok(proto::DownloadFileResponse { file_id })
    }

    async fn handle_get_system_stats(
        _this: Entity<Self>,
        _message: TypedEnvelope<proto::GetSystemStats>,
        cx: AsyncApp,
    ) -> Result<proto::GetSystemStatsResponse> {
        cx.background_spawn(async move {
            static SAMPLER: OnceLock<Mutex<SystemStatsSampler>> = OnceLock::new();
            let sampler = SAMPLER.get_or_init(|| Mutex::new(SystemStatsSampler::new()));
            let mut sampler = sampler
                .lock()
                .map_err(|_| anyhow!("system statistics sampler is unavailable"))?;
            Ok(sampler.sample())
        })
        .await
    }

    async fn handle_create_persistent_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::CreatePersistentTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::CreatePersistentTerminalResponse> {
        // A hosted session belongs to the project that created it rather than to
        // the shell's working directory, which may be a subdirectory of the
        // worktree. The client lists and re-attaches by this same first worktree,
        // so both sides have to agree on it.
        let (manager, hosted, project_root) = this.read_with(&cx, |this, cx| {
            (
                this.persistent_terminals.clone(),
                this.hosted_terminals.clone(),
                this.worktree_store
                    .read(cx)
                    .worktrees()
                    .next()
                    .map(|worktree| worktree.read(cx).abs_path().display().to_string()),
            )
        });
        if message.payload.hosted {
            // New clients create their terminals in the independent service so a
            // later promotion never has to move a running PTY.
            return hosted.create(message.payload, project_root).await;
        }
        cx.background_spawn(async move { manager.create(message.payload) })
            .await
    }

    async fn handle_host_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::HostTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::HostTerminalResponse> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.host(message.payload).await
    }

    async fn handle_list_hosted_terminals(
        this: Entity<Self>,
        message: TypedEnvelope<proto::ListHostedTerminals>,
        cx: AsyncApp,
    ) -> Result<proto::ListHostedTerminalsResponse> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.list(message.payload).await
    }

    async fn handle_attach_hosted_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::AttachHostedTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::AttachHostedTerminalResponse> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.attach(message.payload).await
    }

    async fn handle_unhost_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::UnhostTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.unhost(message.payload).await?;
        Ok(proto::Ack {})
    }

    async fn handle_detach_hosted_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::DetachHostedTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.detach(message.payload).await?;
        Ok(proto::Ack {})
    }

    async fn handle_take_hosted_terminal_control(
        this: Entity<Self>,
        message: TypedEnvelope<proto::TakeHostedTerminalControl>,
        cx: AsyncApp,
    ) -> Result<proto::TakeHostedTerminalControlResponse> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.take_control(message.payload).await
    }

    async fn handle_rename_hosted_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::RenameHostedTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.rename(message.payload).await?;
        Ok(proto::Ack {})
    }

    async fn handle_terminate_hosted_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::TerminateHostedTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.terminate(message.payload).await?;
        Ok(proto::Ack {})
    }

    async fn handle_delete_hosted_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::DeleteHostedTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
        hosted.delete(message.payload).await?;
        Ok(proto::Ack {})
    }

    async fn handle_persistent_terminal_input(
        this: Entity<Self>,
        message: TypedEnvelope<proto::PersistentTerminalInput>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        if message.payload.server_instance_id == HOSTED_INSTANCE_ID {
            let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
            return hosted.input(message.payload).await.map(|_| proto::Ack {});
        }
        let manager = this.read_with(&cx, |this, _| this.persistent_terminals.clone());
        cx.background_spawn(async move { manager.input(message.payload) })
            .await?;
        Ok(proto::Ack {})
    }

    async fn handle_resize_persistent_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::ResizePersistentTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        if message.payload.server_instance_id == HOSTED_INSTANCE_ID {
            let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
            return hosted.resize(message.payload).await.map(|_| proto::Ack {});
        }
        let manager = this.read_with(&cx, |this, _| this.persistent_terminals.clone());
        cx.background_spawn(async move { manager.resize(message.payload) })
            .await?;
        Ok(proto::Ack {})
    }

    async fn handle_read_persistent_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::ReadPersistentTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::ReadPersistentTerminalResponse> {
        anyhow::ensure!(
            message.payload.server_instance_id != HOSTED_INSTANCE_ID,
            "hosted terminals stream their output and cannot be polled"
        );
        let manager = this.read_with(&cx, |this, _| this.persistent_terminals.clone());
        cx.background_spawn(async move { manager.read(message.payload) })
            .await
    }

    async fn handle_close_persistent_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::ClosePersistentTerminal>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        if message.payload.server_instance_id == HOSTED_INSTANCE_ID {
            let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
            return hosted.close(message.payload).await.map(|_| proto::Ack {});
        }
        let manager = this.read_with(&cx, |this, _| this.persistent_terminals.clone());
        cx.background_spawn(async move {
            manager.close(
                &message.payload.server_instance_id,
                &message.payload.terminal_id,
            )
        })
        .await?;
        Ok(proto::Ack {})
    }

    async fn handle_subscribe_persistent_terminal(
        this: Entity<Self>,
        message: TypedEnvelope<proto::SubscribePersistentTerminal>,
        cx: AsyncApp,
    ) -> Result<impl Stream<Item = Result<proto::PersistentTerminalOutput>>> {
        if message.payload.server_instance_id == HOSTED_INSTANCE_ID {
            let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
            let outputs = hosted.subscribe(message.payload).await?;
            let (mut frame_tx, frame_rx) = mpsc::unbounded();
            cx.background_spawn(async move {
                while let Ok(frame) = outputs.recv().await {
                    let exited = frame.exited;
                    if frame_tx.send(Ok(frame)).await.is_err() || exited {
                        break;
                    }
                }
            })
            .detach();
            return Ok(frame_rx);
        }
        let manager = this.read_with(&cx, |this, _| this.persistent_terminals.clone());
        let server_instance_id = message.payload.server_instance_id.clone();
        let terminal_id = message.payload.terminal_id.clone();
        let (generation, kick_rx) = cx
            .background_spawn({
                let manager = manager.clone();
                async move { manager.subscribe(message.payload) }
            })
            .await?;

        let (mut frame_tx, frame_rx) = mpsc::unbounded();
        cx.background_spawn(async move {
            loop {
                match manager.pull_output(&server_instance_id, &terminal_id, generation) {
                    Ok(OutputPull::Frame(frame)) => {
                        let exited = frame.exited;
                        if frame_tx.send(Ok(frame)).await.is_err() || exited {
                            break;
                        }
                    }
                    Ok(OutputPull::WaitForKick) => {
                        if kick_rx.recv().await.is_err() {
                            break;
                        }
                    }
                    Ok(OutputPull::Superseded) => break,
                    Err(error) => {
                        log::debug!("persistent terminal output stream ended: {error:#}");
                        break;
                    }
                }
            }
        })
        .detach();
        Ok(frame_rx)
    }

    async fn handle_persistent_terminal_output_credit(
        this: Entity<Self>,
        message: TypedEnvelope<proto::PersistentTerminalOutputCredit>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        if message.payload.server_instance_id == HOSTED_INSTANCE_ID {
            let hosted = this.read_with(&cx, |this, _| this.hosted_terminals.clone());
            return hosted.credit(message.payload).await.map(|_| proto::Ack {});
        }
        let manager = this.read_with(&cx, |this, _| this.persistent_terminals.clone());
        cx.background_spawn(async move { manager.set_output_credit(message.payload) })
            .await?;
        Ok(proto::Ack {})
    }

    async fn handle_create_temporary_file(
        _this: Entity<Self>,
        message: TypedEnvelope<proto::CreateTemporaryFile>,
        _cx: AsyncApp,
    ) -> Result<proto::CreateTemporaryFileResponse> {
        const MAX_TEMPORARY_FILE_BYTES: usize = 100 * 1024 * 1024;
        anyhow::ensure!(
            message.payload.content.len() <= MAX_TEMPORARY_FILE_BYTES,
            "temporary clipboard file exceeds the 100 MiB limit"
        );

        let suggested_name = Path::new(&message.payload.suggested_name)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty() && name.len() <= 255)
            .context("invalid temporary clipboard file name")?;
        anyhow::ensure!(
            suggested_name == message.payload.suggested_name,
            "temporary clipboard file name must not contain a directory"
        );

        let directory = paths::temp_dir().join("clipboard-files");
        async_fs::create_dir_all(&directory).await?;
        cleanup_temporary_files(&directory).await;

        let extension = Path::new(suggested_name)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| format!(".{extension}"))
            .unwrap_or_default();
        let stem = Path::new(suggested_name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .unwrap_or("clipboard-file");
        let path = directory.join(format!("{stem}-{}{extension}", uuid::Uuid::new_v4()));
        let temporary_path = directory.join(format!(".{}.part", uuid::Uuid::new_v4()));

        async_fs::write(&temporary_path, &message.payload.content).await?;
        if let Err(error) = async_fs::rename(&temporary_path, &path).await {
            if let Err(cleanup_error) = async_fs::remove_file(&temporary_path).await {
                log::warn!("failed to remove temporary clipboard staging file: {cleanup_error:#}");
            }
            return Err(error.into());
        }

        Ok(proto::CreateTemporaryFileResponse {
            path: path.to_string_lossy().into_owned(),
        })
    }

    async fn handle_create_remote_directory(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::CreateRemoteDirectory>,
        cx: AsyncApp,
    ) -> Result<proto::CreateRemoteDirectoryResponse> {
        let fs = cx.read_entity(&this, |this, _| this.fs.clone());
        let expanded = PathBuf::from(shellexpand::tilde(&envelope.payload.path).to_string());
        anyhow::ensure!(
            expanded.is_absolute(),
            "remote directory path must be absolute"
        );

        fs.create_dir(&expanded).await?;
        let canonicalized = fs.canonicalize(&expanded).await?;
        Ok(proto::CreateRemoteDirectoryResponse {
            path: canonicalized.to_string_lossy().into_owned(),
        })
    }

    pub async fn handle_open_new_buffer(
        this: Entity<Self>,
        _message: TypedEnvelope<proto::OpenNewBuffer>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let (buffer_store, buffer) = this.update(&mut cx, |this, cx| {
            let buffer_store = this.buffer_store.clone();
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.create_buffer(None, true, cx)
            });
            (buffer_store, buffer)
        });

        let buffer = buffer.await?;
        let buffer_id = buffer.read_with(&cx, |b, _| b.remote_id());
        buffer_store.update(&mut cx, |buffer_store, cx| {
            buffer_store
                .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                .detach_and_log_err(cx);
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    async fn handle_toggle_lsp_logs(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ToggleLspLogs>,
        cx: AsyncApp,
    ) -> Result<()> {
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        let server_id = LanguageServerId::from_proto(envelope.payload.server_id);
        let lsp_store = this.read_with(&cx, |this, _| this.lsp_store.downgrade());
        cx.update(|cx| {
            let log_store = cx
                .try_global::<GlobalLogStore>()
                .map(|global_log_store| global_log_store.0.clone())
                .context("lsp logs store is missing")?;
            let toggled_log_kind =
                match proto::toggle_lsp_logs::LogType::try_from(envelope.payload.log_type)
                    .ok()
                    .context("invalid log type")?
                {
                    proto::toggle_lsp_logs::LogType::Log => LogKind::Logs,
                    proto::toggle_lsp_logs::LogType::Trace => LogKind::Trace,
                    proto::toggle_lsp_logs::LogType::Rpc => LogKind::Rpc,
                };
            let server_key =
                LanguageServerLogKey::new(LanguageServerKind::LocalSsh { lsp_store }, server_id);
            log_store.update(cx, |log_store, cx| {
                log_store.set_downstream_log_stream(
                    &server_key,
                    peer_id,
                    toggled_log_kind,
                    envelope.payload.enabled,
                    cx,
                );
            });
            anyhow::Ok(())
        })?;

        Ok(())
    }

    async fn handle_open_server_settings(
        this: Entity<Self>,
        _: TypedEnvelope<proto::OpenServerSettings>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let settings_path = paths::settings_file();
        let (worktree, path) = this
            .update(&mut cx, |this, cx| {
                this.worktree_store.update(cx, |worktree_store, cx| {
                    worktree_store.find_or_create_worktree(settings_path, false, cx)
                })
            })
            .await?;

        let (buffer, buffer_store) = this.update(&mut cx, |this, cx| {
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.open_buffer(
                    ProjectPath {
                        worktree_id: worktree.read(cx).id(),
                        path,
                    },
                    cx,
                )
            });

            (buffer, this.buffer_store.clone())
        });

        let buffer = buffer.await?;

        let buffer_id = cx.update(|cx| {
            if buffer.read(cx).is_empty() {
                buffer.update(cx, |buffer, cx| {
                    buffer.edit([(0..0, initial_server_settings_content())], None, cx)
                });
            }

            let buffer_id = buffer.read(cx).remote_id();

            buffer_store.update(cx, |buffer_store, cx| {
                buffer_store
                    .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                    .detach_and_log_err(cx);
            });

            buffer_id
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    async fn handle_spawn_kernel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::SpawnKernel>,
        cx: AsyncApp,
    ) -> Result<proto::SpawnKernelResponse> {
        let fs = this.update(&mut cx.clone(), |this, _| this.fs.clone());

        let mut ports = Vec::new();
        for _ in 0..5 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            ports.push(port);
        }

        let connection_info = serde_json::json!({
            "shell_port": ports[0],
            "iopub_port": ports[1],
            "stdin_port": ports[2],
            "control_port": ports[3],
            "hb_port": ports[4],
            "ip": "127.0.0.1",
            "key": uuid::Uuid::new_v4().to_string(),
            "transport": "tcp",
            "signature_scheme": "hmac-sha256",
            "kernel_name": envelope.payload.kernel_name,
        });

        let connection_file_content = serde_json::to_string_pretty(&connection_info)?;
        let kernel_id = uuid::Uuid::new_v4().to_string();

        let connection_file_path = std::env::temp_dir().join(format!("kernel-{}.json", kernel_id));
        fs.save(
            &connection_file_path,
            &connection_file_content.as_str().into(),
            language::LineEnding::Unix,
        )
        .await?;

        let working_directory = if envelope.payload.working_directory.is_empty() {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        } else {
            Some(envelope.payload.working_directory)
        };

        // Spawn kernel (Assuming python for now, or we'd need to parse kernelspec logic here or pass the command)

        // Spawn kernel
        let spawn_kernel = |binary: &str, args: &[String]| {
            let mut command = smol::process::Command::new(binary);

            if !args.is_empty() {
                for arg in args {
                    if arg == "{connection_file}" {
                        command.arg(&connection_file_path);
                    } else {
                        command.arg(arg);
                    }
                }
            } else {
                command
                    .arg("-m")
                    .arg("ipykernel_launcher")
                    .arg("-f")
                    .arg(&connection_file_path);
            }

            // This ensures subprocesses spawned from the kernel use the correct Python environment
            let python_bin_dir = std::path::Path::new(binary).parent();
            if let Some(bin_dir) = python_bin_dir {
                if let Some(path_var) = std::env::var_os("PATH") {
                    let mut paths = std::env::split_paths(&path_var).collect::<Vec<_>>();
                    paths.insert(0, bin_dir.to_path_buf());
                    if let Ok(new_path) = std::env::join_paths(paths) {
                        command.env("PATH", new_path);
                    }
                }

                if let Some(venv_root) = bin_dir.parent() {
                    command.env("VIRTUAL_ENV", venv_root.to_string_lossy().to_string());
                }
            }

            if let Some(wd) = &working_directory {
                command.current_dir(wd);
            }
            command.spawn()
        };

        // We need to manage the child process lifecycle
        let child = if !envelope.payload.command.is_empty() {
            spawn_kernel(&envelope.payload.command, &envelope.payload.args).context(format!(
                "failed to spawn kernel process (command: {})",
                envelope.payload.command
            ))?
        } else if let Some(venv_python) = working_directory
            .as_ref()
            .and_then(|wd| find_venv_python(wd))
        {
            let path_str = venv_python.to_string_lossy().to_string();
            spawn_kernel(&path_str, &[]).context(format!(
                "failed to spawn kernel process (venv: {})",
                path_str
            ))?
        } else {
            spawn_kernel("python3", &[])
                .or_else(|_| spawn_kernel("python", &[]))
                .context("failed to spawn kernel process (tried python3 and python)")?
        };

        this.update(&mut cx.clone(), |this, _cx| {
            this.kernels.insert(kernel_id.clone(), child);
        });

        Ok(proto::SpawnKernelResponse {
            kernel_id,
            connection_file: connection_file_content,
        })
    }

    async fn handle_kill_kernel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::KillKernel>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let kernel_id = envelope.payload.kernel_id;
        let child = this.update(&mut cx, |this, _| this.kernels.remove(&kernel_id));
        if let Some(mut child) = child {
            child.kill().log_err();
        }
        Ok(proto::Ack {})
    }

    async fn handle_find_search_candidates(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FindSearchCandidates>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        let message = envelope.payload;
        let query = SearchQuery::from_proto(
            message.query.context("missing query field")?,
            PathStyle::local(),
        )?;

        let project_id = message.project_id;
        let buffer_store = this.read_with(&cx, |this, _| this.buffer_store.clone());
        let handle = message.handle;
        let client = this.read_with(&cx, |project, _| project.session.clone());
        let search_buffer_batches =
            this.read_with(&cx, |project, _| project.search_buffer_batches.clone());
        let task = cx.spawn(async move |cx| {
            let results = this.update(cx, |this, cx| {
                project::Search::local(
                    this.fs.clone(),
                    this.buffer_store.clone(),
                    this.worktree_store.clone(),
                    message.limit as _,
                    cx,
                )
                .into_handle(query, cx)
                .matching_buffers(cx)
            });
            let mut batches = std::pin::pin!(
                results
                    .rx
                    .map(|(buffer, _)| buffer)
                    .ready_chunks(MAX_SEARCH_CANDIDATES_PER_BATCH)
            );
            while let Some(buffers) = batches.next().await {
                let (completion, completed) = oneshot::channel();
                search_buffer_batches
                    .send(SearchBufferBatch {
                        buffers,
                        handle,
                        peer_id,
                        project_id,
                        completion,
                    })
                    .await?;
                completed.await??;
            }

            client
                .request(proto::FindSearchCandidatesChunk {
                    handle,
                    peer_id: Some(peer_id),
                    project_id,
                    variant: Some(proto::find_search_candidates_chunk::Variant::Done(
                        proto::FindSearchCandidatesDone {},
                    )),
                })
                .await?;
            anyhow::Ok(())
        });
        buffer_store.update(&mut cx, |store, _| {
            store.register_ongoing_project_search((peer_id, handle), task);
        });

        Ok(proto::Ack {})
    }

    async fn send_search_candidates(
        client: &AnyProtoClient,
        batch: &SearchBufferBatch,
        buffer_ids: Vec<u64>,
    ) -> Result<()> {
        client
            .request(proto::FindSearchCandidatesChunk {
                handle: batch.handle,
                peer_id: Some(batch.peer_id),
                project_id: batch.project_id,
                variant: Some(proto::find_search_candidates_chunk::Variant::Matches(
                    proto::FindSearchCandidatesMatches { buffer_ids },
                )),
            })
            .await?;
        Ok(())
    }

    // Goes from client to host.
    async fn handle_find_search_candidates_cancel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FindSearchCandidatesCancelled>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let buffer_store = this.read_with(&mut cx, |this, _| this.buffer_store.clone());
        BufferStore::handle_find_search_candidates_cancel(buffer_store, envelope, cx).await
    }

    async fn handle_list_remote_directory(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ListRemoteDirectory>,
        cx: AsyncApp,
    ) -> Result<proto::ListRemoteDirectoryResponse> {
        let fs = cx.read_entity(&this, |this, _| this.fs.clone());
        let expanded = PathBuf::from(shellexpand::tilde(&envelope.payload.path).to_string());
        let check_info = envelope
            .payload
            .config
            .as_ref()
            .is_some_and(|config| config.is_dir);

        let mut entries = Vec::new();
        let mut entry_info = Vec::new();
        let mut response = fs.read_dir(&expanded).await?;
        while let Some(path) = response.next().await {
            let path = path?;
            if let Some(file_name) = path.file_name() {
                entries.push(file_name.to_string_lossy().into_owned());
                if check_info {
                    let is_dir = fs.is_dir(&path).await;
                    entry_info.push(proto::EntryInfo { is_dir });
                }
            }
        }
        Ok(proto::ListRemoteDirectoryResponse {
            entries,
            entry_info,
        })
    }

    async fn handle_get_path_metadata(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetPathMetadata>,
        cx: AsyncApp,
    ) -> Result<proto::GetPathMetadataResponse> {
        let fs = cx.read_entity(&this, |this, _| this.fs.clone());
        let expanded = PathBuf::from(shellexpand::tilde(&envelope.payload.path).to_string());

        let metadata = fs.metadata(&expanded).await?;
        let is_dir = metadata.map(|metadata| metadata.is_dir).unwrap_or(false);
        let path = if envelope.payload.canonicalize && metadata.is_some() {
            fs.canonicalize(&expanded)
                .await?
                .to_str()
                .context("canonical file path is not valid UTF-8")?
                .to_owned()
        } else {
            expanded.to_string_lossy().into_owned()
        };

        Ok(proto::GetPathMetadataResponse {
            exists: metadata.is_some(),
            is_dir,
            path,
        })
    }

    async fn handle_shutdown_remote_server(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::ShutdownRemoteServer>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        cx.spawn(async move |cx| {
            cx.update(|cx| {
                // TODO: This is a hack, because in a headless project, shutdown isn't executed
                // when calling quit, but it should be.
                cx.shutdown();
                cx.quit();
            })
        })
        .detach();

        Ok(proto::Ack {})
    }

    pub async fn handle_ping(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::Ping>,
        _cx: AsyncApp,
    ) -> Result<proto::Ack> {
        log::debug!("Received ping from client");
        Ok(proto::Ack {})
    }

    async fn handle_get_processes(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::GetProcesses>,
        _cx: AsyncApp,
    ) -> Result<proto::GetProcessesResponse> {
        let mut processes = Vec::new();
        let refresh_kind = RefreshKind::nothing().with_processes(
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::Always),
        );

        for process in System::new_with_specifics(refresh_kind)
            .processes()
            .values()
        {
            let name = process.name().to_string_lossy().into_owned();
            let command = process
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect::<Vec<_>>();

            processes.push(proto::ProcessInfo {
                pid: process.pid().as_u32(),
                name,
                command,
            });
        }

        processes.sort_by_key(|p| p.name.clone());

        Ok(proto::GetProcessesResponse { processes })
    }

    async fn handle_get_remote_profiling_data(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetRemoteProfilingData>,
        cx: AsyncApp,
    ) -> Result<proto::GetRemoteProfilingDataResponse> {
        let foreground_only = envelope.payload.foreground_only;

        let (deltas, now_nanos) = cx.update(|cx| {
            let timings = if foreground_only {
                vec![gpui::profiler::get_current_thread_timings(
                    TasksIncluded::OnlyCompleted,
                )]
            } else {
                gpui::profiler::get_all_timings(TasksIncluded::OnlyCompleted)
            };
            this.update(cx, |this, _cx| {
                let deltas = this.profiling_collector.collect_unseen(timings);
                let now_nanos = Instant::now()
                    .duration_since(this.profiling_collector.startup_time())
                    .as_nanos() as u64;
                (deltas, now_nanos)
            })
        });

        let threads = deltas
            .into_iter()
            .map(|delta| proto::RemoteProfilingThread {
                thread_name: delta.thread_name,
                thread_id: delta.thread_id,
                timings: delta
                    .new_timings
                    .into_iter()
                    .map(|t| proto::RemoteProfilingTiming {
                        location: Some(proto::RemoteProfilingLocation {
                            file: t.location.file.to_string(),
                            line: t.location.line,
                            column: t.location.column,
                        }),
                        start_nanos: t.start as u64,
                        duration_nanos: t.duration as u64,
                    })
                    .collect(),
            })
            .collect();

        Ok(proto::GetRemoteProfilingDataResponse { threads, now_nanos })
    }

    async fn handle_get_directory_environment(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetDirectoryEnvironment>,
        mut cx: AsyncApp,
    ) -> Result<proto::DirectoryEnvironment> {
        let shell = task::shell_from_proto(envelope.payload.shell.context("missing shell")?)?;
        let directory = PathBuf::from(envelope.payload.directory);
        let environment = this
            .update(&mut cx, |this, cx| {
                this.environment.update(cx, |environment, cx| {
                    environment.local_directory_environment(&shell, directory.into(), cx)
                })
            })
            .await
            .context("failed to get directory environment")?
            .into_iter()
            .collect();
        Ok(proto::DirectoryEnvironment { environment })
    }

    async fn handle_get_terminal_shell(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetTerminalShell>,
        cx: AsyncApp,
    ) -> Result<proto::GetTerminalShellResponse> {
        let worktree_id = envelope.payload.worktree_id.map(WorktreeId::from_proto);
        let shell = cx.update(|cx| {
            let settings_location = worktree_id.map(|worktree_id| SettingsLocation {
                worktree_id,
                path: RelPath::empty(),
            });
            TerminalSettings::get(settings_location, cx).shell.clone()
        });
        log::debug!("handle_get_terminal_shell: resolved remote terminal shell setting: {shell:?}");

        Ok(proto::GetTerminalShellResponse {
            shell: Some(task::shell_to_proto(shell)),
        })
    }
}

fn prompt_to_proto(
    prompt: &project::LanguageServerPromptRequest,
) -> proto::language_server_prompt_request::Level {
    match prompt.level {
        PromptLevel::Info => proto::language_server_prompt_request::Level::Info(
            proto::language_server_prompt_request::Info {},
        ),
        PromptLevel::Warning => proto::language_server_prompt_request::Level::Warning(
            proto::language_server_prompt_request::Warning {},
        ),
        PromptLevel::Critical => proto::language_server_prompt_request::Level::Critical(
            proto::language_server_prompt_request::Critical {},
        ),
    }
}

fn find_venv_python(working_directory: &str) -> Option<std::path::PathBuf> {
    let wd = std::path::Path::new(working_directory);
    for dir_name in &[".venv", "venv", ".env", "env"] {
        let venv_dir = wd.join(dir_name);
        let has_pyvenv_cfg = venv_dir.join("pyvenv.cfg").is_file();
        let has_activate = venv_dir.join("bin").join("activate").is_file();
        if has_pyvenv_cfg || has_activate {
            let python = venv_dir.join("bin").join("python");
            if python.is_file() {
                return Some(python);
            }
            let python3 = venv_dir.join("bin").join("python3");
            if python3.is_file() {
                return Some(python3);
            }
        }
    }
    None
}

/// Resolves the path requested by an `AddWorktree` message on the project host.
///
/// The client's path style says nothing about this host, so a path that is not
/// absolute here can not name a directory here. Resolving it relative to the
/// working directory or the home directory would create a worktree root that can
/// never exist — typically what happens when a client-local path such as
/// `C:\\Users\\user\\...` reaches a POSIX host.
fn requested_worktree_path(requested: &str) -> Result<PathBuf> {
    use client::ErrorCodeExt;

    let path = PathBuf::from(shellexpand::tilde(requested).to_string());
    if !PathStyle::local().is_absolute(&path) {
        return Err(anyhow!(
            proto::ErrorCode::DevServerProjectPathDoesNotExist.with_tag("path", requested)
        ));
    }
    anyhow::Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_worktree_requires_a_path_on_this_host() {
        assert!(requested_worktree_path("/home/user/project").is_ok());
        assert!(requested_worktree_path("~").is_ok());
        assert!(requested_worktree_path("~/code/project").is_ok());

        if !cfg!(windows) {
            // A client-local Windows path must not be joined onto the home
            // directory and turned into a root that never exists.
            assert!(requested_worktree_path("C:\\Users\\user\\.ssh\\config").is_err());
            assert!(requested_worktree_path("relative/folder").is_err());
            assert!(requested_worktree_path("").is_err());
        }
    }

    /// 系统监控采样只需要进程数量，因此用最小刷新种类；这条用例确认换成
    /// `ProcessRefreshKind::nothing()` 后整机指标与进程计数仍然有效。
    #[test]
    fn stats_sampler_reports_machine_metrics_without_process_details() {
        let mut sampler = SystemStatsSampler::new();
        let stats = sampler.sample();
        assert!(stats.process_count > 0, "进程数量应大于 0");
        assert!(stats.memory_total_bytes > 0, "总内存应大于 0");
        assert!(stats.memory_used_bytes <= stats.memory_total_bytes);
        assert!(!stats.hostname.is_empty(), "主机名不应为空");
        for temperature in &stats.temperatures {
            assert!(!temperature.label.is_empty());
            assert!(temperature.celsius.is_finite());
            assert!((0.0..=150.0).contains(&temperature.celsius));
        }
        for gpu in &stats.gpus {
            assert!(!gpu.name.is_empty());
        }
    }
}
